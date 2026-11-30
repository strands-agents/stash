//! `stash mcp` — the tools of a mount's sources as one MCP server, on stdin and
//! stdout. A harness starts it as a stdio server. Each call goes through the
//! daemon as `stash tool call` does, so the agent gets the same short view, and
//! the whole result is saved as files.
//!
//! ```text
//! claude mcp add stash -- stash mcp team
//! ```

use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use stash_backend::content_id;
use stash_daemon::control::{CallResult, MountState, ToolInfo};
use stash_daemon::home::StashHome;
use stash_daemon::{ControlClient, ControlError};

use stash_sync::notes::SAVE_NOTE_TOOL;

use crate::commands::call::{MAX_INPUT_BYTES, printed};
use crate::commands::notes::save_note;
use crate::commands::search::{render_text, results_of};
use crate::commands::status::snapshot_lines;
use crate::output::outln;
use crate::{McpArgs, SearchArgs};

/// The name of the tool that searches the mount. A source tool's name is
/// `SOURCE__TOOL` or a 64-character hashed form, so no source tool can take
/// this name, [`STATUS`], or [`SAVE_NOTE_TOOL`].
const SEARCH: &str = "search";

/// The name of the tool that gives the status of a mount.
const STATUS: &str = "status";

/// How long after the start of `stash mcp` `initialize` and `tools/list` wait
/// for a mount that starts. A harness reads the instructions and lists the
/// tools once, when it starts the server, which is often before the mount is
/// ready. One deadline for both keeps the whole wait under the time that each
/// harness gives each request by default: 30 s for Codex
/// (`DEFAULT_STARTUP_TIMEOUT`), and 30 s for Claude Code (`MCP_TIMEOUT`).
const START_WAIT: Duration = Duration::from_secs(25);

/// The most hits for each path when a search does not say.
const TOP_K: i64 = 10;

/// The protocol version of the answer when the client asks for one that the
/// server does not speak. A version before it sends batches, which the server
/// does not read.
const MCP_VERSION: &str = "2025-06-18";

/// Each protocol version that the server answers with when the client asks for it.
const VERSIONS: [&str; 2] = [MCP_VERSION, "2025-11-25"];

/// The longest tool name that MCP clients accept.
const MAX_NAME: usize = 64;

/// How long `stash mcp` asks again for a mount that the daemon does not list.
/// A daemon that has just started lists each mount only after it restores it.
const RESTORE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// `Ok` when a running daemon knows mount `name`, in any state: a mount that
/// is still starting serves when it is ready.
fn the_mount_exists(name: &str, home: &StashHome) -> Result<(), String> {
    let client = ControlClient::new(home.control_socket());
    crate::bootstrap::require_daemon(&client, home)?;
    let deadline = std::time::Instant::now() + RESTORE_GRACE;
    loop {
        match client.status(name.to_string()) {
            Ok(status) if status.mount.is_some() => return Ok(()),
            Ok(_) if std::time::Instant::now() >= deadline => {
                return Err(format!(
                    "no mount named {name:?} (use `stash ls` to list mounts)"
                ));
            }
            Ok(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(error) => return Err(error.to_string()),
        }
    }
}

pub fn run(args: McpArgs, home: &StashHome) -> i32 {
    // The harness started its wait for the answers when it started the
    // process, so the wait for the mount counts from here.
    let started = Instant::now();
    // A harness marks a server that exits at start as failed, not as connected
    // with no tools.
    if let Err(error) = the_mount_exists(&args.name, home) {
        tracing::error!("mcp: {error}");
        return 1;
    }
    let server = Server {
        mount: args.name,
        home: home.clone(),
        addresses: Mutex::new(HashMap::new()),
        started,
    };
    // The scope waits for each call in flight before the process ends.
    std::thread::scope(|scope| {
        let mut stdin = std::io::stdin().lock();
        let mut line = Vec::new();
        loop {
            line.clear();
            // Bytes, not a `String`: a line that is not UTF-8 is one bad
            // message, not the end of the session.
            match stdin.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Err(error) => {
                    // The harness owns stdin, so the session is over either
                    // way; the exit code stays 0, as for a closed stdin.
                    tracing::warn!("mcp: could not read stdin: {error}");
                    break;
                }
                Ok(_) => {}
            }
            if line.trim_ascii().is_empty() {
                continue;
            }
            let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                reply(&error(Value::Null, -32700, "the message is not JSON"));
                continue;
            };
            if !message.is_object() {
                reply(&error(
                    Value::Null,
                    -32600,
                    "a message must be one JSON object",
                ));
                continue;
            }
            // A notification has no id, and gets no answer.
            let Some(id) = message.get("id").cloned() else {
                continue;
            };
            let server = &server;
            match message.get("method").and_then(Value::as_str) {
                // A call can take minutes, and `initialize` and a list wait for
                // a mount that starts, so none holds up the next request.
                Some("tools/call") => {
                    scope.spawn(move || reply(&server.call(id, &message)));
                }
                Some(method @ ("initialize" | "tools/list")) => {
                    let method = method.to_owned();
                    scope.spawn(move || reply(&server.answer(id, Some(&method), &message)));
                }
                method => reply(&server.answer(id, method, &message)),
            }
        }
    });
    0
}

struct Server {
    mount: String,
    home: StashHome,
    /// Each tool name of the last `tools/list`, with its source and its tool.
    addresses: Mutex<HashMap<String, (String, String)>>,
    /// When the server started: [`START_WAIT`] counts from here.
    started: Instant,
}

impl Server {
    fn answer(&self, id: Value, method: Option<&str>, message: &Value) -> Value {
        match method {
            Some("initialize") => result(id, self.initialize(message)),
            Some("tools/list") => match self.listed() {
                Ok(tools) => result(id, json!({ "tools": tools })),
                Err(why) => error(id, -32603, &why),
            },
            Some("ping") => result(id, json!({})),
            Some(method) => error(id, -32601, &format!("stash mcp has no method {method:?}")),
            None => error(id, -32600, "stash mcp got a request with no method name"),
        }
    }

