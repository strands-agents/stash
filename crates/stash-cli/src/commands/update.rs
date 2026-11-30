//! Change the config of a mount. `update` prints the plan of the change,
//! starts the daemon when none runs, and sends the new config to it
//! (`ControlClient::update`). The daemon stops and starts only this mount.
//! Then `update` writes the steering of each workspace attached to the mount
//! again.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use stash_backend::WriteBack;
use stash_config::{CliOverrides, KindChange, UpdatePlan, WriterChange};
use stash_core::Counts;
use stash_daemon::configuration::{self, Bindings};
use stash_daemon::control::{
    ACTOR_GONE, AttachedWorkspace, ControlError, MountState, MountStatus, SourceState,
};
use stash_daemon::{ControlClient, home::StashHome, runtime, sources, state};
use stash_sync::{KindWrites, Queue};

use super::attach;
use super::delete::REPLY_WAIT;
use crate::UpdateArgs;
use crate::bootstrap;
use crate::output::{note, outln, status};

/// How long `update` waits for the mount to leave `starting`, before it
/// sends the update and after the daemon applied it. The start of a mount
/// includes its hydration.
const READY_WAIT: Duration = Duration::from_secs(120);

/// How long `update` waits for the daemon to end when the actor of the mount
/// that it started no longer exists ([`ACTOR_GONE`]), which a `daemon stop`
/// during the update causes.
const STOP_WAIT: Duration = Duration::from_secs(10);

pub fn run(args: UpdateArgs, home: &StashHome) -> i32 {
    super::exit_code("update: ", run_inner(args, home))
}

fn run_inner(args: UpdateArgs, home: &StashHome) -> Result<(), String> {
    let guard = home
        .take_command_lock()
        .map_err(|error| error.to_string())?;
    let name = args.name.as_str();
    let stored = recorded(home, name)?;
    let bindings = configuration::load_bindings(home, name).map_err(|error| error.to_string())?;
    let new = configuration::read_config(&args.config).map_err(|error| error.to_string())?;
    let plan = plan(home, name, &stored, &bindings, &new)?;
    if plan.is_empty() {
        outln!("no change");
        return Ok(());
    }
    let base = configuration::update_base(home, name, &stored, &bindings)
        .map_err(|error| error.to_string())?;
    let lines = plan_from_disk(home, name, &stored, &bindings, &plan)?;
    let client = ControlClient::new(home.control_socket());
    bootstrap::start_and_wait(&client, home)?;
    outln!("mount {name}:");
    for line in lines {
        outln!("{line}");
    }
    // The lock is for the whole data root, so while the daemon updates the
    // mount, it would block `attach`, `detach`, and `delete` of each other
    // mount.
    drop(guard);
    let client = client.with_request_timeout(REPLY_WAIT);
    // A daemon start starts each mount, and a mount that starts refuses an
    // update.
    started(&client, name)?;
    let lost = match client.update(name.to_string(), new.clone(), base) {
        Ok(()) => None,
        // A start that fails after the save answers its error.
        Err(ControlError::Daemon(refusal)) if !saved(home, name, &new)? => return Err(refusal),
        Err(ControlError::Daemon(_)) => None,
        // A reply that does not come can end before the save, and the mount
        // shows `starting` until the update ends.
        // shortcut: an update that waits in the inbox of the registry behind
        // a long request shows the old mount, so a reply that times out there
        // reads as an update that did not apply; mark the mount when the
        // registry takes the request, if updates queue in practice.
        Err(error) => Some(error.to_string()),
    };
    let started = match started(&client, name) {
        Ok(started) => started,
        Err(error) => return unanswered(home, name, &new, lost.as_deref().unwrap_or(&error)),
    };
    if let Some(error) = &lost {
        // After a lost reply, a mount that does not serve keeps the outcome
        // of `unanswered`.
        let serves = (started.mount.as_ref()).is_some_and(|mount| {
            matches!(
                mount.state,
                MountState::Ready | MountState::PendingConfigResolution
            )
        });
        if !serves || !saved(home, name, &new)? {
            return unanswered(home, name, &new, error);
        }
    }
    // A `daemon stop` during the update ends the actor of the mount that it
    // started.
    let gone = (started.mount.as_ref()).is_some_and(|mount| {
        mount.state == MountState::Failed && mount.error.as_deref() == Some(ACTOR_GONE)
    });
    if gone && daemon_stops(&client) {
        return unanswered(home, name, &new, "the daemon stopped");
    }
    report_started(home, name, &started, plan.harnesses)
}

/// The stored config of mount `name`, when `daemon.state` records the mount
/// and its `config.toml` exists.
fn recorded(home: &StashHome, name: &str) -> Result<String, String> {
    configuration::validate_name(name).map_err(|error| error.to_string())?;
    state::recorded_mount(home, name)?.ok_or_else(|| format!("mount {name:?} does not exist"))?;
    configuration::read_named(home, name)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "mount {name:?} has no config at {}",
                home.mount_config_file(name).display()
            )
        })
}

