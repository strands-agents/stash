//! The Stash daemon process: it takes the process lock, binds the control
//! socket, and serves until asked to stop.

use std::fs::File;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use stash_telemetry::Recorders;
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

use crate::control::ControlServer;
use crate::home::StashHome;
use crate::mount;
use crate::registry::RegistryActor;
use crate::state::DaemonState;
use crate::usage_analytics::Environment;
use crate::usage_ping;

/// Run the daemon of `home`. `recorders` is the map that the metrics layer of
/// the process reads; the daemon puts the recorder of each mount in it.
pub fn run(home: StashHome, recorders: Recorders) -> i32 {
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("failed to build tokio runtime: {e}");
            return 1;
        }
    };
    rt.block_on(serve(home, recorders))
}

async fn serve(home: StashHome, recorders: Recorders) -> i32 {
    // Validate data root and control root
    if let Err(e) = home.prepare_data_root() {
        tracing::error!(
            "could not prepare Stash data root {}: {e}",
            home.root().display()
        );
        return 1;
    }
    if let Err(e) = home.prepare_control_root() {
        tracing::error!(
            "could not prepare Stash control root {}: {e}",
            home.control_root().display()
        );
        return 1;
    }

    // Take the process lock and control lock for the entire lifecycle of the daemon
    let process_lock = match home.take_daemon_lock() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            tracing::info!("another stash daemon is already running; nothing to do");
            return 0;
        }
        Err(e) => {
            tracing::error!("could not take the daemon lock: {e}");
            return 1;
        }
    };
    let control_lock = match home.take_control_lock() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            tracing::error!(
                "the control root {} is in use by the daemon of another data root; \
                 use the running daemon and add another mount",
                home.control_root().display()
            );
            return 1;
        }
        Err(e) => {
            tracing::error!("could not take the control lock: {e}");
            return 1;
        }
    };
    home.record_pid();
    let control_root_lock = home
        .lock_control_root_directory()
        .inspect_err(|error| {
            tracing::warn!(
                "could not lock the control root {}: {error}",
                home.control_root().display()
            );
        })
        .ok();

    // An unreadable state fails the daemon: an empty one would forget each
    // mount and each attach.
    let state = match DaemonState::load(&home) {
        Ok(state) => state,
        Err(error) => {
            tracing::error!("{error}");
            return 1;
        }
    };

    // Bind control socket
    let control_socket_path = home.control_socket();
    let listener = match bind_socket(&control_socket_path) {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!(
                "could not bind the control socket {}: {e}",
                control_socket_path.display()
            );
            return 1;
        }
    };

    tracing::info!("daemon listening on {}", control_socket_path.display());
    home.record_control_root();

    // The `Shutdown` command and SIGTERM cancel it. SIGKILL ends the process
    // as a crash does, and the next daemon restores from disk either way.
    let stop = CancellationToken::new();
    stop_on_sigterm(stop.clone());

    run_tasks(&home, state, recorders, listener, stop).await;

    clean_up_control_root(&home, control_root_lock);
    drop(control_lock);
    drop(process_lock);
    0
}

async fn run_tasks(
    home: &StashHome,
    state: DaemonState,
    recorders: Recorders,
    listener: UnixListener,
    stop: CancellationToken,
) {
    let (registry, registry_actor) = RegistryActor::new(
        home.clone(),
        state,
        mount::start_sources,
        recorders,
        Environment::of_process(),
        stop.clone(),
    );
    let registry_task = tokio::spawn(registry_actor.run());
    let analytics_task = tokio::spawn(usage_ping::run(registry.clone(), stop.clone()));
    let control_task = tokio::spawn(ControlServer::new(listener, registry).run(stop.clone()));

    stop.cancelled().await;
    tracing::info!("shutdown requested; stopping the daemon");

    // Drain the registry, the control server, and the usage analytics
    if let Err(error) = registry_task.await {
        tracing::error!("the registry failed during shutdown: {error}");
    }
    if let Err(error) = control_task.await {
        tracing::error!("control server task failed during shutdown: {error}");
    }
    if let Err(error) = analytics_task.await {
        tracing::error!("the usage analytics task failed during shutdown: {error}");
    }
}

/// Remove the record, then the control root: its socket, its lock, and the
/// folder.
fn clean_up_control_root(home: &StashHome, control_root_lock: Option<File>) {
    home.forget_control_root();
    drop(control_root_lock);
    match home.cleanup_control_root_as_daemon() {
        Ok(true) => tracing::debug!(
            "removed Stash control root {}",
            home.control_root().display()
        ),
        Ok(false) => tracing::debug!(
            "left Stash control root {} because it is in use or contains unknown files",
            home.control_root().display()
        ),
        Err(error) => tracing::warn!(
            "could not remove Stash root directory {}: {error}",
            home.control_root().display()
        ),
    }
}

/// Cancel `stop` on SIGTERM, which `kill` and `stash daemon stop` send.
fn stop_on_sigterm(stop: CancellationToken) {
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => {
            tokio::spawn(async move {
                if terminate.recv().await.is_some() {
                    tracing::info!("SIGTERM received");
                    stop.cancel();
                }
            });
        }
        Err(error) => tracing::warn!("could not handle SIGTERM: {error}"),
    }
}

fn bind_socket(path: &Path) -> io::Result<UnixListener> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}