    fn initialize(&self, message: &Value) -> Value {
        let version = message
            .pointer("/params/protocolVersion")
            .and_then(Value::as_str)
            .filter(|asked| VERSIONS.contains(asked))
            .unwrap_or(MCP_VERSION);
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "stash", "version": env!("CARGO_PKG_VERSION") },
            "instructions": self.instructions(),
        })
    }

    /// What the agent reads about the server: which servers its tools call,
    /// why to prefer them, and the instructions of each server that gave
    /// some. A mount that starts is waited for, as in [`Server::listed`].
    /// With no daemon, or a mount that does not serve, the servers are not
    /// named.
    fn instructions(&self) -> String {
        let client = ControlClient::new(self.home.control_socket());
        let (tools, said) = self
            .served(|| client.tools_and_instructions(self.mount.clone(), None))
            .unwrap_or_default();
        let mut sources: Vec<String> = tools.into_iter().map(|tool| tool.source).collect();
        sources.dedup();
        render_instructions(&self.mount, &sources, &said).unwrap_or_else(|error| {
            tracing::warn!("the MCP server instructions did not render: {error}");
            String::new()
        })
    }

    /// Each tool of the mount, as `tools/list` gives it. It also keeps the
    /// address of each name, for the calls.
    fn tools(&self) -> Result<Vec<Value>, ControlError> {
        let infos =
            ControlClient::new(self.home.control_socket()).tools(self.mount.clone(), None)?;
        let mut addresses = HashMap::new();
        let mut tools = self.own_tools();
        for info in &infos {
            let name = mcp_name(&info.source, &info.tool, &addresses);
            tools.push(entry(&name, info));
            addresses.insert(name, (info.source.clone(), info.tool.clone()));
        }
        *self
            .addresses
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = addresses;
        Ok(tools)
    }

    /// The tools for `tools/list`. A mount that starts is waited for. A mount
    /// that does not serve then, such as one whose sources all failed, still
    /// lists the tools of this server, so that `status` can say why.
    fn listed(&self) -> Result<Vec<Value>, String> {
        match self.served(|| self.tools()) {
            Ok(tools) => Ok(tools),
            Err(ControlError::Daemon(_)) => Ok(self.own_tools()),
            Err(error) => Err(self.why(error)),
        }
    }

    /// The answer of `ask`, which the daemon refuses while the mount starts.
    /// It asks again until the mount serves, or [`START_WAIT`] after the
    /// start of the server.
    fn served<T>(&self, ask: impl Fn() -> Result<T, ControlError>) -> Result<T, ControlError> {
        let deadline = self.started + START_WAIT;
        loop {
            match ask() {
                // The mount can start to serve between the refusal and the
                // status, so a mount that no longer starts is asked once more.
                Err(ControlError::Daemon(_)) if Instant::now() < deadline && self.starting() => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(ControlError::Daemon(_)) => return ask(),
                answer => return answer,
            }
        }
    }

    /// Whether the mount of this server is `starting`.
    fn starting(&self) -> bool {
        ControlClient::new(self.home.control_socket())
            .status(self.mount.clone())
            .is_ok_and(|status| {
                (status.mount).is_some_and(|mount| mount.state == MountState::Starting)
            })
    }

    /// The tools of this server that call no source tool.
    fn own_tools(&self) -> Vec<Value> {
        let mut tools = vec![search_entry(&self.mount), status_entry(&self.mount)];
        // The rule of the steering: without extraction, the agent is not told
        // to save notes.
        if super::mount_config(&self.home, &self.mount).is_ok_and(|config| config.extracts()) {
            tools.push(save_note_entry(&self.mount));
        }
        tools
    }

    fn call(&self, id: Value, message: &Value) -> Value {
        let name = message
            .pointer("/params/name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if name == SEARCH {
            return self.search(id, message.pointer("/params/arguments"));
        }
        if name == SAVE_NOTE_TOOL {
            return self.save_note(id, message.pointer("/params/arguments"));
        }
        if name == STATUS {
            return self.status(id, message.pointer("/params/arguments"));
        }
        let (source, tool) = match self.address(name) {
            Ok(Some(address)) => address,
            Ok(None) => {
                let why = format!("no tool {name:?}: tools/list names each tool");
                return error(id, -32602, &why);
            }
            Err(why) => return failed(id, &why),
        };
        // MCP makes `arguments` optional, and a client can send it as null.
        let input = message
            .pointer("/params/arguments")
            .filter(|arguments| !arguments.is_null())
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !input.is_object() {
            return failed(id, "the arguments must be one JSON object");
        }
        let bytes = input.to_string().len();
        if bytes > MAX_INPUT_BYTES {
            let why =
                format!("the arguments are {bytes} bytes; a call takes at most {MAX_INPUT_BYTES}");
            return failed(id, &why);
        }
        let client = ControlClient::new(self.home.control_socket())
            .with_request_timeout(ControlClient::CALL_TIMEOUT);
        match client.call_tool(self.mount.clone(), source, tool, input) {
            Ok(called) => result(id, called_content(&called)),
            Err(error) => failed(id, &self.why(error)),
        }
    }

    /// A call of the [`SEARCH`] tool: `stash search` with its `query`, each of
    /// its `path`s (one text, or a list), and its `top_k`, answered with what
    /// `stash search` prints.
    fn search(&self, id: Value, arguments: Option<&Value>) -> Value {
        let text = |key: &str| arguments.and_then(|a| a.get(key)).and_then(Value::as_str);
        let Some(query) = text("query").filter(|query| !query.trim().is_empty()) else {
            return failed(id, "search needs a `query`");
        };
        let path: Vec<String> = match arguments.and_then(|a| a.get("path")) {
            Some(Value::String(one)) => vec![one.clone()],
            Some(Value::Array(many)) => many
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        };
        if path.is_empty() {
            return failed(
                id,
                "search needs a `path`: the path of each source to search, as \
                 `/<source-path>/*`; the `_sources/` pages give each path",
            );
        }
        let top_k = match arguments.and_then(|a| a.get("top_k")) {
            None | Some(Value::Null) => TOP_K,
            Some(given) => match given.as_i64().filter(|k| *k >= 1) {
                Some(k) => k,
                None => return failed(id, "`top_k` must be a whole number of at least 1"),
            },
        };
        let args = SearchArgs {
            name: self.mount.clone(),
            query: query.to_string(),
            path,
            top_k: i32::try_from(top_k).unwrap_or(i32::MAX),
            json: false,
        };
        match results_of(&args, &self.home) {
            Ok(results) => result(
                id,
                json!({ "content": [{ "type": "text", "text": render_text(&results) }] }),
            ),
            Err(why) => failed(id, &why),
        }
    }

    /// A call of the [`SAVE_NOTE_TOOL`] tool: `stash note save` with its
    /// `topic` and its `body`, answered with the line that it prints.
    fn save_note(&self, id: Value, arguments: Option<&Value>) -> Value {
        let text = |key: &str| arguments.and_then(|a| a.get(key)).and_then(Value::as_str);
        let (Some(topic), Some(body)) = (text("topic"), text("body")) else {
            return failed(id, "save_note needs a `topic` and a `body`, each one text");
        };
        match save_note(
            self.mount.clone(),
            topic.to_string(),
            body.to_string(),
            &self.home,
        ) {
            Ok(saved) => result(
                id,
                json!({ "content": [{ "type": "text", "text": saved }] }),
            ),
            Err(why) => failed(id, &why),
        }
    }

    /// A call of the [`STATUS`] tool with the `name` of a mount: the `Status`
    /// request that `stash status NAME` sends, answered with what it prints,
    /// with no styles.
    fn status(&self, id: Value, arguments: Option<&Value>) -> Value {
        let name = arguments
            .and_then(|a| a.get("name"))
            .and_then(Value::as_str);
        let Some(name) = name.filter(|name| !name.trim().is_empty()) else {
            return failed(id, "status needs the `name` of a mount");
        };
        let client = ControlClient::new(self.home.control_socket());
        let status = match client.status(name.to_string()) {
            Ok(status) => status,
            Err(error) => return failed(id, &why(name, error)),
        };
        let Some(lines) = snapshot_lines(name, &status) else {
            return failed(id, &format!("mount {name:?} does not exist"));
        };
        let text: String = lines
            .iter()
            .map(|line| format!("{}\n", anstream::adapter::strip_str(line)))
            .collect();
        result(id, json!({ "content": [{ "type": "text", "text": text }] }))
    }

    /// The source and the tool of `name`. A client can call before it lists,
    /// so a name that is not known yet lists the tools again. A list that
    /// fails is an error that says why, not an unknown tool.
    fn address(&self, name: &str) -> Result<Option<(String, String)>, String> {
        if let Some(address) = self.known(name) {
            return Ok(Some(address));
        }
        self.tools().map_err(|error| self.why(error))?;
        Ok(self.known(name))
    }

    fn known(&self, name: &str) -> Option<(String, String)> {
        let addresses = self
            .addresses
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        addresses.get(name).cloned()
    }

    fn why(&self, error: ControlError) -> String {
        why(&self.mount, error)
    }
}