/// The plan of the update of mount `name` from its stored template `stored`
/// with `bindings` to the template `new`. Outside AgentCore Runtime, `new`
/// first passes the checks that `create` runs. The plan checks a config that
/// resolves whole, and a template only as TOML, as `create` does.
fn plan(
    home: &StashHome,
    name: &str,
    stored: &str,
    bindings: &Bindings,
    new: &str,
) -> Result<UpdatePlan, String> {
    let overrides = CliOverrides {
        mount_point: runtime::mount_point(home, name).map_err(|error| error.to_string())?,
    };
    if overrides.mount_point.is_none() {
        configuration::check_create(home, new).map_err(|error| error.to_string())?;
    }
    stash_config::update_plan(stored, new, bindings, &overrides)
        .map_err(|refusal| refusal.to_string())
}

/// The lines of `plan`, with the files that it takes away and the unsent
/// writes that it moves or sets aside, counted from disk. A count that fails
/// refuses the update, because the update asks nothing, and a plan that names
/// no loss would drop what nobody saw.
fn plan_from_disk(
    home: &StashHome,
    name: &str,
    stored: &str,
    bindings: &Bindings,
    plan: &UpdatePlan,
) -> Result<Vec<String>, String> {
    let changing = plan.removed.iter().chain(&plan.read_changed);
    let (names, roots): (Vec<&str>, Vec<_>) =
        sources::roots_of(home, name, stored, bindings, changing)
            .into_iter()
            .unzip();
    let counts = stash_core::files_under(&home.mount_projection_file(name), &roots)?;
    let counts: BTreeMap<&str, Counts> = names.into_iter().zip(counts).collect();
    let files = |source: &str| Ok(counts.get(source).copied().unwrap_or_default());
    let queue = Queue::new(home.mount_dir(name));
    let unsent = |writer: &str, kind| {
        stash_sync::kind_writes(&queue, writer, kind).map_err(|error| {
            format!(
                "could not count the unsent writes of {writer:?} in {}: {error}; nothing changed",
                queue.root().display()
            )
        })
    };
    plan_lines(plan, files, unsent)
}

/// One line for each change of `plan`: a sign, what changes, and what goes.
/// `files` gives the files of a source that goes or changes, and `unsent` the
/// unsent writes of a writer kind that stops, moves, or starts on a writer
/// that stays.
fn plan_lines(
    plan: &UpdatePlan,
    mut files: impl FnMut(&str) -> Result<Counts, String>,
    mut unsent: impl FnMut(&str, WriteBack) -> Result<KindWrites, String>,
) -> Result<Vec<String>, String> {
    let mut rows: Vec<(char, String, String)> = Vec::new();
    for source in &plan.added {
        rows.push(('+', source.clone(), "added".into()));
    }
    for source in &plan.removed {
        let gone = files_go(files(source)?);
        rows.push(('-', source.clone(), format!("removed: {gone}")));
    }
    for source in &plan.read_changed {
        let gone = files_go(files(source)?);
        rows.push(('~', source.clone(), format!("changed: {gone}")));
    }
    for source in &plan.common_only {
        rows.push(('~', source.clone(), "changed: its files stay".into()));
    }
    for WriterChange { writer, kinds } in &plan.writers {
        // An added writer starts at the end of each log. A writer that stays
        // keeps its cursor, so a kind that starts on it also sends its queued
        // writes.
        let added = kinds.iter().all(|(_, change)| *change == KindChange::Start);
        for (kind, change) in kinds {
            let (sign, text) = match change {
                KindChange::Same => continue,
                KindChange::Start if added => {
                    ('+', "starts with the writes after the update".into())
                }
                KindChange::Start => ('+', starts(unsent(writer, *kind)?)),
                KindChange::Stop => ('-', stops(unsent(writer, *kind)?)),
                KindChange::Move => ('~', moves(unsent(writer, *kind)?)),
            };
            rows.push((sign, format!("{writer} {}", kind_name(*kind)), text));
        }
    }
    if let Some(on) = plan.extraction {
        rows.push((
            '~',
            "extraction".into(),
            if on { "on" } else { "off" }.into(),
        ));
    }
    if plan.harnesses {
        let attach = "changed: run `stash attach` again in each workspace";
        rows.push(('~', "harnesses".into(), attach.into()));
    }
    if rows.is_empty() {
        let same = "a new text, with the same sources and writers";
        rows.push(('~', "config".into(), same.into()));
    }
    let width = rows
        .iter()
        .map(|(_, label, _)| label.len())
        .max()
        .unwrap_or(0);
    Ok(rows
        .into_iter()
        .map(|(sign, label, text)| format!("  {sign} {label:<width$}  {text}"))
        .collect())
}

fn kind_name(kind: WriteBack) -> &'static str {
    match kind {
        WriteBack::Trajectory => "turns",
        WriteBack::Notes => "notes",
    }
}

/// `3 records and 1 tool result go`.
fn files_go(counts: Counts) -> String {
    format!(
        "{} and {} go",
        count(counts.records, "record"),
        count(counts.snapshots, "tool result")
    )
}

