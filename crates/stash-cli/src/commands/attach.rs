//! `stash attach` and `stash detach`: the hooks, the MCP server, and the
//! steering block that connect each harness of a mount to that mount.
//!
//! The daemon records each attached workspace in `daemon.state`
//! (`SetWorkspace`), so both commands need a running daemon, and they never
//! start one.
//!
//! The steering block is between [`STEERING_BEGIN`] and [`STEERING_END`].
//! `attach` writes the whole block again from the current config each time, so
//! no old instruction stays. Each byte outside the markers is the user's, and
//! stays.

use std::path::{Path, PathBuf};

use stash_backend_local::note::{MEMORIES, SCRATCHPAD};
use stash_config::{AnySourceConfig, LOCAL, MountConfig};
use stash_daemon::control::{AttachedWorkspace, Scope, ToolInfo, WorkspaceRoute};
use stash_daemon::workspace::{STEERING_BEGIN, STEERING_END};
use stash_daemon::{ControlClient, configuration, home::StashHome};
use stash_sync::Harness;

use crate::harness::{self, HarnessFiles, McpConfig, Place, UserHome, files};
use crate::output::{note, status};
use crate::{AttachArgs, DetachArgs, bootstrap};

pub fn attach(args: AttachArgs, home: &StashHome) -> i32 {
    let result = (|| -> Result<(), String> {
        if !args.global
            && let Some(directory) = home_as_workspace(&args.directory, home)
        {
            return Err(format!(
                "{} is your home folder; to attach every agent session, run \
                 `stash attach {} --global`",
                directory.display(),
                args.name
            ));
        }
        let _guard = home.take_command_lock().map_err(|e| e.to_string())?;
        let cfg = super::mount_config(home, &args.name)?;
        let stash = super::stash_binary()?;
        let client = ControlClient::new(home.control_socket());
        bootstrap::require_daemon(&client, home)?;

        let (user_home, workspace);
        let place = if args.global {
            user_home = UserHome::resolve(home).map_err(|error| error.to_string())?;
            Place::Global(&user_home)
        } else {
            workspace = std::fs::canonicalize(args.directory).map_err(|e| e.to_string())?;
            if !workspace.is_dir() {
                return Err("attach requires a workspace directory".into());
            }
            Place::Workspace(&workspace)
        };
        if cfg.harnesses.is_empty() {
            return Err(
                "managed configuration names no harness; add `harnesses` before installing integrations".into(),
            );
        }
        let harnesses = cfg
            .harnesses
            .iter()
            .map(|&harness| files(harness, place))
            .collect::<Result<Vec<_>, _>>()?;

        // The route comes first, so a hook never fires for a workspace that
        // the daemon does not know.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let route = WorkspaceRoute {
            mount: args.name.clone(),
            harnesses: cfg.harnesses.clone(),
            // Whole seconds, rounded up: a transcript entry written earlier in
            // the same second belongs to the mount that the workspace was
            // attached to before. The cost: an entry written later in that
            // second is not sent.
            attached_at: now.as_secs() + u64::from(now.subsec_nanos() > 0),
        };
        client
            .set_workspace(place.scope(), Some(route.clone()))
            .map_err(|e| format!("could not record the workspace: {e}"))?;
        let failures = install(
            &harnesses,
            place,
            &stash,
            &args.name,
            &cfg,
            &client,
            !args.no_mcp,
        );
        if !failures.is_empty() {
            return Err(record_installed(&client, place, route, &failures));
        }

        match place {
            Place::Global(_) => {
                status(
                    "Attached",
                    format_args!("all agent sessions to {:?}", args.name),
                );
                // A global attach has no workspace to warm from. Each session
                // reports the directory it starts in through its SessionStart
                // hook.
                note(format_args!(
                    "each session warms {:?} from the directory it starts in",
                    args.name
                ));
            }
            Place::Workspace(workspace) => {
                status(
                    "Attached",
                    format_args!("{} to {:?}", workspace.display(), args.name),
                );
                if let Err(error) = client
                    .hydrate_workspace(Some(args.name.clone()), workspace.display().to_string())
                {
                    tracing::warn!(
                        "attach: could not warm {:?} from the workspace: {error}",
                        args.name
                    );
                }
            }
        }
        Ok(())
    })();
    super::exit_code("attach: ", result)
}

pub fn detach(args: DetachArgs, home: &StashHome) -> i32 {
    let result = (|| -> Result<(), String> {
        if !args.global && !args.directory.is_dir() {
            forget_missing_workspace(&args.directory, home);
            return Err(format!(
                "no such directory: {} (detach takes a workspace directory; to remove a \
                 mount, use `stash delete`)",
                args.directory.display()
            ));
        }
        if !args.global
            && let Some(directory) = home_as_workspace(&args.directory, home)
        {
            return Err(format!(
                "{} is your home folder; to detach every agent session, run \
                 `stash detach --global`",
                directory.display()
            ));
        }
        let _guard = home.take_command_lock().map_err(|e| e.to_string())?;
        let installed = configuration::load_all(home).map_err(|e| e.to_string())?;
        let stash = super::stash_binary()?;
        let client = ControlClient::new(home.control_socket());
        bootstrap::require_daemon(&client, home)?;

        let (user_home, workspace);
        let place = if args.global {
            user_home = UserHome::resolve(home).map_err(|error| error.to_string())?;
            Place::Global(&user_home)
        } else {
            workspace = std::fs::canonicalize(&args.directory).map_err(|error| {
                format!("could not resolve {}: {error}", args.directory.display())
            })?;
            Place::Workspace(&workspace)
        };

        // Best effort: a harness whose files cannot change must not keep the
        // others attached. The route goes last, so a `detach` that fails can
        // run again.
        let (changed, failures) = uninstall(&configured_types(&installed), place, &stash);
        for failure in &failures {
            tracing::warn!("could not fully detach {failure}; continuing");
        }
        client
            .set_workspace(place.scope(), None)
            .map_err(|e| format!("could not remove the route of {}: {e}", place.scope()))?;
        let what = match place {
            Place::Global(_) => "all agent sessions".to_string(),
            Place::Workspace(_) => place.scope().to_string(),
        };
        match (changed, failures.is_empty()) {
            (true, _) => status("Detached", what),
            (false, true) => {
                status("Skipped", format_args!("{what}, not attached"));
                note("to see the workspaces of a mount, run `stash status <mount>`");
            }
            (false, false) => return Err(format!("could not detach {what}")),
        }
        Ok(())
    })();
    super::exit_code("detach: ", result)
}

/// Remove the route of `directory`, a workspace folder that no longer exists,
/// when a daemon runs. Its harness files went with the folder, but the route
/// stays until a `detach` removes it.
fn forget_missing_workspace(directory: &Path, home: &StashHome) {
    let client = ControlClient::new(home.control_socket());
    let (Ok(_guard), Ok(directory)) = (home.take_command_lock(), std::path::absolute(directory))
    else {
        return;
    };
    if client.is_live()
        && let Err(error) = client.set_workspace(Scope::Workspace(directory), None)
    {
        tracing::warn!("could not remove the route of the missing folder: {error}");
    }
}

/// `directory`, canonicalized, when it is the user home. The workspace files
/// there are the hook files of a global attach, so a workspace route would own
/// them a second time, and its `detach` would take the global hooks away.
fn home_as_workspace(directory: &Path, home: &StashHome) -> Option<PathBuf> {
    let directory = std::fs::canonicalize(directory).ok()?;
    let user_home = home.user_home().and_then(std::fs::canonicalize).ok()?;
    (directory == user_home).then_some(directory)
}

/// Remove what `attach` wrote for `workspace`, after a `delete` of its mount.
/// The daemon has already dropped its route. Returns each harness whose files
/// did not change, and why.
pub(crate) fn uninstall_workspace(
    workspace: &AttachedWorkspace,
    home: &StashHome,
    stash: &str,
) -> Vec<String> {
    let harnesses = &workspace.harnesses;
    match &workspace.scope {
        Scope::Workspace(path) => uninstall(harnesses, Place::Workspace(path), stash).1,
        Scope::Global => match UserHome::resolve(home) {
            Ok(user_home) => uninstall(harnesses, Place::Global(&user_home), stash).1,
            Err(error) => vec![format!("the hooks of global: {error}")],
        },
    }
}

/// Write the steering block of mount `name` again in each steering file of
/// `workspace`, as `attach` writes it, after an update changed the config of
/// the mount. Each harness keeps the choice of its attach: the block names the
/// tools of `stash mcp` only where its MCP config has the server. It installs
/// no hook. Returns each file that it could not write.
pub(crate) fn rewrite_steering(
    workspace: &AttachedWorkspace,
    home: &StashHome,
    name: &str,
    cfg: &MountConfig,
    tools: &[ToolInfo],
    stash: &str,
) -> Vec<String> {
    let user_home;
    let place = match &workspace.scope {
        Scope::Workspace(path) => Place::Workspace(path),
        Scope::Global => match UserHome::resolve(home) {
            Ok(home) => {
                user_home = home;
                Place::Global(&user_home)
            }
            Err(error) => return vec![format!("the steering of global: {error}")],
        },
    };
    workspace
        .harnesses
        .iter()
        .filter_map(|&harness| {
            files(harness, place)
                .and_then(|files| {
                    let mcp = harness::has_mcp(&files, stash)?;
                    add_steering(&files.steering, name, cfg, tools, mcp)
                        .map_err(|error| error.to_string())
                })
                .err()
                .map(|error| format!("the {harness} steering of {}: {error}", workspace.scope))
        })
        .collect()
}

