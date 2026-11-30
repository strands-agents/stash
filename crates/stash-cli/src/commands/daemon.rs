use std::time::Duration;

use stash_daemon::{ControlClient, ControlError, home::StashHome};

use crate::bootstrap;
use crate::output::{self, GOOD, WARN, field, outln, state_style};

pub fn start(home: &StashHome) -> i32 {
    super::exit_code("", start_inner(home))
}

fn start_inner(home: &StashHome) -> Result<(), String> {
    let _guard = home.take_command_lock().map_err(|e| e.to_string())?;
    let client =
        ControlClient::new(home.control_socket()).with_request_timeout(Duration::from_secs(1));
    let already_running = bootstrap::start_and_wait(&client, home)?;
    let count = client
        .list_mounts()
        .map_err(|error| error.to_string())?
        .len();
    let verb = if already_running { "Running" } else { "Ready" };
    let plural = if count == 1 { "" } else { "s" };
    output::status(verb, format_args!("daemon with {count} mount{plural}"));
    super::usage_analytics::notice(&client, !already_running);
    Ok(())
}

pub fn stop(home: &StashHome) -> i32 {
    let result = (|| -> Result<(), String> {
        let guard = home.take_command_lock().map_err(|e| e.to_string())?;
        let client =
            ControlClient::new(home.control_socket()).with_request_timeout(Duration::from_secs(1));
        match bootstrap::probe_daemon(&client, home, bootstrap::DAEMON_STARTUP_PROBE_GRACE)? {
            bootstrap::DaemonProbe::Live | bootstrap::DaemonProbe::Stopped => {
                match client.shutdown() {
                    Ok(()) | Err(ControlError::NoDaemon(_)) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            bootstrap::DaemonProbe::Unreachable => {
                let pid = bootstrap::terminate_unreachable_daemon(home)?;
                output::status(
                    "Signaled",
                    format_args!("daemon process {pid}, whose control socket did not answer"),
                );
            }
        }
        bootstrap::wait_stopped(home)?;
        drop(guard);
        if let Err(error) = home.cleanup_control_root() {
            tracing::warn!(
                "could not remove Stash control directory {}: {error}",
                home.control_root().display()
            );
        }
        output::status("Stopped", "daemon");
        Ok(())
    })();
    super::exit_code("", result)
}

/// Report the roots and the daemon's liveness: its control socket, whether it is answering,
/// and — when it is — its version, whether usage analytics is on, and how many
/// mounts it supervises.
pub fn status(home: &StashHome) -> i32 {
    let client =
        ControlClient::new(home.control_socket()).with_request_timeout(Duration::from_secs(1));
    field("data_root", home.root().display());
    field("control_root", home.control_root().display());
    field("control_socket", client.socket().display());
    match bootstrap::probe_daemon(&client, home, bootstrap::DAEMON_STARTUP_PROBE_GRACE) {
        Ok(bootstrap::DaemonProbe::Live) => {}
        Ok(bootstrap::DaemonProbe::Unreachable) => {
            field(
                "daemon",
                format_args!("{WARN}running{WARN:#} (control socket not yet reachable)"),
            );
            tracing::error!("{}", bootstrap::unreachable_daemon_message(home));
            return 1;
        }
        Ok(bootstrap::DaemonProbe::Stopped) => {
            field("daemon", format_args!("{WARN}not running{WARN:#}"));
            return 0;
        }
        Err(error) => {
            tracing::error!("{error}");
            return 1;
        }
    }
    match client.list_mounts() {
        Ok(mounts) => {
            field("daemon", format_args!("{GOOD}running{GOOD:#}"));
            match client.daemon_version() {
                Ok(version) => field("version", version.as_deref().unwrap_or("unknown")),
                Err(error) => field("version", format_args!("unknown ({error})")),
            }
            field("usage_analytics", super::usage_analytics::summary(home));
            field("mounts", mounts.len());
            for mount in &mounts {
                let style = state_style(mount.state);
                outln!(
                    "  {} [{style}{}{style:#}] {}",
                    mount.name,
                    mount.state,
                    mount.mount_point
                );
            }
            0
        }
        Err(error) => {
            // The liveness probe answered but the follow-up did not: report the
            // daemon as running and surface the error rather than claim it dead.
            field("daemon", format_args!("{GOOD}running{GOOD:#}"));
            tracing::error!("{error}");
            1
        }
    }
}
