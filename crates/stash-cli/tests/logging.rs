//! The log of the binary when stderr is not a terminal: the file style, and the
//! level that `RUST_LOG` and `--log-level` choose.

mod binary;
mod scratch;

use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A new folder, with a short path because a control socket path has a length
/// limit, and a guard that removes it when the test ends.
fn scratch() -> (PathBuf, scratch::Removed) {
    let path = PathBuf::from(format!(
        "/tmp/ctxl-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    (path.clone(), scratch::Removed(path))
}

fn await_control_socket(path: &std::path::Path) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "{} did not appear after 10s",
                path.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// A hook with a payload that is not JSON: it logs why at the `error` level.
fn failing_hook(args: &[&str], rust_log: Option<&str>) -> io::Result<Output> {
    let (root, _removed) = scratch();
    let mut command = binary::stash_command();
    command
        .args(args)
        .args([
            "hook", "--event", "turn-end", "--source", "kiro", "--name", "team",
        ])
        .env("STASH_DATA_ROOT", root.join("data"))
        .env("STASH_CONTROL_ROOT", root.join("control"))
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(spec) = rust_log {
        command.env("RUST_LOG", spec);
    }
    let mut child = command.spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("stdin is not piped"))?
        .write_all(b"not json")?;
    child.wait_with_output()
}

#[test]
fn a_log_that_is_not_a_terminal_has_the_time_the_level_and_no_style_code() -> io::Result<()> {
    let out = failing_hook(&[], None)?;
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(stderr.contains("ERROR"), "{stderr}");
    assert!(stderr.contains("payload is not valid JSON"), "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    assert!(stderr.starts_with(|c: char| c.is_ascii_digit()), "{stderr}");
    Ok(())
}

/// `ls` with no daemon logs one `debug` line.
fn ls(args: &[&str], rust_log: Option<&str>) -> io::Result<Output> {
    let (root, _removed) = scratch();
    let mut command = binary::stash_command();
    command
        .args(args)
        .arg("ls")
        .env("STASH_DATA_ROOT", root.join("data"))
        .env("STASH_CONTROL_ROOT", root.join("control"))
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .env_remove("RUST_LOG");
    if let Some(spec) = rust_log {
        command.env("RUST_LOG", spec);
    }
    command.output()
}

#[test]
fn rust_log_overrides_the_level_flag() -> io::Result<()> {
    let flag = ls(&["--log-level", "error"], None)?;
    let wider = ls(&["--log-level", "error"], Some("debug"))?;
    let silenced = failing_hook(&["--log-level", "error"], Some("off"))?;
    let by_target = failing_hook(&[], Some("warn,stash=error"))?;

    assert!(!String::from_utf8_lossy(&flag.stderr).contains("no daemon at"));
    assert!(
        String::from_utf8_lossy(&wider.stderr).contains("no daemon at"),
        "RUST_LOG=debug is wider than --log-level error: {}",
        String::from_utf8_lossy(&wider.stderr)
    );
    assert!(
        silenced.stderr.is_empty(),
        "RUST_LOG=off wins over the flag"
    );
    assert!(String::from_utf8_lossy(&by_target.stderr).contains("payload is not valid JSON"));
    Ok(())
}

#[test]
fn a_log_level_that_is_not_a_level_or_a_filter_exits_1_and_names_the_values() -> io::Result<()> {
    let out = ls(&["--log-level", "bogus"], None)?;
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "\"bogus\" is not a log level: use error, warn, info, debug, trace, off, \
             or a filter such as stash=debug,warn"
        ),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn a_rust_log_that_does_not_parse_gets_one_warning_and_the_flag_level() -> io::Result<()> {
    let out = failing_hook(&[], Some("=["))?;
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(stderr.matches("warning: RUST_LOG").count(), 1, "{stderr}");
    assert!(stderr.contains("payload is not valid JSON"), "{stderr}");
    Ok(())
}

#[test]
fn the_background_daemon_keeps_fourteen_daily_logs() -> io::Result<()> {
    let (root, _removed) = scratch();
    let data = root.join("data");
    let control = root.join("control");
    let logs = data.join("logs/daemon");
    std::fs::create_dir_all(&logs)?;
    std::fs::set_permissions(data.join("logs"), std::fs::Permissions::from_mode(0o700))?;
    std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o700))?;
    for age in 0..15 {
        let at = SystemTime::now()
            .checked_sub(Duration::from_secs(age * 24 * 60 * 60))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        std::fs::write(
            stash_persistence::DailyLog::path_for_time(&logs, at),
            b"old\n",
        )?;
    }

    let start = binary::stash_command()
        .args(["daemon", "start"])
        .env("STASH_DATA_ROOT", &data)
        .env("STASH_CONTROL_ROOT", &control)
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .output()?;
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let stop = binary::stash_command()
        .args(["daemon", "stop"])
        .env("STASH_DATA_ROOT", &data)
        .env("STASH_CONTROL_ROOT", &control)
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .output()?;
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );

    let files: Vec<_> = std::fs::read_dir(&logs)?.collect();
    assert_eq!(files.len(), 14);
    let active = std::fs::read_to_string(stash_persistence::DailyLog::current_path(&logs))?;
    assert!(active.contains("daemon listening"), "{active}");
    assert!(active.contains("shutdown requested"), "{active}");
    Ok(())
}