/// `moves: 2 queued writes go to the new destination; 1 failed write goes to
/// dequeued/; a send in flight can go to both`. A send that the stop ends goes
/// again, to the new destination, also when the old one got it.
fn moves(writes: KindWrites) -> String {
    let queued = match writes.queued {
        0 => "no queued write".to_string(),
        1 => "1 queued write goes to the new destination".to_string(),
        n => format!("{n} queued writes go to the new destination"),
    };
    format!(
        "moves: {queued}; {}; a send in flight can go to both",
        set_aside(writes.failed)
    )
}

/// `starts: 2 queued writes from before the update also go`.
fn starts(writes: KindWrites) -> String {
    match writes.queued {
        0 => "starts: no queued write from before the update".to_string(),
        1 => "starts: 1 queued write from before the update also goes".to_string(),
        n => format!("starts: {n} queued writes from before the update also go"),
    }
}

/// `stops: 2 queued writes are not sent; 1 failed write goes to dequeued/`.
fn stops(writes: KindWrites) -> String {
    let queued = match writes.queued {
        0 => "no queued write".to_string(),
        1 => "1 queued write is not sent".to_string(),
        n => format!("{n} queued writes are not sent"),
    };
    format!("stops: {queued}; {}", set_aside(writes.failed))
}

fn set_aside(failed: usize) -> String {
    match failed {
        0 => "no failed write".to_string(),
        1 => "1 failed write goes to dequeued/".to_string(),
        n => format!("{n} failed writes go to dequeued/"),
    }
}

fn count(n: usize, noun: &str) -> String {
    match n {
        1 => format!("1 {noun}"),
        n => format!("{n} {noun}s"),
    }
}

/// The outcome of the update of mount `name` to `new` when the daemon did
/// not answer with `error`, as when it stops or dies during the update. The
/// stored config tells whether the update applied.
fn unanswered(home: &StashHome, name: &str, new: &str, error: &str) -> Result<(), String> {
    if saved(home, name, new)? {
        note(format_args!(
            "the update of {name:?} applied, but the daemon did not answer ({error}). Run \
             `stash status {name}`, then `stash attach {name}` again in each attached workspace"
        ));
        return Ok(());
    }
    Err(format!(
        "the daemon did not answer ({error}), and the update of mount {name:?} did not apply"
    ))
}

/// Whether the daemon of `client` ends within [`STOP_WAIT`].
fn daemon_stops(client: &ControlClient) -> bool {
    let deadline = Instant::now() + STOP_WAIT;
    while client.is_live() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    true
}

/// Whether the stored config of mount `name` is `new`.
fn saved(home: &StashHome, name: &str, new: &str) -> Result<bool, String> {
    let fingerprint = |text: &str| {
        stash_config::configuration_fingerprint(name, text).map_err(|error| error.to_string())
    };
    match configuration::read_named(home, name).map_err(|error| error.to_string())? {
        Some(stored) => Ok(fingerprint(&stored)? == fingerprint(new)?),
        None => Ok(false),
    }
}

