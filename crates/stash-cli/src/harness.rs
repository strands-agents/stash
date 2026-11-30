//! The files of each harness that `attach` writes: where each one is, the
//! hooks that Stash adds to the hook file, and the `stash mcp` server that it
//! adds to the MCP config. Each other entry of a file stays.
//!
//! ```text
//! claude  .claude/settings.local.json      hooks.<event>: [{ "matcher": "", "hooks": [hook] }]
//! codex   .codex/hooks.json                hooks.<event>: [{ "hooks": [hook + "description"] }]
//! kiro    .kiro/hooks/strands-stash.json   the whole file is Stash's own
//!
//! .mcp.json, .kiro/settings/mcp.json       { "mcpServers": { "stash": { "command": …, "args": ["mcp", "team"] } } }
//! .codex/config.toml                       [mcp_servers.stash] command = …, args = ["mcp", "team"]
//! ~/.claude.json (global Claude)           claude mcp add-json --scope user stash { "type": "stdio", "command": …, "args": ["mcp", "team"] }
//! ```

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Map, Value, json};
use stash_daemon::control::Scope;
use stash_daemon::home::StashHome;
use stash_sync::Harness;
use toml_edit::{Array, DocumentMut, Item, Table};

use crate::HookEvent;

/// Where `attach` writes the files of a harness: in one workspace, or in the
/// folders of the user, where they apply to each session.
#[derive(Clone, Copy)]
pub(crate) enum Place<'a> {
    Workspace(&'a Path),
    Global(&'a UserHome),
}

const CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";

/// The folders of a global attach: the user home, and the
/// `CLAUDE_CONFIG_DIR` of this process when it is set and not empty.
pub(crate) struct UserHome {
    home: PathBuf,
    claude_config_dir: Option<PathBuf>,
}

impl UserHome {
    // shortcut: each later command reads the variable of its own process, so a
    // value that changed after `attach` finds no files; record the folder in
    // the global route when a user needs that.
    pub(crate) fn resolve(home: &StashHome) -> std::io::Result<Self> {
        let claude_config_dir = std::env::var_os(CLAUDE_CONFIG_DIR)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        Ok(Self {
            home: home.user_home()?,
            claude_config_dir,
        })
    }
}

impl Place<'_> {
    /// What an attach at this place covers, for its route in the daemon.
    pub(crate) fn scope(self) -> Scope {
        match self {
            Place::Workspace(path) => Scope::Workspace(path.to_path_buf()),
            Place::Global(_) => Scope::Global,
        }
    }
}

/// The files of one harness that `attach` writes. The harness decides where
/// it keeps them, and `attach DIR` or `attach --global` decides which of its
/// two places, so no config names a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HarnessFiles {
    pub(crate) harness: Harness,
    /// The hook config of the harness.
    pub(crate) hooks: PathBuf,
    /// The Markdown file that holds the steering block.
    pub(crate) steering: PathBuf,
    /// The MCP servers of the harness, where `attach` adds `stash mcp`.
    pub(crate) mcp: McpConfig,
}

/// Where `attach` adds the `stash mcp` server of a harness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum McpConfig {
    /// A file that `attach` edits.
    File(PathBuf),
    /// Claude's user config, `.claude.json`. A running Claude rewrites it,
    /// so `attach` only reads it, and the `claude` CLI adds and removes the
    /// server.
    ClaudeUser(ClaudeUser),
}

/// The path of Claude's user config, by the variable that names its folder to
/// the `claude` CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeUser {
    /// `.claude.json` in `CLAUDE_CONFIG_DIR`.
    ConfigDir(PathBuf),
    /// `.claude.json` in the user home, when `CLAUDE_CONFIG_DIR` is not set.
    Home(PathBuf),
}

impl McpConfig {
    pub(crate) fn path(&self) -> &Path {
        match self {
            McpConfig::File(path) => path,
            McpConfig::ClaudeUser(user) => user.path(),
        }
    }
}

impl ClaudeUser {
    fn path(&self) -> &Path {
        let (ClaudeUser::ConfigDir(path) | ClaudeUser::Home(path)) = self;
        path
    }
}

/// The files of `harness` at `place`: the one table of where each harness
/// keeps them. Three files differ by place. The steering file differs, because
/// `CLAUDE.md` at a workspace root is the instructions of that project. A
/// workspace Claude keeps its hooks in `.claude/settings.local.json`, which is
/// not shared with the project. And the MCP servers of a global Claude are
/// in `.claude.json`, which only the `claude` CLI writes. A global Claude with
/// a `CLAUDE_CONFIG_DIR` keeps each file in that folder.
pub(crate) fn files(harness: Harness, place: Place) -> Result<HarnessFiles, String> {
    if let (Harness::Claude, Place::Global(user)) = (harness, place)
        && let Some(folder) = &user.claude_config_dir
    {
        return Ok(HarnessFiles {
            harness,
            hooks: folder.join("settings.json"),
            steering: folder.join("CLAUDE.md"),
            mcp: McpConfig::ClaudeUser(ClaudeUser::ConfigDir(folder.join(".claude.json"))),
        });
    }
    let global = matches!(place, Place::Global(_));
    type Kind = fn(PathBuf) -> McpConfig;
    let (hooks, steering, mcp, kind): (&str, &str, &str, Kind) = match (harness, global) {
        (Harness::Claude, false) => (
            ".claude/settings.local.json",
            "CLAUDE.md",
            ".mcp.json",
            McpConfig::File,
        ),
        (Harness::Claude, true) => (
            ".claude/settings.json",
            ".claude/CLAUDE.md",
            ".claude.json",
            |path| McpConfig::ClaudeUser(ClaudeUser::Home(path)),
        ),
        (Harness::Codex, false) => (
            ".codex/hooks.json",
            "AGENTS.md",
            ".codex/config.toml",
            McpConfig::File,
        ),
        (Harness::Codex, true) => (
            ".codex/hooks.json",
            ".codex/AGENTS.md",
            ".codex/config.toml",
            McpConfig::File,
        ),
        (Harness::Kiro, _) => (
            ".kiro/hooks/strands-stash.json",
            ".kiro/steering/strands-stash.md",
            ".kiro/settings/mcp.json",
            McpConfig::File,
        ),
    };
    // No check in the user home: a `~/.claude` that the user symlinked is
    // their own choice.
    let path = |relative: &str| match place {
        Place::Workspace(workspace) => inside(workspace, relative),
        Place::Global(user) => Ok(user.home.join(relative)),
    };
    Ok(HarnessFiles {
        harness,
        hooks: path(hooks)?,
        steering: path(steering)?,
        mcp: kind(path(mcp)?),
    })
}

/// `relative` below `workspace`, when no symlink takes it out of the
/// workspace. A symlinked `.claude` would install into another workspace or a
/// home.
fn inside(workspace: &Path, relative: &str) -> Result<PathBuf, String> {
    let target = workspace.join(relative);
    let mut ancestor = target.as_path();
    while !ancestor.exists() {
        ancestor = ancestor.parent().ok_or("integration path has no parent")?;
    }
    if !std::fs::canonicalize(ancestor)
        .map_err(|e| e.to_string())?
        .starts_with(workspace)
    {
        return Err(format!(
            "integration path escapes the workspace: {}",
            target.display()
        ));
    }
    Ok(target)
}