/// Every harness a `detach` should sweep: the ones the installed configurations
/// name, or all of them when nothing is installed.
///
/// Detaching has to work for a workspace whose mount is already gone, and
/// uninstalling is idempotent and removes only our own entries — so sweeping a
/// harness the customer never attached costs nothing and missing one leaves a hook
/// behind that nothing will ever remove.
fn configured_types(installed: &[(String, MountConfig)]) -> Vec<Harness> {
    let mut harnesses: Vec<Harness> = Vec::new();
    for (_, config) in installed {
        for &harness in &config.harnesses {
            if !harnesses.contains(&harness) {
                harnesses.push(harness);
            }
        }
    }
    if harnesses.is_empty() {
        harnesses = Harness::ALL.into();
    }
    harnesses
}

/// Write the files of each harness at `place`. Each write is idempotent and
/// touches only the entries of Stash, so an `attach` again completes one that
/// failed part of the way. A harness that fails gets its files taken out
/// again, so it is installed whole or not at all. Returns each harness that
/// failed, and why.
fn install(
    harnesses: &[HarnessFiles],
    place: Place,
    stash: &str,
    mount: &str,
    cfg: &MountConfig,
    client: &ControlClient,
    with_mcp: bool,
) -> Vec<(Harness, String)> {
    // A mount that is still starting has no tool list yet: its steering then
    // names no tools, and the next `attach` adds them.
    let tools = client.tools(mount.to_string(), None).unwrap_or_default();
    let global = matches!(place, Place::Global(_));
    let mut failures = Vec::new();
    for files in harnesses {
        if let Err(error) = install_one(files, stash, mount, cfg, &tools, with_mcp) {
            for failure in uninstall(&[files.harness], place, stash).1 {
                tracing::warn!("attach: could not take out {failure}");
            }
            failures.push((files.harness, error));
            continue;
        }
        if let Some(step) = note_save_step(files.harness, global, cfg.extracts()) {
            note(step);
        }
    }
    failures
}

/// Keep in the route of `place` only the harnesses that installed, because
/// `status`, `delete`, and `update` read the route. With none, remove the
/// route. Returns the error of the attach, which names each harness that
/// failed.
fn record_installed(
    client: &ControlClient,
    place: Place,
    mut route: WorkspaceRoute,
    failures: &[(Harness, String)],
) -> String {
    route
        .harnesses
        .retain(|harness| failures.iter().all(|(failed, _)| failed != harness));
    let installed = route
        .harnesses
        .iter()
        .map(|harness| harness.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let recorded = match installed.is_empty() {
        true => client.set_workspace(place.scope(), None),
        false => client.set_workspace(place.scope(), Some(route)),
    };
    let mut error = failures
        .iter()
        .map(|(harness, error)| format!("{harness}: {error}"))
        .collect::<Vec<_>>()
        .join("; ");
    let scope = place.scope();
    match recorded {
        Err(e) => error.push_str(&format!("; could not record what installed: {e}")),
        Ok(()) if installed.is_empty() => error.push_str(&format!("; {scope} is not attached")),
        Ok(()) => error.push_str(&format!("; {scope} is attached for {installed} only")),
    }
    error.push_str(". Fix the problem and run the same command again");
    error
}

/// Remove what `attach` wrote for each of `harnesses` at `place`, and in a
/// workspace each folder of those files that is then empty. Returns whether a
/// file changed, and each harness whose files did not change, and why.
fn uninstall(harnesses: &[Harness], place: Place, stash: &str) -> (bool, Vec<String>) {
    let scope = place.scope();
    let mut changed = false;
    let mut failures = Vec::new();
    for &harness in harnesses {
        let removed = files(harness, place).and_then(|files| {
            let removed = uninstall_one(&files, stash)?;
            if removed && let Place::Workspace(workspace) = place {
                harness::remove_empty_folders(&files, workspace);
            }
            Ok(removed)
        });
        match removed {
            Ok(removed) => changed |= removed,
            Err(error) => failures.push(format!("the {harness} hook of {scope}: {error}")),
        }
    }
    (changed, failures)
}

/// What the user can do so that the agent of `harness` runs
/// `stash note save` with no prompt. `None` when there is no step.
/// `extracts` is the `extraction` of the mount. Each step is about saving a
/// note, so each follows it. Codex also asks before `stash search`, which no
/// extraction setting changes, so its step keeps that half.
fn note_save_step(harness: Harness, global: bool, extracts: bool) -> Option<&'static str> {
    match harness {
        // `attach` writes no permission: the user adds the rules, in the
        // settings that apply where the agent runs.
        Harness::Claude if extracts && global => Some(
            "Claude Code asks before each `stash note save`. To stop the prompt, add \
             `Bash(stash note save:*)` and `mcp__stash__save_note` to `permissions.allow` \
             in `~/.claude/settings.json`",
        ),
        Harness::Claude if extracts => Some(
            "Claude Code asks before each `stash note save`. To stop the prompt, add \
             `Bash(stash note save:*)` and `mcp__stash__save_note` to `permissions.allow` \
             in `.claude/settings.local.json`",
        ),
        // Codex asks before `stash search` whatever the config says, so that
        // half of the step stays.
        Harness::Codex if extracts => {
            Some("Codex asks before each `stash note save` and `stash search`")
        }
        Harness::Codex => Some("Codex asks before each `stash search`"),
        // https://kiro.dev/docs/permissions/: "User-scoped
        // (`~/.kiro/settings/permissions.yaml`) - applies across all projects."
        // That file is the user's, and a hook file cannot hold a rule, so
        // `attach` writes none.
        // The step of Kiro is only about saving a note, so with no extraction
        // it says nothing: the rule would allow a command that the daemon
        // refuses.
        Harness::Kiro if extracts => Some(
            "Kiro asks before each `stash note save`. To stop the prompt, add this \
             rule to `rules` in `~/.kiro/settings/permissions.yaml`: \
             {capability: shell, match: [\"stash note save *\"], effect: allow}",
        ),
        Harness::Kiro => None,
        Harness::Claude => None,
    }
}

/// The note for a Claude Code older than the exec form of its hooks, from
/// `printed`, the output of `claude --version`. An unknown version gets none.
fn exec_form_note(printed: Option<&str>) -> Option<String> {
    let version = printed.and_then(harness::claude_version_of)?;
    let (major, minor, patch) = harness::CLAUDE_EXEC_FORM;
    (version < harness::CLAUDE_EXEC_FORM).then(|| {
        let (a, b, c) = version;
        format!(
            "Claude Code {a}.{b}.{c} is older than {major}.{minor}.{patch}, which the Stash hooks need; update Claude Code"
        )
    })
}

/// Install one harness's hooks and write its steering file. With `with_mcp`,
/// also add the `stash mcp` server, and the steering names its tools.
fn install_one(
    files: &HarnessFiles,
    stash: &str,
    mount: &str,
    cfg: &MountConfig,
    tools: &[ToolInfo],
    with_mcp: bool,
) -> Result<(), String> {
    let added = harness::add_hooks(files, stash, mount)
        .map_err(|e| format!("could not install the hooks: {e}"))?;
    let (verb, already) = match added {
        true => ("Installed", ""),
        false => ("Skipped", ", already installed"),
    };
    status(verb, format_args!("{} hooks{already}", files.harness));
    if files.harness == Harness::Claude
        && let Some(text) = exec_form_note(harness::claude_version().as_deref())
    {
        note(text);
    }

    if files.harness != Harness::Kiro
        && !harness::path_finds(stash, std::env::var_os("PATH").as_deref())
    {
        // The Claude Code and Codex hooks run `stash` by name, so a box can run
        // its own `stash` tool.
        note(format_args!(
            "the {harness} hooks run `{name}` by name, and PATH here finds no `{name}` at {stash}; put {folder} on the PATH that {harness} starts with",
            harness = files.harness,
            name = Path::new(stash)
                .file_name()
                .map(|name| name.to_string_lossy())
                .unwrap_or_default(),
            folder = Path::new(stash)
                .parent()
                .map(|folder| folder.display().to_string())
                .unwrap_or_default(),
        ));
    }
    if files.harness == Harness::Codex {
        note("review and trust the Codex hooks in `/hooks` before you expect them to run");
    }

    // The steering names the server's tools only where the server is in place.
    let mcp_steering = if with_mcp {
        add_mcp(files, stash, mount, cfg)?
    } else {
        if let Err(e) = remove_mcp(files, stash) {
            // An attach with `--no-mcp` takes out the server of an earlier one,
            // so no server runs for a mount that the workspace has left. A file
            // that it cannot read must not fail this attach.
            tracing::warn!("attach: {e}");
        }
        false
    };
    add_steering(&files.steering, mount, cfg, tools, mcp_steering).map_err(|e| {
        format!(
            "could not write steering file {}: {e}",
            files.steering.display()
        )
    })
}

/// Remove one harness's hooks, its steering block, and its `stash mcp`
/// server.
/// Returns whether it removed a hook, the steering block, or the MCP server.
fn uninstall_one(files: &HarnessFiles, stash: &str) -> Result<bool, String> {
    let hooks = harness::remove_hooks(files)?;
    let steering = remove_steering(&files.steering).map_err(|e| {
        format!(
            "could not remove steering from {}: {e}",
            files.steering.display()
        )
    })?;
    // After the steering: an MCP file that the user broke must not keep the
    // block in place.
    let mcp = remove_mcp(files, stash)?;
    let changed = hooks || steering || mcp;
    if changed {
        harness::remove_if_empty(&files.hooks)?;
    }
    Ok(changed)
}

