//! A hook runs inside the turn of a harness, so its failure must not block the
//! agent. No hook exits 2, because some harnesses read 2 as "abort the turn".
//! The daemon writes each turn into the queue of its mount, so a hook and a
//! `delete` never race.
//!
//! Claude Code and Codex get a due note request with the tool result
//! ([`tool_end`]). Kiro drops that output, so its turn-end hook gives the
//! request ([`capture`]).

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;
use stash_backend::SessionId;
use stash_backend_local::note::{self, MEMORIES};
use stash_config::{LOCAL, MountConfig};
use stash_daemon::control::{CaptureEvent, MountMap, MountState, SourceMap, ToolInfo};
use stash_daemon::home::StashHome;
use stash_daemon::{ControlClient, ControlError, configuration};
use stash_sync::{Harness, IngestBatch};

use crate::output::outln;
use crate::{HookArgs, HookEvent, Source};

/// How many of a source's hydration failures the digest names. One is usually the
/// same story as ten, and the count carries the rest.
const FAILURES_NAMED: usize = 2;

/// Cap on the injected text: the pointer to the notes of the session, and the
/// digest in the bytes that it leaves. A hook that pushed an unbounded block into the
/// session would cost the agent the context it was meant to save.
const MAX_CONTEXT_BYTES: usize = 4096;

/// The most characters of the first line of a note in the notes digest. A
/// title has no length limit, so one long title must not fill the cap.
const NOTE_LINE_CHARS: usize = 200;

/// JSON escaping can expand the one-MiB content cap substantially. Bound stdin
/// independently from the search socket transport while leaving enough room
/// for the fully escaped, schema-bounded batch.
const MAX_INGEST_INPUT_BYTES: u64 = 8 * 1024 * 1024;
const INTEGRATION_CONTEXT_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
struct IntegrationSessionContext {
    version: u32,
    state: &'static str,
    workspace_root: PathBuf,
    mount_point: PathBuf,
    display_mount_point: PathBuf,
    context: String,
}

pub fn run(args: HookArgs, input: impl Read, home: &StashHome) -> i32 {
    hook(&args, input, home).unwrap_or_else(|error| {
        tracing::error!("hook: {error}");
        failure_code(&args)
    })
}

fn hook(args: &HookArgs, input: impl Read, home: &StashHome) -> Result<i32, String> {
    // A harness gets its steering from the file that `attach` writes, and
    // LangGraph registers native tools, so `--no-mcp` changes only Strands.
    let strands_start = args.event == HookEvent::SessionStart && args.source == Source::Strands;
    if args.no_mcp && !strands_start {
        return Err("--no-mcp is only for --event session-start --source strands".into());
    }
    if args.virtual_workspace_root.is_some()
        && !(args.event == HookEvent::SessionStart && args.source == Source::Langgraph)
    {
        return Err(
            "--virtual-workspace-root is only for --event session-start --source langgraph".into(),
        );
    }
    let name = || {
        args.name
            .as_deref()
            .ok_or_else(|| format!("--event {:?} requires --name <mount>", args.event))
    };

    match (args.event, args.source.harness()) {
        (HookEvent::Ingest, _) => {
            ingest_batch(name()?, args.source, input, home)?;
            Ok(0)
        }
        (HookEvent::SessionStart, None) => {
            args.source.integration().ok_or_else(|| {
                format!("--source {} is not an integration", args.source.as_str())
            })?;
            if let Some(root) = args.virtual_workspace_root.as_deref() {
                let root = normalized_virtual_root(root)?;
                if let Some(context) = resolved_integration_session_context(
                    name()?,
                    args.source,
                    !args.no_mcp,
                    home,
                    Some(&root),
                ) {
                    let encoded = serde_json::to_string(&context)
                        .map_err(|error| format!("could not encode session context: {error}"))?;
                    outln!("{encoded}");
                }
            } else if let Some(text) =
                integration_session_context(name()?, args.source, !args.no_mcp, home)
            {
                outln!("{text}");
            }
            Ok(0)
        }
        (HookEvent::TurnEnd | HookEvent::ToolEnd, None) => Err(format!(
            "--source {} is not a harness; --event {:?} needs claude, kiro, or codex",
            args.source.as_str(),
            args.event
        )),
        // Read the payload before `name()`. If the hook exits first, the write
        // of the harness to its stdin can fail.
        (HookEvent::TurnEnd, Some(harness)) => {
            let payload = harness_payload(input)?;
            capture(harness, name()?, payload, home)
        }
        (HookEvent::ToolEnd, Some(harness)) => {
            let payload = harness_payload(input)?;
            tool_end(harness, name()?, payload, home)?;
            Ok(0)
        }
        (HookEvent::SessionStart, Some(harness)) => {
            let payload = harness_payload(input)?;
            begin_session(harness, name()?, &payload, home);
            Ok(0)
        }
    }
}

fn harness_payload(mut input: impl Read) -> Result<serde_json::Value, String> {
    let mut buf = String::new();
    input
        .read_to_string(&mut buf)
        .map_err(|e| format!("could not read payload from stdin: {e}"))?;
    serde_json::from_str(&buf).map_err(|e| format!("payload is not valid JSON: {e}"))
}

/// Send the turn to mount `name`. A mount that waits for `bind` does not queue
/// the turn, and that is not a failure.
fn capture(
    harness: Harness,
    name: &str,
    payload: serde_json::Value,
    home: &StashHome,
) -> Result<i32, String> {
    let client = ControlClient::new(home.control_socket());
    let (queued, request) = client
        .capture(name.to_string(), harness, CaptureEvent::TurnEnd, payload)
        .map_err(|error| error.to_string())?;
    if !queued {
        tracing::debug!("hook: mount {name:?} waits for its values; not capturing the turn");
    }
    Ok(match (harness, request) {
        // Kiro reads exit 1 from a `Stop` hook as "keep working", and
        // gives the agent the standard error.
        (Harness::Kiro, Some(request)) => {
            // A lost request costs one note, so a write error is not a
            // failure.
            let _ = writeln!(std::io::stderr().lock(), "{request}");
            1
        }
        // Codex turn-end hooks require valid JSON on stdout.
        (Harness::Codex, _) => {
            outln!("{{}}");
            0
        }
        (Harness::Claude | Harness::Kiro, _) => 0,
    })
}

/// Send the new text of a tool call to mount `name`, and print a due note
/// request as `additionalContext`. It never prints `decision: "block"`, because
/// Codex then replaces the tool output with the reason.
fn tool_end(
    harness: Harness,
    name: &str,
    payload: serde_json::Value,
    home: &StashHome,
) -> Result<(), String> {
    let client = ControlClient::new(home.control_socket());
    let (_, request) = client
        .capture(name.to_string(), harness, CaptureEvent::ToolEnd, payload)
        .map_err(|error| error.to_string())?;
    if let Some(request) = request {
        outln!(
            "{}",
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PostToolUse",
                    "additionalContext": request,
                }
            })
        );
    }
    Ok(())
}

