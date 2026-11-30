//! `stash search` keeps one line for each search in the folder of its mount,
//! and a search of the local store names the folder to read.

mod binary;
mod common;
mod ready;
mod scratch;

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use common::run_local;
use scratch::Removed;

fn search_with_timeout(state: &std::path::Path, args: &[&str]) -> io::Result<Output> {
    let mut child = binary::stash_command()
        .args(args)
        .env("STASH_DATA_ROOT", state.join("data"))
        .env("STASH_CONTROL_ROOT", state.join("control"))
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .env_remove("XDG_RUNTIME_DIR")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output();
        }
        if Instant::now() >= deadline {
            child.kill()?;
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "search waited for the busy log for more than 5 seconds",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_search_adds_one_line_to_the_search_log_of_its_mount() -> io::Result<()> {
    let state = common::scratch_dir();
    let _removed_at_the_end = Removed(state.clone());
    fs::create_dir_all(&state)?;
    let config = state.join("stash.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\n",
            state.join("mnt").display().to_string()
        ),
    )?;
    let config = config.display().to_string();

    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let (code, text) = run_local(&state, &["create", "demo", "--config", &config])?;
    assert_eq!(code, 0, "create failed:\n{text}");
    ready::await_ready(|args| run_local(&state, args), "demo")?;
    for query in ["first", "second"] {
        let (code, text) = run_local(&state, &["search", "demo", query, "--path", "/local/local"])?;
        assert_eq!(code, 0, "search failed:\n{text}");
    }
    let (code, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");

    let logs = state.join("data/mounts/demo/logs/search");
    let log = stash_persistence::DailyLog::current_path(&logs);
    let lines = fs::read_to_string(&log)?;
    assert_eq!(
        lines.lines().count(),
        2,
        "one line for each search: {lines:?}"
    );
    assert!(
        lines.contains("query=\"first\"") && lines.contains("query=\"second\""),
        "each line names its query: {lines:?}"
    );
    assert_eq!(fs::metadata(&log)?.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[test]
fn a_search_keeps_fourteen_daily_logs() -> io::Result<()> {
    let state = common::scratch_dir();
    let _removed_at_the_end = Removed(state.clone());
    fs::create_dir_all(&state)?;
    let config = state.join("stash.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\n",
            state.join("mnt").display().to_string()
        ),
    )?;
    let config = config.display().to_string();

    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let (code, text) = run_local(&state, &["create", "demo", "--config", &config])?;
    assert_eq!(code, 0, "create failed:\n{text}");
    ready::await_ready(|args| run_local(&state, args), "demo")?;
    let (code, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");

    let logs = state.join("data/mounts/demo/logs/search");
    fs::create_dir_all(&logs)?;
    fs::set_permissions(
        logs.parent()
            .ok_or_else(|| io::Error::other("search log has no parent"))?,
        fs::Permissions::from_mode(0o700),
    )?;
    fs::set_permissions(&logs, fs::Permissions::from_mode(0o700))?;
    for age in 0..15 {
        let at = SystemTime::now()
            .checked_sub(Duration::from_secs(age * 24 * 60 * 60))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        fs::write(
            stash_persistence::DailyLog::path_for_time(&logs, at),
            b"old\n",
        )?;
    }
    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon restart failed:\n{text}");
    ready::await_ready(|args| run_local(&state, args), "demo")?;
    let (code, text) = run_local(
        &state,
        &["search", "demo", "after rollover", "--path", "/local/local"],
    )?;
    assert_eq!(code, 0, "search failed:\n{text}");
    let (code, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");

    let entries: Vec<_> = fs::read_dir(&logs)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    let active = fs::read_to_string(stash_persistence::DailyLog::current_path(&logs))?;
    assert_eq!(entries.len(), 14, "{entries:?}; active={active:?}");
    assert!(active.contains("query=\"after rollover\""), "{active}");
    Ok(())
}

#[test]
fn an_advisory_lock_on_the_search_log_folder_does_not_delay_the_search() -> io::Result<()> {
    let state = common::scratch_dir();
    let _removed_at_the_end = Removed(state.clone());
    fs::create_dir_all(&state)?;
    let config = state.join("stash.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\n",
            state.join("mnt").display().to_string()
        ),
    )?;
    let config = config.display().to_string();

    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let (code, text) = run_local(&state, &["create", "demo", "--config", &config])?;
    assert_eq!(code, 0, "create failed:\n{text}");
    ready::await_ready(|args| run_local(&state, args), "demo")?;

    let logs = state.join("data/mounts/demo/logs/search");
    fs::create_dir_all(&logs)?;
    fs::set_permissions(
        logs.parent()
            .ok_or_else(|| io::Error::other("search log has no parent"))?,
        fs::Permissions::from_mode(0o700),
    )?;
    fs::set_permissions(&logs, fs::Permissions::from_mode(0o700))?;
    let log = stash_persistence::DailyLog::current_path(&logs);
    fs::write(&log, b"before\n")?;
    let folder = File::open(&logs)?;
    folder.lock()?;
    let started = Instant::now();
    let search = search_with_timeout(
        &state,
        &["search", "demo", "busy log", "--path", "/local/local"],
    )?;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "search logging delayed the command for {:?}",
        started.elapsed()
    );
    drop(folder);
    let (code, stop_text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{stop_text}");

    assert!(search.status.success(), "{}", common::output_text(&search));
    let after = fs::read_to_string(&log)?;
    assert!(after.contains("query=\"busy log\""), "{after}");
    Ok(())
}

#[test]
fn a_search_log_setup_failure_does_not_fail_the_search() -> io::Result<()> {
    let state = common::scratch_dir();
    let _removed_at_the_end = Removed(state.clone());
    fs::create_dir_all(&state)?;
    let config = state.join("stash.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\n",
            state.join("mnt").display().to_string()
        ),
    )?;
    let config = config.display().to_string();

    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let (code, text) = run_local(&state, &["create", "demo", "--config", &config])?;
    assert_eq!(code, 0, "create failed:\n{text}");
    ready::await_ready(|args| run_local(&state, args), "demo")?;
    let logs = state.join("data/mounts/demo/logs");
    fs::remove_dir_all(&logs)?;
    fs::write(&logs, b"blocks the optional search log directory")?;

    let (code, text) = run_local(
        &state,
        &["search", "demo", "still served", "--path", "/local/local"],
    )?;
    let (stopped, stop_text) = run_local(&state, &["daemon", "stop"])?;

    assert_eq!(
        code, 0,
        "search failed because its log was unavailable:\n{text}"
    );
    assert!(
        text.contains("search log") && text.contains("could not be opened"),
        "the optional output failure is visible:\n{text}"
    );
    assert_eq!(stopped, 0, "daemon stop failed:\n{stop_text}");
    assert_eq!(fs::read(logs)?, b"blocks the optional search log directory");
    Ok(())
}

#[test]
fn a_search_under_local_exits_0_and_names_local() -> io::Result<()> {
    let state = common::scratch_dir();
    let _removed_at_the_end = Removed(state.clone());
    fs::create_dir_all(state.join("run"))?;
    let mount_point = state.join("mnt");
    let config = state.join("stash.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\n",
            mount_point.display().to_string()
        ),
    )?;
    let config = config.display().to_string();
    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let (code, text) = run_local(&state, &["create", "demo", "--config", &config])?;
    assert_eq!(code, 0, "create failed:\n{text}");
    ready::await_ready(|args| run_local(&state, args), "demo")?;

    let (code, text) = run_local(
        &state,
        &[
            "search",
            "demo",
            "build steps",
            "--path",
            "/local/memories/*",
            "--path",
            "/local/scratchpad",
        ],
    )?;
    let (stopped, stop_text) = run_local(&state, &["daemon", "stop"])?;

    assert_eq!(stopped, 0, "daemon stop failed:\n{stop_text}");
    assert_eq!(code, 0, "{text}");
    let local = format!("ls, cat, or grep {}/local/\n", mount_point.display());
    assert_eq!(text.matches(&local).count(), 2, "{text}");
    Ok(())
}
