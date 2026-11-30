//! Delete one mount. The daemon forgets it, and with `--remove-data` also
//! removes its files and its folder.
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use stash_daemon::configuration;
use stash_daemon::control::{
    AttachedWorkspace, DeleteData, DeleteResult, Force, MountState, UnsentWrites,
};
use stash_daemon::{ControlClient, ControlError, home::StashHome};
use stash_sync::Queue;

use super::attach;
use crate::output::{self, out, outln};
use crate::{DeleteArgs, bootstrap};

/// How long a command waits for the daemon's reply to a delete. The daemon
/// waits for the searches and calls in flight of the mount, as long as
/// `ControlClient::CALL_TIMEOUT`, then up to 35 s for the sync writer to stop
/// and 10 s for the mount lock. This wait is 30 s more than all three.
pub(crate) const REPLY_WAIT: Duration =
    Duration::from_secs(ControlClient::CALL_TIMEOUT.as_secs() + 35 + 10 + 30);

pub fn run(args: DeleteArgs, home: &StashHome) -> i32 {
    super::exit_code("delete: ", run_inner(args, home))
}

fn run_inner(args: DeleteArgs, home: &StashHome) -> Result<(), String> {
    let _guard = home
        .take_command_lock()
        .map_err(|error| error.to_string())?;
    let client = ControlClient::new(home.control_socket()).with_request_timeout(REPLY_WAIT);
    // Require a daemon that is already up rather than spawning one: starting the
    // daemon runs `restore()`, which brings up *every* configured mount — a
    // surprising side effect for a command whose job is to remove one. `attach`
    // and `detach` refuse the same way for the same reason.
    bootstrap::require_daemon(&client, home)?;

    // The daemon knows which mounts exist; ask it, so the confirmation names the
    // directory that is really about to be emptied rather than whatever a config
    // file on disk claims.
    let status = client
        .status(args.name.clone())
        .map_err(|error| error.to_string())?;
    // The daemon counts the writes of a `ready` or `starting` mount with the
    // config that it holds, not with the file on disk.
    let (mount_point, writers_held) = match status.mount {
        Some(mount) => (
            PathBuf::from(mount.mount_point),
            matches!(mount.state, MountState::Ready | MountState::Starting),
        ),
        // A delete that kept the data leaves no mount; only a removal has
        // work to do then.
        None if args.remove_data => (kept_mount_point(home, &args.name)?, false),
        None => return Err(format!("mount {:?} does not exist", args.name)),
    };
    let Some(data) = choose_data(&args, home, &mount_point)? else {
        outln!("delete cancelled");
        return Ok(());
    };

    let attached = match client.delete_mount(args.name.clone(), data) {
        Ok(DeleteResult::Deleted(attached)) => attached,
        Ok(DeleteResult::Refused(unsent)) => {
            let writers_known = writers_held
                || matches!(
                    configuration::resolve_named(home, &args.name),
                    Ok(Some(configuration::Resolution::Ready(_)))
                );
            return Err(refusal(&args.name, &unsent, writers_known));
        }
        Err(ControlError::NoDaemon(_)) => return Err("daemon stopped during deletion".into()),
        Err(error) => return Err(error.to_string()),
    };
    output::status("Deleted", format_args!("{:?}", args.name));
    if data == DeleteData::Keep {
        output::status(
            "Kept",
            format_args!(
                "its data; `stash delete {} --remove-data` removes it",
                args.name
            ),
        );
    }
    uninstall_workspaces(&attached, home);
    Ok(())
}

/// What the delete does with the data, after the confirmation, or `None`
/// when the user said no.
fn choose_data(
    args: &DeleteArgs,
    home: &StashHome,
    mount_point: &Path,
) -> Result<Option<DeleteData>, String> {
    if !args.remove_data {
        let kept = || confirm(&keep_prompt(&args.name, mount_point));
        return Ok((args.yes || kept()?).then_some(DeleteData::Keep));
    }
    let unsent = count_unsent(home, &args.name)?;
    let ask = || confirm(&prompt(&args.name, mount_point, &unsent));
    Ok(choose_force(args, &unsent, ask)?.map(DeleteData::Remove))
}

