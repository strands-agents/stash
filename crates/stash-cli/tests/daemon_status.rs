mod binary;
mod common;
mod scratch;

use std::fs;
use std::io;
use std::path::Path;

use common::{run_local, run_local_with, scratch_dir};

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
}

fn first_keys(text: &str) -> Vec<&str> {
    text.lines()
        .take(3)
        .filter_map(|line| line.split_once(": ").map(|(key, _)| key))
        .collect()
}

const FIRST_KEYS: [&str; 3] = ["data_root", "control_root", "control_socket"];

#[test]
fn daemon_status_prints_the_data_root_and_the_control_root_whether_or_not_the_daemon_runs()
-> io::Result<()> {
    let state = scratch_dir();
    fs::create_dir_all(&state)?;
    let data_root = fs::canonicalize(&state)?.join("data");

    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");

    let (code, running) = run_local(&state, &["daemon", "status"])?;
    assert_eq!(code, 0, "daemon status failed:\n{running}");
    assert_eq!(first_keys(&running), FIRST_KEYS, "{running}");
    assert_eq!(field(&running, "daemon"), Some("running"), "{running}");
    assert_eq!(
        field(&running, "data_root").map(Path::new),
        Some(data_root.as_path()),
        "{running}"
    );
    let control_root = field(&running, "control_root")
        .map(Path::new)
        .ok_or_else(|| io::Error::other(format!("no control_root line:\n{running}")))?;
    let socket = control_root.join("control.sock");
    assert!(
        socket.exists(),
        "the printed control root has no socket:\n{running}"
    );
    assert_eq!(
        field(&running, "control_socket").map(Path::new),
        Some(socket.as_path()),
        "{running}"
    );

    let (code, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");

    let (code, stopped) = run_local(&state, &["daemon", "status"])?;
    assert_eq!(code, 0, "daemon status failed:\n{stopped}");
    assert_eq!(first_keys(&stopped), FIRST_KEYS, "{stopped}");
    assert_eq!(field(&stopped, "daemon"), Some("not running"), "{stopped}");
    assert_eq!(
        field(&stopped, "data_root").map(Path::new),
        Some(data_root.as_path()),
        "{stopped}"
    );
    assert_eq!(
        field(&stopped, "control_root").map(Path::new),
        Some(control_root),
        "{stopped}"
    );

    fs::remove_dir_all(state)?;
    Ok(())
}

#[test]
fn daemon_status_prints_the_version_of_the_daemon_and_whether_usage_analytics_is_on()
-> io::Result<()> {
    let state = scratch_dir();
    fs::create_dir_all(&state)?;
    let control = state.join("control");
    let run = |args: &[&str]| -> io::Result<(i32, String)> {
        let output = common::local_command(&state, &[("STASH_CONTROL_ROOT", &control)])
            .env_remove("CI")
            .env_remove("DO_NOT_TRACK")
            .args(args)
            .output()?;
        Ok((
            output.status.code().unwrap_or(-1),
            common::output_text(&output),
        ))
    };

    let (code, text) = run(&["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let (_, on) = run(&["daemon", "status"])?;
    let (code, text) = run(&["usage-analytics", "disable"])?;
    assert_eq!(code, 0, "disable failed:\n{text}");
    let (_, off) = run(&["daemon", "status"])?;
    let _ = run(&["daemon", "stop"]);
    fs::remove_dir_all(state)?;

    assert_eq!(
        field(&on, "version"),
        Some(env!("CARGO_PKG_VERSION")),
        "{on}"
    );
    assert_eq!(field(&on, "usage_analytics"), Some("on"), "{on}");
    assert_eq!(
        field(&off, "usage_analytics"),
        Some("off (disabled)"),
        "{off}"
    );
    Ok(())
}

/// Start the daemon with `daemon_env`, then check that a client with
/// `client_env` reaches it, stops it, and leaves no control root or record.
fn a_client_reaches_and_stops_a_daemon_started_with(
    state: &Path,
    daemon_env: &[(&str, &Path)],
    client_env: &[(&str, &Path)],
) -> io::Result<()> {
    let (code, text) = run_local_with(state, daemon_env, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let (_, started) = run_local_with(state, daemon_env, &["daemon", "status"])?;
    let bound = field(&started, "control_root")
        .map(Path::new)
        .ok_or_else(|| io::Error::other(format!("no control_root line:\n{started}")))?
        .to_path_buf();

    let (code, other) = run_local_with(state, client_env, &["daemon", "status"])?;
    assert_eq!(code, 0, "daemon status failed:\n{other}");
    assert_eq!(field(&other, "daemon"), Some("running"), "{other}");
    assert_eq!(
        field(&other, "control_root").map(Path::new),
        Some(bound.as_path()),
        "{other}"
    );

    let (code, text) = run_local_with(state, client_env, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");
    assert!(
        !bound.exists(),
        "the stop removes the control root that the daemon bound"
    );
    assert!(
        !state.join("data").join("daemon.control").exists(),
        "the daemon removes its record when it stops"
    );
    Ok(())
}

#[test]
fn two_runtime_dirs_reach_one_control_root() -> io::Result<()> {
    let state = scratch_dir();
    let first = state.join("run");
    let second = state.join("other-run");
    fs::create_dir_all(&first)?;
    fs::create_dir_all(&second)?;

    let control = state.join("control");
    a_client_reaches_and_stops_a_daemon_started_with(
        &state,
        &[
            ("XDG_RUNTIME_DIR", &first),
            ("STASH_CONTROL_ROOT", &control),
        ],
        &[
            ("XDG_RUNTIME_DIR", &second),
            ("STASH_CONTROL_ROOT", &control),
        ],
    )?;

    fs::remove_dir_all(state)?;
    Ok(())
}

#[test]
fn one_control_root_rejects_a_second_data_root_at_startup() -> io::Result<()> {
    let first = scratch_dir();
    let second = scratch_dir();
    let control = first.join("control");

    let (first_code, first_text) = run_local_with(
        &first,
        &[("STASH_CONTROL_ROOT", &control)],
        &["daemon", "start"],
    )?;
    assert_eq!(first_code, 0, "first daemon start failed:\n{first_text}");

    let (second_code, second_text) = run_local_with(
        &second,
        &[("STASH_CONTROL_ROOT", &control)],
        &["daemon", "start"],
    )?;

    let (status_code, status_text) = run_local_with(
        &first,
        &[("STASH_CONTROL_ROOT", &control)],
        &["daemon", "status"],
    )?;
    let (stop_code, stop_text) = run_local_with(
        &first,
        &[("STASH_CONTROL_ROOT", &control)],
        &["daemon", "stop"],
    )?;
    fs::remove_dir_all(&first)?;
    if second.exists() {
        fs::remove_dir_all(&second)?;
    }

    assert_eq!(status_code, 0, "first daemon status failed:\n{status_text}");
    assert_eq!(
        field(&status_text, "daemon"),
        Some("running"),
        "{status_text}"
    );
    assert_eq!(stop_code, 0, "first daemon stop failed:\n{stop_text}");
    assert_eq!(
        second_code, 1,
        "second daemon unexpectedly reused the first:\n{second_text}"
    );
    assert!(
        second_text.contains("another data root"),
        "second startup did not explain the conflict:\n{second_text}"
    );
    Ok(())
}

#[test]
fn a_client_without_the_control_root_of_the_daemon_reaches_and_stops_it() -> io::Result<()> {
    let state = scratch_dir();
    // Not under `state`: the temp directory of macOS is so long that its
    // `control.sock` does not fit a socket address.
    let name = state
        .file_name()
        .ok_or_else(|| io::Error::other("the scratch directory has no name"))?;
    let explicit = Path::new("/tmp").join(format!("{}-control", name.to_string_lossy()));
    let _explicit = scratch::Removed(explicit.clone());

    a_client_reaches_and_stops_a_daemon_started_with(
        &state,
        &[("STASH_CONTROL_ROOT", &explicit)],
        &[],
    )?;

    fs::remove_dir_all(state)?;
    Ok(())
}

/// The control root that `daemon status` reports for the daemon of `state`.
fn bound_control_root(state: &Path) -> io::Result<std::path::PathBuf> {
    let (_, text) = run_local(state, &["daemon", "status"])?;
    field(&text, "control_root")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| io::Error::other(format!("no control_root line:\n{text}")))
}

#[test]
fn a_running_daemon_holds_a_shared_lock_on_its_control_root() -> io::Result<()> {
    let state = scratch_dir();
    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let root = bound_control_root(&state)?;

    let directory = fs::File::open(&root)?;
    let exclusive = directory.try_lock();

    let (code, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");
    assert!(
        matches!(exclusive, Err(fs::TryLockError::WouldBlock)),
        "a cleaner of /tmp skips a directory that holds a BSD lock: {exclusive:?}"
    );
    fs::remove_dir_all(state)?;
    Ok(())
}

#[test]
fn daemon_stop_stops_a_daemon_whose_control_socket_is_gone() -> io::Result<()> {
    let state = scratch_dir();
    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    fs::remove_file(bound_control_root(&state)?.join("control.sock"))?;

    let (code, text) = run_local(&state, &["daemon", "stop"])?;

    assert_eq!(code, 0, "daemon stop failed:\n{text}");
    assert!(text.contains("Signaled"), "{text}");
    let (_, status) = run_local(&state, &["daemon", "status"])?;
    assert_eq!(field(&status, "daemon"), Some("not running"), "{status}");
    assert!(
        !state.join("data").join("daemon.control").exists(),
        "SIGTERM stops the daemon as `Shutdown` does, so it removes its record"
    );
    fs::remove_dir_all(state)?;
    Ok(())
}