/// Each event that Stash hooks: its key in the hook file of the harness, and
/// the [`HookEvent`] that the hook command gives Stash. The Stop hook captures
/// a turn. The SessionStart hook reports the directory of a session, which is
/// the one workspace that a global attach gets. The PostToolUse hook asks for
/// a note when one is due. Kiro drops the output of a PostToolUse hook, so it
/// gets only the first two.
const EVENTS: [(&str, HookEvent); 3] = [
    ("Stop", HookEvent::TurnEnd),
    ("SessionStart", HookEvent::SessionStart),
    ("PostToolUse", HookEvent::ToolEnd),
];

/// The allow rules that let a Claude agent save a note with no permission
/// prompt: `stash note save`, and the `save_note` tool of the `stash` MCP
/// server. `attach` prints them, and writes no permission: the user adds them.
#[cfg(test)]
const NOTE_SAVE_RULES: [&str; 2] = ["Bash(stash note save:*)", "mcp__stash__save_note"];

/// The `description` of each Codex hook of Stash, and the name of its Kiro
/// Stop hook.
const MARKER: &str = "stash-sync";

/// The name of the Kiro SessionStart hook of Stash.
const KIRO_SESSION_MARKER: &str = "stash-sync-session-start";

/// The `--event` value of `event`, from the parser of `stash hook`, so that
/// the command that a hook runs always parses.
fn event_argument(event: HookEvent) -> String {
    // No variant of `HookEvent` is skipped, so each has a value.
    clap::ValueEnum::to_possible_value(&event)
        .map(|value| value.get_name().to_owned())
        .unwrap_or_default()
}

/// The command that the hook of `event` runs for `mount`.
fn command(stash: &str, harness: Harness, event: HookEvent, mount: &str) -> String {
    format!(
        "{} hook --name {} --event {} --source {harness}",
        shell_quote(stash),
        shell_quote(mount),
        event_argument(event)
    )
}

/// The shell line that the Claude Code or Codex hook of `event` runs for
/// `mount`. It runs the binary at `stash` by its file name, which `PATH`
/// finds, so in a box the box's own `stash` tool runs. `exec` makes a signal
/// or a kill from the harness reach `stash`.
fn shell_line(stash: &str, harness: Harness, event: HookEvent, mount: &str) -> String {
    let name = Path::new(stash)
        .file_name()
        .map(|name| shell_quote(&name.to_string_lossy()))
        .unwrap_or_else(|| shell_quote(stash));
    format!(
        "exec {name} hook --name {} --event {} --source {harness}",
        shell_quote(mount),
        event_argument(event)
    )
}

/// Whether `path`, a `PATH` value, finds the file name of `stash` at the
/// binary `stash` itself, so that a hook that runs the name runs this binary.
pub(crate) fn path_finds(stash: &str, path: Option<&std::ffi::OsStr>) -> bool {
    let binary = Path::new(stash);
    let (Some(name), Some(path)) = (binary.file_name(), path) else {
        return false;
    };
    let target = std::fs::canonicalize(binary).ok();
    std::env::split_paths(path)
        .map(|folder| folder.join(name))
        .find(|candidate| candidate.is_file())
        .is_some_and(|found| std::fs::canonicalize(found).ok() == target && target.is_some())
}

/// The hook entry of `event` for `mount`. Claude Code and Codex run
/// `sh -c`, so a box starts the line in its own shell: Claude Code in exec
/// form, which starts `sh` by name and not `/bin/sh`.
pub(crate) fn hook_entry(stash: &str, harness: Harness, event: HookEvent, mount: &str) -> Value {
    let line = shell_line(stash, harness, event, mount);
    match harness {
        Harness::Codex => json!({
            "type": "command",
            "command": format!("sh -c {}", shell_quote(&line)),
            "description": MARKER,
        }),
        _ => json!({ "type": "command", "command": "sh", "args": ["-c", line] }),
    }
}

/// The version from which Claude Code runs a hook in exec form (`command` and
/// `args`), as the Claude Code hooks of Stash are.
pub(crate) const CLAUDE_EXEC_FORM: (u64, u64, u64) = (2, 1, 139);

/// The version that `claude --version` printed, such as `2.1.330 (Claude
/// Code)`, or `None` when the output holds none.
pub(crate) fn claude_version_of(printed: &str) -> Option<(u64, u64, u64)> {
    let word = printed.split_whitespace().next()?;
    let mut parts = word.split('.').map(|part| part.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

/// What `claude --version` prints, or `None` when `claude` does not run, fails,
/// or does not finish within 10 seconds.
pub(crate) fn claude_version() -> Option<String> {
    let mut child = Command::new("claude")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut printed = String::new();
    child.stdout.take()?.read_to_string(&mut printed).ok()?;
    Some(printed)
}

/// Whether `hook` is the hook of Stash for `event`, in the command form or
/// the `sh -c` form. The mount and the path of the binary may differ, so an
/// entry of an earlier attach is also found.
fn is_ours(hook: &Value, harness: Harness, event: HookEvent) -> bool {
    let event = event_argument(event);
    let after_name = format!(" --event {event} --source {harness}");
    let holds = |value: &Value| {
        value.as_str().is_some_and(|text| {
            text.split_once("hook --name ").is_some_and(|(_, rest)| {
                // The source ends the line, or a quote of `sh -c` or another
                // option follows it.
                rest.match_indices(&after_name).any(|(at, _)| {
                    rest.get(at + after_name.len()..)
                        .and_then(|tail| tail.chars().next())
                        .is_none_or(|next| matches!(next, '\'' | '"' | ' '))
                })
            })
        })
    };
    hook.get("type").and_then(Value::as_str) == Some("command")
        && (hook.get("command").is_some_and(holds)
            || hook
                .get("args")
                .and_then(Value::as_array)
                .is_some_and(|args| args.iter().any(holds)))
}

/// Add the hooks of Stash for `mount` to the hook file of `files`, where each
/// runs the `stash` binary at `stash`. Returns whether the file changed.
pub(crate) fn add_hooks(files: &HarnessFiles, stash: &str, mount: &str) -> Result<bool, String> {
    let harness = files.harness;
    if harness == Harness::Kiro {
        // `zip` takes the first two events, the Stop and SessionStart hooks.
        let hooks: Vec<Value> = [MARKER, KIRO_SESSION_MARKER]
            .into_iter()
            .zip(EVENTS)
            .map(|(name, (key, event))| {
                json!({
                    "name": name,
                    "trigger": key,
                    "action": { "type": "command", "command": command(stash, harness, event, mount) },
                })
            })
            .collect();
        let mut document = Map::new();
        document.insert("version".into(), json!("v1"));
        document.insert("hooks".into(), Value::Array(hooks));
        // A file that does not parse is written again: Stash owns it.
        let same = load_json(&files.hooks).is_ok_and(|current| current == document);
        if !same {
            save_json(&files.hooks, &document)?;
        }
        return Ok(!same);
    }
    edit_json(&files.hooks, |doc| {
        let mut changed = false;
        for (key, event) in EVENTS {
            let entry = hook_entry(stash, harness, event, mount);
            let ours = |hook: &Value| is_ours(hook, harness, event);
            // A hook of an attach for another mount, or by a binary that
            // moved, sends the turns to the wrong place. Only what the hook runs counts, so a field that the user
            // adds, such as `timeout`, stays.
            let stale = |hook: &Value| {
                ours(hook)
                    && (hook.get("command") != entry.get("command")
                        || hook.get("args") != entry.get("args"))
            };
            changed |= remove_groups(doc, key, stale);
            let group = match harness {
                Harness::Codex => json!({ "hooks": [entry.clone()] }),
                _ => json!({ "matcher": "", "hooks": [entry.clone()] }),
            };
            changed |= add_group(doc, key, group, ours)?;
        }
        Ok(changed)
    })
}

/// Remove each hook of Stash from the hook file of `files`, and for Kiro the
/// whole file. Each other entry stays. Returns whether it removed a hook.
pub(crate) fn remove_hooks(files: &HarnessFiles) -> Result<bool, String> {
    let harness = files.harness;
    if harness == Harness::Kiro {
        return match std::fs::remove_file(&files.hooks) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!(
                "could not remove {}: {error}",
                files.hooks.display()
            )),
        };
    }
    let removed = edit_json(&files.hooks, |doc| {
        let mut changed = false;
        for (key, event) in EVENTS {
            changed |= remove_groups(doc, key, |hook| is_ours(hook, harness, event));
        }
        Ok(changed)
    })
    .map_err(|e| format!("could not uninstall the {harness} hooks: {e}"))?;
    Ok(removed)
}