/// What to turn off so that the agent of `harness` sees each tool of the `mcp`
/// sources of `cfg` once, through the `stash` server: the harness's own copy
/// of each server. `attach` changes no MCP config of the user or of a plugin.
/// `None` when `cfg` has no `mcp` source.
fn native_copies_note(harness: Harness, cfg: &MountConfig) -> Option<String> {
    let sources: Vec<String> = cfg
        .sources
        .iter()
        .filter(|source| source.config.kind() == "mcp")
        .map(|source| format!("`{}`", source.name))
        .collect();
    if sources.is_empty() {
        return None;
    }
    let (name, how) = match harness {
        Harness::Claude => (
            "Claude Code",
            "Turn off a server in `/mcp`. To turn off a server of the project, you can also \
             add it to `disabledMcpjsonServers` in `.claude/settings.local.json`. To turn off the \
             copy of a plugin, turn off the plugin in `/plugin`.",
        ),
        Harness::Codex => (
            "Codex",
            "Set `enabled = false` in the `[mcp_servers.<name>]` table of the server in \
             `config.toml`.",
        ),
        Harness::Kiro => (
            "Kiro",
            "Set `\"disabled\": true` in the entry of the server in `mcp.json`.",
        ),
    };
    Some(format!(
        "the `stash` MCP server serves the MCP sources {}. {name} can also run its own copy \
         of one of these servers, from the user config, the project config, or a plugin. \
         Then the agent sees each tool more than once. Turn off each copy that is not off \
         already. {how}",
        sources.join(", ")
    ))
}

/// Add the `stash mcp` server for `mount` with [`harness::add_mcp`], and
/// print what changed. Returns whether the server is in place. For a global
/// Claude, a failure is a warning, because the `claude` CLI can be missing.
fn add_mcp(
    files: &HarnessFiles,
    stash: &str,
    mount: &str,
    cfg: &MountConfig,
) -> Result<bool, String> {
    let name = harness::MCP_SERVER;
    let path = files.mcp.path();
    let added = match (harness::add_mcp(files, stash, mount), &files.mcp) {
        (Ok(added), _) => added,
        (Err(e), McpConfig::ClaudeUser(_)) => {
            tracing::warn!("attach: could not add the MCP server: {e}");
            return Ok(false);
        }
        (Err(e), McpConfig::File(_)) => return Err(format!("could not add the MCP server: {e}")),
    };
    let (verb, already) = match added {
        true => ("Installed", ""),
        false => ("Skipped", ", already installed"),
    };
    status(
        verb,
        format_args!(
            "{} MCP server {name:?} in {}{already}",
            files.harness,
            path.display()
        ),
    );
    if files.harness == Harness::Codex {
        note("Codex reads a project's `.codex/config.toml` only when it trusts the project");
    }
    if let Some(copies) = native_copies_note(files.harness, cfg) {
        note(copies);
    }
    Ok(true)
}

/// Remove the `stash mcp` server with [`harness::remove_mcp`]. Returns whether
/// it removed it.
fn remove_mcp(files: &HarnessFiles, stash: &str) -> Result<bool, String> {
    harness::remove_mcp(files, stash).map_err(|e| format!("could not remove the MCP server: {e}"))
}

/// Write or refresh the steering block in `path`, and create the file if it
/// is missing. The block is generated from the configuration, so a refresh
/// needs no opt-in; each byte outside the block stays.
fn add_steering(
    path: &Path,
    name: &str,
    cfg: &MountConfig,
    tools: &[ToolInfo],
    mcp: bool,
) -> std::io::Result<()> {
    let block = steering_block(name, cfg, tools, mcp).map_err(std::io::Error::other)?;
    let current = match std::fs::read_to_string(path) {
        Ok(current) => current,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let new_contents = with_block(&current, &block).map_err(std::io::Error::other)?;
    harness::write(path, new_contents.as_bytes()).map_err(std::io::Error::other)?;
    status(
        "Wrote",
        format_args!("steering block to {}", path.display()),
    );
    Ok(())
}

/// Remove the steering block from `path`, and the file when nothing else is
/// left in it. Returns whether it removed a block.
fn remove_steering(path: &Path) -> std::io::Result<bool> {
    let current = match std::fs::read_to_string(path) {
        Ok(current) => current,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let Some(remaining) = without_block(&current).map_err(std::io::Error::other)? else {
        return Ok(false);
    };
    if remaining.is_empty() {
        std::fs::remove_file(path)?;
    } else {
        stash_persistence::write_atomic(path, remaining.as_bytes())?;
    }
    Ok(true)
}

/// `text` with `block` in place of its steering block, or with `block` on a
/// line of its own after `text`.
fn with_block(text: &str, block: &str) -> Result<String, String> {
    Ok(match split_block(text)? {
        Some((before, after)) => format!("{before}{block}{after}"),
        None if text.is_empty() => format!("{block}\n"),
        None => format!("{text}\n{block}\n"),
    })
}

/// `text` without its steering block, or `None` when it has none. It also
/// removes the line ends that [`with_block`] added, so a detach after an
/// attach gives back each byte.
fn without_block(text: &str) -> Result<Option<String>, String> {
    let Some((before, after)) = split_block(text)? else {
        return Ok(None);
    };
    let after = after.strip_prefix('\n').unwrap_or(after);
    // With text after the block, one line end must stay before it, or two
    // lines of the user become one.
    let before = match after.is_empty() || before.ends_with("\n\n") {
        true => before.strip_suffix('\n').unwrap_or(before),
        false => before,
    };
    Ok(Some(format!("{before}{after}")))
}

/// The text before and after the steering block of `text`, or `None` when
/// `text` holds no marker. Each other mix of markers is an error: attach and
/// detach do not guess which bytes are the block.
fn split_block(text: &str) -> Result<Option<(&str, &str)>, String> {
    let begins = text.matches(STEERING_BEGIN).count();
    let ends = text.matches(STEERING_END).count();
    if (begins, ends) == (0, 0) {
        return Ok(None);
    }
    if (begins, ends) == (1, 1)
        && let Some((before, rest)) = text.split_once(STEERING_BEGIN)
        && let Some((_, after)) = rest.split_once(STEERING_END)
    {
        return Ok(Some((before, after)));
    }
    Err(format!(
        "the file holds {begins} {STEERING_BEGIN} and {ends} {STEERING_END} markers, \
         which are not one steering block; fix the markers by hand"
    ))
}

/// The marked steering block that teaches the agent about the mount. With
/// `mcp`, it tells the agent to call the tools through the `stash mcp`
/// server, in place of `stash tool call`.
///
/// The markers stay here and not in the template: `detach` and the workspace
/// reader find the block by them, so a template edit must not be able to move
/// them.
pub(crate) fn steering_block(
    name: &str,
    cfg: &MountConfig,
    tools: &[ToolInfo],
    mcp: bool,
) -> Result<String, minijinja::Error> {
    steering_block_via(name, cfg, tools, if mcp { "mcp" } else { "cli" })
}

pub(crate) fn langgraph_steering_block(
    name: &str,
    cfg: &MountConfig,
    tools: &[ToolInfo],
) -> Result<String, minijinja::Error> {
    steering_block_via(name, cfg, tools, "langgraph")
}

fn steering_block_via(
    name: &str,
    cfg: &MountConfig,
    tools: &[ToolInfo],
    via: &str,
) -> Result<String, minijinja::Error> {
    let mcp = via == "mcp";
    let mount = cfg.mount_point.to_string_lossy();
    let mount = mount.trim_end_matches('/');
    // The block names the mount point once and writes `{{ mount }}` for it after,
    // also in the notes blocks. Only the leading mount point is replaced, so a
    // source named like the mount, or a mount at `/`, keeps its paths.
    let shown = |path: &str| match path.strip_prefix(mount) {
        Some(rest) => format!("{MOUNT_ALIAS}{rest}"),
        None => path.to_string(),
    };
    let notes = shown(&format!("{mount}/{LOCAL}/{MEMORIES}"));
    let scratchpad = shown(&format!("{mount}/{LOCAL}/{SCRATCHPAD}"));
    let writes = cfg
        .writers(stash_backend::WriteBack::Trajectory)
        .next()
        .is_some();
    let extraction = cfg.extracts();
    let copies = note_copies(cfg);
    let notes_remote = copies.is_some();
    let (notes_source, notes_search_path) = copies.unwrap_or_default();
    // The sources that the agent reads and searches come first, and the MCP
    // servers, which it calls, after them.
    let mut ordered: Vec<_> = cfg.sources.iter().collect();
    ordered.sort_by_key(|source| source.config.kind() == "mcp");
    // The schema file of the first tool that the block names: only an MCP
    // server has tools in the block (see `own` below). It is a full path,
    // because an agent without one guesses a schema folder that does not exist.
    let schema_example = ordered
        .iter()
        .filter(|source| source.config.kind() == "mcp")
        .find_map(|source| {
            tools
                .iter()
                .find(|tool| tool.source == source.name.as_str())
        })
        .map(|tool| shown(&tool.schema_file));
    let sources: Vec<minijinja::Value> = ordered
        .into_iter()
        .map(|source| {
            let description = source.config.description().lines().next().unwrap_or("");
            let name = source.name.to_string();
            // Only an MCP server's tools are for the agent to call: a Gateway
            // source is read with `stash search`, and naming its tools steers
            // the agent to call them with an input it must guess.
            let own: Vec<String> = tools
                .iter()
                .filter(|tool| source.config.kind() == "mcp" && tool.source == name)
                .map(|tool| tool.tool.clone())
                .collect();
            let cap = if mcp {
                TOOLS_NAMED
            } else {
                TOOLS_NAMED_FOR_CALLS
            };
            minijinja::context! {
                kind => source.config.kind(),
                path => stash_daemon::sources::root(source.config.kind(), &source.name).to_string(),
                description => description.chars().take(MAX_SOURCE_LINE).collect::<String>(),
                more_tools => own.len().saturating_sub(cap),
                tools => own.into_iter().take(cap).collect::<Vec<_>>(),
                name,
            }
        })
        .collect();
    let body = stash_prompts::steering(minijinja::context! {
        mount, name, notes, scratchpad, extraction, writes, sources, via, schema_example,
        notes_remote, notes_source, notes_search_path,
        mount_alias => MOUNT_ALIAS,
        note_body => stash_prompts::NOTE_BODY,
    })?;
    if body.contains(STEERING_BEGIN) || body.contains(STEERING_END) {
        return Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            "the steering text holds a steering marker, from the config or a tool name",
        ));
    }
    Ok(format!("{STEERING_BEGIN}\n{body}\n{STEERING_END}"))
}