/// Why a request about mount `mount` failed.
fn why(mount: &str, error: ControlError) -> String {
    match error {
        ControlError::NoDaemon(_) => {
            format!("no mount {mount:?} is being served: the daemon is not running")
        }
        other => other.to_string(),
    }
}

/// `<source>__<tool>`, with each character that MCP does not accept in a name
/// as `_`. A name that is too long, or that another tool has, ends with a hash
/// of the address, so each tool keeps one name.
fn mcp_name(source: &str, tool: &str, taken: &HashMap<String, (String, String)>) -> String {
    let name: String = format!("{source}__{tool}")
        .chars()
        .map(
            |c| match c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                true => c,
                false => '_',
            },
        )
        .collect();
    if name.len() <= MAX_NAME && !taken.contains_key(&name) {
        return name;
    }
    let id = content_id("mcp-name", &[source, tool]);
    let hash = id.get(..8).unwrap_or(&id);
    // The name is ASCII here, so a byte cut is a character cut.
    let head = name.get(..MAX_NAME - hash.len() - 1).unwrap_or(&name);
    format!("{head}_{hash}")
}

/// The `tools/list` entry of the [`SEARCH`] tool. Its words are those of the
/// steering's search section and its rules, so the agent gets one account of
/// when to search.
fn search_entry(mount: &str) -> Value {
    tool_entry(
        SEARCH,
        mount,
        stash_prompts::MCP_SEARCH,
        stash_prompts::MCP_SEARCH_SCHEMA,
        Some(json!({ "readOnlyHint": true })),
    )
}

/// The `tools/list` entry of the [`SAVE_NOTE_TOOL`] tool. Its description
/// points to the Note-taking section of the steering.
fn save_note_entry(mount: &str) -> Value {
    tool_entry(
        SAVE_NOTE_TOOL,
        mount,
        stash_prompts::MCP_SAVE_NOTE,
        stash_prompts::MCP_SAVE_NOTE_SCHEMA,
        None,
    )
}

/// The `tools/list` entry of the [`STATUS`] tool, which takes the `name` of a
/// mount.
fn status_entry(mount: &str) -> Value {
    tool_entry(
        STATUS,
        mount,
        stash_prompts::MCP_STATUS,
        stash_prompts::MCP_STATUS_SCHEMA,
        Some(json!({ "readOnlyHint": true })),
    )
}