/// Remove the JSON file at `path` when it holds nothing, such as
/// `{"hooks": {}, "permissions": {}}` after `detach` took out the entries of
/// Stash. A file with any other value stays.
pub(crate) fn remove_if_empty(path: &Path) -> Result<(), String> {
    if path.exists() && load_json(path)?.values().all(holds_nothing) {
        remove_file(path)?;
    }
    Ok(())
}

/// Whether `value` is an empty list, or an object whose values hold nothing.
fn holds_nothing(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.values().all(holds_nothing),
        Value::Array(list) => list.is_empty(),
        _ => false,
    }
}

/// Remove each folder of the files of `files` below `workspace` that is empty,
/// from the deepest up. A folder that holds a file of the user stays, because
/// `remove_dir` removes only an empty folder.
pub(crate) fn remove_empty_folders(files: &HarnessFiles, workspace: &Path) {
    let mcp = match &files.mcp {
        McpConfig::File(path) => Some(path),
        // The `claude` CLI owns `~/.claude.json`, and its folder is the home.
        McpConfig::ClaudeUser(_) => None,
    };
    let paths = [Some(&files.hooks), Some(&files.steering), mcp];
    for path in paths.into_iter().flatten() {
        for folder in path.ancestors().skip(1) {
            if !folder.starts_with(workspace) || folder == workspace {
                break;
            }
            if std::fs::remove_dir(folder).is_err() {
                break;
            }
        }
    }
}

/// Add `group` to `hooks.<event>` of `doc`, unless a hook there is already
/// ours. Returns whether it added the group.
fn add_group(
    doc: &mut Map<String, Value>,
    event: &str,
    group: Value,
    is_ours: impl Fn(&Value) -> bool,
) -> Result<bool, String> {
    let hooks = doc
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("hooks is not an object")?;
    let groups = hooks
        .entry(event)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| format!("hooks.{event} is not an array"))?;
    if groups
        .iter()
        .filter_map(|group| group.get("hooks")?.as_array())
        .flatten()
        .any(&is_ours)
    {
        return Ok(false);
    }
    groups.push(group);
    Ok(true)
}

/// Remove each hook that is ours from `hooks.<event>` of `doc`, and each
/// group that holds nothing else. Returns whether it removed a hook.
fn remove_groups(
    doc: &mut Map<String, Value>,
    event: &str,
    is_ours: impl Fn(&Value) -> bool,
) -> bool {
    let Some(hooks) = doc.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let Some(groups) = hooks.get_mut(event).and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    groups.retain_mut(|group| {
        let Some(inner) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = inner.len();
        inner.retain(|hook| !is_ours(hook));
        changed |= inner.len() != before;
        inner.len() == before || !inner.is_empty()
    });
    if changed && groups.is_empty() {
        hooks.remove(event);
    }
    changed
}

/// Minimal POSIX-shell quoting: bare when safe, single-quoted otherwise.
fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b'=')
        });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// The name of the `stash mcp` server in each harness's MCP config.
pub(crate) const MCP_SERVER: &str = "stash";

/// The Claude setting that names each server of `.mcp.json` that runs with no
/// prompt.
const APPROVED: &str = "enabledMcpjsonServers";

/// Add the `stash mcp` server for `mount`, which runs `stash`, to the MCP
/// config of `files`. A workspace Claude also gets the server in its
/// [`APPROVED`] setting, so a session in a trusted folder runs it with no
/// prompt. Returns whether the MCP config changed.
pub(crate) fn add_mcp(files: &HarnessFiles, stash: &str, mount: &str) -> Result<bool, String> {
    let path = match &files.mcp {
        McpConfig::File(path) => path,
        McpConfig::ClaudeUser(user) => return add_claude_user_server(user, stash, mount),
    };
    let added = add_server(files.harness, path, stash, mount)?;
    if files.harness == Harness::Claude {
        approve(&files.hooks)?;
    }
    Ok(added)
}

/// Remove the `stash mcp` server from the MCP config of `files`, when it is
/// Stash's own, and for Claude its approval with it. Returns whether the MCP
/// config changed.
pub(crate) fn remove_mcp(files: &HarnessFiles, stash: &str) -> Result<bool, String> {
    let path = match &files.mcp {
        McpConfig::File(path) => path,
        McpConfig::ClaudeUser(user) => return remove_claude_user_server(user, stash),
    };
    let removed = remove_server(files.harness, path, stash)?;
    if removed && files.harness == Harness::Claude {
        unapprove(&files.hooks)?;
    }
    Ok(removed)
}

/// Whether the MCP config of `files` has Stash's own `stash mcp` server, which
/// `attach` adds unless it is given `--no-mcp`.
pub(crate) fn has_mcp(files: &HarnessFiles, stash: &str) -> Result<bool, String> {
    let path = files.mcp.path();
    Ok(match files.harness {
        Harness::Codex => load_toml(path)?
            .get("mcp_servers")
            .and_then(Item::as_table_like)
            .and_then(|servers| servers.get(MCP_SERVER))
            .is_some_and(|entry| {
                let first = entry
                    .get("args")
                    .and_then(Item::as_array)
                    .and_then(|args| args.get(0))
                    .and_then(|arg| arg.as_str());
                is_our_server(entry.get("command").and_then(Item::as_str), first, stash)
            }),
        Harness::Claude | Harness::Kiro => load_json(path)?
            .get("mcpServers")
            .and_then(|servers| servers.get(MCP_SERVER))
            .is_some_and(|entry| {
                let first = entry.pointer("/args/0").and_then(Value::as_str);
                is_our_server(entry.get("command").and_then(Value::as_str), first, stash)
            }),
    })
}

/// Add the server, which runs `command mcp mount`, to the MCP config at `path`.
/// An entry of Stash's own for another mount is replaced. An entry named
/// [`MCP_SERVER`] that is not Stash's own is an error, and the file does not change.
/// Returns whether the file changed.
fn add_server(harness: Harness, path: &Path, command: &str, mount: &str) -> Result<bool, String> {
    match harness {
        Harness::Codex => add_toml_server(path, command, mount),
        Harness::Claude | Harness::Kiro => add_json_server(path, harness, command, mount),
    }
}

/// Remove the server from the MCP config at `path`, when it is Stash's own.
/// Returns whether the file changed.
fn remove_server(harness: Harness, path: &Path, command: &str) -> Result<bool, String> {
    match harness {
        Harness::Codex => remove_toml_server(path, command),
        Harness::Claude | Harness::Kiro => remove_json_server(path, command),
    }
}