/// `main` also uses it, for a hook that fails before `run`.
pub fn failure_code(args: &HookArgs) -> i32 {
    match (args.event, args.source.harness()) {
        // A tool-end hook captures nothing. Kiro reads exit 1 from a `Stop` hook
        // as "keep working", so a failed capture would cost one more turn.
        (HookEvent::TurnEnd, Some(Harness::Kiro)) | (HookEvent::ToolEnd, Some(_)) => 0,
        (HookEvent::TurnEnd, Some(Harness::Claude | Harness::Codex))
        | (HookEvent::TurnEnd | HookEvent::ToolEnd, None)
        | (HookEvent::SessionStart | HookEvent::Ingest, _) => 1,
    }
}

fn ingest_batch(
    name: &str,
    source: Source,
    input: impl Read,
    home: &StashHome,
) -> Result<(), String> {
    let mut bytes = Vec::new();
    input
        .take(MAX_INGEST_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("could not read ingest stdin: {error}"))?;
    if bytes.len() as u64 > MAX_INGEST_INPUT_BYTES {
        return Err(format!(
            "ingest input exceeds the {MAX_INGEST_INPUT_BYTES}-byte limit"
        ));
    }
    let batch: IngestBatch = serde_json::from_slice(&bytes)
        .map_err(|error| format!("ingest payload is not a valid batch: {error}"))?;
    batch.validate().map_err(|error| error.to_string())?;

    let client = ControlClient::new(home.control_socket());
    let (queued, request) = client
        .ingest(name.to_string(), batch, source.integration())
        .map_err(|error| error.to_string())?;
    if !queued {
        return Err("the mount takes no batch until `bind` gives each of its values".into());
    }
    // The integration gives the request to its agent.
    if let Some(request) = request {
        outln!("{request}");
    }
    Ok(())
}

/// Start-of-session work: warm the mounts from this workspace, then tell the
/// agent where the notes of this session are, what its memory already holds,
/// and which notes the earlier sessions saved.
///
/// The order matters only for latency — the warming is a detached task on the
/// daemon's side, so the digest describes the tree as it stands, which is what
/// the agent can rely on for this turn.
fn begin_session(harness: Harness, name: &str, payload: &serde_json::Value, home: &StashHome) {
    announce_workspace(name, payload, home);
    let config = configuration::load_named(home, name).ok().flatten();
    let pointer = config
        .as_ref()
        .and_then(|config| notes_pointer(config, payload));
    let digest =
        session_digest(name, home, digest_budget(pointer.as_deref())).unwrap_or_else(|error| {
            tracing::debug!("hook: no hydration digest to report: {error}");
            None
        });
    let room = digest_budget(pointer.iter().chain(&digest).map(String::as_str));
    let notes = config
        .as_ref()
        .and_then(|config| notes_digest(config, payload_session(payload).as_ref(), room));
    let text: Vec<String> = pointer.into_iter().chain(digest).chain(notes).collect();
    if !text.is_empty() {
        outln!("{}", session_context(harness, &text.join("\n")));
    }
}

/// The bytes of [`MAX_CONTEXT_BYTES`] that `texts`, each with the line end
/// after it, leave for the next part.
fn digest_budget<'a>(texts: impl IntoIterator<Item = &'a str>) -> usize {
    let used: usize = texts.into_iter().map(|text| text.len() + 1).sum();
    MAX_CONTEXT_BYTES.saturating_sub(used)
}

/// The session ID in a hook `payload`, which names the folder that a save of
/// the session writes.
fn payload_session(payload: &serde_json::Value) -> Option<SessionId> {
    payload
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|id| SessionId::try_from(id).ok())
}

/// The line that names the folder of the notes of this session, at a session
/// start where the folder holds a note: after a compaction, or a resume. The
/// session ID is the one in `payload`, which names the folder that a save of
/// the session writes.
fn notes_pointer(config: &MountConfig, payload: &serde_json::Value) -> Option<String> {
    if !config.extracts() {
        return None;
    }
    let session = payload_session(payload)?;
    let mount = config.mount_point.to_string_lossy();
    let folder = format!(
        "{}/{LOCAL}/{MEMORIES}/{}/",
        mount.trim_end_matches('/'),
        session.as_str()
    );
    let holds_a_note = std::fs::read_dir(&folder)
        .ok()?
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "md")
        });
    if !holds_a_note {
        return None;
    }
    stash_prompts::render(
        stash_prompts::SESSION_POINTER,
        minijinja::context! { folder },
    )
    .inspect_err(|error| tracing::warn!("the SessionStart pointer did not render: {error}"))
    .ok()
}

/// One line for each note of an earlier session, on a mount whose steering
/// lists the local notes: the newest notes that fit in `room` bytes, oldest
/// first. The notes of `own` stay out, because the pointer names their folder.
/// `None` when no note fits.
fn notes_digest(config: &MountConfig, own: Option<&SessionId>, room: usize) -> Option<String> {
    if !config.extracts() || super::attach::note_copies(config).is_some() {
        return None;
    }
    let mount = config.mount_point.to_string_lossy();
    let local = PathBuf::from(format!("{}/{LOCAL}", mount.trim_end_matches('/')));
    let own = own.map(|session| format!("{}/", session.as_str()));
    let mut notes: Vec<(SystemTime, String)> = note::names(&local)
        .inspect_err(|error| tracing::debug!("hook: no notes digest: {error}"))
        .ok()?
        .into_iter()
        .filter(|name| {
            own.as_ref()
                .is_none_or(|own| !name.starts_with(own.as_str()))
        })
        .filter_map(|name| {
            let saved = std::fs::metadata(local.join(note::path_of(&name)))
                .and_then(|metadata| metadata.modified())
                .ok()?;
            Some((saved, name))
        })
        .collect();
    notes.sort();
    let mut shown: Vec<minijinja::Value> = Vec::new();
    let mut text = None;
    for (_, name) in notes.iter().rev() {
        let Some(line) = first_line(&local.join(note::path_of(name))) else {
            continue;
        };
        let topic = name
            .rsplit_once('/')
            .map_or(name.as_str(), |(_, slug)| slug);
        shown.insert(0, minijinja::context! { topic, line });
        let rendered = stash_prompts::render(
            stash_prompts::NOTES_DIGEST,
            minijinja::context! { notes => &shown },
        )
        .inspect_err(|error| tracing::warn!("the notes digest did not render: {error}"))
        .ok()?;
        if rendered.len() > room {
            break;
        }
        text = Some(rendered);
    }
    text
}

/// The first line of the note file `path` that is not a heading, cut to
/// [`NOTE_LINE_CHARS`]: the title of the note, or its first entry when it has
/// no title.
fn first_line(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("##"))?;
    Some(stash_backend::truncate(line, NOTE_LINE_CHARS))
}