/// The mount point of the data that a delete kept for mount `name`, from its
/// stored config.
fn kept_mount_point(home: &StashHome, name: &str) -> Result<PathBuf, String> {
    match configuration::resolve_named(home, name).map_err(|error| error.to_string())? {
        Some(configuration::Resolution::Ready(config)) => Ok(config.mount_point.clone()),
        Some(configuration::Resolution::Pending { mount_point, .. }) => Ok(mount_point),
        None => Err(format!("mount {name:?} does not exist, and has no data")),
    }
}

/// Remove the hooks and steering of each workspace that was attached to the
/// deleted mount. A file that cannot change gets a warning, and the delete
/// stays done.
fn uninstall_workspaces(attached: &[AttachedWorkspace], home: &StashHome) {
    let stash = match super::stash_binary() {
        Ok(stash) => stash,
        Err(error) => {
            tracing::warn!(
                "delete: could not find this executable ({error}), so the hooks of {} \
                 workspace(s) stay; run `stash detach` in each",
                attached.len()
            );
            return;
        }
    };
    for workspace in attached {
        let failures = attach::uninstall_workspace(workspace, home, &stash);
        for failure in &failures {
            tracing::warn!("delete: could not remove {failure}");
        }
        if failures.is_empty() {
            output::status("Detached", &workspace.scope);
        }
    }
}

/// The unsent writes in the queue of the mount `name`, counted from disk. A
/// count that fails is an error, because a prompt that names no writes would
/// let a "y" discard writes that nobody saw.
fn count_unsent(home: &StashHome, name: &str) -> Result<UnsentWrites, String> {
    let queue = Queue::new(home.mount_dir(name));
    // A mount that waits for `bind`, or whose stored config does not parse,
    // has no known writers, so each record and unread transcript counts.
    let writers = match configuration::resolve_named(home, name) {
        Ok(Some(configuration::Resolution::Ready(config))) => {
            Some(configuration::writer_names(&config))
        }
        _ => None,
    };
    UnsentWrites::count(&queue, writers.as_deref()).map_err(|error| {
        format!(
            "could not count the unsent writes of mount {name:?} in {}: {error}; the mount \
             was not deleted",
            queue.root().display()
        )
    })
}

/// Which unsent writes the delete may discard, or `None` when the user said no.
///
/// `--yes` alone never discards a write, because scripts use it only to skip
/// the prompt. A "y" at the prompt sends `Force::Failed`: the daemon discards
/// each group in a writer's `terminal/` and `redrive/`. Only `--force` discards
/// queued writes.
fn choose_force(
    args: &DeleteArgs,
    unsent: &UnsentWrites,
    ask: impl FnOnce() -> Result<bool, String>,
) -> Result<Option<Force>, String> {
    let failed = unsent.terminal > 0;
    if args.yes && !args.force && failed {
        return Err(format!(
            "mount {:?} has unsent writes ({}). Run `stash redrive {}` first to try \
             sending them again, or pass --force to discard them",
            args.name,
            failed_counts(unsent).join(", "),
            args.name
        ));
    }
    if !args.yes && !ask()? {
        return Ok(None);
    }
    Ok(Some(if args.force {
        Force::All
    } else if failed {
        Force::Failed
    } else {
        Force::No
    }))
}

/// One phrase for each kind of failed write that the mount holds.
fn failed_counts(unsent: &UnsentWrites) -> Vec<String> {
    let mut counts = Vec::new();
    if unsent.terminal > 0 {
        counts.push(format!(
            "{} refused by the store (waiting for redrive)",
            unsent.terminal
        ));
    }
    counts
}

/// The confirmation of a delete that keeps the data.
fn keep_prompt(name: &str, mount_point: &Path) -> String {
    format!(
        "Delete mount {name:?}? Its files in {} and its data stay, and a `create` with \
         the same config serves it again.\nContinue? [y/N] ",
        mount_point.display()
    )
}