/// The status of mount `name` once its start has ended, or at
/// [`READY_WAIT`].
fn started(client: &ControlClient, name: &str) -> Result<MountStatus, String> {
    let deadline = Instant::now() + READY_WAIT;
    loop {
        let status = client
            .status(name.to_string())
            .map_err(|error| error.to_string())?;
        let starting = status
            .mount
            .as_ref()
            .is_none_or(|mount| mount.state == MountState::Starting);
        if !starting || Instant::now() >= deadline {
            return Ok(status);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// After an update that applied: report the state of mount `name`. Once the
/// mount is ready, name each source that did not start, and write the
/// steering of each workspace attached to it again.
fn report_started(
    home: &StashHome,
    name: &str,
    started: &MountStatus,
    harnesses: bool,
) -> Result<(), String> {
    let mount = started.mount.as_ref();
    match mount.map(|mount| mount.state) {
        Some(MountState::Ready) => {}
        Some(MountState::PendingConfigResolution) => {
            let unbound = mount
                .map(|mount| mount.unbound.as_slice())
                .unwrap_or_default();
            outln!("{}", configuration::pending_message(name, unbound));
            let attached = state::recorded_mount(home, name)?.unwrap_or_default();
            if !attached.is_empty() {
                let places: Vec<String> = attached.iter().map(|ws| ws.scope.to_string()).collect();
                note(format_args!(
                    "after the bind, run `stash attach {name}` again in each attached \
                     workspace: {}",
                    places.join(", ")
                ));
            }
            return Ok(());
        }
        Some(MountState::Failed) => {
            let reason = mount.and_then(|mount| mount.error.as_deref());
            return Err(format!(
                "the update of mount {name:?} applied, but the mount failed: {}",
                reason.unwrap_or("no reason given")
            ));
        }
        None | Some(MountState::Starting) => {
            return Err(format!(
                "the update of mount {name:?} applied, but the mount is still starting \
                 after {} s; run `stash status {name}`, then `stash attach {name}` in each \
                 attached workspace",
                READY_WAIT.as_secs()
            ));
        }
    }
    for source in &started.sources {
        if let SourceState::Failed { reason } = &source.state {
            let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
            outln!("source {} did not start: {reason}", source.name);
        }
    }
    let _guard = home
        .take_command_lock()
        .map_err(|error| error.to_string())?;
    let attached = state::recorded_mount(home, name)?.unwrap_or_default();
    rewrite_steering(home, name, &attached)?;
    outln!("mount {name} is updated");
    if harnesses {
        note(format_args!(
            "`harnesses` changed: run `stash attach {name}` again in each workspace, so that \
             each new harness gets its hooks"
        ));
    }
    Ok(())
}

/// Write the steering block of each workspace in `attached` again, from the
/// new config of mount `name`. A file that cannot change gets a warning.
fn rewrite_steering(
    home: &StashHome,
    name: &str,
    attached: &[AttachedWorkspace],
) -> Result<(), String> {
    if attached.is_empty() {
        return Ok(());
    }
    let config = configuration::load_named(home, name)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("mount {name:?} has no config"))?;
    let client = ControlClient::new(home.control_socket());
    let tools = client.tools(name.to_string(), None).unwrap_or_default();
    let hook_cmd = std::env::current_exe()
        .map_err(|error| error.to_string())?
        .display()
        .to_string();
    let mut updated = Vec::new();
    for workspace in attached {
        let failures = attach::rewrite_steering(workspace, home, name, &config, &tools, &hook_cmd);
        for failure in &failures {
            tracing::warn!("update: could not write {failure}; run `stash attach` there");
        }
        if failures.is_empty() {
            updated.push(workspace.scope.to_string());
        }
    }
    if !updated.is_empty() {
        let noun = if updated.len() == 1 {
            "workspace"
        } else {
            "workspaces"
        };
        status(
            "Updated",
            format_args!(
                "the steering in {} attached {noun}: {}",
                updated.len(),
                updated.join(", ")
            ),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::test_config::memory;
    use stash_daemon::control::{ControlResponse, MountResponse};

    /// A data root whose `daemon.state` records the mount `team`. A test
    /// that sends the update starts a [`FakeDaemon`], because `update` starts
    /// the daemon when none runs.
    struct Fixture {
        root: PathBuf,
        home: StashHome,
    }

    impl Fixture {
        fn new(test: &str) -> Fixture {
            let root =
                Path::new("/tmp").join(format!("stash-update-{test}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
            std::fs::create_dir_all(home.control_root()).unwrap();
            std::fs::set_permissions(home.control_root(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let state = serde_json::json!({
                "version": 1,
                "mounts": { "team": { "mount_point": root.join("mnt") } },
                "workspaces": {},
            });
            std::fs::create_dir_all(home.root()).unwrap();
            std::fs::write(home.daemon_state(), state.to_string()).unwrap();
            Fixture { root, home }
        }

        /// A config of the mount point of the fixture, with `rest` after it.
        fn config(&self, rest: &str) -> String {
            let mount_point = self.root.join("mnt").display().to_string();
            format!("version = 1\nmount_point = {mount_point:?}\n{rest}")
        }

        /// Store the config with `rest` as the config of `team`.
        fn store(&self, rest: &str) {
            let path = self.home.mount_config_file("team");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, self.config(rest)).unwrap();
        }

        /// Record `workspace` in `daemon.state` as attached to `team` for Claude Code.
        fn attach(&self, workspace: &Path) {
            let state = serde_json::json!({
                "version": 1,
                "mounts": { "team": { "mount_point": self.root.join("mnt") } },
                "workspaces": {
                    workspace.display().to_string(): {
                        "mount": "team", "harnesses": ["claude"], "attached_at": 0
                    }
                },
            });
            std::fs::write(self.home.daemon_state(), state.to_string()).unwrap();
        }

        /// `stash update team --config FILE`, with `text` in FILE.
        fn update(&self, text: &str) -> Result<(), String> {
            run_inner(self.args(text), &self.home)
        }

        /// The exit code of [`Fixture::update`].
        fn exit_code(&self, text: &str) -> i32 {
            run(self.args(text), &self.home)
        }

        fn args(&self, text: &str) -> UpdateArgs {
            let config = self.root.join("new.toml");
            std::fs::write(&config, text).unwrap();
            UpdateArgs {
                name: "team".into(),
                config,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    const ALICE: &str = "write.trajectory.actor = \"alice\"";

    #[test]
    fn the_plan_names_each_change_with_the_files_and_the_unsent_writes_that_go() {
        let at = |rest: &str| format!("version = 1\nmount_point = \"/tmp/stash\"\n{rest}");
        let stored = at(&[
            "harnesses = [\"claude\"]\n".to_string(),
            memory(
                "kept",
                "write.trajectory.actor = \"alice\"\nwrite.notes.namespace = \"/notes/alice/\"",
            ),
            memory("gone", "write.trajectory.actor = \"bob\""),
            memory("changed", "namespaces = [\"/a/*\"]"),
            memory("described", "description = \"old\""),
            memory("noted", "write.trajectory.actor = \"carol\""),
        ]
        .concat());
        let new = at(&[
            "harnesses = [\"claude\", \"kiro\"]\nextraction = { enabled = true }\n".to_string(),
            memory(
                "kept",
                "write.trajectory.actor = \"alice\"\nwrite.notes.namespace = \"/notes/bob/\"",
            ),
            memory("changed", "namespaces = [\"/b/*\"]"),
            memory("described", "description = \"new\""),
            memory(
                "noted",
                "write.trajectory.actor = \"carol\"\nwrite.notes.namespace = \"/notes/carol/\"",
            ),
            memory("added", "write.trajectory.actor = \"dave\""),
        ]
        .concat());
        let plan =
            stash_config::update_plan(&stored, &new, &Bindings::new(), &CliOverrides::default())
                .unwrap();
        let files = |source: &str| {
            Ok(match source {
                "gone" => Counts {
                    records: 3,
                    snapshots: 1,
                },
                _ => Counts::default(),
            })
        };
        let unsent = |writer: &str, kind| match (writer, kind) {
            ("kept", WriteBack::Notes) => Ok(KindWrites {
                queued: 2,
                failed: 1,
            }),
            ("gone", WriteBack::Trajectory) => Ok(KindWrites {
                queued: 1,
                failed: 0,
            }),
            ("noted", WriteBack::Notes) => Ok(KindWrites {
                queued: 3,
                failed: 0,
            }),
            other => panic!("{other:?} neither stops nor moves"),
        };

        let lines = plan_lines(&plan, files, unsent).unwrap();

        assert_eq!(
            lines,
            [
                "  + added        added",
                "  - gone         removed: 3 records and 1 tool result go",
                "  ~ changed      changed: 0 records and 0 tool results go",
                "  ~ described    changed: its files stay",
                "  ~ kept notes   moves: 2 queued writes go to the new destination; 1 failed \
                 write goes to dequeued/; a send in flight can go to both",
                "  + noted notes  starts: 3 queued writes from before the update also go",
                "  + added turns  starts with the writes after the update",
                "  - gone turns   stops: 1 queued write is not sent; no failed write",
                "  ~ extraction   on",
                "  ~ harnesses    changed: run `stash attach` again in each workspace",
            ]
        );
    }

    /// A daemon on the socket of a fixture. It answers `Ping`, `Status` with
    /// mount `team` ready, and `Update` with its reply. Before an `Updated`
    /// reply, it saves the new config, as the daemon does.
    struct FakeDaemon {
        socket: PathBuf,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        /// Whether the command lock was free at each `Update`.
        thread: std::thread::JoinHandle<Vec<bool>>,
    }

    impl FakeDaemon {
        fn start(home: &StashHome, reply: ControlResponse) -> FakeDaemon {
            let effect = if matches!(reply, ControlResponse::Updated) {
                apply
            } else {
                |_: &StashHome, _: &str, _: &str| {}
            };
            FakeDaemon::with(home, Some(reply), effect)
        }

        /// A daemon that runs `effect` on the files at an `Update`, then
        /// gives `reply`, or with no `reply`, closes with no answer.
        fn with(
            home: &StashHome,
            reply: Option<ControlResponse>,
            effect: fn(&StashHome, &str, &str),
        ) -> FakeDaemon {
            FakeDaemon::serving(home, reply, effect, ready)
        }

        /// A daemon as [`FakeDaemon::with`] that answers `Status` with
        /// `status` after the `Update`. After it shows a mount whose actor no
        /// longer exists, it ends, as a daemon that `daemon stop` ends.
        fn serving(
            home: &StashHome,
            reply: Option<ControlResponse>,
            effect: fn(&StashHome, &str, &str),
            status: fn(&StashHome) -> ControlResponse,
        ) -> FakeDaemon {
            use stash_daemon::control::{Command, ControlRequest, PROTOCOL_VERSION};
            use std::io::{BufRead, BufReader, Write};

            let listener = std::os::unix::net::UnixListener::bind(home.control_socket()).unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (socket, home, stopped) = (home.control_socket(), home.clone(), stop.clone());
            let thread = std::thread::spawn(move || {
                let mut free = Vec::new();
                for stream in listener.incoming() {
                    if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let mut stream = stream.unwrap();
                    let mut body = String::new();
                    BufReader::new(&stream).read_line(&mut body).unwrap();
                    let request: ControlRequest = serde_json::from_str(&body).unwrap();
                    let response = match request.command {
                        Command::Ping => ControlResponse::Pong {
                            version: PROTOCOL_VERSION,
                            daemon_version: None,
                        },
                        // The mount serves until the update.
                        Command::Status { .. } if free.is_empty() => ready(&home),
                        Command::Status { .. } => status(&home),
                        Command::Tools { .. } => ControlResponse::Tools {
                            tools: Vec::new(),
                            instructions: BTreeMap::new(),
                        },
                        Command::Update { name, config, .. } => {
                            let lock = std::fs::File::open(home.command_lock()).unwrap();
                            // A process that another test starts holds a copy
                            // of each open file until it runs its program, so
                            // a free lock can show as taken for a moment.
                            let deadline = Instant::now() + Duration::from_secs(1);
                            while lock.try_lock().is_err() && Instant::now() < deadline {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            free.push(lock.try_lock().is_ok());
                            effect(&home, &name, &config);
                            let Some(reply) = reply.clone() else {
                                continue;
                            };
                            reply
                        }
                        other => panic!("the update sent {other:?}"),
                    };
                    stream
                        .write_all(&serde_json::to_vec(&response).unwrap())
                        .unwrap();
                    if let ControlResponse::Status { status } = &response
                        && (status.mount.as_ref())
                            .is_some_and(|m| m.error.as_deref() == Some(ACTOR_GONE))
                    {
                        break;
                    }
                }
                free
            });
            FakeDaemon {
                socket,
                stop,
                thread,
            }
        }

        /// Stop the daemon, and give whether the command lock was free at
        /// each `Update`.
        fn stop(self) -> Vec<bool> {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(std::os::unix::net::UnixStream::connect(&self.socket));
            let free = self.thread.join().unwrap();
            std::fs::remove_file(&self.socket).unwrap();
            free
        }
    }

    fn ready(home: &StashHome) -> ControlResponse {
        ControlResponse::Status {
            status: Box::new(MountStatus {
                mount: Some(MountResponse {
                    name: "team".into(),
                    mount_point: home.root().join("mnt").display().to_string(),
                    running: true,
                    uptime_seconds: 0.0,
                    state: MountState::Ready,
                    unbound: Vec::new(),
                    error: None,
                }),
                ..MountStatus::default()
            }),
        }
    }

    /// The status of mount `team` whose actor no longer exists.
    fn failed(home: &StashHome) -> ControlResponse {
        failed_with(home, ACTOR_GONE)
    }

    /// The status of mount `team` that failed its start.
    fn failed_to_start(home: &StashHome) -> ControlResponse {
        failed_with(home, "no source started")
    }

    fn failed_with(home: &StashHome, reason: &str) -> ControlResponse {
        let ControlResponse::Status { mut status } = ready(home) else {
            unreachable!()
        };
        let mount = status.mount.as_mut().unwrap();
        mount.state = MountState::Failed;
        mount.error = Some(reason.into());
        ControlResponse::Status { status }
    }

    /// Save `config` as the config of mount `name`, as the daemon does.
    fn apply(home: &StashHome, name: &str, config: &str) {
        std::fs::write(home.mount_config_file(name), config).unwrap();
    }

    /// [`apply`] after the reply ended, as a daemon whose stop takes longer
    /// than the wait of the CLI.
    fn apply_later(home: &StashHome, name: &str, config: &str) {
        let (home, name, config) = (home.clone(), name.to_owned(), config.to_owned());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            apply(&home, &name, &config);
        });
    }

    /// The status of mount `team`: `starting` until its config has the source
    /// `added`, and then ready.
    fn updating(home: &StashHome) -> ControlResponse {
        let ControlResponse::Status { mut status } = ready(home) else {
            unreachable!()
        };
        let stored = configuration::read_named(home, "team").unwrap();
        if !stored.unwrap_or_default().contains("[sources.added]") {
            status.mount.as_mut().unwrap().state = MountState::Starting;
        }
        ControlResponse::Status { status }
    }

    #[test]
    fn a_valid_config_applies_with_no_question_and_no_terminal() {
        let fixture = Fixture::new("applies");
        fixture.store(&memory("team", ALICE));
        let new = fixture.config(&format!("{}{}", memory("team", ALICE), memory("added", "")));
        let daemon = FakeDaemon::start(&fixture.home, ControlResponse::Updated);

        let updated = fixture.update(&new);

        let asked = daemon.stop();
        assert_eq!(updated, Ok(()));
        assert_eq!(asked.len(), 1, "one Update");
        assert_eq!(
            configuration::read_named(&fixture.home, "team").unwrap(),
            Some(new)
        );
    }

    #[test]
    fn an_update_whose_daemon_does_not_answer_says_what_the_stored_config_says() {
        let fixture = Fixture::new("unanswered");
        fixture.store(&memory("team", ALICE));
        let new = fixture.config(&format!("{}{}", memory("team", ALICE), memory("added", "")));

        let daemon = FakeDaemon::with(&fixture.home, None, |_, _, _| {});
        let lost = fixture.update(&new).unwrap_err();
        daemon.stop();
        assert!(
            lost.ends_with("and the update of mount \"team\" did not apply"),
            "{lost}"
        );

        let daemon = FakeDaemon::with(&fixture.home, None, apply);
        let applied = fixture.update(&new);
        daemon.stop();
        assert_eq!(
            applied,
            Ok(()),
            "the update applied before the daemon stopped"
        );
    }

    #[test]
    fn an_update_that_the_daemon_saves_after_the_reply_ended_is_reported_and_writes_the_steering() {
        let fixture = Fixture::new("saved-late");
        fixture.store(&memory("team", ALICE));
        std::fs::create_dir_all(fixture.root.join("workspace")).unwrap();
        // As `attach` records it: on macOS, `/tmp` is a link to `/private/tmp`.
        let workspace = std::fs::canonicalize(fixture.root.join("workspace")).unwrap();
        fixture.attach(&workspace);
        let new = fixture.config(&format!("{}{}", memory("team", ALICE), memory("added", "")));
        let daemon = FakeDaemon::serving(&fixture.home, None, apply_later, updating);

        let updated = fixture.update(&new);

        daemon.stop();
        assert_eq!(updated, Ok(()), "the update applied after the reply ended");
        let steering = std::fs::read_to_string(workspace.join("CLAUDE.md")).unwrap_or_default();
        assert!(
            steering.contains("`added`"),
            "the steering names the source that the update added: {steering}"
        );
    }

    #[test]
    fn a_lost_reply_after_the_save_of_a_mount_that_then_fails_its_start_exits_0() {
        let fixture = Fixture::new("lost-failed");
        fixture.store(&memory("team", ALICE));
        let new = fixture.config(&format!("{}{}", memory("team", ALICE), memory("added", "")));
        let daemon = FakeDaemon::serving(&fixture.home, None, apply, failed_to_start);

        let updated = fixture.update(&new);

        daemon.stop();
        assert_eq!(
            updated,
            Ok(()),
            "the update applied, and `stash status` names the failure"
        );
    }

    #[test]
    fn an_update_that_saved_its_config_before_a_daemon_stop_ended_the_mount_exits_0() {
        let fixture = Fixture::new("stopped-after");
        fixture.store(&memory("team", ALICE));
        let new = fixture.config(&format!("{}{}", memory("team", ALICE), memory("added", "")));
        let daemon =
            FakeDaemon::serving(&fixture.home, Some(ControlResponse::Updated), apply, failed);

        let updated = fixture.update(&new);

        daemon.stop();
        assert_eq!(updated, Ok(()));
    }

    #[test]
    fn an_error_reply_after_the_save_reports_the_mount_that_failed_its_start() {
        let fixture = Fixture::new("applied-error");
        fixture.store(&memory("team", ALICE));
        let new = fixture.config(&format!("{}{}", memory("team", ALICE), memory("added", "")));
        let refused = ControlResponse::Err {
            message: "the start failed".into(),
        };
        let daemon = FakeDaemon::serving(&fixture.home, Some(refused), apply, failed_to_start);

        let failed = fixture.update(&new).unwrap_err();

        daemon.stop();
        assert_eq!(
            failed,
            "the update of mount \"team\" applied, but the mount failed: no source started"
        );
    }

    #[test]
    fn a_mount_that_fails_its_start_after_the_update_is_reported_with_no_wait_for_a_stop() {
        let fixture = Fixture::new("failed-at-once");
        fixture.store(&memory("team", ALICE));
        let new = fixture.config(&format!("{}{}", memory("team", ALICE), memory("added", "")));
        let daemon = FakeDaemon::serving(
            &fixture.home,
            Some(ControlResponse::Updated),
            apply,
            failed_to_start,
        );

        let begun = Instant::now();
        let failed = fixture.update(&new);

        assert!(begun.elapsed() < STOP_WAIT / 2, "{:?}", begun.elapsed());
        daemon.stop();
        assert_eq!(
            failed,
            Err(
                "the update of mount \"team\" applied, but the mount failed: no source started"
                    .into()
            )
        );
    }

    #[test]
    fn the_plan_counts_the_files_of_each_source_that_goes_or_changes() {
        let fixture = Fixture::new("plan-counts");
        let sources = format!("{}{}", memory("gone", ""), memory("changed", ""));
        fixture.store(&sources);
        let file = |kind: serde_json::Value| serde_json::json!({ "kind": kind, "sha256": [], "written_at": 0 });
        let record = |id: &str| file(serde_json::json!({ "type": "record", "id": id }));
        let snapshot = || file(serde_json::json!({ "type": "snapshot" }));
        let manifest = serde_json::json!({
            "files": {
                "agentcore-memory/gone/a.md": record("a"),
                "agentcore-memory/gone/_tools_results/t/1/out.json": snapshot(),
                "agentcore-memory/gone/_tools_results/t/2/out.json": snapshot(),
                "agentcore-memory/changed/b.md": record("b"),
                "agentcore-memory/changed/c.md": record("c"),
                "agentcore-memory/changed/d.md": record("d"),
            },
            "dirs": [],
        });
        let projection = fixture.home.mount_projection_file("team");
        std::fs::write(&projection, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let stored = fixture.config(&sources);
        let new = fixture.config(&memory("changed", "namespaces = [\"/other/\"]"));
        let bindings = Bindings::new();
        let plan =
            stash_config::update_plan(&stored, &new, &bindings, &CliOverrides::default()).unwrap();

        let lines = plan_from_disk(&fixture.home, "team", &stored, &bindings, &plan).unwrap();

        let line = |source: &str| {
            let named = format!(" {source} ");
            lines.iter().find(|line| line.contains(&named)).cloned()
        };
        assert_eq!(
            [line("gone"), line("changed")].map(|line| line.unwrap_or_default().trim().to_owned()),
            [
                "- gone     removed: 1 record and 2 tool results go",
                "~ changed  changed: 3 records and 0 tool results go",
            ]
        );
    }

    #[test]
    fn the_command_lock_is_free_while_update_waits_for_the_reply() {
        let fixture = Fixture::new("lock");
        fixture.store(&memory("team", ALICE));
        let new = fixture.config(&format!("{}{}", memory("team", ALICE), memory("added", "")));
        let daemon = FakeDaemon::start(&fixture.home, ControlResponse::Updated);

        let updated = fixture.update(&new);

        assert_eq!(daemon.stop(), [true]);
        assert_eq!(updated, Ok(()));
    }

    #[test]
    fn an_error_reply_of_the_daemon_exits_1_with_its_reason() {
        let fixture = Fixture::new("error-reply");
        fixture.store(&memory("team", ALICE));
        let new = fixture.config(&format!("{}{}", memory("team", ALICE), memory("added", "")));
        let message = "the update of mount \"team\" was refused: the reason";
        let daemon = FakeDaemon::start(
            &fixture.home,
            ControlResponse::Err {
                message: message.into(),
            },
        );

        let refused = fixture.update(&new);
        let code = fixture.exit_code(&new);

        daemon.stop();
        assert_eq!(refused, Err(message.to_string()));
        assert_eq!(code, 1);
    }

    #[test]
    fn an_update_refuses_a_mount_that_daemon_state_does_not_record() {
        let fixture = Fixture::new("unrecorded");
        fixture.store(&memory("team", ALICE));
        let empty = r#"{"version": 1, "mounts": {}, "workspaces": {}}"#;
        std::fs::write(fixture.home.daemon_state(), empty).unwrap();

        let refused = fixture.update(&fixture.config(&memory("added", "")));

        assert_eq!(refused, Err("mount \"team\" does not exist".into()));
    }

    #[test]
    fn an_update_refuses_a_mount_whose_stored_config_is_missing() {
        let fixture = Fixture::new("no-config");

        let refused = fixture.update(&fixture.config(&memory("added", "")));

        let error = refused.unwrap_err();
        assert!(
            error.starts_with("mount \"team\" has no config at "),
            "{error}"
        );
    }

    #[test]
    fn an_update_refuses_a_fixed_key_before_it_starts_a_daemon() {
        let fixture = Fixture::new("fixed");
        fixture.store(&memory("team", ALICE));
        let moved = format!(
            "version = 1\nmount_point = {:?}\n{}",
            fixture.root.join("elsewhere").display().to_string(),
            memory("team", ALICE)
        );
        let larger = fixture.config(&format!(
            "cache_max_bytes = 20000000\n{}",
            memory("team", ALICE)
        ));

        let refused = [moved, larger].map(|text| fixture.update(&text));

        assert_eq!(
            refused,
            [
                Err("an update cannot change `mount_point`".into()),
                Err("an update cannot change `cache_max_bytes`".into()),
            ]
        );
        assert_eq!(bootstrap::is_running(&fixture.home), Ok(false));
    }

    #[test]
    fn an_invalid_config_exits_1_and_a_template_is_checked_as_create_checks_it() {
        let fixture = Fixture::new("invalid");
        fixture.store(&memory("team", ALICE));
        let invalid = fixture.config(&memory("team", "bogus = 1"));

        let refused = fixture.update(&invalid);
        let code = fixture.exit_code(&invalid);

        let error = refused.unwrap_err();
        assert!(error.contains("bogus"), "{error}");
        assert_eq!(code, 1);
        let actor = "write.trajectory.actor = \"${actorId}\"";
        let template = memory("team", &format!("{actor}\nbogus = 1"));
        let daemon = FakeDaemon::start(&fixture.home, ControlResponse::Updated);
        let updated = fixture.update(&fixture.config(&template));
        assert_eq!(
            daemon.stop().len(),
            1,
            "as for `create`, the last `bind` checks the keys of a template"
        );
        assert_eq!(updated, Ok(()));
    }

    #[test]
    fn a_config_with_the_stored_fingerprint_is_no_change_and_starts_no_daemon() {
        let fixture = Fixture::new("same");
        fixture.store(&memory("team", ALICE));
        let same = format!(
            "# Another layout.\n{}",
            fixture.config(&memory("team", ALICE))
        );

        assert_eq!(fixture.update(&same), Ok(()));
        assert_eq!(bootstrap::is_running(&fixture.home), Ok(false));
    }
}