/// The steering block of mount `name`, its digest, and its notes digest, or
/// `None` when the mount is not `ready`. A framework integration has no
/// steering file, so it puts this text into the system prompt of its agent. It
/// passes no harness session payload, so it gets no pointer to the notes of its
/// session, and its notes digest leaves out no session. With `mcp`, the
/// steering names the tools of `stash mcp`.
///
/// The steering tells the agent to read a mount that is served. An app names its
/// mount by hand, not through `attach`, so a wrong name, root, or state must not
/// be silent.
fn integration_session_context(
    name: &str,
    source: Source,
    mcp: bool,
    home: &StashHome,
) -> Option<String> {
    resolved_integration_session_context(name, source, mcp, home, None)
        .map(|resolved| resolved.context)
}

fn resolved_integration_session_context(
    name: &str,
    source: Source,
    mcp: bool,
    home: &StashHome,
    virtual_workspace_root: Option<&Path>,
) -> Option<IntegrationSessionContext> {
    let client = ControlClient::new(home.control_socket());
    let state = match client.status_from(name.to_string(), source.integration()) {
        Ok(status) => status.mount.map(|mount| mount.state),
        Err(error) => {
            tracing::warn!("hook: no session context for mount {name:?}: {error}");
            return None;
        }
    };
    match state {
        Some(MountState::Ready) => {}
        Some(state) => {
            tracing::warn!("hook: no session context: mount {name:?} is {state}, not ready");
            return None;
        }
        None => {
            tracing::warn!("hook: no session context: no mount named {name:?}");
            return None;
        }
    }
    // The same tools that `attach` names in its steering, so an integration and
    // a steering file tell the agent about the same MCP servers. A failed
    // listing names none, and the next session asks again.
    let tools = client.tools(name.to_string(), None).unwrap_or_default();
    let config = match super::mount_config(home, name) {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!("hook: no steering for mount {name:?}: {error}");
            return None;
        }
    };
    let mount_point = config.mount_point.clone();
    let workspace_root = mount_point.clone();
    let display_mount_point = match virtual_workspace_root {
        Some(root) => root.to_path_buf(),
        None => mount_point.clone(),
    };
    let mut shown_config = config.clone();
    shown_config.mount_point.clone_from(&display_mount_point);
    let shown_tools = tools_at(&tools, &mount_point, &display_mount_point);
    let steering = match source {
        Source::Langgraph => {
            super::attach::langgraph_steering_block(name, &shown_config, &shown_tools)
        }
        _ => super::attach::steering_block(name, &shown_config, &shown_tools, mcp),
    };
    let steering = match steering {
        Ok(block) => block,
        Err(error) => {
            tracing::warn!("hook: no steering for mount {name:?}: {error}");
            return None;
        }
    };
    let digest = session_digest_at(name, home, MAX_CONTEXT_BYTES, Some(&display_mount_point))
        .unwrap_or_else(|error| {
            tracing::warn!("hook: no digest for mount {name:?}: {error}");
            None
        });
    let notes = notes_digest(&config, None, digest_budget(digest.as_deref()));
    let after: Vec<String> = digest.into_iter().chain(notes).collect();
    let context = if after.is_empty() {
        steering
    } else {
        format!("{steering}\n\n{}", after.join("\n"))
    };
    Some(IntegrationSessionContext {
        version: INTEGRATION_CONTEXT_VERSION,
        state: "ready",
        workspace_root,
        mount_point,
        display_mount_point,
        context,
    })
}

fn normalized_virtual_root(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!(
            "--virtual-workspace-root must be an absolute path, got {}",
            path.display()
        ));
    }
    let mut normalized = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(segment) => normalized.push(segment),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(format!(
                    "--virtual-workspace-root must not contain . or .., got {}",
                    path.display()
                ));
            }
        }
    }
    Ok(normalized)
}

fn tools_at(tools: &[ToolInfo], mount: &Path, shown_mount: &Path) -> Vec<ToolInfo> {
    tools
        .iter()
        .cloned()
        .map(|mut tool| {
            if let Ok(relative) = Path::new(&tool.schema_file).strip_prefix(mount) {
                tool.schema_file = shown_mount.join(relative).to_string_lossy().into_owned();
            }
            tool
        })
        .collect()
}

/// The digest of the one mount `name` in `budget` bytes, or `None` when it has
/// nothing to claim.
fn session_digest(
    name: &str,
    home: &StashHome,
    budget: usize,
) -> Result<Option<String>, ControlError> {
    session_digest_at(name, home, budget, None)
}

fn session_digest_at(
    name: &str,
    home: &StashHome,
    budget: usize,
    mount_point: Option<&Path>,
) -> Result<Option<String>, ControlError> {
    // Only the named mount, not every mount that the daemon serves: a session
    // reports on the one mount that its hook names.
    let mut maps = ControlClient::new(home.control_socket()).mount_maps(Some(name.to_string()))?;
    if let (Some(map), Some(mount_point)) = (maps.first_mut(), mount_point) {
        map.mount_point = mount_point.to_string_lossy().into_owned();
    }
    Ok(digest_text(maps.first(), budget))
}

/// The standard output that gives the digest to the harness. Claude Code and
/// Codex read `additionalContext` from the JSON of a `SessionStart` hook. Kiro
/// adds the standard output of the hook to the context as it is.
fn session_context(harness: Harness, text: &str) -> String {
    match harness {
        Harness::Claude | Harness::Codex => serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": text,
            }
        })
        .to_string(),
        Harness::Kiro => text.to_string(),
    }
}

/// The digest of mount `map` in `budget` bytes, or `None` when there is no
/// mount or no source.
///
/// Silence is the right answer only when there are no sources at all. A source
/// that is mounted but holds nothing yet — a query-driven gateway source always
/// starts this way — is still listed, as *available to search*, so the agent
/// learns it exists rather than being told nothing is there.
fn digest_text(map: Option<&MountMap>, budget: usize) -> Option<String> {
    let map = map.filter(|map| !map.sources.is_empty())?;
    let mount_point = map.mount_point.trim_end_matches('/');
    let sources: Vec<minijinja::Value> = map
        .sources
        .iter()
        .map(|source| {
            minijinja::context! {
                path => format!("{mount_point}/{}", source.root),
                records => source.records,
                tree => folder_tree(source),
                failures => named_with_remainder(&source.failures, FAILURES_NAMED),
            }
        })
        .collect();
    let context = minijinja::context! {
        mount_point,
        words => &map.words,
        sources,
    };
    let text =
        stash_prompts::render(stash_prompts::SESSION_DIGEST, context).unwrap_or_else(|error| {
            tracing::warn!("the SessionStart digest did not render: {error}");
            String::new()
        });
    Some(truncated_to(text, budget))
}

/// A folder of the tree that `folder_tree` prints: the files directly in it,
/// and its subfolders by name.
#[derive(Default)]
struct Folder {
    files: usize,
    /// The keywords of the files directly in it
    /// ([`stash_daemon::control::FolderFiles::words`]).
    words: Vec<String>,
    children: std::collections::BTreeMap<String, Folder>,
}

impl Folder {
    fn total(&self) -> usize {
        self.files + self.children.values().map(Folder::total).sum::<usize>()
    }
}