/// The `tools/list` entry of a tool of this server, from its description
/// template and its schema file.
fn tool_entry(
    name: &str,
    mount: &str,
    description: &str,
    schema: &str,
    annotations: Option<Value>,
) -> Value {
    let description = stash_prompts::render(description, minijinja::context! { mount })
        .unwrap_or_else(|error| {
            tracing::warn!("the description of the {name} tool did not render: {error}");
            String::new()
        });
    let schema = serde_json::from_str(schema).unwrap_or_else(|error| {
        tracing::warn!("the input schema of the {name} tool is not JSON: {error}");
        json!({ "type": "object" })
    });
    let mut entry = json!({ "name": name, "description": description, "inputSchema": schema });
    if let (Some(entry), Some(annotations)) = (entry.as_object_mut(), annotations) {
        entry.insert("annotations".into(), annotations);
    }
    entry
}

/// The server's `instructions` for `mount`, which name each of its `servers`
/// and end with what each server `said` about how to use it, by its name.
/// A harness gives them to the agent when it connects, also with no `attach`.
/// It gives the agent a server's own instructions when the agent reaches the
/// server without Stash, so the agent gets them here also.
///
/// The whole text is at most `INSTRUCTIONS_BUDGET_CHARS`. When the texts of the
/// servers do not fit, each gets a share of the room that is left ([`shared`]).
fn render_instructions(
    mount: &str,
    servers: &[String],
    said: &BTreeMap<String, String>,
) -> Result<String, minijinja::Error> {
    let render = |said: &BTreeMap<String, String>| {
        stash_prompts::render(
            stash_prompts::MCP_INSTRUCTIONS,
            minijinja::context! {
                mount, servers => servers.to_vec(), said, search => SEARCH, status => STATUS
            },
        )
    };
    let whole = render(said)?;
    if whole.chars().count() <= INSTRUCTIONS_BUDGET_CHARS {
        return Ok(whole);
    }
    let no_text = said
        .keys()
        .map(|name| (name.clone(), String::new()))
        .collect();
    let room = INSTRUCTIONS_BUDGET_CHARS.saturating_sub(render(&no_text)?.chars().count());
    render(&shared(said, room))
}

/// The most characters of the `instructions` of the `stash mcp` server. A
/// harness cuts the instructions of a server (Claude Code keeps 4,096
/// characters), and the MCP servers of the mount share this one text. With no
/// budget, the servers that come last lose their text.
const INSTRUCTIONS_BUDGET_CHARS: usize = 4096;

/// Each text of `said`, cut so that all of them fit in `room` characters. Each
/// text gets an equal share of the room, and a text that is shorter than its
/// share leaves the rest to the others. A text that is cut ends with `…`.
fn shared(said: &BTreeMap<String, String>, room: usize) -> BTreeMap<String, String> {
    // The shortest first, so that the room that a short text leaves goes to
    // the longer ones.
    let mut by_length: Vec<(&String, &String)> = said.iter().collect();
    by_length.sort_by_key(|(_, text)| text.chars().count());
    let mut room = room;
    let mut cut = BTreeMap::new();
    for (place, (name, text)) in by_length.iter().enumerate() {
        let share = room / (by_length.len() - place);
        let kept = if text.chars().count() <= share {
            (*text).clone()
        } else {
            let mut start: String = text.chars().take(share.saturating_sub(1)).collect();
            start.push('…');
            start
        };
        room = room.saturating_sub(kept.chars().count());
        cut.insert((*name).clone(), kept);
    }
    cut
}