/// Name the server in Claude's [`APPROVED`] setting in the settings file at
/// `path`, so a session in a trusted folder runs it with no prompt. Returns
/// whether the file changed.
fn approve(path: &Path) -> Result<bool, String> {
    edit_json(path, |doc| {
        let names = doc
            .entry(APPROVED)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| format!("{APPROVED} in {} is not a list", path.display()))?;
        if names.iter().any(|name| name == MCP_SERVER) {
            return Ok(false);
        }
        names.push(json!(MCP_SERVER));
        Ok(true)
    })
}

/// Take the server out of Claude's [`APPROVED`] setting. Returns whether the
/// file changed.
fn unapprove(path: &Path) -> Result<bool, String> {
    edit_json(path, |doc| {
        let Some(names) = doc.get_mut(APPROVED).and_then(Value::as_array_mut) else {
            return Ok(false);
        };
        let before = names.len();
        names.retain(|name| name != MCP_SERVER);
        if names.len() == before {
            return Ok(false);
        }
        if names.is_empty() {
            doc.remove(APPROVED);
        }
        Ok(true)
    })
}

/// Whether an entry runs a `stash` binary's `mcp`: `mcp` as its first argument,
/// and this binary or another file named `stash` as its command. A binary that
/// moved, or a second build, still owns the entry that an earlier one added.
fn is_our_server(entry_command: Option<&str>, first_arg: Option<&str>, command: &str) -> bool {
    let Some(entry_command) = entry_command else {
        return false;
    };
    let named_stash = Path::new(entry_command).file_name() == Some("stash".as_ref());
    first_arg == Some("mcp") && (entry_command == command || named_stash)
}

/// [`is_our_server`] for an entry of a JSON MCP config.
fn is_our_json_server(entry: &Value, command: &str) -> bool {
    let first = entry.pointer("/args/0").and_then(Value::as_str);
    is_our_server(entry.get("command").and_then(Value::as_str), first, command)
}

/// The JSON entry of the server, which runs `command mcp mount`.
fn json_entry(harness: Harness, command: &str, mount: &str) -> Value {
    let mut entry = Map::new();
    // Claude reads an entry with no `type` as stdio, and Kiro has no `type`.
    if harness == Harness::Claude {
        entry.insert("type".into(), json!("stdio"));
    }
    entry.insert("command".into(), json!(command));
    entry.insert("args".into(), json!(["mcp", mount]));
    Value::Object(entry)
}

fn add_json_server(
    path: &Path,
    harness: Harness,
    command: &str,
    mount: &str,
) -> Result<bool, String> {
    let entry = json_entry(harness, command, mount);
    edit_json(path, |doc| {
        let servers = doc
            .entry("mcpServers")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| format!("mcpServers in {} is not an object", path.display()))?;
        if let Some(existing) = servers.get(MCP_SERVER) {
            if *existing == entry {
                return Ok(false);
            }
            if !is_our_json_server(existing, command) {
                return Err(foreign(path));
            }
        }
        servers.insert(MCP_SERVER.into(), entry);
        Ok(true)
    })
}

fn remove_json_server(path: &Path, command: &str) -> Result<bool, String> {
    let mut doc = load_json(path)?;
    let Some(servers) = doc.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let ours = servers
        .get(MCP_SERVER)
        .is_some_and(|entry| is_our_json_server(entry, command));
    if !ours {
        return Ok(false);
    }
    servers.remove(MCP_SERVER);
    if servers.is_empty() {
        doc.remove("mcpServers");
    }
    // A file that held only the server was Stash's own, as `detach` removes
    // a steering file that held only the block.
    match doc.is_empty() {
        true => remove_file(path),
        false => {
            save_json(path, &doc)?;
            Ok(true)
        }
    }
}

/// The `stash` entry of Claude's user config at `path`, which `attach` only
/// reads.
fn claude_user_entry(path: &Path) -> Result<Option<Value>, String> {
    let mut doc = load_json(path)?;
    Ok(doc
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.remove(MCP_SERVER)))
}

/// Add the server to Claude's user config `user` with `claude mcp add-json`.
/// An entry of Stash's own for another mount or binary is removed first. An
/// entry that Stash did not add is an error. Returns whether the config
/// changed.
fn add_claude_user_server(user: &ClaudeUser, command: &str, mount: &str) -> Result<bool, String> {
    let entry = json_entry(Harness::Claude, command, mount);
    match claude_user_entry(user.path())? {
        Some(existing) if existing == entry => return Ok(false),
        Some(existing) if is_our_json_server(&existing, command) => {
            claude(user, &["mcp", "remove", "--scope", "user", MCP_SERVER]).map_err(|error| {
                format!(
                    "{error}; the server of the earlier attach stays. Remove it with \
                     `claude mcp remove --scope user {MCP_SERVER}`, then attach again"
                )
            })?;
        }
        Some(_) => return Err(foreign(user.path())),
        None => {}
    }
    let json = entry.to_string();
    claude(
        user,
        &["mcp", "add-json", "--scope", "user", MCP_SERVER, &json],
    )
    .map_err(|error| {
        format!(
            "{error}; add the server for every Claude session with: \
             claude mcp add --scope user {MCP_SERVER} -- {command} mcp {mount}"
        )
    })?;
    Ok(true)
}

/// Remove the server from Claude's user config `user` with `claude mcp
/// remove`, when it is Stash's own. Returns whether the config changed.
fn remove_claude_user_server(user: &ClaudeUser, command: &str) -> Result<bool, String> {
    let ours =
        claude_user_entry(user.path())?.is_some_and(|entry| is_our_json_server(&entry, command));
    if ours {
        claude(user, &["mcp", "remove", "--scope", "user", MCP_SERVER])?;
    }
    Ok(ours)
}

/// How long `attach` waits for one `claude mcp` command. `attach` holds the
/// command lock while it waits.
const CLAUDE_LIMIT: Duration = Duration::from_secs(30);

/// Run the `claude` CLI with `args` on the user config `user`, for at most
/// [`CLAUDE_LIMIT`].
fn claude(user: &ClaudeUser, args: &[&str]) -> Result<(), String> {
    // Claude writes `.claude.json` in `$CLAUDE_CONFIG_DIR`, or else in
    // `$HOME`. With the folder that Stash resolved, it writes the file that
    // `attach` reads, also for a run with other roots.
    let folder = user
        .path()
        .parent()
        .ok_or("the Claude user config has no folder")?;
    let mut command = Command::new("claude");
    command.args(args);
    match user {
        ClaudeUser::ConfigDir(_) => command.env(CLAUDE_CONFIG_DIR, folder),
        ClaudeUser::Home(_) => command.env("HOME", folder).env_remove(CLAUDE_CONFIG_DIR),
    };
    run_within(command, CLAUDE_LIMIT)
        .map_err(|error| format!("`claude {}` {error}", args.join(" ")))
}