/// The folders of `source` as an indented tree, each with its file count. A
/// chain of folders with one subfolder and no files is one line
/// (`actorId/jordan/`), and the folders that hold only files share a line.
fn folder_tree(source: &SourceMap) -> String {
    let mut root = Folder::default();
    for folder in &source.folders {
        let mut node = &mut root;
        for segment in folder.path.split('/').filter(|s| !s.is_empty()) {
            node = node.children.entry(segment.to_string()).or_default();
        }
        node.files += folder.files;
        node.words.extend(folder.words.iter().cloned());
    }
    let mut out = String::new();
    branch(&root, "    ", &mut out);
    if root.files > 0 {
        out.push_str(&format!(
            "    (top) ({}){}\n",
            root.files,
            about(&root.words)
        ));
    }
    if source.other_files > 0 {
        out.push_str(&format!("    +{} in other folders\n", source.other_files));
    }
    out
}

/// Print the subfolders of `folder` at `indent`: each one that has subfolders
/// on its own line, then the ones that hold only files on one shared line.
fn branch(folder: &Folder, indent: &str, out: &mut String) {
    let mut children: Vec<(&String, &Folder)> = folder.children.iter().collect();
    children.sort_by(|a, b| b.1.total().cmp(&a.1.total()).then_with(|| a.0.cmp(b.0)));
    let mut leaves = Vec::new();
    for (name, child) in children {
        let (name, child) = collapsed(name.clone(), child);
        // A folder with keywords takes a line of its own, so that its words
        // are not read as the words of the folder next to it.
        if child.children.is_empty() && child.words.is_empty() {
            leaves.push(format!("{name}/ ({})", child.files));
            continue;
        }
        if child.children.is_empty() {
            out.push_str(&format!(
                "{indent}{name}/ ({}){}\n",
                child.files,
                about(&child.words)
            ));
            continue;
        }
        out.push_str(&format!("{indent}{name}/ ({})\n", child.total()));
        branch(child, &format!("{indent}  "), out);
        if child.files > 0 {
            out.push_str(&format!(
                "{indent}  +{} here{}\n",
                child.files,
                about(&child.words)
            ));
        }
    }
    if !leaves.is_empty() {
        out.push_str(&format!("{indent}{}\n", leaves.join("   ")));
    }
}

/// `": kafka, retry"` for a folder line with keywords, or nothing.
fn about(words: &[String]) -> String {
    if words.is_empty() {
        String::new()
    } else {
        format!(": {}", words.join(", "))
    }
}

/// `child` with each folder that holds no file and one subfolder folded into
/// its name.
fn collapsed(mut name: String, mut child: &Folder) -> (String, &Folder) {
    while child.files == 0 && child.children.len() == 1 {
        let Some((next, grandchild)) = child.children.iter().next() else {
            break;
        };
        name = format!("{name}/{next}");
        child = grandchild;
    }
    (name, child)
}