/// The confirmation of a delete that removes the data, up to and including
/// the question.
fn prompt(name: &str, mount_point: &Path, unsent: &UnsentWrites) -> String {
    let counts = failed_counts(unsent);
    let mut text = if counts.is_empty() {
        format!(
            "Delete mount {name:?} and remove its data, with its files in {}?\n",
            mount_point.display()
        )
    } else {
        let mut text = format!("Mount {name:?} has unsent writes that will be discarded:\n");
        for count in &counts {
            text.push_str(&format!("  {count}\n"));
        }
        text.push_str(&format!(
            "Run `stash redrive {name}` first to try sending them again.\n"
        ));
        text
    };
    text.push_str(&format!(
        "Warning: the delete removes every file in {}, also each file that Stash did \
         not write.\n",
        mount_point.display()
    ));
    if counts.is_empty() {
        text.push_str("Continue? [y/N] ");
    } else {
        text.push_str(&format!("Delete {name:?} and discard them? [y/N] "));
    }
    text
}

fn confirm(prompt: &str) -> Result<bool, String> {
    if !std::io::stdin().is_terminal() {
        return Err("confirmation requires a terminal; pass --yes to delete".into());
    }
    out!("{prompt}");
    crate::output::flush();
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| error.to_string())?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Why the daemon kept the mount. For a mount that is not `ready` or
/// `starting`, a stored config that is gone, waits for `bind`, or does not
/// parse names no writer, so each queued record counts, also one that a
/// writer sent.
fn refusal(name: &str, unsent: &UnsentWrites, writers_known: bool) -> String {
    if unsent.queued > 0 && !writers_known {
        return format!(
            "mount {name:?} has {} record(s) that Stash cannot confirm were sent, because \
             Stash does not know the writers of the mount. The mount was not deleted. Pass \
             --force to discard them",
            unsent.queued
        );
    }
    if unsent.queued > 0 {
        return format!(
            "mount {name:?} still has {} write(s) that were not sent, so it was not deleted. \
             Make sure that the mount is serving (`stash status {name}`) so that it sends \
             them, then delete it again, or pass --force to discard them",
            unsent.queued
        );
    }
    format!(
        "mount {name:?} has unsent writes ({}), so it was not deleted. Run `stash redrive \
         {name}` first, or pass --force to discard them",
        failed_counts(unsent).join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(yes: bool, force: bool) -> DeleteArgs {
        DeleteArgs {
            name: "team".into(),
            yes,
            remove_data: true,
            force,
        }
    }

    const FAILED: UnsentWrites = UnsentWrites {
        queued: 0,
        terminal: 1,
        streams: 0,
    };

    fn never_asked() -> Result<bool, String> {
        panic!("--yes must not prompt")
    }

    #[test]
    fn yes_with_unsent_writes_refuses_and_names_force() {
        let error = choose_force(&args(true, false), &FAILED, never_asked).unwrap_err();
        assert!(error.contains("--force"), "{error}");
        assert!(error.contains("redrive team"), "{error}");
    }

    #[test]
    fn yes_with_force_deletes_and_discards_every_unsent_write() {
        assert_eq!(
            choose_force(&args(true, true), &FAILED, never_asked).unwrap(),
            Some(Force::All)
        );
        assert_eq!(
            choose_force(&args(true, false), &UnsentWrites::default(), never_asked).unwrap(),
            Some(Force::No)
        );
    }

    #[test]
    fn a_yes_at_the_prompt_discards_only_the_failed_writes() {
        assert_eq!(
            choose_force(&args(false, false), &FAILED, || Ok(true)).unwrap(),
            Some(Force::Failed)
        );
        assert_eq!(
            choose_force(&args(false, false), &FAILED, || Ok(false)).unwrap(),
            None
        );
    }

    /// A daemon on the socket of `home` that answers `Ping` and `Status` for
    /// a mount `team` in `state`, answers every other request with `reply`,
    /// and sends back the commands that it got when `stop` is set and one
    /// more client connects.
    fn fake_daemon(
        home: &StashHome,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        state: MountState,
        reply: stash_daemon::control::ControlResponse,
    ) -> std::thread::JoinHandle<Vec<String>> {
        use stash_daemon::control::{
            Command, ControlRequest, ControlResponse, MountResponse, MountStatus, PROTOCOL_VERSION,
        };
        use std::io::{BufRead, BufReader, Write};

        let listener = std::os::unix::net::UnixListener::bind(home.control_socket()).unwrap();
        std::thread::spawn(move || {
            let mut asked = Vec::new();
            for stream in listener.incoming() {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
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
                    Command::Status { .. } => ControlResponse::Status {
                        status: Box::new(MountStatus {
                            mount: Some(MountResponse {
                                name: "team".into(),
                                mount_point: "/projection".into(),
                                running: state == MountState::Ready,
                                uptime_seconds: 0.0,
                                state,
                                unbound: Vec::new(),
                                error: None,
                            }),
                            paused_writers: Default::default(),
                            usage: None,
                            ..MountStatus::default()
                        }),
                    },
                    other => {
                        asked.push(format!("{other:?}"));
                        reply.clone()
                    }
                };
                stream
                    .write_all(&serde_json::to_vec(&response).unwrap())
                    .unwrap();
            }
            asked
        })
    }

    /// One `delete team --remove-data --yes` against a `fake_daemon` that
    /// shows the mount in `state` and refuses the delete for 2 queued records.
    fn refused_delete(home: &StashHome, state: MountState) -> Result<(), String> {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let daemon = fake_daemon(
            home,
            stop.clone(),
            state,
            stash_daemon::control::ControlResponse::DeleteRefused {
                unsent: UnsentWrites {
                    queued: 2,
                    ..UnsentWrites::default()
                },
            },
        );
        let outcome = run_inner(args(true, false), home);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(std::os::unix::net::UnixStream::connect(
            home.control_socket(),
        ));
        daemon.join().unwrap();
        // The next `fake_daemon` binds the same path.
        std::fs::remove_file(home.control_socket()).unwrap();
        outcome
    }

    #[test]
    fn delete_yes_with_a_writer_folder_that_cannot_be_read_refuses_before_it_asks_the_daemon() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::path::Path::new("/tmp").join(format!("stash-delete-count-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        std::fs::set_permissions(home.control_root(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let terminal = home.mount_dir("team").join("writers/memory/terminal");
        std::fs::create_dir_all(&terminal).unwrap();
        std::fs::write(terminal.join("s-1-0-0.json"), b"{}").unwrap();
        let sink = terminal.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&sink, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&sink).is_ok() {
            tracing::info!("skipping: root reads a folder with mode 000");
            std::fs::set_permissions(&sink, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::remove_dir_all(&root).unwrap();
            return;
        }
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let daemon = fake_daemon(
            &home,
            stop.clone(),
            MountState::Ready,
            stash_daemon::control::ControlResponse::Deleted {
                attached: Vec::new(),
            },
        );

        let outcome = run_inner(args(true, false), &home);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(std::os::unix::net::UnixStream::connect(
            home.control_socket(),
        ));
        let asked = daemon.join().unwrap();
        std::fs::set_permissions(&sink, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        let error = outcome.expect_err("a folder that cannot be read is not an empty queue");
        assert!(error.contains("could not count"), "{error}");
        assert!(asked.is_empty(), "the daemon got {asked:?}");
    }

    #[test]
    fn a_mount_with_no_writer_has_no_unsent_write_even_with_an_unread_transcript() {
        let root = std::path::Path::new("/tmp")
            .join(format!("stash-delete-no-writer-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        let folder = home.mount_dir("team");
        std::fs::create_dir_all(folder.join("streams/s-1")).unwrap();
        let config = format!(
            "version = 1\nmount_point = {:?}\n\n[sources.memory]\nkind = \"agentcore-memory\"\narn = \
             \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-AbCdEfGh12\"\nauth = {{ sigv4 = {{}} }}\n",
            root.join("mnt").display().to_string()
        );
        std::fs::write(folder.join("config.toml"), config).unwrap();
        let transcript = root.join("s-1.jsonl");
        std::fs::write(&transcript, b"{\"type\":\"user\"}\n").unwrap();
        let source = serde_json::json!({"harness": "claude", "transcript": transcript});
        std::fs::write(
            folder.join("streams/s-1/transcript.json"),
            source.to_string(),
        )
        .unwrap();

        let unsent = count_unsent(&home, "team");
        std::fs::remove_dir_all(&root).unwrap();

        assert_eq!(
            unsent,
            Ok(UnsentWrites::default()),
            "no source sends the turn, so the prompt names no write"
        );
    }

    #[test]
    fn a_mount_with_no_writer_still_counts_a_group_that_an_old_writer_left_in_terminal() {
        let root = std::path::Path::new("/tmp")
            .join(format!("stash-delete-old-writer-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        let folder = home.mount_dir("team");
        std::fs::create_dir_all(folder.join("writers/old/terminal")).unwrap();
        let config = format!(
            "version = 1\nmount_point = {:?}\n\n[sources.memory]\nkind = \"agentcore-memory\"\narn = \
             \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-AbCdEfGh12\"\nauth = {{ sigv4 = {{}} }}\n",
            root.join("mnt").display().to_string()
        );
        std::fs::write(folder.join("config.toml"), config).unwrap();
        std::fs::write(folder.join("writers/old/terminal/s-1-0-0.json"), b"{}").unwrap();

        let unsent = count_unsent(&home, "team");
        std::fs::remove_dir_all(&root).unwrap();

        assert_eq!(
            unsent.map(|unsent| unsent.terminal),
            Ok(1),
            "the config no longer names the writer, but its refused group is still unsent"
        );
    }

    #[test]
    fn the_prompt_names_the_unsent_writes_and_redrive() {
        let text = prompt("team", Path::new("/mnt/team"), &FAILED);
        assert_eq!(
            text,
            "Mount \"team\" has unsent writes that will be discarded:\n  \
             1 refused by the store (waiting for redrive)\n\
             Run `stash redrive team` first to try sending them again.\n\
             Warning: the delete removes every file in /mnt/team, also each file that Stash \
             did not write.\n\
             Delete \"team\" and discard them? [y/N] "
        );
        let plain = prompt("team", Path::new("/mnt/team"), &UnsentWrites::default());
        assert_eq!(
            plain,
            "Delete mount \"team\" and remove its data, with its files in /mnt/team?\n\
             Warning: the delete removes every file in /mnt/team, also each file that Stash \
             did not write.\n\
             Continue? [y/N] "
        );
    }

    #[test]
    fn a_mount_whose_stored_config_no_longer_parses_counts_its_unsent_writes() {
        let root =
            std::path::Path::new("/tmp").join(format!("stash-delete-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::new(root.join("data")).unwrap();
        let config = home.mount_config_file("team");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            "version = 1\nmount_point = \"/tmp/stash-delete-old-mnt\"\n\n[local]\n",
        )
        .unwrap();
        let terminal = home.mount_dir("team").join("writers/memory/terminal");
        std::fs::create_dir_all(&terminal).unwrap();
        std::fs::write(terminal.join("s-1-0-0.json"), b"{}").unwrap();

        let unsent = count_unsent(&home, "team");

        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(unsent.map(|unsent| unsent.terminal), Ok(1));
    }

    #[test]
    fn a_refused_delete_of_a_mount_whose_writers_are_not_known_says_its_sends_cannot_be_confirmed()
    {
        use std::os::unix::fs::PermissionsExt;

        let root = std::path::Path::new("/tmp")
            .join(format!("stash-delete-unparsed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        std::fs::set_permissions(home.control_root(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let config = home.mount_config_file("team");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            "version = 1\nmount_point = \"/projection\"\n\n\
             [sources.memory]\n\
             kind = \"agentcore-memory\"\n\
             arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-abcdefghij\"\n\
             auth = { sigv4 = {} }\n\
             write.trajectory.actor = \"${actorId}\"\n",
        )
        .unwrap();

        // A mount that waits for `bind` shows `pending_config_resolution`.
        let pending = refused_delete(&home, MountState::PendingConfigResolution);
        std::fs::write(
            &config,
            "version = 1\nmount_point = \"/projection\"\n\n[local]\n",
        )
        .unwrap();
        let unparsed = refused_delete(&home, MountState::Failed);
        std::fs::remove_file(&config).unwrap();
        let gone = refused_delete(&home, MountState::Failed);
        std::fs::remove_dir_all(&root).unwrap();

        let refusal: Result<(), String> = Err(
            "mount \"team\" has 2 record(s) that Stash cannot confirm were sent, because \
             Stash does not know the writers of the mount. The mount was not deleted. Pass \
             --force to discard them"
                .into(),
        );
        assert_eq!(pending, refusal, "a config that waits for `bind`");
        assert_eq!(unparsed, refusal, "a config that does not parse");
        assert_eq!(gone, refusal, "a config that is gone");
    }

    #[test]
    fn a_refused_delete_of_a_ready_or_starting_mount_knows_its_writers_without_a_config_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::path::Path::new("/tmp")
            .join(format!("stash-delete-serving-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        std::fs::set_permissions(home.control_root(), std::fs::Permissions::from_mode(0o700))
            .unwrap();

        let outcomes = [MountState::Starting, MountState::Ready]
            .map(|state| (state, refused_delete(&home, state)));
        std::fs::remove_dir_all(&root).unwrap();

        for (state, outcome) in outcomes {
            assert_eq!(
                outcome,
                Err(
                    "mount \"team\" still has 2 write(s) that were not sent, so it was not \
                     deleted. Make sure that the mount is serving (`stash status team`) so \
                     that it sends them, then delete it again, or pass --force to discard them"
                        .into()
                ),
                "a {state} mount"
            );
        }
    }

    #[test]
    fn a_refused_delete_leaves_the_hooks_and_steering_of_each_workspace() {
        use crate::harness::{Place, add_hooks, files};
        use stash_daemon::control::ControlResponse;
        use stash_daemon::workspace::{STEERING_BEGIN, STEERING_END};
        use stash_sync::Harness;
        use std::os::unix::fs::PermissionsExt;

        let root = std::path::Path::new("/tmp")
            .join(format!("stash-delete-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        std::fs::set_permissions(home.control_root(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        std::fs::create_dir_all(root.join("workspace/.claude")).unwrap();
        let workspace = std::fs::canonicalize(root.join("workspace")).unwrap();
        let steering = workspace.join("CLAUDE.md");
        let steering_text = format!("mine\n{STEERING_BEGIN}\nowned\n{STEERING_END}\n");
        std::fs::write(&steering, &steering_text).unwrap();
        let settings = workspace.join(".claude/settings.local.json");
        let target = files(Harness::Claude, Place::Workspace(&workspace)).unwrap();
        add_hooks(&target, &crate::commands::stash_binary().unwrap(), "team").unwrap();
        let settings_text = std::fs::read_to_string(&settings).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let daemon = fake_daemon(
            &home,
            stop.clone(),
            MountState::Ready,
            ControlResponse::DeleteRefused {
                unsent: UnsentWrites {
                    queued: 1,
                    ..UnsentWrites::default()
                },
            },
        );

        let outcome = run_inner(args(true, false), &home);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(std::os::unix::net::UnixStream::connect(
            home.control_socket(),
        ));
        let asked = daemon.join().unwrap();

        let error = outcome.expect_err("the daemon refused the delete");
        assert!(error.contains("not deleted"), "{error}");
        assert!(error.contains("--force"), "{error}");
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(std::fs::read_to_string(&steering).unwrap(), steering_text);
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), settings_text);
        std::fs::remove_dir_all(root).unwrap();
    }
}