/// The `tools/list` entry of a tool: the description and the input schema of
/// the source's tool, from its schema file.
fn entry(name: &str, info: &ToolInfo) -> Value {
    let file: Value = std::fs::read(&info.schema_file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    let description = file
        .get("description")
        .and_then(Value::as_str)
        .or(info.description.as_deref())
        .unwrap_or_default();
    let schema = file
        .get("inputSchema")
        .filter(|schema| schema.is_object())
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object" }));
    let mut tool = Map::new();
    tool.insert("name".into(), json!(name));
    tool.insert("description".into(), json!(description));
    // No `outputSchema`: MCP requires `structuredContent` in each result of a
    // tool that declares one, and this server answers with text only. The
    // full result is in the mount.
    tool.insert("inputSchema".into(), schema);
    // A client that checks `tools/list` can reject the whole list for one
    // entry whose annotations are not an object.
    if let Some(annotations) = file.get("annotations").filter(|a| a.is_object()) {
        tool.insert("annotations".into(), annotations.clone());
    }
    Value::Object(tool)
}

fn reply(message: &Value) {
    outln!("{message}");
}

fn result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The result of a call that ran: what `stash tool call` prints, with
/// `isError` when the tool reported a failure.
fn called_content(called: &CallResult) -> Value {
    json!({
        "content": [{ "type": "text", "text": printed(called) }],
        "isError": called.is_error,
    })
}

/// A call that did not reach the tool: a result that the client shows the
/// agent, with `isError`.
fn failed(id: Value, why: &str) -> Value {
    result(
        id,
        json!({ "content": [{ "type": "text", "text": why }], "isError": true }),
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use stash_daemon::control::MountStatus;

    use super::*;

    /// A new, empty folder for one test.
    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stash-mcp-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn info(dir: &std::path::Path, source: &str, tool: &str, file: Option<Value>) -> ToolInfo {
        let schema_file = dir.join(format!("{source}-{tool}.json"));
        if let Some(file) = file {
            std::fs::write(&schema_file, file.to_string()).unwrap();
        }
        ToolInfo {
            source: source.into(),
            tool: tool.into(),
            description: Some("Short.".into()),
            schema_file: schema_file.display().to_string(),
        }
    }

    #[test]
    fn a_tool_is_named_by_its_source_and_its_tool_in_the_characters_that_mcp_accepts() {
        let none = HashMap::new();
        assert_eq!(
            mcp_name("issues", "search_issues", &none),
            "issues__search_issues"
        );
        assert_eq!(
            mcp_name("gw", "scholarly.search-arxiv", &none),
            "gw__scholarly_search-arxiv"
        );
    }

    #[test]
    fn a_long_name_or_a_name_that_is_taken_ends_with_a_hash_of_its_address() {
        let long = mcp_name("source", &"t".repeat(80), &HashMap::new());
        assert_eq!(long.len(), MAX_NAME, "{long}");
        assert_ne!(long, mcp_name("source", &"t".repeat(81), &HashMap::new()));

        let mut taken = HashMap::new();
        taken.insert("a__b_c".to_string(), ("a".to_string(), "b_c".to_string()));
        let second = mcp_name("a", "b.c", &taken);
        assert!(
            second.starts_with("a__b_c_") && second != "a__b_c",
            "{second}"
        );
    }

    #[test]
    fn an_entry_has_the_description_schema_and_annotations_of_the_tool_file() {
        let dir = folder("entry");
        let file = json!({
            "name": "search",
            "description": "Find issues by text. Long description.",
            "inputSchema": { "type": "object", "required": ["q"] },
            "annotations": { "readOnlyHint": true }
        });
        let tool = entry(
            "issues__search",
            &info(&dir, "issues", "search", Some(file)),
        );

        assert_eq!(tool["name"], "issues__search");
        assert_eq!(
            tool["description"], "Find issues by text. Long description.",
            "a source tool keeps its own description, with no text added to each tool"
        );
        assert_eq!(
            tool["inputSchema"],
            json!({ "type": "object", "required": ["q"] })
        );
        assert_eq!(tool["annotations"], json!({ "readOnlyHint": true }));
    }

    #[test]
    fn a_tool_whose_file_cannot_be_read_takes_any_object_and_its_short_description() {
        let dir = folder("gone");
        let tool = entry("issues__gone", &info(&dir, "issues", "gone", None));

        assert_eq!(tool["inputSchema"], json!({ "type": "object" }));
        assert!(
            tool["description"].as_str().unwrap().starts_with("Short."),
            "{tool}"
        );
        assert!(tool.get("annotations").is_none());
    }

    #[test]
    fn an_entry_never_declares_the_output_schema_of_the_tool_file() {
        let dir = folder("output");
        let file = json!({
            "inputSchema": { "type": "object" },
            "outputSchema": { "type": "object", "required": ["n"] }
        });
        let tool = entry("issues__count", &info(&dir, "issues", "count", Some(file)));

        assert!(tool.get("outputSchema").is_none(), "{tool}");
    }

    #[test]
    fn a_call_that_the_tool_reports_as_failed_answers_with_is_error_and_the_printed_text() {
        let called = |is_error| CallResult {
            dir: "/m/mcp/issues/_tools_results/fails/1".into(),
            files: Vec::new(),
            shown: "error: the tool failed\n".into(),
            is_error,
        };

        let failed = called_content(&called(true));
        let normal = called_content(&called(false));

        assert_eq!(failed["isError"], true, "{failed}");
        assert_eq!(failed["content"][0]["text"], printed(&called(true)));
        assert_eq!(normal["isError"], false, "{normal}");
    }

    #[test]
    fn a_schema_or_annotations_that_are_not_an_object_are_left_out() {
        let dir = folder("null");
        let file = json!({ "inputSchema": "none", "annotations": null });
        let tool = entry("issues__odd", &info(&dir, "issues", "odd", Some(file)));

        assert_eq!(tool["inputSchema"], json!({ "type": "object" }));
        assert!(tool.get("annotations").is_none(), "{tool}");
    }

    #[test]
    fn the_search_tool_needs_a_query_and_a_path_and_says_when_to_search() {
        let tool = search_entry("team");
        assert_eq!(tool["name"], SEARCH);
        assert_eq!(tool["inputSchema"]["required"], json!(["query", "path"]));
        let description = tool["description"].as_str().unwrap();
        assert!(
            description.contains("mount `team`")
                && description.contains("Prefer recall over re-asking")
                && description.contains("Do not search on every turn"),
            "{description}"
        );
        assert!(
            description.contains("Fetch more context")
                && description.contains("It does not search the files already on the mount")
                && description.contains("prefer this tool to a tool of that source")
                && description.contains("which is usually enough"),
            "search fetches into the mount, and a preview is enough: {description}"
        );

        let server = server();
        let search = |arguments: Value| {
            let answer = server.call(
                json!(1),
                &json!({ "params": { "name": SEARCH, "arguments": arguments } }),
            );
            assert_eq!(answer["result"]["isError"], true, "{answer}");
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(search(json!({ "path": ["/a/*"] })).contains("needs a `query`"));
        assert!(search(json!({ "query": "deploy" })).contains("needs a `path`"));
        assert!(
            search(json!({ "query": "deploy", "path": "/a/*" })).contains("is being served"),
            "one path as text is a path, and with no daemon the search says why"
        );
        for top_k in [json!(0), json!("5"), json!(2.5)] {
            assert!(
                search(json!({ "query": "deploy", "path": "/a/*", "top_k": top_k }))
                    .contains("`top_k` must be a whole number of at least 1"),
                "{top_k} is refused in the tool's own words, not as --top-k"
            );
        }
    }

    #[test]
    fn the_search_schema_gives_the_top_k_that_a_search_with_none_uses() {
        let tool = search_entry("team");
        assert_eq!(tool["inputSchema"]["properties"]["top_k"]["default"], TOP_K);
    }

    #[test]
    fn the_save_note_tool_needs_a_topic_and_a_body_and_takes_no_session() {
        let tool = save_note_entry("team");
        assert_eq!(tool["name"], SAVE_NOTE_TOOL);
        assert_eq!(tool["inputSchema"]["required"], json!(["topic", "body"]));
        assert_eq!(
            tool["inputSchema"]["properties"]
                .as_object()
                .map(|properties| properties.len()),
            Some(2),
            "the harness gives the session: {tool}"
        );
        let description = tool["description"].as_str().unwrap();
        assert!(
            description.contains("Follow the Note-taking section of your instructions")
                && description.contains("It returns the path of the saved note file."),
            "{description}"
        );
        let topic = tool["inputSchema"]["properties"]["topic"]["description"]
            .as_str()
            .unwrap();
        assert!(topic.contains("named after its subject"), "{topic}");

        let server = server();
        let save = |arguments: Value| {
            let answer = server.call(
                json!(1),
                &json!({ "params": { "name": SAVE_NOTE_TOOL, "arguments": arguments } }),
            );
            assert_eq!(answer["result"]["isError"], true, "{answer}");
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let body = "## Key facts\n- a fact";
        assert!(save(json!({ "body": body })).contains("needs a `topic` and a `body`"));
        assert!(save(json!({ "topic": "t", "body": 1 })).contains("needs a `topic` and a `body`"));
        assert!(
            save(json!({ "topic": "t", "body": body })).contains("is being served"),
            "with no daemon, the save says why"
        );
    }

    fn server() -> Server {
        // Roots that no daemon serves, so each request finds no daemon.
        let root = std::env::temp_dir().join(format!("stash-mcp-server-{}", std::process::id()));
        Server {
            mount: "team".into(),
            home: StashHome::with_control_root(root.join("data"), root.join("control")).unwrap(),
            addresses: Mutex::new(HashMap::new()),
            started: Instant::now(),
        }
    }

    /// A server of mount `team`, and a daemon that answers each `Status` with
    /// `status`, and each other request with the tools `status` and
    /// `mount_status` of source `ops`.
    fn server_with_a_daemon_that_reports(tag: &str, status: MountStatus) -> Server {
        server_with_a_daemon_whose_mount_starts(tag, status, 0, 0)
    }

    /// A server as [`server_with_a_daemon_that_reports`], whose daemon refuses
    /// the first `refusals` requests that are not `Status`, as it does for a
    /// mount that starts, and shows `starting` in its first `starting`
    /// statuses.
    fn server_with_a_daemon_whose_mount_starts(
        tag: &str,
        status: MountStatus,
        refusals: usize,
        starting: usize,
    ) -> Server {
        use std::io::{BufReader, Write};

        use stash_daemon::control::{Command, ControlRequest, ControlResponse};

        // Not `temp_dir()`: a long TMPDIR pushes the socket path past the
        // `sun_path` limit.
        let root =
            std::path::Path::new("/tmp").join(format!("stash-mcp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(home.control_socket()).unwrap();
        std::thread::spawn(move || {
            let (mut statuses, mut refused) = (0, 0);
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut body = String::new();
                BufReader::new(&stream).read_line(&mut body).unwrap();
                let request: ControlRequest = serde_json::from_str(&body).unwrap();
                let response = match request.command {
                    Command::Status { selector, .. } => {
                        let mut status = match selector.as_str() {
                            "team" => status.clone(),
                            _ => MountStatus::default(),
                        };
                        if statuses < starting
                            && let Some(mount) = status.mount.as_mut()
                        {
                            mount.state = stash_daemon::control::MountState::Starting;
                        }
                        statuses += 1;
                        ControlResponse::Status {
                            status: Box::new(status),
                        }
                    }
                    _ if refused < refusals => {
                        refused += 1;
                        ControlResponse::Err {
                            message: "mount \"team\" is starting".into(),
                        }
                    }
                    _ => ControlResponse::Tools {
                        tools: [STATUS, "mount_status"]
                            .map(|tool| ToolInfo {
                                source: "ops".into(),
                                tool: tool.into(),
                                description: None,
                                schema_file: String::new(),
                            })
                            .into(),
                        instructions: BTreeMap::new(),
                    },
                };
                stream
                    .write_all(&serde_json::to_vec(&response).unwrap())
                    .unwrap();
            }
        });
        Server {
            mount: "team".into(),
            home,
            addresses: Mutex::new(HashMap::new()),
            started: Instant::now(),
        }
    }

    fn remove_the_test_home(server: &Server) {
        std::fs::remove_dir_all(server.home.root().parent().unwrap()).unwrap();
    }

    /// The status of a ready mount `team` whose MCP source `down` did not start.
    fn a_mount_with_a_source_that_did_not_start() -> MountStatus {
        use stash_daemon::control::{MountResponse, MountState, SourceState, SourceStatus};

        MountStatus {
            mount: Some(MountResponse {
                name: "team".into(),
                mount_point: "/tmp/stash".into(),
                running: true,
                uptime_seconds: 60.0,
                state: MountState::Ready,
                unbound: Vec::new(),
                error: None,
            }),
            sources: vec![
                SourceStatus {
                    name: "team".into(),
                    kind: "agentcore-memory".into(),
                    state: SourceState::Ok,
                },
                SourceStatus {
                    name: "down".into(),
                    kind: "mcp".into(),
                    state: SourceState::Failed {
                        reason: "connection refused".into(),
                    },
                },
            ],
            ..MountStatus::default()
        }
    }

    #[test]
    fn the_tool_list_has_a_status_tool_that_takes_the_name_of_a_mount_and_only_reads() {
        let server =
            server_with_a_daemon_that_reports("list", a_mount_with_a_source_that_did_not_start());

        let listed = server.answer(json!(1), Some("tools/list"), &json!({}));

        let tools = listed["result"]["tools"].as_array().unwrap();
        let names: Vec<&Value> = tools.iter().map(|tool| &tool["name"]).collect();
        assert_eq!(
            names,
            [SEARCH, STATUS, "ops__status", "ops__mount_status"],
            "a source tool named status keeps its own name"
        );
        let status = &tools[1];
        assert_eq!(status["inputSchema"]["required"], json!(["name"]));
        assert_eq!(
            status["inputSchema"]["properties"]["name"]["type"],
            "string"
        );
        assert_eq!(status["annotations"], json!({ "readOnlyHint": true }));
        let description = status["description"].as_str().unwrap();
        assert!(
            description.contains("`stash status NAME`")
                && description.contains("This server serves the mount `team`."),
            "{description}"
        );
        remove_the_test_home(&server);
    }

    fn listed_names(server: &Server) -> Vec<Value> {
        let listed = server.answer(json!(1), Some("tools/list"), &json!({}));
        let tools = listed["result"]["tools"].as_array().unwrap();
        tools.iter().map(|tool| tool["name"].clone()).collect()
    }

    #[test]
    fn a_tool_list_waits_for_a_mount_that_starts_and_then_lists_each_tool() {
        let server = server_with_a_daemon_whose_mount_starts(
            "starts",
            a_mount_with_a_source_that_did_not_start(),
            2,
            2,
        );

        assert_eq!(
            listed_names(&server),
            [SEARCH, STATUS, "ops__status", "ops__mount_status"],
            "a harness lists the tools once, so the list has the tools of the sources"
        );
        remove_the_test_home(&server);
    }

    #[test]
    fn a_tool_list_asks_again_for_a_mount_that_serves_after_the_refusal_and_before_the_status() {
        let server = server_with_a_daemon_whose_mount_starts(
            "race",
            a_mount_with_a_source_that_did_not_start(),
            1,
            0,
        );

        assert_eq!(
            listed_names(&server),
            [SEARCH, STATUS, "ops__status", "ops__mount_status"]
        );
        remove_the_test_home(&server);
    }

    #[test]
    fn a_tool_list_of_a_failed_mount_does_not_wait_and_lists_the_tools_of_stash_mcp() {
        let mut failed = a_mount_with_a_source_that_did_not_start();
        if let Some(mount) = failed.mount.as_mut() {
            mount.state = MountState::Failed;
        }
        let server = server_with_a_daemon_whose_mount_starts("failed", failed, usize::MAX, 0);

        let start = Instant::now();
        let names = listed_names(&server);

        assert_eq!(names, [SEARCH, STATUS]);
        assert!(
            start.elapsed() < START_WAIT / 5,
            "a mount that does not start is not waited for: {:?}",
            start.elapsed()
        );
        remove_the_test_home(&server);
    }

    #[test]
    fn initialize_waits_for_a_mount_that_starts_and_its_instructions_name_its_servers() {
        let server = server_with_a_daemon_whose_mount_starts(
            "init",
            a_mount_with_a_source_that_did_not_start(),
            2,
            2,
        );

        let initialized = server.answer(json!(1), Some("initialize"), &json!({}));

        let instructions = initialized["result"]["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("the Stash mount `team` serves (ops)"),
            "the harness reads the instructions once: {instructions}"
        );
        remove_the_test_home(&server);
    }

    #[test]
    fn the_wait_counts_from_the_start_of_the_server_so_a_list_after_a_wait_does_not_wait_again() {
        let mut server = server_with_a_daemon_whose_mount_starts(
            "deadline",
            a_mount_with_a_source_that_did_not_start(),
            usize::MAX,
            usize::MAX,
        );
        server.started = Instant::now().checked_sub(START_WAIT).unwrap();

        let start = Instant::now();
        let names = listed_names(&server);

        assert_eq!(names, [SEARCH, STATUS]);
        assert!(
            start.elapsed() < START_WAIT / 5,
            "the wait ended {START_WAIT:?} after the start: {:?}",
            start.elapsed()
        );
        remove_the_test_home(&server);
    }

    #[test]
    fn the_status_tool_names_each_source_that_did_not_start_and_its_error_in_plain_text() {
        let server =
            server_with_a_daemon_that_reports("down", a_mount_with_a_source_that_did_not_start());

        let answer = server.call(
            json!(1),
            &json!({ "params": { "name": STATUS, "arguments": { "name": "team" } } }),
        );

        assert_eq!(answer["result"]["isError"], Value::Null, "{answer}");
        let text = answer["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("  state: ready\n")
                && text.contains("  health: degraded (1 of 2 sources not started: down)\n")
                && text.contains("  down (mcp): not started (connection refused)\n"),
            "{text}"
        );
        assert!(!text.contains('\u{1b}'), "no ANSI style: {text:?}");
        remove_the_test_home(&server);
    }

    #[test]
    fn the_status_tool_answers_a_missing_name_a_mount_that_does_not_exist_or_no_daemon_with_is_error()
     {
        let ghost =
            server_with_a_daemon_that_reports("ghost", a_mount_with_a_source_that_did_not_start());
        let call = |server: &Server, arguments: Value| {
            let params = json!({ "params": { "name": STATUS, "arguments": arguments } });
            let answer = server.call(json!(1), &params);
            assert_eq!(answer["result"]["isError"], true, "{answer}");
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };

        assert_eq!(
            call(&ghost, json!({})),
            "status needs the `name` of a mount"
        );
        assert_eq!(
            call(&ghost, json!({ "name": " " })),
            "status needs the `name` of a mount"
        );
        assert_eq!(
            call(&ghost, json!({ "name": "other" })),
            r#"mount "other" does not exist"#
        );
        assert_eq!(
            call(&server(), json!({ "name": "other" })),
            r#"no mount "other" is being served: the daemon is not running"#,
            "with no daemon, the status says why"
        );
        remove_the_test_home(&ghost);
    }

    #[test]
    fn the_instructions_name_the_servers_of_the_mount_and_the_search_tool() {
        let tail = ". Prefer them to the same servers' own MCP tools: a long result shows as a \
                    preview, which is usually enough; the whole result is saved as a file that \
                    the preview names, and a failure shows inline. Its `search` tool fetches \
                    more from the sources of the mount into it, each with its own optimized \
                    search: where a source supports search, prefer it to a tool of that source \
                    for the same job. Prefer recall over re-asking, and search before you ask \
                    the user something they may have told you before. When a tool that you \
                    expect is missing from the list, or a call fails because a source is not \
                    ready, call its `status` tool with the `name` `team`: it names each source \
                    that did not start, and why.";
        let head =
            "The tools of this server call the MCP servers that the Stash mount `team` serves";

        let silent = BTreeMap::new();
        let named = render_instructions("team", &["git".into(), "github".into()], &silent).unwrap();
        let none = render_instructions("team", &[], &silent).unwrap();

        assert_eq!(named, format!("{head} (git, github){tail}"));
        assert_eq!(none, format!("{head}{tail}"));
    }

    #[test]
    fn instructions_that_do_not_fit_give_each_server_a_share_and_none_loses_its_text() {
        let long = "word ".repeat(1000);
        let said = BTreeMap::from([
            ("alpha".to_string(), long.clone()),
            ("beta".to_string(), "Short.".to_string()),
            ("gamma".to_string(), long),
        ]);
        let servers = ["alpha".into(), "beta".into(), "gamma".into()];

        let text = render_instructions("team", &servers, &said).unwrap();

        assert!(
            text.chars().count() <= INSTRUCTIONS_BUDGET_CHARS,
            "{} characters",
            text.chars().count()
        );
        let of = |name: &str| {
            let after = text
                .split(&format!("The instructions of the `{name}` server:\n\n"))
                .nth(1)
                .unwrap();
            after.split("\n\nThe instructions of the").next().unwrap()
        };
        assert_eq!(of("beta"), "Short.", "a text that fits stays whole");
        let (alpha, gamma) = (of("alpha"), of("gamma"));
        assert!(alpha.ends_with('…') && gamma.ends_with('…'), "a cut shows");
        assert!(
            alpha.chars().count().abs_diff(gamma.chars().count()) <= 1,
            "the long texts get equal shares: {} and {}",
            alpha.chars().count(),
            gamma.chars().count()
        );
        assert!(
            gamma.chars().count() > 1500,
            "the last server keeps its share, and the room that `beta` left: {}",
            gamma.chars().count()
        );
    }

    #[test]
    fn the_instructions_end_with_the_instructions_of_each_server_that_gave_some() {
        let said = BTreeMap::from([
            (
                "yfinance".to_string(),
                "Give each ticker in upper case.\nUse `1d` for a day.".to_string(),
            ),
            (
                "git".to_string(),
                "Commit before you switch a branch.".to_string(),
            ),
        ]);
        let servers = ["git".into(), "github".into(), "yfinance".into()];

        let text = render_instructions("team", &servers, &said).unwrap();

        let (stash, servers) = text.split_once("\n\n").unwrap();
        assert!(
            stash.ends_with("it names each source that did not start, and why."),
            "{stash}"
        );
        assert_eq!(
            servers,
            "The instructions of the `git` server:\n\n\
             Commit before you switch a branch.\n\n\
             The instructions of the `yfinance` server:\n\n\
             Give each ticker in upper case.\nUse `1d` for a day."
        );
    }

    #[test]
    fn initialize_answers_the_version_that_the_client_asks_for_and_offers_tools() {
        let asked = json!({ "params": { "protocolVersion": "2025-11-25" } });
        let answer = server().answer(json!(1), Some("initialize"), &asked);

        assert_eq!(answer["id"], 1);
        assert_eq!(answer["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(answer["result"]["capabilities"], json!({ "tools": {} }));
        let instructions = answer["result"]["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("mount `team` serves. Prefer them to the same servers' own"),
            "with no daemon, no server is named: {instructions}"
        );
        let none = server().answer(json!(2), Some("initialize"), &json!({}));
        assert_eq!(none["result"]["protocolVersion"], MCP_VERSION);
        let batches = json!({ "params": { "protocolVersion": "2025-03-26" } });
        let old = server().answer(json!(3), Some("initialize"), &batches);
        assert_eq!(
            old["result"]["protocolVersion"], MCP_VERSION,
            "a version that sends batches is not answered with"
        );
    }

    #[test]
    fn a_request_with_no_daemon_or_no_such_method_is_an_error_that_says_why() {
        let listed = server().answer(json!(1), Some("tools/list"), &json!({}));
        assert!(
            listed["error"]["message"]
                .as_str()
                .unwrap()
                .contains("the daemon is not running"),
            "{listed}"
        );

        let unknown = server().answer(json!(2), Some("resources/list"), &json!({}));
        assert_eq!(unknown["error"]["code"], -32601);
        assert_eq!(
            server().answer(json!(3), Some("ping"), &json!({}))["result"],
            json!({})
        );
    }

    #[test]
    fn an_unknown_method_is_named_as_the_client_sent_it_and_a_missing_one_is_named_missing() {
        let unknown = server().answer(json!(1), Some("server/discover"), &json!({}));
        let missing = server().answer(json!(2), None, &json!({}));

        assert_eq!(unknown["error"]["code"], -32601);
        assert_eq!(
            unknown["error"]["message"],
            r#"stash mcp has no method "server/discover""#
        );
        assert_eq!(missing["error"]["code"], -32600, "an invalid request");
        assert_eq!(
            missing["error"]["message"],
            "stash mcp got a request with no method name"
        );
    }

    #[test]
    fn a_call_that_cannot_list_the_tools_says_why_and_not_that_the_tool_is_unknown() {
        let called = server().call(json!(7), &json!({ "params": { "name": "issues__search" } }));

        assert_eq!(called["id"], 7);
        assert_eq!(called["result"]["isError"], true, "{called}");
        assert!(
            called["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("the daemon is not running"),
            "{called}"
        );
    }

    #[test]
    fn a_call_with_arguments_that_are_not_an_object_or_too_large_fails_before_the_daemon() {
        let server = server();
        server
            .addresses
            .lock()
            .unwrap()
            .insert("issues__search".into(), ("issues".into(), "search".into()));
        let call = |arguments: Value| {
            server.call(
                json!(1),
                &json!({ "params": { "name": "issues__search", "arguments": arguments } }),
            )
        };

        let list = call(json!([1]));
        assert_eq!(list["result"]["isError"], true);
        assert!(
            list["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("one JSON object")
        );

        let large = call(json!({ "q": "x".repeat(MAX_INPUT_BYTES) }));
        assert!(
            large["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("at most")
        );

        for arguments in [json!({ "q": "bug" }), Value::Null] {
            let no_daemon = call(arguments);
            assert!(
                no_daemon["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("the daemon is not running"),
                "null arguments are no arguments: {no_daemon}"
            );
        }
    }
}