/// The source where the agent searches the copies of the notes, and the
/// `--path` of those copies: the folder of the source in the mount, then its
/// notes namespace. Each source with `write.notes` gets every note, so the
/// first one is enough.
pub(crate) fn note_copies(cfg: &MountConfig) -> Option<(String, String)> {
    cfg.writers(stash_backend::WriteBack::Notes)
        .find_map(|source| {
            let AnySourceConfig::AgentCoreMemory(memory) = &source.config else {
                return None;
            };
            let namespace = memory.write.notes.as_ref()?.namespace.as_str();
            let root = stash_daemon::sources::root(source.config.kind(), &source.name);
            Some((source.name.to_string(), format!("/{root}{namespace}")))
        })
}

/// The short name of the mount point in the steering block: the block names the
/// whole path once, says that this text stands for it, and uses this text after.
const MOUNT_ALIAS: &str = "{{ mount }}";

/// The most characters of a source's description in the steering block; its
/// `_sources` page has the rest.
const MAX_SOURCE_LINE: usize = 120;

/// The most tool names of one source in the steering block. The block is in
/// each session's context, and `stash tool list` prints the rest.
const TOOLS_NAMED: usize = 10;

/// The most tool names of one source in the steering block for `stash tool
/// call`. There the block is the only list of the tools that the agent has
/// before it runs a command, so it names each tool: the cap is for a server
/// with hundreds of tools.
const TOOLS_NAMED_FOR_CALLS: usize = 100;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_config::{config, memory};
    use proptest::prelude::*;
    use stash_sync::notes::SAVE_NOTE_TOOL;
    use std::path::PathBuf;

    /// A new workspace below a scratch folder of one test, and a data root
    /// beside it.
    fn workspace_for(test: &str) -> (PathBuf, PathBuf, StashHome) {
        let root = std::env::temp_dir().join(format!("stash-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let workspace = std::fs::canonicalize(root.join("workspace")).unwrap();
        let home = StashHome::new(root.join("home/.stash")).unwrap();
        (root, workspace, home)
    }

    #[test]
    fn the_user_home_is_refused_as_a_workspace_also_through_a_symlink() {
        let (root, workspace, home) = workspace_for("home-as-workspace");
        let user_home = root.join("home");
        std::fs::create_dir_all(&user_home).unwrap();
        std::os::unix::fs::symlink(&user_home, root.join("link")).unwrap();

        let refused = std::fs::canonicalize(&user_home).ok();
        assert_eq!(home_as_workspace(&user_home, &home), refused);
        assert_eq!(home_as_workspace(&root.join("link"), &home), refused);
        assert_eq!(home_as_workspace(&workspace, &home), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_steering_rewrite_keeps_the_mcp_choice_of_each_harness_and_installs_no_hook() {
        let (root, workspace, home) = workspace_for("rewrite-steering");
        let cfg = config("version = 1\nmount_point = \"/tmp/stash\"\n");
        let claude = files(Harness::Claude, Place::Workspace(&workspace)).unwrap();
        let kiro = files(Harness::Kiro, Place::Workspace(&workspace)).unwrap();
        harness::add_mcp(&claude, "/usr/bin/true", "team").unwrap();
        let attached = AttachedWorkspace {
            scope: Scope::Workspace(workspace.clone()),
            harnesses: vec![Harness::Claude, Harness::Kiro],
        };

        let failures = rewrite_steering(&attached, &home, "team", &cfg, &[], "/usr/bin/true");

        let claude_steering = std::fs::read_to_string(&claude.steering).unwrap();
        let kiro_steering = std::fs::read_to_string(&kiro.steering).unwrap();
        let hooks = [&claude.hooks, &kiro.hooks]
            .map(|path| std::fs::read_to_string(path).is_ok_and(|text| text.contains("\"hooks\"")));
        std::fs::remove_dir_all(root).unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        assert!(
            claude_steering.contains("mcp__stash__search"),
            "{claude_steering}"
        );
        assert!(
            kiro_steering.contains("### stash tool call"),
            "Kiro has no server, so its steering names no tool of it: {kiro_steering}"
        );
        assert_eq!(hooks, [false, false], "the rewrite installs no hook");
    }

    #[test]
    fn attach_then_detach_leaves_an_empty_workspace_empty_and_a_second_detach_changes_nothing() {
        let (root, workspace, _) = workspace_for("attach-detach-empty");
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n{}",
            memory("notes", "")
        ));
        for harness in Harness::ALL {
            let target = files(harness, Place::Workspace(&workspace)).unwrap();
            install_one(&target, "/usr/bin/true", "team", &cfg, &[], true).unwrap();
        }
        assert!(std::fs::read_dir(&workspace).unwrap().count() > 0);

        let place = Place::Workspace(&workspace);
        let (changed, failures) = uninstall(&Harness::ALL, place, "/usr/bin/true");
        assert!(changed && failures.is_empty(), "{failures:?}");
        let left: Vec<_> = walk(&workspace);
        assert!(left.is_empty(), "attach left {left:?}");

        let (changed, failures) = uninstall(&Harness::ALL, place, "/usr/bin/true");
        assert!(!changed && failures.is_empty(), "{failures:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn detach_keeps_a_settings_file_and_a_folder_that_hold_a_key_of_the_user() {
        let (root, workspace, _) = workspace_for("detach-keeps-user");
        let cfg = config("version = 1\nmount_point = \"/tmp/stash\"\n");
        let target = files(Harness::Claude, Place::Workspace(&workspace)).unwrap();
        std::fs::create_dir_all(target.hooks.parent().unwrap()).unwrap();
        std::fs::write(&target.hooks, "{\"model\": \"opus\"}\n").unwrap();
        install_one(&target, "/usr/bin/true", "team", &cfg, &[], false).unwrap();

        uninstall(
            &[Harness::Claude],
            Place::Workspace(&workspace),
            "/usr/bin/true",
        );

        let kept: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&target.hooks).unwrap()).unwrap();
        assert_eq!(kept["model"], "opus", "{kept}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Each file and folder below `dir`.
    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(walk(&path));
            }
            found.push(path);
        }
        found
    }

    #[test]
    fn detach_sweeps_every_harness_when_nothing_is_configured() {
        // A workspace can outlive the mount that attached it, and uninstalling
        // touches only our own entries — so the sweep is by convention, not by
        // config, or a hook would be left with nothing left to remove it.
        assert_eq!(configured_types(&[]), Harness::ALL);
    }

    #[test]
    fn steering_says_to_look_before_reading_and_never_to_read_results_whole() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash/\"\n{}",
            memory("team", "")
        ));

        let rendered = steering_block("team-memory", &cfg, &[], false).unwrap();
        assert!(
            rendered.contains("`grep -ril '<term>' <folder>`"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Read only the files and parts you need"),
            "{rendered}"
        );
        assert!(!rendered.contains("with `cat` or `grep`"), "{rendered}");
    }

    #[test]
    fn the_steering_says_to_explore_the_tree_first_and_to_search_for_what_it_does_not_hold() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash/\"\n{}",
            memory("team", "")
        ));
        for mcp in [false, true] {
            let rendered = steering_block("demo", &cfg, &[], mcp).unwrap();
            let explore = rendered
                .find("explore the tree first")
                .expect("explore first");
            let search = rendered
                .find("Search when a task starts and the mount does not hold what you need,")
                .expect("search for the rest");
            let section = rendered.find("### When to search").expect("the section");
            assert!(explore < section && section < search, "{rendered}");
            assert!(!rendered.contains("no file read"), "{rendered}");
        }
    }

    #[test]
    fn steering_says_that_search_fetches_into_the_mount_and_that_a_preview_is_enough() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash/\"\n{}",
            memory("team", "")
        ));

        for mcp in [false, true] {
            let rendered = steering_block("demo", &cfg, &[], mcp).unwrap();
            for text in [
                "It saves the matches as files in the mount, so you can reuse them later",
                "Search does not look at the files on the mount.",
                "prefer it to a tool call of that source for the same job",
                "A preview is usually enough.",
                "only if the preview lacks something you need",
                "Prefer that file to calling the tool again.",
            ] {
                assert!(
                    rendered.contains(text),
                    "{text:?} (mcp {mcp}) in:\n{rendered}"
                );
            }
        }
    }

    #[test]
    fn steering_names_the_sources_directory_and_the_search_command() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash/\"\n{}",
            memory("team", "")
        ));

        let rendered = steering_block("team-memory", &cfg, &[], false).unwrap();
        assert!(
            rendered.contains("read-only files at `/tmp/stash` (short as `{{ mount }}` below)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("cat {{ mount }}/_sources/<source>.md")
                && rendered
                    .contains("- In your commands, use `/tmp/stash` in place of `{{ mount }}`.")
                && rendered.matches("/tmp/stash").count() == 2,
            "the block names the mount point first and in the rule for commands, and the short \
             name everywhere else: {rendered}"
        );
        // zsh, the macOS default shell, stops a command whose glob matches no
        // file, so the agent must get the path quoted.
        assert!(
            rendered.contains("stash search team-memory \"your query\" --path '/<source-path>/*'"),
            "{rendered}"
        );
        assert!(!rendered.contains("--mount-point"), "{rendered}");
        assert!(rendered.contains("### When to search"), "{rendered}");
    }

    #[test]
    fn a_gateway_only_mount_reaches_its_sources_through_the_sources_directory() {
        // Every source, memory or gateway, is described by its `_sources/`
        // file. So a mount with only a gateway source still gets the pointer and
        // the search command.
        let cfg = config(
            "version = 1\nmount_point = \"/tmp/stash\"\nharnesses = [\"claude\"]\n\
             [sources.kb]\nkind = \"gateway.bedrock-knowledge-bases\"\n\
             gateway_url = \"https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp\"\n\
             target = \"t\"\n",
        );

        let rendered = steering_block("demo", &cfg, &[], false).unwrap();
        assert!(
            rendered.contains("Sources of this mount:\n- `kb` (")
                && rendered.contains("cat {{ mount }}/_sources/<source>.md"),
            "the block lists each source, so the agent reads only the page it needs: {rendered}"
        );
        assert!(
            rendered.contains("stash search demo \"your query\""),
            "{rendered}"
        );
        assert!(rendered.contains("stash tool list demo\n"), "{rendered}");
        assert!(
            rendered
                .contains("stash tool call demo <source>/<tool> --input '{\"key\": \"value\"}'"),
            "a source with tools is called, not searched: {rendered}"
        );
        assert!(
            rendered.contains("**Prefer it to calling the same MCP server directly.**"),
            "the agent calls an MCP server through the mount: {rendered}"
        );
        assert!(
            rendered.contains("read its schema, `_tools/<tool>.json`, before its first call"),
            "a tool with optional arguments gets its schema read first: {rendered}"
        );
        assert!(
            rendered.contains("Get more with `stash search` and `stash tool call`."),
            "{rendered}"
        );
    }

    #[test]
    fn the_steering_names_the_path_of_each_source_after_its_name() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n{}\
             [sources.kb]\nkind = \"gateway.bedrock-knowledge-bases\"\n\
             gateway_url = \"https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp\"\n\
             target = \"t\"\n",
            memory("team", "")
        ));

        for (mcp, search) in [
            (false, "by its path in the list above followed by *."),
            (
                true,
                "its path in the list of sources above, followed by `*`.",
            ),
        ] {
            let rendered = steering_block("demo", &cfg, &[], mcp).unwrap();
            for line in [
                "- `team` (`/agentcore-memory/team/`, agentcore-memory):",
                "- `kb` (`/gateway/bedrock-knowledge-bases/kb/`, gateway.bedrock-knowledge-bases):",
                search,
            ] {
                assert!(
                    rendered.contains(line),
                    "the agent gets the search path without reading `_sources/`, and adds `*` \
                     to it (mcp {mcp}): {line:?} in:\n{rendered}"
                );
            }
        }
    }

    #[test]
    fn the_steering_says_to_read_the_page_in_its_own_command_before_the_first_search() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n{}",
            memory("team", "")
        ));
        let rule = "Read the page before your first search, in its own command: do not chain it \
                    with a search, because the page says how to write the search.";

        for mcp in [false, true] {
            let rendered = steering_block("demo", &cfg, &[], mcp).unwrap();
            let find = |text: &str| {
                rendered
                    .find(text)
                    .unwrap_or_else(|| panic!("{text:?} (mcp {mcp}) in:\n{rendered}"))
            };
            let (pages, at, search) = (
                find("Each page tells what the source holds"),
                find(rule),
                find("### When to search"),
            );
            assert!(
                pages < at && at < search,
                "the rule follows the page commands and comes before the search section \
                 (mcp {mcp}):\n{rendered}"
            );
        }
    }

    #[test]
    fn an_mcp_attach_names_the_mcp_sources_and_how_each_harness_turns_off_its_own_copy() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n[sources.git]\nkind = \"mcp\"\ncommand = \"true\"\n\
             [sources.github]\nkind = \"mcp\"\ncommand = \"true\"\n{}",
            memory("notes", "")
        ));
        for (harness, how) in [
            (Harness::Claude, "`disabledMcpjsonServers`"),
            (Harness::Codex, "`enabled = false`"),
            (Harness::Kiro, "`\"disabled\": true`"),
        ] {
            let text = native_copies_note(harness, &cfg).unwrap();
            assert!(
                text.contains("serves the MCP sources `git`, `github`."),
                "only the mcp sources, by name: {text}"
            );
            assert!(text.contains(how), "{harness}: {text}");
        }

        let no_mcp = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n{}",
            memory("notes", "")
        ));
        assert_eq!(native_copies_note(Harness::Claude, &no_mcp), None);
    }

    #[test]
    fn for_stash_tool_call_the_block_gives_the_path_of_each_schema_and_one_real_example() {
        // `zeta` is first in the block, and `alpha` is first in the tool list of the daemon.
        let cfg = config(
            "version = 1\nmount_point = \"/tmp/stash\"\n\
             [sources.zeta]\nkind = \"mcp\"\ncommand = \"true\"\n\
             [sources.alpha]\nkind = \"mcp\"\ncommand = \"true\"\n",
        );
        let tool = |source: &str, name: &str| ToolInfo {
            source: source.into(),
            tool: name.into(),
            description: None,
            schema_file: format!("/tmp/stash/mcp/{source}/_tools/{name}.json"),
        };
        let tools = [
            tool("alpha", "add"),
            tool("zeta", "get"),
            tool("zeta", "put"),
        ];

        let rendered = steering_block("demo", &cfg, &tools, false).unwrap();

        assert!(
            rendered.contains(
                "  Its tools: `get`, `put`.\n- `alpha` (`/mcp/alpha/`, mcp): \n  Its tools: `add`.\n\n\
                 Call a tool with `stash tool call demo <source>/<tool>`.\n\
                 Each tool's arguments are in its schema, `{{ mount }}/mcp/<source>/_tools/<tool>.json`. \
                 For example:\n\n\
                 ```bash\ncat {{ mount }}/mcp/zeta/_tools/get.json\n```\n\n\
                 For more about a source, read its page:\n\n```bash\ncat {{ mount }}/_sources/<source>.md\n"
            ),
            "one sentence on the call, the path of each schema, and the file of the first tool \
             that the block names: {rendered}"
        );

        let mcp = steering_block("demo", &cfg, &tools, true).unwrap();
        assert!(
            mcp.contains("  `add`.\n\n```bash\ncat {{ mount }}/_sources/<source>.md\n"),
            "with the server, nothing is between the list and the page: {mcp}"
        );
    }

    #[test]
    fn the_steering_lists_mcp_servers_last_and_names_their_tools_up_to_a_cap_and_how_to_list_the_rest()
     {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n[sources.team]\nkind = \"mcp\"\ncommand = \"true\"\n\
             [sources.web]\nkind = \"gateway.web-search\"\ngateway_url = \"https://gw.example/mcp\"\nregion = \"us-east-1\"\ntarget = \"t\"\n{}",
            memory("notes", "")
        ));
        let tool = |source: &str, n: usize| ToolInfo {
            source: source.into(),
            tool: format!("tool_{n}"),
            description: None,
            schema_file: format!("/tmp/stash/mcp/{source}/_tools/tool_{n}.json"),
        };
        let mut tools: Vec<ToolInfo> = (0..TOOLS_NAMED_FOR_CALLS + 5)
            .map(|n| tool("team", n))
            .collect();
        tools.push(tool("elsewhere", 999));
        tools.push(tool("notes", 998));

        let rendered = steering_block("demo", &cfg, &tools, false).unwrap();

        assert!(
            rendered.contains("### The sources and their tools\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  Its tools: `tool_0`, `tool_1`"),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("`tool_{TOOLS_NAMED}`"))
                && !rendered.contains(&format!("`tool_{TOOLS_NAMED_FOR_CALLS}`")),
            "for `stash tool call` the block names each tool, up to its own cap: {rendered}"
        );
        assert!(
            rendered.contains("and 5 more (`stash tool list demo --source team`).\n\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "\n\nCall a tool with `stash tool call demo <source>/<tool>`.\n\
                 Each tool's arguments are in its schema, `{{ mount }}/mcp/<source>/_tools/<tool>.json`."
            ),
            "the block says once how to call a tool and where each schema is: {rendered}"
        );
        assert!(
            rendered.contains(
                "For example:\n\n\
                 ```bash\ncat {{ mount }}/mcp/team/_tools/tool_0.json\n```\n\n\
                 For more about a source, read its page:\n\n```bash\ncat {{ mount }}/_sources/<source>.md\n"
            ),
            "one command reads a schema, and the example is a real file: {rendered}"
        );
        assert!(
            !rendered.contains("When a tool also takes optional arguments"),
            "the block says once when to read a schema: {rendered}"
        );
        assert!(
            !rendered.contains("tool_999"),
            "a tool of another source: {rendered}"
        );
        assert!(
            !rendered.contains("tool_998"),
            "a source that is not an MCP server: {rendered}"
        );
        let web = rendered.find("- `web`").unwrap();
        let team = rendered.find("- `team`").unwrap();
        assert!(
            web < team,
            "a source to read comes before an MCP server, whatever the config's order: {rendered}"
        );
        let no_tools = steering_block("demo", &cfg, &[], false).unwrap();
        assert!(!no_tools.contains("Its tools"), "{no_tools}");
        assert!(
            no_tools.contains("### First step: read the page of the source you need\n")
                && no_tools
                    .contains("read its schema, `_tools/<tool>.json`, before its first call")
                && !no_tools.contains("Each tool's arguments are in its schema"),
            "a block that names no tool keeps its words: {no_tools}"
        );

        let mcp = steering_block("demo", &cfg, &tools, true).unwrap();
        assert!(
            mcp.contains(
                "### First step: read the page of the source you need\n\nSources of this mount:\n"
            ) && mcp.contains(
                "  Its tools, to call through the `stash` MCP server as `team__<tool>`:\n  `tool_0`, `tool_1`"
            ),
            "{mcp}"
        );
        assert!(
            !mcp.contains("Each tool's arguments are in its schema")
                && !mcp.contains("The sources and their tools"),
            "with the server, the harness holds each schema: {mcp}"
        );
        assert!(
            !mcp.contains(&format!("`tool_{TOOLS_NAMED}`"))
                && mcp.contains(&format!(
                    "and {} more.",
                    TOOLS_NAMED_FOR_CALLS + 5 - TOOLS_NAMED
                ))
                && !mcp.contains("stash tool list"),
            "with the server, the steering names up to its cap and no CLI command: {mcp}"
        );
    }

    #[test]
    fn steering_asks_a_tool_for_only_what_the_task_needs() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash/\"\n{}",
            memory("team", "")
        ));
        for mcp in [false, true] {
            let rendered = steering_block("demo", &cfg, &[], mcp).unwrap();
            let ask =
                "Ask a tool for only what the task needs: use its filters, limits, and queries";
            let preview = rendered
                .find("A long result shows as a preview")
                .expect("the preview line");
            let at = rendered
                .find(ask)
                .unwrap_or_else(|| panic!("{ask:?} (mcp {mcp}) in:\n{rendered}"));
            assert!(
                at < preview,
                "the narrow call comes before the saved result:\n{rendered}"
            );
        }
    }

    /// The steering of a mount at `/tmp/stash`, whose hooks ask for notes
    /// when `extraction`.
    fn steering(extraction: bool) -> String {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash/\"\nextraction = {{ enabled = {extraction} }}\n{}",
            memory("team", "")
        ));
        steering_block("demo", &cfg, &[], false).unwrap()
    }

    #[test]
    fn the_steering_tells_where_the_notes_are_and_where_the_agent_writes_and_how_to_save_one_only_with_extraction()
     {
        let always = [
            "- Do not write to the mount, except in `{{ mount }}/local/scratchpad/`: write a \
             draft, or any other file that you keep, there.",
        ];
        let only_with_extraction = [
            "The notes of earlier sessions are read-only Markdown files in `{{ mount }}/local/memories/`. At\n\
             the start of each session you get a list of them, with the topic and first line of\neach.",
            "`cat {{ mount }}/local/memories/*/<topic>.md` opens the note",
            "### Note-taking",
            "  each answer while the work goes on. Save the topic again only when later work\n  \
             changes what its note says.",
            "Save it before your final\n  answer, or before the tool call that submits your result.",
            "  source or a note already holds needs no note.",
            "Save a note with this command, the whole note on standard input:\n\n      \
             stash note save demo --topic <topic> <<'EOF'",
            "- Never write a secret, a token, or a password in a note.",
        ];
        let structure: Vec<String> = stash_prompts::NOTE_BODY
            .lines()
            .map(|line| {
                if line.is_empty() {
                    String::new()
                } else {
                    format!("    {line}")
                }
            })
            .collect();
        for extraction in [false, true] {
            let rendered = steering(extraction);
            assert_eq!(
                rendered.contains(&structure.join("\n")),
                extraction,
                "the note structure, indented, with extraction {extraction}:\n{rendered}"
            );
            for text in always {
                assert!(rendered.contains(text), "{text:?} in:\n{rendered}");
            }
            for text in only_with_extraction {
                assert_eq!(
                    rendered.contains(text),
                    extraction,
                    "{text:?} with extraction {extraction} in:\n{rendered}"
                );
            }
            assert!(!rendered.contains("Then stop."), "{rendered}");
        }
    }

    #[test]
    fn with_the_mcp_server_the_steering_saves_a_note_with_its_save_note_tool() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash/\"\nextraction = {{ enabled = true }}\n{}",
            memory("team", "")
        ));

        let mcp = steering_block("demo", &cfg, &[], true).unwrap();

        assert!(
            mcp.contains(&format!(
                "Save a note with the `{SAVE_NOTE_TOOL}` tool, its `topic` and the whole\n  note as `body` \
                 (if the tool is missing, run\n  `stash note save demo --topic <topic>`"
            )) && !mcp.contains("`session`"),
            "{mcp}"
        );
        assert!(
            !mcp.contains("<<'EOF'"),
            "with the server, the command is only the fallback: {mcp}"
        );
    }

    #[test]
    fn a_source_that_keeps_copies_of_the_notes_gives_their_search_in_place_of_the_local_folder() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n{}",
            memory("team", "write.notes.namespace = \"/notes/a/\"\n")
        ));

        let cli = steering_block("demo", &cfg, &[], false).unwrap();
        let mcp = steering_block("demo", &cfg, &[], true).unwrap();

        for rendered in [&cli, &mcp] {
            assert!(
                rendered.contains(
                    "Notes of this and other mounts are in the `team` source, under\n`/agentcore-memory/team/notes/a/`;"
                ),
                "{rendered}"
            );
            assert!(
                !rendered.contains("grep -ri '<term>' {{ mount }}/local/memories/"),
                "{rendered}"
            );
        }
        assert!(
            cli.contains(
                "stash search demo \"<your query>\" --path '/agentcore-memory/team/notes/a/*'"
            ),
            "{cli}"
        );
        assert!(
            mcp.contains("the `path`\n`/agentcore-memory/team/notes/a/*`."),
            "{mcp}"
        );
    }

    #[test]
    fn the_steering_says_the_session_is_written_back_only_when_a_source_writes() {
        let local_only = config("version = 1\nmount_point = \"/tmp/stash\"\n");
        let writer = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n{}",
            memory("team", "write.trajectory.actor = \"a\"\n")
        ));
        let reader = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n{}",
            memory("team", "")
        ));

        let written =
            "\n\nContext is written automatically from your session in the background.\n\n";
        let local_only = steering_block("demo", &local_only, &[], false).unwrap();
        let writer = steering_block("demo", &writer, &[], false).unwrap();
        let reader = steering_block("demo", &reader, &[], false).unwrap();
        assert!(!local_only.contains(written), "{local_only}");
        assert!(!reader.contains(written), "{reader}");
        assert!(writer.contains(written), "{writer}");
    }

    #[test]
    fn the_block_names_the_mount_point_twice_also_with_notes() {
        for extraction in [false, true] {
            let cfg = config(&format!(
                "version = 1\nmount_point = \"/tmp/stash/\"\nextraction = {{ enabled = {extraction} }}\n{}",
                memory("team", "")
            ));
            for mcp in [false, true] {
                let rendered = steering_block("demo", &cfg, &[], mcp).unwrap();
                assert_eq!(
                    rendered.matches("/tmp/stash").count(),
                    2,
                    "the mount point: in the first line and the rule for commands \
                     (extraction {extraction}, mcp {mcp}):\n{rendered}"
                );
                assert_eq!(
                    rendered.contains("`{{ mount }}/local/memories/`"),
                    extraction,
                    "the notes use the short name (extraction {extraction}, mcp {mcp}):\n{rendered}"
                );
            }
        }
    }

    #[test]
    fn the_short_name_replaces_only_the_leading_mount_point() {
        // A source named like the mount: only the leading `/stash` is the mount.
        let cfg = config(
            "version = 1\nmount_point = \"/stash\"\n[sources.stash]\nkind = \"mcp\"\ncommand = \"true\"\n",
        );
        let tools = [ToolInfo {
            source: "stash".into(),
            tool: "t".into(),
            description: None,
            schema_file: "/stash/mcp/stash/_tools/t.json".into(),
        }];
        let rendered = steering_block("demo", &cfg, &tools, false).unwrap();
        assert!(
            rendered.contains("cat {{ mount }}/mcp/stash/_tools/t.json"),
            "{rendered}"
        );
        assert!(
            rendered.contains("`{{ mount }}/local/scratchpad/`"),
            "{rendered}"
        );
    }

    #[test]
    fn the_steering_block_is_the_rendered_template_between_the_markers() {
        for extraction in [false, true] {
            let rendered = steering(extraction);
            let inner = rendered
                .strip_prefix(&format!("{STEERING_BEGIN}\n"))
                .and_then(|rest| rest.strip_suffix(&format!("\n{STEERING_END}")))
                .unwrap_or_else(|| panic!("the markers must wrap the block:\n{rendered}"));
            let tags = inner.replace(MOUNT_ALIAS, "");
            assert!(
                !tags.contains("{{") && !tags.contains("{%"),
                "a template tag was not rendered (the mount's short name is the only `{{{{`):\n{inner}"
            );
            assert!(
                !inner.contains("strands-stash"),
                "the template holds a marker:\n{inner}"
            );
            assert!(
                inner.starts_with("## Context is available as a mounted filesystem"),
                "{inner}"
            );
        }
    }

    #[test]
    fn with_the_mcp_server_the_steering_names_its_tools_in_place_of_stash_tool_call() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n{}",
            memory("team", "")
        ));

        let mcp = steering_block("demo", &cfg, &[], true).unwrap();
        let cli = steering_block("demo", &cfg, &[], false).unwrap();

        assert!(mcp.contains("### The tools of the sources"), "{mcp}");
        assert!(mcp.contains("`mcp__stash__<source>__<tool>`"), "{mcp}");
        assert!(mcp.contains("`mcp__stash__search`"), "{mcp}");
        assert!(
            !mcp.contains("stash tool call demo") && !mcp.contains("stash search demo"),
            "the agent sees one way to call and one way to search: {mcp}"
        );
        assert!(
            mcp.contains("Get more with the tools of the `stash` MCP server."),
            "{mcp}"
        );
        assert!(
            cli.contains("Get more with `stash search` and `stash tool call`.")
                && cli.contains("stash search demo \"your query\""),
            "{cli}"
        );
        assert!(cli.contains("### stash tool call"), "{cli}");
        assert!(!cli.contains("### The tools of the sources"), "{cli}");
        assert!(
            mcp.contains("call the `status` tool of the `stash` MCP server with the `name` `demo`")
                && !cli.contains("`status` tool"),
            "only the agent with the server is told to ask it for the sources: {mcp}"
        );
        assert!(
            !cli.contains("\n\n\n") && !mcp.contains("\n\n\n"),
            "the condition adds no blank lines:\n{cli}"
        );
    }

    #[test]
    fn detach_removes_the_mcp_server_and_its_approval_and_keeps_the_rest() {
        let (root, workspace, _) = workspace_for("detach-mcp");
        let target = files(Harness::Claude, Place::Workspace(&workspace)).unwrap();
        let mcp_file = &mcp_file(&target);
        let cfg = config("version = 1\nmount_point = \"/tmp/stash\"\n");
        add_mcp(&target, "/usr/bin/true", "team", &cfg).unwrap();
        let mcp = read_json(mcp_file);
        assert_eq!(
            mcp["mcpServers"]["stash"]["args"],
            serde_json::json!(["mcp", "team"])
        );
        assert!(
            std::fs::read_to_string(&target.hooks)
                .unwrap()
                .contains("\"stash\"")
        );

        uninstall_one(&target, "/usr/bin/true").unwrap();

        assert!(
            !mcp_file.exists(),
            "the .mcp.json that held only the server is removed"
        );
        assert!(
            !target.hooks.exists(),
            "the settings file that held only the hooks and the approval is removed"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_attach_without_the_flag_takes_out_the_server_of_an_earlier_attach() {
        let (root, workspace, _) = workspace_for("reattach-mcp");
        let cfg = config("version = 1\nmount_point = \"/tmp/stash\"\n");
        let target = files(Harness::Claude, Place::Workspace(&workspace)).unwrap();

        install_one(&target, "/usr/bin/true", "team", &cfg, &[], true).unwrap();
        assert!(mcp_file(&target).exists());
        install_one(&target, "/usr/bin/true", "other", &cfg, &[], false).unwrap();

        assert!(
            !mcp_file(&target).exists(),
            "no server runs for the mount that the workspace left"
        );
        let settings = std::fs::read_to_string(&target.hooks).unwrap();
        assert!(!settings.contains("enabledMcpjsonServers"), "{settings}");
        let steering = std::fs::read_to_string(&target.steering).unwrap();
        assert!(steering.contains("### stash tool call"), "{steering}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detach_removes_the_steering_also_when_the_mcp_file_is_not_json() {
        let (root, workspace, _) = workspace_for("broken-mcp");
        let target = files(Harness::Claude, Place::Workspace(&workspace)).unwrap();
        std::fs::write(mcp_file(&target), "{ not json").unwrap();
        std::fs::write(
            &target.steering,
            format!("{STEERING_BEGIN}\nowned\n{STEERING_END}\n"),
        )
        .unwrap();

        let result = uninstall_one(&target, "/usr/bin/true");

        assert!(result.is_err(), "the broken file is reported");
        assert!(!target.steering.exists(), "the steering is removed first");
        assert_eq!(
            std::fs::read_to_string(mcp_file(&target)).unwrap(),
            "{ not json"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detach_removes_only_the_owned_steering_block() {
        let (root, workspace, _) = workspace_for("detach-steering");
        let path = workspace.join("AGENTS.md");
        std::fs::write(
            &path,
            format!("before\n\n{STEERING_BEGIN}\nowned\n{STEERING_END}\n\nafter\n"),
        )
        .unwrap();
        remove_steering(&path).unwrap();
        let remaining = std::fs::read_to_string(&path).unwrap();
        assert!(remaining.contains("before"));
        assert!(remaining.contains("after"));
        assert!(!remaining.contains(STEERING_BEGIN));

        std::fs::write(&path, format!("{STEERING_BEGIN}\nowned\n{STEERING_END}\n")).unwrap();
        remove_steering(&path).unwrap();
        assert!(!path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detaching_a_workspace_keeps_the_customers_settings() {
        let (root, workspace, _) = workspace_for("rm-hooks");
        let target = files(Harness::Claude, Place::Workspace(&workspace)).unwrap();
        std::fs::create_dir_all(target.hooks.parent().unwrap()).unwrap();
        std::fs::write(&target.hooks, r#"{"theme": "dark"}"#).unwrap();
        harness::add_hooks(&target, "/usr/bin/true", "team").unwrap();
        assert!(
            std::fs::read_to_string(&target.hooks)
                .unwrap()
                .contains("true hook --name team --event")
        );

        uninstall_one(&target, "/usr/bin/true").unwrap();

        let settings = std::fs::read_to_string(&target.hooks).unwrap();
        assert!(!settings.contains("--event"), "{settings}");
        assert!(settings.contains("dark"), "{settings}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_codex_workspace_attach_writes_both_hooks_and_detach_keeps_each_other_entry() {
        let (root, workspace, _) = workspace_for("codex-hooks");
        let target = files(Harness::Codex, Place::Workspace(&workspace)).unwrap();
        std::fs::create_dir_all(target.hooks.parent().unwrap()).unwrap();
        let users_hook = serde_json::json!({ "type": "command", "command": "user-tool" });
        std::fs::write(
            &target.hooks,
            serde_json::json!({
                "hooks": { "SessionStart": [{ "hooks": [users_hook] }] }
            })
            .to_string(),
        )
        .unwrap();

        harness::add_hooks(&target, "/usr/bin/true", "team").unwrap();
        let hooks: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&target.hooks).unwrap()).unwrap();
        for (event, kind) in [
            ("Stop", crate::args::HookEvent::TurnEnd),
            ("SessionStart", crate::args::HookEvent::SessionStart),
        ] {
            let ours = harness::hook_entry("/usr/bin/true", Harness::Codex, kind, "team");
            let entries = hooks["hooks"][event].as_array().unwrap();
            assert!(
                entries.iter().any(|group| group["hooks"][0] == ours),
                "{event}: {hooks}"
            );
        }

        uninstall_one(&target, "/usr/bin/true").unwrap();

        let hooks: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&target.hooks).unwrap()).unwrap();
        assert!(hooks["hooks"].get("Stop").is_none(), "{hooks}");
        assert_eq!(
            hooks["hooks"]["SessionStart"],
            serde_json::json!([{ "hooks": [users_hook] }])
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_kiro_workspace_attach_writes_the_hook_file_and_detach_deletes_it() {
        let (root, workspace, _) = workspace_for("kiro-hooks");
        let target = files(Harness::Kiro, Place::Workspace(&workspace)).unwrap();
        harness::add_hooks(&target, "/usr/bin/true", "team").unwrap();
        let hook_file = workspace.join(".kiro/hooks/strands-stash.json");
        let hooks = std::fs::read_to_string(&hook_file).unwrap();
        assert!(
            hooks.contains("/usr/bin/true hook --name team --event turn-end --source kiro"),
            "{hooks}"
        );
        assert!(
            hooks.contains("/usr/bin/true hook --name team --event session-start --source kiro"),
            "{hooks}"
        );

        uninstall_one(&target, "/usr/bin/true").unwrap();

        assert!(!hook_file.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_kiro_hook_file_of_the_user_named_stash_survives_attach_and_detach() {
        let (root, workspace, _) = workspace_for("kiro-user-hook");
        std::fs::create_dir_all(workspace.join(".kiro/hooks")).unwrap();
        let users_hook = workspace.join(".kiro/hooks/stash.json");
        let mine = r#"{"version":"v1","hooks":[{"name":"stash","trigger":"Stop"}]}"#;
        std::fs::write(&users_hook, mine).unwrap();
        let target = files(Harness::Kiro, Place::Workspace(&workspace)).unwrap();

        harness::add_hooks(&target, "/usr/bin/true", "team").unwrap();
        assert_eq!(std::fs::read_to_string(&users_hook).unwrap(), mine);
        uninstall_one(&target, "/usr/bin/true").unwrap();

        assert_eq!(std::fs::read_to_string(&users_hook).unwrap(), mine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_steering_block_with_a_marker_in_its_text_is_refused() {
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n{}",
            memory("team", &format!("description = {STEERING_END:?}"))
        ));

        assert!(steering_block("demo", &cfg, &[], false).is_err());
    }

    #[test]
    fn a_detach_keeps_text_after_the_block_on_its_own_line() {
        let block = format!("{STEERING_BEGIN}\nowned\n{STEERING_END}");

        let remaining = without_block(&format!("mine\n{block}\nafter\n")).unwrap();

        assert_eq!(remaining.as_deref(), Some("mine\nafter\n"));
    }

    #[test]
    fn a_detach_leaves_a_file_with_a_stray_marker_as_it_was() {
        let (root, workspace, _) = workspace_for("stray-marker");
        let path = workspace.join("CLAUDE.md");
        let text = format!(
            "mine\n{STEERING_BEGIN}\nnotes of the user\n\n{STEERING_BEGIN}\nowned\n{STEERING_END}\n"
        );
        std::fs::write(&path, &text).unwrap();

        assert!(remove_steering(&path).is_err());

        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The text of a file of the user: words, each kind of line end, blank
    /// lines, code fences, and parts of a marker, but no whole marker.
    fn user_text() -> impl Strategy<Value = String> {
        let pieces = vec![
            "a",
            "word",
            "é",
            " ",
            "\n",
            "\n\n\n",
            "\r\n",
            "\r",
            "```\n",
            "<!-- BEGIN strands",
            "END strands-stash -->",
        ];
        proptest::collection::vec(proptest::sample::select(pieces), 0..24)
            .prop_map(|pieces| pieces.concat())
            .prop_filter("a whole marker", |text| {
                !text.contains(STEERING_BEGIN) && !text.contains(STEERING_END)
            })
    }

    /// A steering block as [`steering_block`] writes it.
    fn block() -> impl Strategy<Value = String> {
        user_text().prop_map(|body| format!("{STEERING_BEGIN}\n{body}\n{STEERING_END}"))
    }

    proptest! {
        #[test]
        fn detach_after_attach_gives_back_each_byte_of_the_file(
            text in user_text(),
            block in block(),
        ) {
            let attached = with_block(&text, &block).unwrap();

            prop_assert_eq!(without_block(&attached).unwrap(), Some(text));
        }

        #[test]
        fn an_attach_over_an_earlier_attach_writes_what_one_attach_writes(
            text in user_text(),
            first in block(),
            second in block(),
        ) {
            let twice = with_block(&with_block(&text, &first).unwrap(), &second).unwrap();

            prop_assert_eq!(twice, with_block(&text, &second).unwrap());
        }

        #[test]
        fn an_attach_keeps_each_byte_around_the_block(
            before in user_text(),
            after in user_text(),
            old in block(),
            new in block(),
        ) {
            let file = format!("{before}{old}{after}");

            prop_assert_eq!(with_block(&file, &new).unwrap(), format!("{before}{new}{after}"));
        }

        #[test]
        fn a_detach_removes_the_block_and_at_most_one_line_end_on_each_side(
            before in user_text(),
            after in user_text(),
            block in block(),
        ) {
            let remaining = without_block(&format!("{before}{block}{after}")).unwrap().unwrap();

            let befores = [before.as_str(), before.strip_suffix('\n').unwrap_or(&before)];
            let afters = [after.as_str(), after.strip_prefix('\n').unwrap_or(&after)];
            prop_assert!(
                befores.iter().any(|b| afters.iter().any(|a| remaining == format!("{b}{a}"))),
                "{remaining:?}"
            );
        }

        #[test]
        fn a_file_whose_markers_are_not_one_block_is_refused(
            parts in proptest::collection::vec(user_text(), 5),
            markers in proptest::sample::select(vec![
                vec![STEERING_BEGIN],
                vec![STEERING_END],
                vec![STEERING_END, STEERING_BEGIN],
                vec![STEERING_BEGIN, STEERING_BEGIN, STEERING_END],
                vec![STEERING_BEGIN, STEERING_END, STEERING_END],
                vec![STEERING_BEGIN, STEERING_END, STEERING_BEGIN, STEERING_END],
            ]),
            block in block(),
        ) {
            let file: String = parts
                .iter()
                .map(String::as_str)
                .zip(markers.into_iter().chain(std::iter::repeat("")))
                .flat_map(|(part, marker)| [part, marker])
                .collect();

            prop_assert!(with_block(&file, &block).is_err());
            prop_assert!(without_block(&file).is_err());
        }
    }

    /// Install the hooks and the steering of a `type` harness, and return the
    /// hook file.
    /// Install the hooks of one harness in `workspace`. `extracts` sets the
    /// `extraction` of the mount, which decides the allow rules of a note.
    fn attach_hooks(r#type: Harness, workspace: &Path, extracts: bool) -> PathBuf {
        let extraction = match extracts {
            true => "extraction = { enabled = true }\n",
            false => "",
        };
        let cfg = config(&format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n\
             harnesses = [\"{type}\"]\n{extraction}{}",
            memory("team", "")
        ));
        let target = files(cfg.harnesses[0], Place::Workspace(workspace)).unwrap();
        install_one(&target, "/usr/bin/true", "team", &cfg, &[], false).unwrap();
        target.hooks
    }

    /// Run the hook removal of a `delete` for `type`.
    fn remove_hooks_of(r#type: Harness, workspace: &Path, home: &StashHome) {
        let attached = AttachedWorkspace {
            scope: Scope::Workspace(workspace.to_path_buf()),
            harnesses: vec![r#type],
        };
        assert_eq!(
            uninstall_workspace(&attached, home, "/usr/bin/true"),
            Vec::<String>::new()
        );
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// The MCP config file that `attach` edits for `target`.
    fn mcp_file(target: &HarnessFiles) -> PathBuf {
        let McpConfig::File(path) = &target.mcp else {
            panic!("{:?} has no MCP config file", target.harness);
        };
        path.clone()
    }

    /// The command of each `Stop` hook in a Claude or Codex hook file.
    fn stop_commands(path: &Path) -> Vec<String> {
        read_json(path)["hooks"]["Stop"]
            .as_array()
            .map(|groups| {
                groups
                    .iter()
                    .flat_map(|group| group["hooks"].as_array().unwrap().clone())
                    .map(|hook| hook["command"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_claude_code_older_than_the_exec_form_gets_a_note() {
        let old = exec_form_note(Some("2.1.138 (Claude Code)")).unwrap();
        assert!(
            old.contains("Claude Code 2.1.138") && old.contains("2.1.139"),
            "{old}"
        );
        assert_eq!(exec_form_note(Some("2.1.139 (Claude Code)")), None);
        assert_eq!(exec_form_note(Some("3.0.0")), None);
        assert_eq!(exec_form_note(Some("not a version")), None);
        assert_eq!(exec_form_note(None), None);
    }

    #[test]
    fn attach_installs_the_post_tool_use_hook_and_detach_removes_it() {
        for (r#type, source) in [(Harness::Claude, "claude"), (Harness::Codex, "codex")] {
            let (root, workspace, home) = workspace_for(&format!("post-tool-use-{source}"));
            // `attach_hooks` attaches a mount with `[extraction]` off.
            let hooks = attach_hooks(r#type, &workspace, true);
            let commands = |hooks: &Path| -> Vec<serde_json::Value> {
                read_json(hooks)["hooks"]["PostToolUse"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|group| group["hooks"].as_array().unwrap().clone())
                    .collect()
            };
            let attached = commands(&hooks);

            remove_hooks_of(r#type, &workspace, &home);

            // A hook file that held only the hooks of Stash is removed.
            let detached = match hooks.exists() {
                true => commands(&hooks),
                false => Vec::new(),
            };
            std::fs::remove_dir_all(root).unwrap();
            assert_eq!(
                attached,
                [harness::hook_entry(
                    "/usr/bin/true",
                    r#type,
                    crate::args::HookEvent::ToolEnd,
                    "team"
                )],
                "{source}"
            );
            assert_eq!(detached, Vec::<serde_json::Value>::new(), "{source}");
        }
    }

    /// `attach` writes no rule of a note save for Claude, with or without the
    /// `extraction` of the mount, and keeps each rule of the user.
    #[test]
    fn attach_writes_no_note_save_rule_for_claude_and_keeps_the_rules_of_the_user() {
        for extracts in [true, false] {
            let (root, workspace, _) = workspace_for(&format!("claude-allow-{extracts}"));
            let settings = workspace.join(".claude/settings.local.json");
            std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
            std::fs::write(
                &settings,
                r#"{"permissions": {"allow": ["Bash(make lint)"]}}"#,
            )
            .unwrap();

            attach_hooks(Harness::Claude, &workspace, extracts);

            let allowed = read_json(&settings)["permissions"]["allow"].clone();
            std::fs::remove_dir_all(root).unwrap();
            assert_eq!(
                allowed,
                serde_json::json!(["Bash(make lint)"]),
                "extraction {extracts}: only the rule of the user"
            );
        }
    }

    #[test]
    fn detach_removes_the_claude_capture_hook_and_keeps_the_rules_of_the_user() {
        let (root, workspace, home) = workspace_for("claude-detach");
        let settings = workspace.join(".claude/settings.local.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(
            &settings,
            r#"{"permissions": {"allow": ["Bash(make lint)"]}}"#,
        )
        .unwrap();
        attach_hooks(Harness::Claude, &workspace, true);

        remove_hooks_of(Harness::Claude, &workspace, &home);

        assert_eq!(stop_commands(&settings), Vec::<String>::new());
        assert_eq!(
            read_json(&settings)["permissions"]["allow"],
            serde_json::json!(["Bash(make lint)"])
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn attach_prints_how_to_run_stash_note_save_with_no_prompt() {
        let claude = "Claude Code asks before each `stash note save`. To stop the prompt, add \
                      `Bash(stash note save:*)` and `mcp__stash__save_note` to `permissions.allow` \
                      in `.claude/settings.local.json`";
        let claude_global = "Claude Code asks before each `stash note save`. To stop the prompt, \
                             add `Bash(stash note save:*)` and `mcp__stash__save_note` to \
                             `permissions.allow` in `~/.claude/settings.json`";
        let codex = "Codex asks before each `stash note save` and `stash search`";
        let kiro = "Kiro asks before each `stash note save`. To stop the prompt, add this \
                    rule to `rules` in `~/.kiro/settings/permissions.yaml`: \
                    {capability: shell, match: [\"stash note save *\"], effect: allow}";

        // Codex and Kiro ask whatever the config says, so their step does not
        // follow the extraction of the mount.
        for global in [false, true] {
            assert_eq!(note_save_step(Harness::Codex, global, true), Some(codex));
            assert_eq!(note_save_step(Harness::Kiro, global, true), Some(kiro));
            // With no extraction nothing tells the agent to save a note, so no
            // step names it. Codex still asks before `stash search`.
            assert_eq!(
                note_save_step(Harness::Codex, global, false),
                Some("Codex asks before each `stash search`")
            );
            assert_eq!(note_save_step(Harness::Kiro, global, false), None);
        }
        assert_eq!(note_save_step(Harness::Claude, false, true), Some(claude));
        assert_eq!(
            note_save_step(Harness::Claude, true, true),
            Some(claude_global),
            "the user settings of a global attach need no trust"
        );
        for global in [false, true] {
            assert_eq!(
                note_save_step(Harness::Claude, global, false),
                None,
                "with no extraction nothing tells the agent to save a note"
            );
        }
    }
}