/// Run `command` until it exits, and kill it and each process that it started
/// when `limit` ends first. A failure gives what it printed on standard error.
fn run_within(mut command: Command, limit: Duration) -> Result<(), String> {
    let deadline = Instant::now() + limit;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| format!("cannot start: {error}"))?;
    let group = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    // A thread reads standard error, so a full pipe cannot stop the child.
    let (sent, errors) = mpsc::channel();
    if let Some(mut stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            let _ = sent.send(text);
        });
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            waited => {
                // Before the wait, so that the group cannot yet belong to
                // another process.
                if let Some(group) = group {
                    let _ = kill_process_group(group, Signal::KILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(match waited {
                    Err(error) => format!("cannot wait for it: {error}"),
                    _ => format!("did not finish within {}s", limit.as_secs_f32()),
                });
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    // A process that the child started can hold the pipe open after it exits,
    // so the read gets a short wait of its own.
    let printed = errors
        .recv_timeout(Duration::from_secs(1))
        .unwrap_or_default();
    Err(format!("failed ({status}): {}", printed.trim()))
}

fn add_toml_server(path: &Path, command: &str, mount: &str) -> Result<bool, String> {
    let mut doc = load_toml(path)?;
    let servers = doc
        .entry("mcp_servers")
        .or_insert_with(|| {
            let mut table = Table::new();
            // Only `[mcp_servers.stash]` shows, not an empty `[mcp_servers]`.
            table.set_implicit(true);
            Item::Table(table)
        })
        // A table, or an inline table (`mcp_servers = { … }`).
        .as_table_like_mut()
        .ok_or_else(|| format!("mcp_servers in {} is not a table", path.display()))?;
    if let Some(existing) = servers.get(MCP_SERVER) {
        let entry_command = existing.get("command").and_then(Item::as_str);
        let args = existing.get("args").and_then(Item::as_array);
        let first = args
            .and_then(|args| args.get(0))
            .and_then(|arg| arg.as_str());
        let second = args
            .and_then(|args| args.get(1))
            .and_then(|arg| arg.as_str());
        if !is_our_server(entry_command, first, command) {
            return Err(foreign(path));
        }
        if entry_command == Some(command) && second == Some(mount) {
            return Ok(false);
        }
    }
    let mut entry = Table::new();
    entry.insert("command", toml_edit::value(command));
    let args: Array = ["mcp", mount].into_iter().collect();
    entry.insert("args", toml_edit::value(args));
    servers.insert(MCP_SERVER, Item::Table(entry));
    write(path, doc.to_string().as_bytes())?;
    Ok(true)
}

fn remove_toml_server(path: &Path, command: &str) -> Result<bool, String> {
    let mut doc = load_toml(path)?;
    let Some(servers) = doc.get_mut("mcp_servers").and_then(Item::as_table_like_mut) else {
        return Ok(false);
    };
    let ours = servers.get(MCP_SERVER).is_some_and(|entry| {
        let first = entry
            .get("args")
            .and_then(Item::as_array)
            .and_then(|args| args.get(0))
            .and_then(|arg| arg.as_str());
        is_our_server(entry.get("command").and_then(Item::as_str), first, command)
    });
    if !ours {
        return Ok(false);
    }
    servers.remove(MCP_SERVER);
    if servers.is_empty() {
        doc.remove("mcp_servers");
    }
    match doc.as_table().is_empty() && doc.to_string().trim().is_empty() {
        true => remove_file(path),
        false => {
            write(path, doc.to_string().as_bytes())?;
            Ok(true)
        }
    }
}

fn remove_file(path: &Path) -> Result<bool, String> {
    std::fs::remove_file(path)
        .map_err(|error| format!("cannot remove {}: {error}", path.display()))?;
    Ok(true)
}

fn foreign(path: &Path) -> String {
    format!(
        "{} already has an MCP server named {MCP_SERVER:?} that Stash did not add; \
         rename or remove it, then attach again",
        path.display()
    )
}

fn load_toml(path: &Path) -> Result<DocumentMut, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .parse()
            .map_err(|error| format!("{} is not TOML: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

/// The JSON object in `path`, or an empty one when there is no file.
fn load_json(path: &Path) -> Result<Map<String, Value>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(format!("{} is not a JSON object", path.display())),
        Err(error) => Err(format!("{} is not JSON: {error}", path.display())),
    }
}

/// Write `doc` to `path`, pretty-printed with a line end at the end.
fn save_json(path: &Path, doc: &Map<String, Value>) -> Result<(), String> {
    let mut body = serde_json::to_vec_pretty(doc).map_err(|error| error.to_string())?;
    body.push(b'\n');
    write(path, &body)
}

/// Load the JSON object in `path`, apply `change`, and write the object when
/// `change` returns that it changed it. Returns whether the file changed.
fn edit_json(
    path: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> Result<bool, String>,
) -> Result<bool, String> {
    let mut doc = load_json(path)?;
    if !change(&mut doc)? {
        return Ok(false);
    }
    save_json(path, &doc)?;
    Ok(true)
}

/// Write `body` to `path` atomically, and make its folder first.
pub(crate) fn write(path: &Path, body: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    stash_persistence::write_atomic(path, body).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STASH: &str = "/usr/bin/true";

    /// A new workspace below a scratch folder of one test.
    fn workspace_for(test: &str) -> (PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("stash-harness-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let workspace = std::fs::canonicalize(root.join("workspace")).unwrap();
        (root, workspace)
    }

    /// The files of `harness` in a new workspace of one test, and its scratch
    /// folder.
    fn files_for(harness: Harness, test: &str) -> (PathBuf, HarnessFiles) {
        let (root, workspace) = workspace_for(test);
        (root, files(harness, Place::Workspace(&workspace)).unwrap())
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn write_json(path: &Path, value: Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, value.to_string()).unwrap();
    }

    #[test]
    fn a_workspace_attach_installs_inside_that_workspace() {
        let (root, workspace) = workspace_for("inside");
        std::fs::create_dir_all(root.join("outside")).unwrap();

        let local = files(Harness::Claude, Place::Workspace(&workspace)).unwrap();
        assert_eq!(local.hooks, workspace.join(".claude/settings.local.json"));
        assert_eq!(local.steering, workspace.join("CLAUDE.md"));
        let local = files(Harness::Kiro, Place::Workspace(&workspace)).unwrap();
        assert_eq!(
            local.hooks,
            workspace.join(".kiro/hooks/strands-stash.json")
        );
        assert_eq!(
            local.steering,
            workspace.join(".kiro/steering/strands-stash.md")
        );

        assert!(inside(&workspace, "../outside/settings.json").is_err());
        // A symlinked `.claude` would install into another workspace or a home.
        std::os::unix::fs::symlink(root.join("outside"), workspace.join(".claude")).unwrap();
        assert!(files(Harness::Claude, Place::Workspace(&workspace)).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The folders of a global attach in `home`, with no `CLAUDE_CONFIG_DIR`.
    fn user_home(home: &Path) -> UserHome {
        UserHome {
            home: home.to_path_buf(),
            claude_config_dir: None,
        }
    }

    #[test]
    fn a_global_attach_installs_in_the_harnesss_own_home() {
        // A global attach applies to each session, so it writes into the home
        // of the harness, and never into one project.
        let home = Path::new("/home/someone");
        let user = user_home(home);

        let claude = files(Harness::Claude, Place::Global(&user)).unwrap();
        assert_eq!(claude.hooks, home.join(".claude/settings.json"));
        assert_eq!(
            claude.steering,
            home.join(".claude/CLAUDE.md"),
            "the steering that applies to every session lives with the harness, \
             not at the top of the home directory"
        );

        for (harness, hooks, steering) in [
            (Harness::Codex, ".codex/hooks.json", ".codex/AGENTS.md"),
            (
                Harness::Kiro,
                ".kiro/hooks/strands-stash.json",
                ".kiro/steering/strands-stash.md",
            ),
        ] {
            let target = files(harness, Place::Global(&user)).unwrap();
            assert_eq!(target.hooks, home.join(hooks), "{harness} hooks");
            assert_eq!(target.steering, home.join(steering), "{harness} steering");
        }
    }

    #[test]
    fn a_global_claude_keeps_each_file_in_its_claude_config_dir_and_the_others_stay_in_the_home() {
        let home = Path::new("/home/someone");
        let dir = Path::new("/srv/claude");
        let user = UserHome {
            home: home.to_path_buf(),
            claude_config_dir: Some(dir.to_path_buf()),
        };

        assert_eq!(
            files(Harness::Claude, Place::Global(&user)).unwrap(),
            HarnessFiles {
                harness: Harness::Claude,
                hooks: dir.join("settings.json"),
                steering: dir.join("CLAUDE.md"),
                mcp: McpConfig::ClaudeUser(ClaudeUser::ConfigDir(dir.join(".claude.json"))),
            }
        );
        for harness in [Harness::Codex, Harness::Kiro] {
            assert_eq!(
                files(harness, Place::Global(&user)),
                files(harness, Place::Global(&user_home(home))),
                "{harness} does not read CLAUDE_CONFIG_DIR"
            );
        }
    }

    #[test]
    fn each_harness_names_its_mcp_config_and_a_global_claude_has_its_user_config() {
        let workspace = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let home = Path::new("/home/me");
        let user = user_home(home);

        let claude = files(Harness::Claude, Place::Workspace(&workspace)).unwrap();
        assert_eq!(claude.mcp, McpConfig::File(workspace.join(".mcp.json")));
        assert_eq!(
            files(Harness::Claude, Place::Global(&user)).unwrap().mcp,
            McpConfig::ClaudeUser(ClaudeUser::Home(home.join(".claude.json")))
        );
        assert_eq!(
            files(Harness::Codex, Place::Global(&user)).unwrap().mcp,
            McpConfig::File(home.join(".codex/config.toml"))
        );
        assert_eq!(
            files(Harness::Kiro, Place::Workspace(&workspace))
                .unwrap()
                .mcp,
            McpConfig::File(workspace.join(".kiro/settings/mcp.json"))
        );
    }

    #[test]
    fn a_global_claude_has_the_stash_server_when_its_user_config_names_it() {
        let home = std::env::temp_dir().join(format!("stash-has-mcp-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let claude = files(Harness::Claude, Place::Global(&user_home(&home))).unwrap();
        let before = has_mcp(&claude, "/usr/bin/true");
        let servers = json!({ "mcpServers": {
            MCP_SERVER: json_entry(Harness::Claude, "/usr/bin/true", "team")
        } });
        std::fs::write(home.join(".claude.json"), servers.to_string()).unwrap();

        let after = has_mcp(&claude, "/usr/bin/true");

        std::fs::remove_dir_all(&home).unwrap();
        assert_eq!((before, after), (Ok(false), Ok(true)));
    }

    #[test]
    fn an_attach_and_a_detach_leave_each_permission_of_the_user() {
        let (root, claude) = files_for(Harness::Claude, "permissions");
        // A rule of the user, and the two rules of a note save that the user
        // added, as `attach` tells.
        let mut rules = vec!["Bash(make lint)"];
        rules.extend(NOTE_SAVE_RULES);
        write_json(&claude.hooks, json!({ "permissions": { "allow": rules } }));

        add_hooks(&claude, STASH, "team").unwrap();
        let attached = read_json(&claude.hooks)["permissions"].clone();
        remove_hooks(&claude).unwrap();
        let detached = read_json(&claude.hooks)["permissions"].clone();

        std::fs::remove_dir_all(&root).unwrap();
        let expected = json!({ "allow": rules });
        assert_eq!(attached, expected, "the attach changed a permission");
        assert_eq!(detached, expected, "the detach changed a permission");
    }

    #[test]
    fn the_note_save_rules_allow_the_command_and_the_save_note_tool_of_the_stash_server() {
        assert_eq!(
            NOTE_SAVE_RULES.map(String::from),
            [
                "Bash(stash note save:*)".to_string(),
                format!("mcp__stash__{}", stash_sync::notes::SAVE_NOTE_TOOL),
            ]
        );
    }

    #[test]
    fn the_command_quotes_a_mount_name_and_a_binary_path_that_the_shell_would_split() {
        assert_eq!(
            command(STASH, Harness::Claude, HookEvent::TurnEnd, "team"),
            "/usr/bin/true hook --name team --event turn-end --source claude"
        );
        assert_eq!(
            command(
                "/opt/my tools/stash",
                Harness::Codex,
                HookEvent::TurnEnd,
                "my mount; rm -rf x"
            ),
            "'/opt/my tools/stash' hook --name 'my mount; rm -rf x' --event turn-end --source codex"
        );
    }

    #[test]
    fn each_hook_command_parses_as_the_hook_of_its_event_mount_and_harness() {
        use clap::Parser;
        for harness in Harness::ALL {
            for (key, event) in EVENTS {
                let line = command(STASH, harness, event, "team");
                let parsed = crate::args::Cli::try_parse_from(line.split_whitespace())
                    .unwrap_or_else(|error| panic!("{line}: {error}"));
                let crate::args::Command::Hook(hook) = parsed.command else {
                    panic!("{line} is not a hook");
                };
                assert_eq!(hook.event, event, "{harness} {key}");
                assert_eq!(hook.source.harness(), Some(harness), "{line}");
                assert_eq!(hook.name.as_deref(), Some("team"), "{line}");
            }
        }
    }

    #[test]
    fn a_hook_is_ours_for_its_own_event_with_any_mount_or_binary_path() {
        for harness in [Harness::Claude, Harness::Codex] {
            for (_, event) in EVENTS {
                let hooks = [hook_entry("/opt/new/stash", harness, event, "other")];
                for hook in &hooks {
                    for (_, other) in EVENTS {
                        assert_eq!(
                            is_ours(hook, harness, other),
                            event == other,
                            "{harness} {event:?} hook {hook}, asked for {other:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_second_add_changes_nothing_and_each_entry_of_the_user_stays() {
        let (root, claude) = files_for(Harness::Claude, "claude-again");
        write_json(
            &claude.hooks,
            json!({
                "theme": "dark",
                "hooks": { "Stop": [{ "matcher": "x", "hooks": [{ "type": "command", "command": "other-tool" }] }] },
            }),
        );

        let first = add_hooks(&claude, STASH, "team").unwrap();
        let second = add_hooks(&claude, STASH, "team").unwrap();

        assert!(first);
        assert!(!second, "a second add changes nothing");
        let settings = read_json(&claude.hooks);
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["hooks"]["Stop"].as_array().unwrap().len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_add_for_another_mount_or_binary_replaces_the_hook_of_the_earlier_attach() {
        for harness in [Harness::Claude, Harness::Codex] {
            let (root, files) = files_for(harness, &format!("replace-{harness}"));
            let commands = |event: &str| -> Vec<Value> {
                read_json(&files.hooks)["hooks"][event]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|group| group["hooks"].as_array().unwrap().clone())
                    .collect()
            };

            for (stash, mount) in [
                (STASH, "team"),
                (STASH, "other"),
                ("/opt/new/stash", "other"),
            ] {
                add_hooks(&files, stash, mount).unwrap();

                for (key, event) in EVENTS {
                    assert_eq!(
                        commands(key),
                        [hook_entry(stash, harness, event, mount)],
                        "{harness} {key} after an add of {mount:?} by {stash}"
                    );
                }
            }
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_claude_hook_runs_sh_in_exec_form_with_the_file_name_of_the_binary() {
        let (root, claude) = files_for(Harness::Claude, "claude-exec-form");
        add_hooks(&claude, "/opt/stash dir/stash", "team").unwrap();
        assert_eq!(
            read_json(&claude.hooks)["hooks"]["Stop"][0]["hooks"][0],
            json!({
                "type": "command",
                "command": "sh",
                "args": ["-c", "exec stash hook --name team --event turn-end --source claude"],
            })
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn path_finds_the_binary_only_when_its_name_leads_there() {
        let root = std::env::temp_dir().join(format!("stash-path-finds-{}", std::process::id()));
        let (first, second) = (root.join("first"), root.join("second"));
        for folder in [&first, &second] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join("stash"), "").unwrap();
        }
        let binary = second.join("stash");
        let binary = binary.to_str().unwrap();
        let path = |folders: &[&PathBuf]| std::env::join_paths(folders).unwrap();

        assert!(path_finds(binary, Some(&path(&[&second]))));
        assert!(
            !path_finds(binary, Some(&path(&[&first, &second]))),
            "another stash comes first"
        );
        assert!(
            !path_finds(binary, Some(&path(&[&first]))),
            "PATH holds another stash only"
        );
        assert!(!path_finds(binary, None));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_add_keeps_a_field_that_the_user_added_to_the_hook_of_stash() {
        for harness in [Harness::Claude, Harness::Codex] {
            let (root, files) = files_for(harness, &format!("user-field-{harness}"));
            add_hooks(&files, STASH, "team").unwrap();
            let mut doc = read_json(&files.hooks);
            doc["hooks"]["Stop"][0]["hooks"][0]["timeout"] = json!(30);
            write_json(&files.hooks, doc);

            assert!(!add_hooks(&files, STASH, "team").unwrap(), "{harness}");
            assert_eq!(
                read_json(&files.hooks)["hooks"]["Stop"][0]["hooks"][0]["timeout"],
                30,
                "{harness}"
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn the_version_of_claude_is_the_first_word_that_claude_version_prints() {
        assert_eq!(
            claude_version_of("2.1.330 (Claude Code)\n"),
            Some((2, 1, 330))
        );
        assert_eq!(claude_version_of("2.1.139"), Some((2, 1, 139)));
        assert_eq!(claude_version_of("Claude Code 2.1.330"), None);
        assert_eq!(claude_version_of("2.1"), None);
        assert_eq!(claude_version_of("2.1.3.4"), None);
        assert_eq!(claude_version_of(""), None);
    }

    #[test]
    fn a_codex_hook_carries_the_marker_and_each_other_event_stays() {
        let (root, codex) = files_for(Harness::Codex, "codex-marker");
        write_json(
            &codex.hooks,
            json!({
                "description": "workspace hooks",
                "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "other" }] }] },
            }),
        );

        add_hooks(&codex, STASH, "team").unwrap();

        let file = read_json(&codex.hooks);
        assert_eq!(file["description"], "workspace hooks");
        assert!(file["hooks"]["PreToolUse"].is_array());
        assert_eq!(
            file["hooks"]["Stop"],
            json!([{ "hooks": [{
                "type": "command",
                "command": "sh -c 'exec true hook --name team --event turn-end --source codex'",
                "description": MARKER,
            }] }])
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remove_takes_out_only_our_hook_and_keeps_each_other_hook_in_its_group() {
        let (root, codex) = files_for(Harness::Codex, "codex-remove");
        let ours = command(STASH, Harness::Codex, HookEvent::TurnEnd, "team");
        write_json(
            &codex.hooks,
            json!({ "hooks": { "Stop": [
                { "hooks": [
                    { "type": "command", "command": "other" },
                    { "type": "command", "command": ours },
                ] },
                { "hooks": [{ "type": "command", "command": "also-other" }] },
            ] } }),
        );

        remove_hooks(&codex).unwrap();
        let once = std::fs::read_to_string(&codex.hooks).unwrap();
        remove_hooks(&codex).unwrap();

        assert_eq!(std::fs::read_to_string(&codex.hooks).unwrap(), once);
        assert_eq!(
            read_json(&codex.hooks)["hooks"]["Stop"],
            json!([
                { "hooks": [{ "type": "command", "command": "other" }] },
                { "hooks": [{ "type": "command", "command": "also-other" }] },
            ])
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_command_without_our_name_argument_is_not_ours() {
        let (root, codex) = files_for(Harness::Codex, "codex-foreign");
        let foreign = json!({ "hooks": { "Stop": [
            { "hooks": [{ "type": "command", "command": "/opt/old-location/stash hook --event turn-end --source codex" }] },
            { "hooks": [{ "type": "command", "command": "/usr/local/bin/some-wrapper.sh --then run hook --event turn-end --source codex" }] },
        ] } });
        write_json(&codex.hooks, foreign.clone());

        remove_hooks(&codex).unwrap();
        assert_eq!(read_json(&codex.hooks), foreign);
        add_hooks(&codex, STASH, "team").unwrap();

        let stop = read_json(&codex.hooks)["hooks"]["Stop"].clone();
        assert_eq!(stop.as_array().unwrap().len(), 3, "{stop}");
        assert_eq!(stop[2]["hooks"][0]["description"], MARKER);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn kiro_gets_a_stop_and_a_session_start_hook_and_a_second_add_changes_nothing() {
        let (root, kiro) = files_for(Harness::Kiro, "kiro-add");

        assert!(add_hooks(&kiro, STASH, "team").unwrap());
        assert!(
            !add_hooks(&kiro, STASH, "team").unwrap(),
            "a second add changes nothing"
        );

        let file = read_json(&kiro.hooks);
        assert_eq!(file["version"], "v1");
        let hooks = file["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 2);
        for (hook, name, trigger, event) in [
            (&hooks[0], MARKER, "Stop", HookEvent::TurnEnd),
            (
                &hooks[1],
                KIRO_SESSION_MARKER,
                "SessionStart",
                HookEvent::SessionStart,
            ),
        ] {
            assert_eq!(hook["name"], name);
            assert_eq!(hook["trigger"], trigger);
            assert_eq!(hook["action"]["type"], "command");
            assert_eq!(
                hook["action"]["command"],
                command(STASH, Harness::Kiro, event, "team")
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn kiro_writes_again_a_file_for_another_mount_or_one_that_does_not_parse() {
        let (root, kiro) = files_for(Harness::Kiro, "kiro-stale");
        add_hooks(&kiro, STASH, "team").unwrap();
        let expected = std::fs::read_to_string(&kiro.hooks).unwrap();
        add_hooks(&kiro, STASH, "other").unwrap();
        let other_mount = std::fs::read_to_string(&kiro.hooks).unwrap();

        for stale in ["not json", r#"{"version":"v1","hooks":[]}"#, &other_mount] {
            std::fs::write(&kiro.hooks, stale).unwrap();
            assert!(add_hooks(&kiro, STASH, "team").unwrap(), "{stale}");
            assert_eq!(std::fs::read_to_string(&kiro.hooks).unwrap(), expected);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn kiro_remove_deletes_the_hook_file_and_a_second_remove_changes_nothing() {
        let (root, kiro) = files_for(Harness::Kiro, "kiro-remove");
        add_hooks(&kiro, STASH, "team").unwrap();

        remove_hooks(&kiro).unwrap();
        assert!(!kiro.hooks.exists());
        remove_hooks(&kiro).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod mcp_tests {
    use super::*;

    const STASH: &str = "/opt/stash/bin/stash";

    fn folder(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("stash-mcp-config-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn json_of(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn the_server_is_added_once_next_to_the_other_servers_and_removed_alone() {
        let path = folder("json").join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"other":{"command":"x"}},"note":1}"#,
        )
        .unwrap();

        assert!(add_server(Harness::Claude, &path, STASH, "team").unwrap());
        assert!(
            !add_server(Harness::Claude, &path, STASH, "team").unwrap(),
            "a second add changes nothing"
        );
        let doc = json_of(&path);
        assert_eq!(
            doc["mcpServers"]["stash"],
            json!({ "type": "stdio", "command": STASH, "args": ["mcp", "team"] })
        );
        assert_eq!(doc["mcpServers"]["other"], json!({ "command": "x" }));
        assert_eq!(doc["note"], 1);

        assert!(remove_server(Harness::Claude, &path, STASH).unwrap());
        let doc = json_of(&path);
        assert!(doc["mcpServers"].get("stash").is_none());
        assert_eq!(doc["mcpServers"]["other"], json!({ "command": "x" }));
        assert!(!remove_server(Harness::Claude, &path, STASH).unwrap());
    }

    #[test]
    fn a_kiro_entry_has_no_type_and_an_attach_to_another_mount_replaces_the_entry() {
        let path = folder("kiro").join(".kiro/settings/mcp.json");

        assert!(add_server(Harness::Kiro, &path, STASH, "team").unwrap());
        assert!(add_server(Harness::Kiro, &path, STASH, "other").unwrap());

        assert_eq!(
            json_of(&path)["mcpServers"]["stash"],
            json!({ "command": STASH, "args": ["mcp", "other"] })
        );
    }

    #[test]
    fn a_file_that_held_only_the_server_is_removed_with_it() {
        let dir = folder("only");
        let json = dir.join(".mcp.json");
        let toml = dir.join(".codex/config.toml");
        add_server(Harness::Claude, &json, STASH, "team").unwrap();
        add_server(Harness::Codex, &toml, STASH, "team").unwrap();

        assert!(remove_server(Harness::Claude, &json, STASH).unwrap());
        assert!(remove_server(Harness::Codex, &toml, STASH).unwrap());

        assert!(!json.exists(), "an empty .mcp.json is not left behind");
        assert!(!toml.exists(), "an empty config.toml is not left behind");
    }

    #[test]
    fn an_entry_that_another_stash_binary_added_is_updated_and_removed() {
        let dir = folder("moved");
        let json = dir.join(".mcp.json");
        let toml = dir.join(".codex/config.toml");
        let old = "/old/worktree/target/debug/stash";
        add_server(Harness::Claude, &json, old, "team").unwrap();
        add_server(Harness::Codex, &toml, old, "team").unwrap();

        assert!(add_server(Harness::Claude, &json, STASH, "team").unwrap());
        assert!(add_server(Harness::Codex, &toml, STASH, "team").unwrap());

        assert_eq!(json_of(&json)["mcpServers"]["stash"]["command"], STASH);
        let codex = std::fs::read_to_string(&toml).unwrap();
        assert!(codex.contains(STASH) && !codex.contains(old), "{codex}");

        add_server(Harness::Claude, &json, old, "team").unwrap();
        assert!(
            remove_server(Harness::Claude, &json, STASH).unwrap(),
            "a detach from a new binary removes what the old one added"
        );
        assert!(!json.exists());
    }

    #[test]
    fn a_server_named_stash_that_stash_did_not_add_is_refused_and_kept() {
        let path = folder("foreign").join(".mcp.json");
        let theirs = r#"{"mcpServers":{"stash":{"command":"/their/stash","args":["serve"]}}}"#;
        std::fs::write(&path, theirs).unwrap();

        let error = add_server(Harness::Claude, &path, STASH, "team").unwrap_err();

        assert!(error.contains("that Stash did not add"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
        assert!(
            !remove_server(Harness::Claude, &path, STASH).unwrap(),
            "detach keeps it too"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
    }

    #[test]
    fn the_codex_table_is_added_and_removed_and_the_rest_of_the_toml_keeps_its_text() {
        let path = folder("toml").join(".codex/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let theirs = "# my settings\nmodel = \"o4\"\n\n[mcp_servers.other]\ncommand = \"x\"\n";
        std::fs::write(&path, theirs).unwrap();

        assert!(add_server(Harness::Codex, &path, STASH, "team").unwrap());
        assert!(!add_server(Harness::Codex, &path, STASH, "team").unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(theirs), "{text}");
        assert!(
            text.contains("[mcp_servers.stash]\ncommand = \"/opt/stash/bin/stash\"\nargs = [\"mcp\", \"team\"]"),
            "{text}"
        );

        assert!(remove_server(Harness::Codex, &path, STASH).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
    }

    #[test]
    fn a_codex_config_with_an_inline_servers_table_takes_the_server_too() {
        let path = folder("inline").join(".codex/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "mcp_servers = { other = { command = \"x\" } }\n").unwrap();

        assert!(add_server(Harness::Codex, &path, STASH, "team").unwrap());
        let doc: toml_edit::DocumentMut = std::fs::read_to_string(&path).unwrap().parse().unwrap();
        assert_eq!(doc["mcp_servers"]["stash"]["command"].as_str(), Some(STASH));
        assert_eq!(doc["mcp_servers"]["other"]["command"].as_str(), Some("x"));

        assert!(remove_server(Harness::Codex, &path, STASH).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("stash") && text.contains("other"), "{text}");
    }

    #[test]
    fn the_approval_names_the_server_once_and_its_removal_keeps_the_other_names() {
        let path = folder("approve").join(".claude/settings.local.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"hooks":{},"enabledMcpjsonServers":["mine"]}"#).unwrap();

        assert!(approve(&path).unwrap());
        assert!(!approve(&path).unwrap());
        assert_eq!(json_of(&path)[APPROVED], json!(["mine", "stash"]));

        assert!(unapprove(&path).unwrap());
        assert_eq!(json_of(&path)[APPROVED], json!(["mine"]));
        assert_eq!(json_of(&path)["hooks"], json!({}));
    }

    #[test]
    fn a_command_that_outlives_its_limit_is_killed_with_each_process_that_it_started() {
        let pid_file = folder("limit").join("pid");
        let mut command = Command::new("sh");
        let script = format!("sleep 300 & echo $! > {}; wait", pid_file.display());
        command.args(["-c", &script]);
        let started = Instant::now();

        let error = run_within(command, Duration::from_millis(500)).unwrap_err();

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait ends at the limit, not when the command exits"
        );
        assert!(error.contains("did not finish within 0.5s"), "{error}");
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        // `ps` prints nothing for a process that is gone, and `Z` for a zombie,
        // which is dead too.
        let alive = || {
            Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .is_ok_and(|ps| {
                    let state = String::from_utf8_lossy(&ps.stdout);
                    !state.trim().is_empty() && !state.trim_start().starts_with('Z')
                })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive() {
            assert!(
                Instant::now() < deadline,
                "the `sleep` that the command started ends with it"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_command_that_fails_reports_its_standard_error_and_one_that_exits_0_is_ok() {
        let mut failing = Command::new("sh");
        failing.args(["-c", "echo oops >&2; exit 3"]);

        let error = run_within(failing, Duration::from_secs(10)).unwrap_err();

        assert!(error.contains("oops"), "{error}");
        assert_eq!(
            run_within(Command::new("true"), Duration::from_secs(10)),
            Ok(())
        );
    }
}