#[test]
fn a_daemon_log_setup_failure_does_not_block_startup() -> io::Result<()> {
    let (root, _removed) = scratch();
    let data = root.join("data");
    let control = root.join("control");
    std::fs::create_dir_all(&data)?;
    std::fs::write(data.join("logs"), b"blocks the optional log directory")?;

    let start = binary::stash_command()
        .args(["daemon", "start"])
        .env("STASH_DATA_ROOT", &data)
        .env("STASH_CONTROL_ROOT", &control)
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .output()?;
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let diagnostic = std::fs::read_to_string(control.join("daemon.stderr"))?;
    assert!(
        diagnostic.contains("could not write daemon log"),
        "{diagnostic}"
    );

    let stop = binary::stash_command()
        .args(["daemon", "stop"])
        .env("STASH_DATA_ROOT", &data)
        .env("STASH_CONTROL_ROOT", &control)
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .output()?;

    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert_eq!(
        std::fs::read(data.join("logs"))?,
        b"blocks the optional log directory"
    );
    Ok(())
}

#[test]
fn the_daemon_uses_the_log_inside_its_resolved_data_root() -> io::Result<()> {
    let (root, _removed) = scratch();
    let data = root.join("data");
    let control = root.join("control");
    let other = root.join("other.log");
    std::fs::create_dir_all(&data)?;

    let mut daemon = binary::stash_command()
        .args(["daemon", "run"])
        .env("STASH_DATA_ROOT", &data)
        .env("STASH_CONTROL_ROOT", &control)
        .env("_STASH_DAEMON_LOG_PATH", &other)
        .spawn()?;
    await_control_socket(&control.join("control.sock"))?;

    let stop = binary::stash_command()
        .args(["daemon", "stop"])
        .env("STASH_DATA_ROOT", &data)
        .env("STASH_CONTROL_ROOT", &control)
        .output()?;
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(daemon.wait()?.success());

    let active = std::fs::read_to_string(stash_persistence::DailyLog::current_path(
        &data.join("logs/daemon"),
    ))?;
    assert!(active.contains("daemon listening"), "{active}");
    assert!(!other.exists());
    Ok(())
}

#[test]
fn a_bad_control_record_is_warned_about_during_root_resolution() -> io::Result<()> {
    let (root, _removed) = scratch();
    let data = root.join("data");
    std::fs::create_dir_all(&data)?;
    std::fs::write(data.join("daemon.control"), b"not json")?;

    let output = binary::stash_command()
        .arg("ls")
        .env("STASH_DATA_ROOT", &data)
        .env_remove("STASH_CONTROL_ROOT")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("ignoring"), "{stderr}");
    assert!(stderr.contains("daemon.control"), "{stderr}");
    Ok(())
}