/// `"a", "b", +3 more` — the first `limit` items quoted, then a count.
fn named_with_remainder(items: &[String], limit: usize) -> String {
    let named = items
        .iter()
        .take(limit)
        .map(|item| format!("{item:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    match items.len().saturating_sub(limit) {
        0 => named,
        rest => format!("{named}, +{rest} more"),
    }
}

/// Bound the injected text to `limit` bytes, marker included, on a character
/// boundary, saying that it was cut.
fn truncated_to(mut text: String, limit: usize) -> String {
    const MARKER: &str = "\n… (truncated)\n";
    if text.len() <= limit {
        return text;
    }
    text.truncate(text.floor_char_boundary(limit.saturating_sub(MARKER.len())));
    text.push_str(MARKER);
    text
}

/// Tell the daemon which workspace this session started in, so it can warm its
/// mounts from that directory's prose.
///
/// This is the only moment a globally attached harness names a workspace: a
/// global `attach` installs into the harness's own configuration and has no
/// directory to scan, while a session always has one.
///
/// A failure is only logged. With no daemon, no mount, or no prose in the
/// directory, the agent works with what the mount already holds.
fn announce_workspace(name: &str, payload: &serde_json::Value, home: &StashHome) {
    let Some(workspace) = workspace_of(payload) else {
        tracing::debug!("hook: no session directory to warm from");
        return;
    };
    let client = ControlClient::new(home.control_socket());
    // The one mount this session's workspace is attached to — the name was baked
    // into the hook by `attach`, so warming reaches only the mount that workspace
    // belongs to, not every mount the daemon serves.
    match client.hydrate_workspace(Some(name.to_string()), workspace.display().to_string()) {
        Ok(()) => tracing::debug!(
            "hook: asked the daemon to warm {name:?} from {}",
            workspace.display()
        ),
        Err(error) => tracing::debug!("hook: nothing warmed from {}: {error}", workspace.display()),
    }
}

/// The directory the session is running in: what the harness reported, or failing
/// that the process's own working directory — the hook is spawned inside the
/// session, so that is the same place.
fn workspace_of(payload: &serde_json::Value) -> Option<PathBuf> {
    let reported = payload
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from);
    let directory = match reported {
        Some(cwd) => cwd,
        None => std::env::current_dir().ok()?,
    };
    // Canonical, because the daemon compares it against recorded workspaces and a
    // symlinked path would name the same directory under a second key.
    let canonical = std::fs::canonicalize(&directory).unwrap_or(directory);
    canonical.is_dir().then_some(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use stash_daemon::control::{FolderFiles, Integration};
    use stash_daemon::workspace::{STEERING_BEGIN, STEERING_END};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn source(records: usize, folders: &[(&str, usize)], failures: &[&str]) -> SourceMap {
        SourceMap {
            root: "agentcore-memory/team".into(),
            records,
            failures: failures.iter().map(ToString::to_string).collect(),
            folders: folders
                .iter()
                .map(|(path, files)| FolderFiles {
                    path: path.to_string(),
                    files: *files,
                    words: Vec::new(),
                })
                .collect(),
            other_files: 0,
        }
    }

    fn digest(sources: Vec<SourceMap>) -> MountMap {
        MountMap {
            name: "team".into(),
            mount_point: "/tmp/stash".into(),
            sources,
            words: Vec::new(),
        }
    }

    #[test]
    fn the_digest_maps_each_source_by_its_folders() {
        let team = source(
            30,
            &[("team/claims/playbooks", 21), ("actorId/jordan/facts", 9)],
            &[],
        );
        let text = digest_text(Some(&digest(vec![team])), MAX_CONTEXT_BYTES).unwrap();
        assert!(
            text.contains("- `/tmp/stash/agentcore-memory/team/` — 30 file(s)\n"),
            "{text}"
        );
        assert!(
            text.contains("    team/claims/playbooks/ (21)   actorId/jordan/facts/ (9)\n"),
            "{text}"
        );
    }

    #[test]
    fn the_digest_names_the_recent_topics_and_gives_a_folder_its_words() {
        let mut memory = source(
            154,
            &[
                ("users/b0c17cf1/sessions", 77),
                ("users/3caea0c6/sessions", 77),
            ],
            &[],
        );
        memory.folders[0].words = vec!["kafka".into(), "retry".into()];
        let map = MountMap {
            words: vec!["health".into(), "allergies".into(), "kafka".into()],
            ..digest(vec![memory])
        };
        let text = digest_text(Some(&map), MAX_CONTEXT_BYTES).unwrap();

        assert!(
            text.contains(
                "Recent topics, from the searches that found the files used last: \
                 health, allergies, kafka.\n\n\
                 What each source holds now:\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "    users/ (154)\n\
                 \x20     b0c17cf1/sessions/ (77): kafka, retry\n\
                 \x20     3caea0c6/sessions/ (77)\n"
            ),
            "a folder with words takes its own line: {text}"
        );
    }

    #[test]
    fn a_digest_with_no_words_has_no_topics_line() {
        let text = digest_text(
            Some(&digest(vec![source(1, &[("a", 1)], &[])])),
            MAX_CONTEXT_BYTES,
        )
        .unwrap();
        assert!(!text.contains("Recent topics"), "{text}");
    }

    #[test]
    fn the_folders_print_as_a_tree_that_folds_a_chain_into_one_line() {
        let memory = source(
            107,
            &[
                ("actorId/jordan/session", 34),
                ("actorId/jordan/facts", 22),
                ("team/claims/playbooks", 21),
                ("team/claims/lessons", 16),
                ("actorId/jordan/preferences", 10),
                ("actorId/jordan", 4),
            ],
            &[],
        );
        let text = digest_text(Some(&digest(vec![memory])), MAX_CONTEXT_BYTES).unwrap();
        assert!(
            text.contains(
                "    actorId/jordan/ (70)\n\
                 \x20     session/ (34)   facts/ (22)   preferences/ (10)\n\
                 \x20     +4 here\n\
                 \x20   team/claims/ (37)\n\
                 \x20     playbooks/ (21)   lessons/ (16)\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_digest_names_the_mount_and_what_it_holds_and_no_command_that_the_steering_gives() {
        let text = digest_text(
            Some(&digest(vec![source(142, &[("a", 142)], &[])])),
            MAX_CONTEXT_BYTES,
        )
        .unwrap();
        assert!(
            text.starts_with("## Context mounted at `/tmp/stash`\n"),
            "{text}"
        );
        assert!(text.contains("`/tmp/stash/agentcore-memory/team/` — 142 file(s)"));
        for command in ["grep", "stash search", "stash tool list", "_sources"] {
            assert!(
                !text.contains(command),
                "{command:?} is in the steering: {text}"
            );
        }
    }
    #[test]
    fn the_files_past_the_named_folders_are_counted() {
        let mut team = source(40, &[("a", 30)], &[]);
        team.other_files = 10;
        let text = digest_text(Some(&digest(vec![team])), MAX_CONTEXT_BYTES).unwrap();
        assert!(
            text.contains("    a/ (30)\n    +10 in other folders\n"),
            "{text}"
        );
    }

    #[test]
    fn the_files_at_a_source_root_are_named_as_its_top() {
        let text = digest_text(
            Some(&digest(vec![source(2, &[("", 2)], &[])])),
            MAX_CONTEXT_BYTES,
        )
        .unwrap();
        assert!(text.contains("  (top) (2)\n"), "{text}");
    }

    #[test]
    fn the_digest_stays_in_the_cap_at_the_source_cap_with_the_longest_names() {
        let sources: Vec<SourceMap> = (0..stash_config::MAX_SOURCES)
            .map(|i| {
                let mut s = source(0, &[], &[]);
                s.root = format!("gateway.bedrock-knowledge-bases/{i:0>255}");
                s
            })
            .collect();
        let text = digest_text(Some(&digest(sources)), MAX_CONTEXT_BYTES).unwrap();
        assert!(
            text.len() <= MAX_CONTEXT_BYTES + "\n… (truncated)\n".len(),
            "{}",
            text.len()
        );
        assert!(
            text.contains("`/tmp/stash/gateway.bedrock-knowledge-bases/"),
            "{text}"
        );
    }
    #[test]
    fn a_mount_point_longer_than_the_cap_is_bounded_too() {
        // A mount point has no length limit, so the header alone can pass the cap.
        let long = MountMap {
            mount_point: format!("/{}", "m".repeat(MAX_CONTEXT_BYTES)),
            ..digest(vec![source(1, &[("a", 1)], &[])])
        };
        let text = digest_text(Some(&long), MAX_CONTEXT_BYTES).unwrap();
        assert!(
            text.len() <= MAX_CONTEXT_BYTES + "\n… (truncated)\n".len(),
            "{}",
            text.len()
        );
        assert!(text.contains("… (truncated)"));
    }
    #[test]
    fn a_partial_hydration_says_so() {
        // A thin tree and a memory with little in it read the same way, so the
        // agent is told which one it is looking at.
        let text = digest_text(
            Some(&digest(vec![source(
                3,
                &[("a", 3)],
                &["listing /m/strategy/* failed: operation not supported"],
            )])),
            MAX_CONTEXT_BYTES,
        )
        .unwrap();
        assert!(text.contains("Did not load"));
        assert!(text.contains("/m/strategy/*"));
    }

    #[test]
    fn the_digest_reaches_each_harness_in_its_own_context_channel() {
        let text = "the digest";
        for harness in [Harness::Claude, Harness::Codex] {
            let out: serde_json::Value =
                serde_json::from_str(&session_context(harness, text)).unwrap();
            assert_eq!(
                out,
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": "SessionStart",
                        "additionalContext": text,
                    }
                }),
                "{harness:?}"
            );
        }
        assert_eq!(session_context(Harness::Kiro, text), text);
    }

    #[test]
    fn the_pointer_names_the_folder_of_the_session_once_it_holds_a_note_and_only_with_extraction() {
        let root = std::env::temp_dir().join(format!("stash-hook-pointer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mount = root.join("mnt");
        let with = |extraction: bool| {
            crate::test_config::config(&format!(
                "version = 1\nmount_point = {:?}\nextraction = {{ enabled = {extraction} }}\n",
                mount.display().to_string()
            ))
        };
        let folder = mount.join("local/memories/s-1");
        let payload = json!({ "session_id": "s-1", "hook_event_name": "SessionStart" });

        let no_folder = notes_pointer(&with(true), &payload);
        std::fs::create_dir_all(&folder).unwrap();
        let empty = notes_pointer(&with(true), &payload);
        std::fs::write(folder.join("build-steps.md"), "## Key facts\n- x\n").unwrap();
        let pointer = notes_pointer(&with(true), &payload);
        let off = notes_pointer(&with(false), &payload);
        let no_id = notes_pointer(&with(true), &json!({ "hook_event_name": "SessionStart" }));

        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(no_folder, None, "no folder yet");
        assert_eq!(empty, None, "a folder with no note");
        assert_eq!(
            pointer,
            Some(format!(
                "Your notes from this conversation are in {}/. Read a note before you update \
                 it, or if the compaction summary lacks detail you need.",
                folder.display()
            ))
        );
        assert_eq!(
            off, None,
            "without extraction, the agent is not told about notes"
        );
        assert_eq!(no_id, None, "no session ID, so no folder of the session");
    }

    const HEADER: &str = "Notes of earlier sessions, oldest first (older ones may be left out): \
                          each note's topic and first line.";

    fn notes_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("stash-hook-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    /// The config of a mount at `root/mnt` with `[extraction]` as `extraction`,
    /// then `more`.
    fn notes_mount(root: &Path, extraction: bool, more: &str) -> MountConfig {
        crate::test_config::config(&format!(
            "version = 1\nmount_point = {:?}\nextraction = {{ enabled = {extraction} }}\n{more}",
            root.join("mnt").display().to_string()
        ))
    }

    /// The note `name` of the mount at `root/mnt`, with `body`, saved at second
    /// `saved` of the epoch.
    fn note_at(root: &Path, name: &str, body: &str, saved: u64) {
        let file = root.join("mnt/local").join(note::path_of(name));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, body).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(saved))
            .unwrap();
    }

    #[test]
    fn the_notes_digest_lists_each_note_of_another_session_oldest_first_by_its_topic_and_first_line()
     {
        let root = notes_root("notes-digest");
        let config = notes_mount(&root, true, "");
        let own = SessionId::try_from("s-1").unwrap();
        let before = notes_digest(&config, Some(&own), MAX_CONTEXT_BYTES);
        let long = "word ".repeat(60);
        note_at(
            &root,
            "s-0/build-steps",
            "Build steps: lint first\n\n## Key facts\n- x\n",
            1,
        );
        note_at(&root, "release", "## Key facts\n- tag it\n", 2);
        note_at(
            &root,
            "s-0/long",
            &format!("{long}\n\n## Key facts\n- y\n"),
            3,
        );
        note_at(&root, "s-1/mine", "Mine\n\n## Key facts\n- z\n", 4);

        let digest = notes_digest(&config, Some(&own), MAX_CONTEXT_BYTES);

        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(before, None, "no note, no digest");
        assert_eq!(
            digest,
            Some(format!(
                "{HEADER}\n- build-steps: Build steps: lint first\n- release: - tag it\n- long: {}",
                stash_backend::truncate(&long, NOTE_LINE_CHARS)
            ))
        );
    }

    #[test]
    fn the_notes_digest_keeps_the_newest_notes_that_fit_and_never_only_its_header() {
        let root = notes_root("notes-digest-room");
        let config = notes_mount(&root, true, "");
        for (saved, topic) in [(1, "a"), (2, "b"), (3, "c")] {
            note_at(
                &root,
                topic,
                &format!("Note {topic}\n\n## Key facts\n- x\n"),
                saved,
            );
        }
        let lines = "- b: Note b\n- c: Note c";

        let newest = notes_digest(&config, None, HEADER.len() + 1 + lines.len());
        let none = notes_digest(&config, None, HEADER.len() + 1);

        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(newest, Some(format!("{HEADER}\n{lines}")));
        assert_eq!(none, None, "the header alone tells nothing");
    }

    #[test]
    fn only_a_mount_with_extraction_and_local_notes_gets_the_notes_digest() {
        let root = notes_root("notes-digest-gate");
        note_at(
            &root,
            "s-0/build-steps",
            "Build steps\n\n## Key facts\n- x\n",
            1,
        );
        let copies = crate::test_config::memory("team", "write.notes.namespace = \"/notes/a/\"\n");

        let local = notes_digest(&notes_mount(&root, true, ""), None, MAX_CONTEXT_BYTES);
        let off = notes_digest(&notes_mount(&root, false, ""), None, MAX_CONTEXT_BYTES);
        let remote = notes_digest(&notes_mount(&root, true, &copies), None, MAX_CONTEXT_BYTES);

        std::fs::remove_dir_all(&root).unwrap();
        assert!(local.is_some());
        assert_eq!(
            off, None,
            "without extraction, the agent is not told about notes"
        );
        assert_eq!(
            remote, None,
            "with a notes source, the steering searches the notes there"
        );
    }

    #[test]
    fn no_sources_at_all_announces_nothing() {
        assert_eq!(digest_text(None, MAX_CONTEXT_BYTES), None);
        assert_eq!(
            digest_text(Some(&digest(Vec::new())), MAX_CONTEXT_BYTES),
            None
        );
    }

    #[test]
    fn a_mounted_but_empty_source_is_listed_as_available_not_dropped() {
        // A query-driven source (e.g. a gateway KB) always starts with no files.
        // It must still be announced, else the agent never learns it exists.
        let text = digest_text(Some(&digest(vec![source(0, &[], &[])])), MAX_CONTEXT_BYTES)
            .expect("a mounted-but-empty source is still worth announcing");
        assert!(
            text.contains("`/tmp/stash/agentcore-memory/team/` — nothing loaded yet"),
            "{text}"
        );
        assert!(
            !text.contains("file(s)") && !text.contains("look in them"),
            "an empty mount claims no files: {text}"
        );
    }

    #[test]
    fn a_warm_memory_and_an_empty_gateway_kb_are_both_listed() {
        // An agent told only of a warm memory would never search the KB.
        let memory = source(50, &[("a", 50)], &[]);
        let mut kb = source(0, &[], &[]);
        kb.root = "gateway/knowledge-base".into();

        let text = digest_text(Some(&digest(vec![memory, kb])), MAX_CONTEXT_BYTES)
            .expect("both sources announced");
        assert!(
            text.contains("`/tmp/stash/agentcore-memory/team/` — 50 file(s)"),
            "{text}"
        );
        assert!(
            text.contains("`/tmp/stash/gateway/knowledge-base/` — nothing loaded yet"),
            "{text}"
        );
        assert!(text.contains("What each source holds now:"), "{text}");
    }

    #[test]
    fn the_injected_context_is_bounded() {
        let folders: Vec<(String, usize)> = (0..8)
            .map(|n| (format!("a/rather/long/folder/name/number/{n}"), 1))
            .collect();
        let folders: Vec<(&str, usize)> = folders.iter().map(|(p, n)| (p.as_str(), *n)).collect();
        let sources = vec![source(8, &folders, &[]); 40];
        let text = digest_text(Some(&digest(sources)), MAX_CONTEXT_BYTES).unwrap();
        assert!(
            text.len() <= MAX_CONTEXT_BYTES + "\n… (truncated)\n".len(),
            "a hook that pushed an unbounded block would cost the context it saves"
        );
    }

    #[test]
    fn the_session_directory_comes_from_the_payload() {
        let root = std::fs::canonicalize(std::env::temp_dir()).expect("a real temp dir");
        let payload = json!({ "cwd": root.to_string_lossy(), "session_id": "s-1" });
        assert_eq!(workspace_of(&payload), Some(root));
    }

    #[test]
    fn a_payload_without_a_directory_falls_back_to_the_processs_own() {
        // The hook is spawned inside the session, so its own cwd is the session's.
        let expected = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert_eq!(workspace_of(&json!({})), Some(expected));
    }

    #[test]
    fn a_reported_directory_that_is_not_one_warms_nothing() {
        // Better to warm nothing than to hand the daemon a path it will only log
        // a failure for.
        let file = std::env::temp_dir().join("stash-hook-not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let payload = json!({ "cwd": file.to_string_lossy() });
        assert_eq!(workspace_of(&payload), None);
        let _ = std::fs::remove_file(file);
    }

    /// The document of a config with one memory source named `name` at
    /// `mount`. When `writable`, the source writes back, as `actor`.
    fn memory_config(mount: &Path, name: &str, writable: bool, actor: &str) -> String {
        let write = if writable {
            format!("write.trajectory.actor = {actor:?}")
        } else {
            String::new()
        };
        format!(
            "version = 1\nmount_point = {:?}\n{}",
            mount.display().to_string(),
            crate::test_config::memory(name, &write)
        )
    }

    /// A home with one mount config written to disk. `writable` decides whether
    /// the source can write back.
    fn home_with_mount(tag: &str, name: &str, writable: bool) -> StashHome {
        let root = std::env::temp_dir().join(format!("stash-hook-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::new(root.join("home")).expect("home");
        // Write-back is opt-in: the source writes back only when it has
        // `write.trajectory`.
        let document = memory_config(&root.join("mnt"), name, writable, "actor-1");
        crate::test_config::config(&document);
        // Persist it where `configuration::load_named` reads it.
        let config_file = home.mount_config_file(name);
        std::fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        std::fs::write(&config_file, document).expect("save config");
        home
    }

    /// Both home helpers of this module put each root of the home in one folder
    /// named after the tag, so that folder holds everything the test made.
    fn remove_the_test_home(home: &StashHome) {
        std::fs::remove_dir_all(home.root().parent().unwrap()).unwrap();
    }

    fn turn_payload() -> serde_json::Value {
        json!({ "session_id": "s-1", "cwd": ".", "hook_event_name": "Stop" })
    }

    /// Run the hook with the turn payload on its standard input.
    fn exit_code(event: HookEvent, source: Source, name: Option<&str>, home: &StashHome) -> i32 {
        let args = HookArgs {
            event,
            source,
            name: name.map(str::to_string),
            no_mcp: false,
            virtual_workspace_root: None,
        };
        run(args, turn_payload().to_string().as_bytes(), home)
    }

    #[test]
    fn turn_end_without_a_name_fails_cleanly() {
        // Missing --name is a clean exit 1 (never 2, which aborts the turn).
        let home = home_with_mount("noname", "team", true);
        assert_eq!(
            exit_code(HookEvent::TurnEnd, Source::Claude, None, &home),
            1
        );
        remove_the_test_home(&home);
    }

    #[test]
    fn a_strands_session_start_without_a_name_fails_cleanly() {
        let home = home_with_mount("noname-strands", "team", true);
        assert_eq!(
            exit_code(HookEvent::SessionStart, Source::Strands, None, &home),
            1
        );
        remove_the_test_home(&home);
    }

    /// A home with a loadable config for mount `team`, and a daemon that reports
    /// `team` in `state` with one source that holds three files.
    fn home_with_a_daemon_that_reports(tag: &str, state: MountState) -> StashHome {
        home_with_a_daemon_that_records(tag, state).0
    }

    /// The home of [`home_with_a_daemon_that_reports`], and the integration of
    /// each status and ingest that its daemon got.
    fn home_with_a_daemon_that_records(
        tag: &str,
        state: MountState,
    ) -> (StashHome, Arc<Mutex<Vec<Option<Integration>>>>) {
        use stash_daemon::control::{
            Command, ControlRequest, ControlResponse, MountResponse, MountStatus, PROTOCOL_VERSION,
        };
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::fs::PermissionsExt;

        // Not `temp_dir()`: this helper binds a real socket, and a long TMPDIR
        // (the macOS runners set one) pushes the path past the `sun_path` limit.
        let root =
            std::path::Path::new("/tmp").join(format!("stash-hook-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        std::fs::set_permissions(home.control_root(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let config = home.mount_config_file("team");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let mount_point = root.join("mnt");
        std::fs::write(
            &config,
            format!(
                "version = 1\nmount_point = {:?}\n",
                mount_point.to_string_lossy()
            ),
        )
        .unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_by_daemon = Arc::clone(&seen);
        let listener = std::os::unix::net::UnixListener::bind(home.control_socket()).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut body = String::new();
                BufReader::new(&stream).read_line(&mut body).unwrap();
                let request: ControlRequest = serde_json::from_str(&body).unwrap();
                let response = match request.command {
                    Command::Ping => ControlResponse::Pong {
                        version: PROTOCOL_VERSION,
                        daemon_version: None,
                    },
                    Command::Status { integration, .. } => {
                        seen_by_daemon.lock().unwrap().push(integration);
                        ControlResponse::Status {
                            status: Box::new(MountStatus {
                                mount: Some(MountResponse {
                                    name: "team".into(),
                                    mount_point: "/projection".into(),
                                    running: true,
                                    uptime_seconds: 0.0,
                                    state,
                                    unbound: Vec::new(),
                                    error: None,
                                }),
                                ..MountStatus::default()
                            }),
                        }
                    }
                    Command::Ingest { integration, .. } => {
                        seen_by_daemon.lock().unwrap().push(integration);
                        ControlResponse::Queued {
                            queued: true,
                            request: None,
                        }
                    }
                    // The steering names the tools of each MCP source, and this
                    // config has none.
                    Command::Tools { .. } => ControlResponse::Tools {
                        tools: Vec::new(),
                        instructions: std::collections::BTreeMap::new(),
                    },
                    _ => ControlResponse::MountMaps {
                        maps: vec![digest(vec![source(3, &[("actor/alice/facts", 3)], &[])])],
                    },
                };
                stream
                    .write_all(&serde_json::to_vec(&response).unwrap())
                    .unwrap();
            }
        });
        (home, seen)
    }

    #[test]
    fn an_ingest_names_the_integration_of_its_source() {
        let batch = br#"{"version":1,"session_id":"s-1","batch_id":"b-1","messages":[{"id":"m","role":"USER","content":"hi"}]}"#;
        for (source, integration) in [
            (Source::Langgraph, Some(Integration::Langgraph)),
            (Source::Strands, Some(Integration::Strands)),
            (Source::Claude, None),
        ] {
            let tag = format!("ingest-{}", source.as_str());
            let (home, seen) = home_with_a_daemon_that_records(&tag, MountState::Ready);

            ingest_batch("team", source, &batch[..], &home).unwrap();

            assert_eq!(*seen.lock().unwrap(), [integration], "{source:?}");
            remove_the_test_home(&home);
        }
    }

    #[test]
    fn a_strands_session_gets_no_context_from_a_mount_that_is_starting() {
        let home = home_with_a_daemon_that_reports("starting", MountState::Starting);
        assert_eq!(
            integration_session_context("team", Source::Strands, true, &home),
            None
        );
        remove_the_test_home(&home);
    }

    #[test]
    fn a_strands_session_gets_the_steering_then_the_digest_from_a_ready_mount() {
        let (home, seen) = home_with_a_daemon_that_records("ready", MountState::Ready);
        let context = integration_session_context("team", Source::Strands, true, &home)
            .expect("a ready mount has a session context");
        assert_eq!(
            *seen.lock().unwrap(),
            [Some(Integration::Strands)],
            "the session start tags its status for usage analytics"
        );
        assert!(context.starts_with(STEERING_BEGIN), "{context}");
        let steering_end = context
            .find(STEERING_END)
            .unwrap_or_else(|| panic!("the steering block ends\n{context}"));
        let digest = context
            .find("## Context mounted at")
            .unwrap_or_else(|| panic!("a ready mount with a source has a digest\n{context}"));
        assert!(
            steering_end < digest,
            "the steering comes first, then the digest\n{context}"
        );
        assert!(
            context.contains("agentcore-memory/team/"),
            "the digest names the source of the mount\n{context}"
        );
        remove_the_test_home(&home);
    }

    #[test]
    fn a_strands_session_with_extraction_gets_the_note_taking_section_in_its_steering_and_no_pointer()
     {
        let home = home_with_a_daemon_that_reports("ready-extraction", MountState::Ready);
        let config = home.mount_config_file("team");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("{text}[extraction]\nenabled = true\n")).unwrap();
        let earlier = home.root().parent().unwrap().join("mnt/local/memories/s-0");
        std::fs::create_dir_all(&earlier).unwrap();
        std::fs::write(
            earlier.join("release.md"),
            "Release: tag first\n\n## Key facts\n- x\n",
        )
        .unwrap();

        let context =
            integration_session_context("team", Source::Strands, true, &home).unwrap_or_default();

        remove_the_test_home(&home);
        let steering_end = context.find(STEERING_END).unwrap_or(0);
        let section = context.find("### Note-taking").unwrap_or(usize::MAX);
        assert!(
            section < steering_end,
            "the Note-taking section is in the steering\n{context}"
        );
        let digest = context.find("## Context mounted at").unwrap_or(usize::MAX);
        let notes = context.find("\n- release: Release: tag first").unwrap_or(0);
        assert!(
            digest < notes,
            "the notes of earlier sessions come after the digest\n{context}"
        );
        assert!(
            !context.contains("Your notes from this conversation")
                && !context.contains("## Notes of this session"),
            "a Strands session has no ID, so no pointer\n{context}"
        );
    }

    #[test]
    fn a_strands_session_steering_names_the_stash_mcp_tools_unless_the_app_turns_them_off() {
        let home = home_with_a_daemon_that_reports("mcp", MountState::Ready);
        // Only the steering block: the digest after it is the same for both.
        let steering = |mcp| {
            let context = integration_session_context("team", Source::Strands, mcp, &home)
                .expect("a ready mount has a context");
            let end = context.find(STEERING_END).expect("the steering block ends");
            context.split_at(end).0.to_string()
        };
        let mcp = steering(true);
        assert!(mcp.contains("the `stash` MCP server"), "{mcp}");
        assert!(!mcp.contains("stash search team"), "{mcp}");
        let shell = steering(false);
        assert!(shell.contains("stash search team"), "{shell}");
        assert!(!shell.contains("the `stash` MCP server"), "{shell}");
        remove_the_test_home(&home);
    }

    #[test]
    fn a_strands_session_start_with_no_daemon_exits_0() {
        let home = home_with_mount("nodaemon-strands", "team", true);
        assert_eq!(
            exit_code(
                HookEvent::SessionStart,
                Source::Strands,
                Some("team"),
                &home
            ),
            0
        );
        remove_the_test_home(&home);
    }

    #[test]
    fn a_langgraph_session_tags_status_with_its_integration() {
        let (home, seen) = home_with_a_daemon_that_records("langgraph", MountState::Ready);

        let context = integration_session_context("team", Source::Langgraph, false, &home);

        assert!(context.is_some());
        assert_eq!(*seen.lock().unwrap(), [Some(Integration::Langgraph)]);
        remove_the_test_home(&home);
    }

    #[test]
    fn a_langgraph_virtual_workspace_maps_the_mount_and_context() {
        let (home, _) = home_with_a_daemon_that_records("langgraph-virtual", MountState::Ready);

        let resolved = resolved_integration_session_context(
            "team",
            Source::Langgraph,
            false,
            &home,
            Some(Path::new("/workspace")),
        )
        .expect("a ready mount has a mapped context");

        assert_eq!(
            resolved.workspace_root,
            home.root().parent().unwrap().join("mnt")
        );
        assert_eq!(
            resolved.mount_point,
            home.root().parent().unwrap().join("mnt")
        );
        assert_eq!(resolved.display_mount_point, Path::new("/workspace"));
        assert!(
            resolved.context.contains("/workspace"),
            "{}",
            resolved.context
        );
        assert!(
            resolved.context.contains("stash_search"),
            "{}",
            resolved.context
        );
        assert!(
            !resolved.context.contains("stash search"),
            "{}",
            resolved.context
        );
        assert!(
            !resolved
                .context
                .contains(resolved.mount_point.to_string_lossy().as_ref()),
            "{}",
            resolved.context
        );
        remove_the_test_home(&home);
    }

    #[test]
    fn a_virtual_workspace_is_only_for_a_langgraph_session_start() {
        let home = home_with_mount("virtual-scope", "team", true);
        let args = |event, source, root: &str| HookArgs {
            event,
            source,
            name: Some("team".to_string()),
            no_mcp: false,
            virtual_workspace_root: Some(PathBuf::from(root)),
        };

        let wrong_source = hook(
            &args(HookEvent::SessionStart, Source::Strands, "/workspace"),
            &[][..],
            &home,
        )
        .unwrap_err();
        assert!(wrong_source.contains("only for"), "{wrong_source}");
        let wrong_event = hook(
            &args(HookEvent::Ingest, Source::Langgraph, "/workspace"),
            &[][..],
            &home,
        )
        .unwrap_err();
        assert!(wrong_event.contains("only for"), "{wrong_event}");
        let relative = hook(
            &args(HookEvent::SessionStart, Source::Langgraph, "workspace"),
            &[][..],
            &home,
        )
        .unwrap_err();
        assert!(relative.contains("must be an absolute path"), "{relative}");
        remove_the_test_home(&home);
    }

    #[test]
    fn session_start_without_a_name_fails_cleanly() {
        let home = home_with_mount("noname-ss", "team", true);
        assert_eq!(
            exit_code(HookEvent::SessionStart, Source::Claude, None, &home),
            1
        );
        remove_the_test_home(&home);
    }
}
