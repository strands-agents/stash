use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::mount::Mount;
use crate::{Output, stash_bin};

const TIMEOUT: Duration = Duration::from_secs(300);
/// The Bedrock model that Codex runs on. Without it, the Codex tests skip.
const CODEX_MODEL: &str = "STASH_TEST_CODEX_MODEL";
const MAX_TURNS: &str = "12";
// `mcp__stash` allows each tool of the `stash` server that `attach` adds.
const ALLOWED_TOOLS: &str = "Read,Bash,Glob,Grep,mcp__stash";

/// The transcript that Claude Code wrote for `session`, for a failure message.
/// Claude Code keeps it at `<config>/projects/<project>/<session>.jsonl`, where
/// `<config>` is `CLAUDE_CONFIG_DIR` or `~/.claude`.
pub fn transcript_of(session: &str) -> String {
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".claude")))
        .unwrap_or_default();
    let projects = config.join("projects");
    fs::read_dir(&projects)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|project| project.path().join(format!("{session}.jsonl")))
        .find_map(|path| fs::read_to_string(&path).ok())
        .unwrap_or_else(|| format!("no {session}.jsonl under {}", projects.display()))
}

pub fn claude_bin() -> Option<PathBuf> {
    on_path("claude")
}

fn on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// One test for each harness that runs `scenario`, named `scenario::<harness>`,
/// so the harnesses of a scenario run in parallel. `scenario` takes the
/// [`Harness`], and returns when the harness cannot run on this machine.
#[macro_export]
macro_rules! for_each_harness {
    ($($scenario:ident),+ $(,)?) => {$(
        mod $scenario {
            #[test]
            fn claude() {
                super::$scenario($crate::agent::Harness::Claude);
            }

            #[test]
            fn codex() {
                super::$scenario($crate::agent::Harness::Codex);
            }
        }
    )+};
}

/// An agent harness that a test can run as a real agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    Claude,
    Codex,
}

impl Harness {
    /// The file of a project where `attach` writes the steering of this harness.
    pub fn steering_file(self) -> &'static str {
        match self {
            Harness::Claude => "CLAUDE.md",
            Harness::Codex => "AGENTS.md",
        }
    }

    /// The file of a project where `attach` writes the hooks of this harness.
    pub fn hook_file(self) -> &'static str {
        match self {
            Harness::Claude => ".claude/settings.local.json",
            Harness::Codex => ".codex/hooks.json",
        }
    }

    /// The name in `harnesses = [...]` of a mount config.
    pub fn name(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
        }
    }

    /// Whether this machine can run the harness. If not, it logs the
    /// `skipping:` line, and the test returns.
    pub fn ready(self) -> bool {
        let missing = match self {
            Harness::Claude if claude_bin().is_none() => Some("claude is not on PATH".to_string()),
            Harness::Codex if on_path("codex").is_none() => {
                Some("codex is not on PATH".to_string())
            }
            Harness::Codex if std::env::var(CODEX_MODEL).is_err() => {
                Some(format!("{CODEX_MODEL} is not set"))
            }
            _ => None,
        };
        if let Some(reason) = &missing {
            tracing::info!("skipping: {reason}");
        }
        missing.is_none()
    }

    /// One headless session of `prompt` in the project of `mount`.
    pub fn session(self, mount: &Mount, prompt: &str) -> Session {
        match self {
            Harness::Claude => session(mount, prompt),
            Harness::Codex => codex_session(mount, prompt),
        }
    }

    /// The tool name and the input key of a shell command, in a TOOL turn that
    /// write-back sends: the names that the harness writes in its transcript.
    pub fn written_shell_call(self) -> (&'static str, &'static str) {
        match self {
            Harness::Claude => ("Bash", "command"),
            Harness::Codex => ("exec_command", "cmd"),
        }
    }
}

/// Symlink `stash` next to the project so the steering block's bare
/// `stash search` command resolves.
fn stash_on_path(project: &Path) -> PathBuf {
    let bin_dir = project.join("bin");
    fs::create_dir_all(&bin_dir).expect("create bin dir");

    let link = bin_dir.join("stash");
    let _ = fs::remove_file(&link);
    std::os::unix::fs::symlink(stash_bin(), &link).expect("symlink stash onto PATH");
    bin_dir
}

/// One tool call the agent made, from its `stream-json` output.
#[derive(Debug)]
pub struct ToolUse {
    pub name: String,
    pub input: Value,
    /// What the tool returned to the agent.
    pub output: String,
    id: String,
}

impl ToolUse {
    /// The words of a `Bash` command, split on whitespace and shell separators,
    /// so a test can ask which programs it ran. Empty for any other tool.
    pub fn programs(&self) -> Vec<String> {
        if self.name != "Bash" {
            return Vec::new();
        }
        self.input["command"]
            .as_str()
            .unwrap_or_default()
            .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '$'))
            // `'cat` in `bash -c 'cat …'`, and `/bin/cat`, are both `cat`.
            .map(|word| word.trim_matches(|c| c == '\'' || c == '"'))
            .map(|word| word.rsplit('/').next().unwrap_or(word))
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// The part of the call before its first `stash search`: the command up
    /// to it, and the output up to the first search result. A shell command can
    /// read files and then search, and only the first half shows file use.
    pub fn before_search(&self) -> ToolUse {
        let mut input = self.input.clone();
        if let Some(command) = self.input["command"].as_str() {
            let head = command.split("stash search").next().unwrap_or_default();
            input["command"] = Value::String(head.to_string());
        }
        ToolUse {
            name: self.name.clone(),
            input,
            output: self
                .output
                .lines()
                .take_while(|line| !line.ends_with(" result(s):"))
                .collect::<Vec<_>>()
                .join("\n"),
            id: self.id.clone(),
        }
    }

    /// The path, pattern, or command that the call names, whichever it has.
    pub fn target(&self) -> String {
        ["command", "file_path", "path", "pattern"]
            .iter()
            .filter_map(|key| self.input[key].as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// One hook that the harness ran during the session.
#[derive(Debug)]
pub struct HookRun {
    /// `SessionStart`, `Stop`, …
    pub event: String,
    pub exit_code: Option<i64>,
    pub stdout: String,
}

/// What a headless session did.
pub struct Session {
    pub code: i32,
    /// The model the harness reported when the session started.
    pub model: String,
    /// The agent's final answer.
    pub answer: String,
    pub tools: Vec<ToolUse>,
    /// The hooks that the harness reported. Codex reports none.
    pub hooks: Vec<HookRun>,
    /// The text that each `SessionStart` hook added to the context of the agent.
    pub digests: Vec<String>,
    /// The whole `stream-json` output, for failure messages.
    pub transcript: String,
}

impl Session {
    fn parse(code: i32, transcript: String) -> Session {
        let mut session = Session {
            code,
            model: String::new(),
            answer: String::new(),
            tools: Vec::new(),
            hooks: Vec::new(),
            digests: Vec::new(),
            transcript: String::new(),
        };
        for event in transcript
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        {
            match (event["type"].as_str(), event["subtype"].as_str()) {
                (Some("assistant"), _) => {
                    for block in event["message"]["content"].as_array().into_iter().flatten() {
                        if block["type"] == "tool_use" {
                            session.tools.push(ToolUse {
                                name: block["name"].as_str().unwrap_or_default().to_string(),
                                input: block["input"].clone(),
                                output: String::new(),
                                id: block["id"].as_str().unwrap_or_default().to_string(),
                            });
                        }
                    }
                }
                (Some("user"), _) => {
                    for block in event["message"]["content"].as_array().into_iter().flatten() {
                        if block["type"] != "tool_result" {
                            continue;
                        }
                        let output = match &block["content"] {
                            Value::String(text) => text.clone(),
                            Value::Array(parts) => parts
                                .iter()
                                .filter_map(|part| part["text"].as_str())
                                .collect::<Vec<_>>()
                                .join("\n"),
                            _ => String::new(),
                        };
                        if let Some(tool) = session
                            .tools
                            .iter_mut()
                            .find(|tool| tool.id == block["tool_use_id"])
                        {
                            tool.output = output;
                        }
                    }
                }
                (Some("system"), Some("init")) => {
                    session.model = event["model"].as_str().unwrap_or_default().to_string();
                }
                (Some("system"), Some("hook_response")) => session.hooks.push(HookRun {
                    event: event["hook_event"].as_str().unwrap_or_default().to_string(),
                    exit_code: event["exit_code"].as_i64(),
                    stdout: event["stdout"].as_str().unwrap_or_default().to_string(),
                }),
                (Some("result"), _) => {
                    session.answer = event["result"].as_str().unwrap_or_default().to_string();
                }
                _ => {}
            }
        }
        session.digests = session
            .hook_runs("SessionStart")
            .iter()
            .filter(|hook| hook.exit_code == Some(0))
            .filter_map(|hook| serde_json::from_str::<Value>(hook.stdout.trim()).ok())
            .filter_map(|out| {
                out["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        session.transcript = transcript;
        session
    }

    /// The session of the `--json` events of `codex exec`. Codex does not report
    /// its hooks there, so the digests come from its own session transcript in
    /// `codex_home`, where each one is a developer message.
    fn parse_codex(code: i32, transcript: String, model: String, codex_home: &Path) -> Session {
        let mut session = Session {
            code,
            model,
            answer: String::new(),
            tools: Vec::new(),
            hooks: Vec::new(),
            digests: Vec::new(),
            transcript: String::new(),
        };
        let mut thread = String::new();
        for event in transcript
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        {
            let item = &event["item"];
            match (event["type"].as_str(), item["type"].as_str()) {
                (Some("thread.started"), _) => {
                    thread = event["thread_id"].as_str().unwrap_or_default().to_string();
                }
                (Some("item.completed"), Some("agent_message")) => {
                    session.answer = item["text"].as_str().unwrap_or_default().to_string();
                }
                // A shell command, in the shape of a Claude `Bash` call, so a
                // scenario reads the tool calls of each harness the same way.
                (Some("item.completed"), Some("command_execution")) => {
                    session.tools.push(ToolUse {
                        name: "Bash".to_string(),
                        input: serde_json::json!({ "command": item["command"] }),
                        output: item["aggregated_output"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        id: item["id"].as_str().unwrap_or_default().to_string(),
                    });
                }
                _ => {}
            }
        }
        session.digests = codex_digests(codex_home, &thread);
        session.transcript = transcript;
        session
    }

    /// The runs of the `event` hook.
    pub fn hook_runs(&self, event: &str) -> Vec<&HookRun> {
        self.hooks
            .iter()
            .filter(|hook| hook.event == event)
            .collect()
    }

    /// The tool calls whose target names `needle`.
    pub fn tools_naming(&self, needle: &str) -> Vec<&ToolUse> {
        self.tools
            .iter()
            .filter(|tool| tool.target().contains(needle))
            .collect()
    }
}

pub fn ask(mount: &Mount, prompt: &str) -> Output {
    let (code, text) = run(mount, prompt, &[]);
    Output { code, text }
}

/// Like `ask`, but the agent writes one JSON event per line: each tool call,
/// each hook run, and the final answer. So a test can tell how the agent got
/// its answer, not only what it answered.
pub fn session(mount: &Mount, prompt: &str) -> Session {
    let (code, text) = run(
        mount,
        prompt,
        &[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-hook-events",
        ],
    );
    Session::parse(code, text)
}

/// One turn of an agent session: a new session when `resume` is `None`, else
/// the next turn of session `resume`. Returns the output and the session id
/// that Claude reports.
pub fn ask_in_session(mount: &Mount, prompt: &str, resume: Option<&str>) -> (Output, String) {
    let mut extra = vec!["--output-format", "json"];
    if let Some(session) = resume {
        extra.extend(["--resume", session]);
    }
    let (code, text) = run(mount, prompt, &extra);
    let out = Output { code, text };
    let session = out
        .text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find_map(|value| value.get("session_id")?.as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("the agent output names no session_id\n{}", out.text));
    (out, session)
}

/// One `codex exec` session on Bedrock, with a `CODEX_HOME` of its own. It
/// trusts the project, so Codex reads the `.codex/hooks.json` that `attach`
/// wrote there. It runs with no sandbox, because the sandbox blocks the control
/// socket that `stash search` uses. It bypasses hook trust, because Codex runs a
/// hook only after a person trusts it in `/hooks`; the only hooks are the ones
/// that `attach` wrote.
fn codex_session(mount: &Mount, prompt: &str) -> Session {
    let codex = on_path("codex").expect("codex is on PATH");
    let model = std::env::var(CODEX_MODEL).expect("the Codex model is set");
    let project = mount.project();
    let codex_home = mount.state().join("codex-home");
    fs::create_dir_all(&codex_home).expect("create CODEX_HOME");
    // Codex keys the trust of a project by its real path: `/tmp` is
    // `/private/tmp` on macOS.
    let trusted = fs::canonicalize(project).expect("resolve the project");
    let region = std::env::var("AWS_REGION")
        .map(|region| {
            format!("[model_providers.amazon-bedrock-runtime.aws]\nregion = {region:?}\n")
        })
        .unwrap_or_default();
    fs::write(
        codex_home.join("config.toml"),
        format!(
            "model_provider = \"amazon-bedrock-runtime\"\nmodel = {model:?}\n{region}\n\
             [projects.{:?}]\ntrust_level = \"trusted\"\n",
            trusted.display().to_string()
        ),
    )
    .expect("write the Codex config");

    let mut command = Command::new(&codex);
    command
        .current_dir(project)
        .args([
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--sandbox",
            "danger-full-access",
            "--dangerously-bypass-hook-trust",
        ])
        .env("CODEX_HOME", &codex_home);
    // Codex starts an MCP server with only a few variables of its own
    // environment, so the `stash` server needs the roots of the test mount.
    let mcp = fs::read_to_string(project.join(".codex/config.toml")).unwrap_or_default();
    if mcp.contains("[mcp_servers.stash]") {
        command.args([
            "-c",
            r#"mcp_servers.stash.env_vars=["STASH_DATA_ROOT","STASH_CONTROL_ROOT"]"#,
        ]);
    }
    command.arg(prompt);
    let (code, text) = wait_for(mount, command);
    Session::parse_codex(code, text, model, &codex_home)
}

/// The digests in the session transcript of Codex thread `thread`.
fn codex_digests(codex_home: &Path, thread: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut dirs = vec![codex_home.join("sessions")];
    while let Some(dir) = dirs.pop() {
        for path in fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
        {
            let of_thread = !thread.is_empty()
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().contains(thread));
            if path.is_dir() {
                dirs.push(path);
            } else if of_thread {
                let lines = fs::read_to_string(&path).unwrap_or_default();
                found.extend(lines.lines().filter_map(hook_context));
            }
        }
    }
    found
}

/// The text of a transcript line that Codex wrote as a developer message from
/// the `additionalContext` of a hook.
fn hook_context(line: &str) -> Option<String> {
    let entry: Value = serde_json::from_str(line).ok()?;
    let payload = &entry["payload"];
    let kinds = &payload["internal_chat_message_metadata_passthrough"]["content_item_kinds"];
    let from_hook = kinds
        .as_array()?
        .iter()
        .any(|kind| kind == "hooks.additional_context");
    (payload["role"] == "developer" && from_hook).then(|| {
        payload["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect()
    })
}

fn run(mount: &Mount, prompt: &str, extra: &[&str]) -> (i32, String) {
    let claude = claude_bin().expect("claude is on PATH");
    let mut command = Command::new(&claude);
    command
        .current_dir(mount.project())
        .arg("--add-dir")
        .arg(mount.mount_point())
        .args([
            "-p",
            prompt,
            "--allowedTools",
            ALLOWED_TOOLS,
            "--max-turns",
            MAX_TURNS,
        ])
        .args(extra)
        // The model the harness picks by default differs between machines, so a
        // run can name the one CI uses.
        .args(
            std::env::var("STASH_TEST_AGENT_MODEL")
                .map(|model| vec!["--model".to_string(), model])
                .unwrap_or_default(),
        );
    wait_for(mount, command)
}

/// Run an agent in the project of `mount`, with `stash` on its `PATH` and the
/// roots of the mount, and wait for it. Its exit code and its output.
fn wait_for(mount: &Mount, mut command: Command) -> (i32, String) {
    let project = mount.project();
    let out_path = project.join("agent.out");
    let out = fs::File::create(&out_path).expect("create agent output");
    let path = {
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![stash_on_path(project)];
        dirs.extend(std::env::split_paths(&existing));
        std::env::join_paths(dirs).expect("join PATH")
    };
    // The agent's `stash note save` must read the session of this agent, not
    // of a harness that runs the suite.
    for variable in stash_sync::Harness::session_variables() {
        command.env_remove(variable);
    }
    let mut child = command
        // The hooks and `stash` calls of the agent run with usage analytics off.
        .env("DO_NOT_TRACK", "1")
        .env("PATH", path)
        .env("STASH_DATA_ROOT", mount.data_root())
        .env("STASH_CONTROL_ROOT", mount.control_root())
        .stdin(Stdio::null())
        .stdout(Stdio::from(out.try_clone().expect("clone output handle")))
        .stderr(Stdio::from(out))
        .spawn()
        .unwrap_or_else(|e| panic!("could not execute {:?}: {e}", command.get_program()));

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait().expect("poll the agent") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "the agent did not finish within {}s\n--- agent output ---\n{}",
                    TIMEOUT.as_secs(),
                    fs::read_to_string(&out_path).unwrap_or_default()
                );
            }
            None => sleep(Duration::from_millis(500)),
        }
    };

    (
        status.code().expect("the agent was killed by a signal"),
        fs::read_to_string(&out_path).unwrap_or_default(),
    )
}
