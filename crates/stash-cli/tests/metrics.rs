//! The daemon process installs the metrics layer: a mount that serves leaves
//! `metrics.jsonl` with the operations that it served.

mod binary;
mod common;
mod ready;
mod scratch;

use std::fs;
use std::io;

use common::run_local;
use scratch::Removed;

#[test]
fn a_mount_of_the_daemon_process_writes_its_metrics_file() -> io::Result<()> {
    let state = common::scratch_dir();
    let _removed_at_the_end = Removed(state.clone());
    fs::create_dir_all(&state)?;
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
    // The local store has no search, and the search is still an operation.
    run_local(
        &state,
        &["search", "demo", "hello", "--path", "/local/local"],
    )?;
    let (code, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");

    let file = state.join("data/mounts/demo/metrics/metrics.jsonl");
    let lines = fs::read_to_string(&file)?;
    assert!(
        lines.contains("stash.operation.requests"),
        "the stop writes the last snapshot with the search: {lines:?}"
    );
    Ok(())
}

#[test]
fn a_metrics_setup_failure_does_not_block_the_mount_or_search_log() -> io::Result<()> {
    let state = common::scratch_dir();
    let _removed_at_the_end = Removed(state.clone());
    fs::create_dir_all(&state)?;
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
    let (code, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");

    let mount = state.join("data/mounts/demo");
    let metrics = mount.join("metrics");
    if metrics.exists() {
        fs::remove_dir_all(&metrics)?;
    }
    fs::write(&metrics, b"blocks the optional metrics directory")?;

    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(
        code, 0,
        "daemon restore failed because metrics were unavailable:\n{text}"
    );
    ready::await_ready(|args| run_local(&state, args), "demo")?;
    let (code, text) = run_local(
        &state,
        &["search", "demo", "still served", "--path", "/local/local"],
    )?;
    assert_eq!(code, 0, "search failed:\n{text}");
    let (code, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");

    assert_eq!(fs::read(metrics)?, b"blocks the optional metrics directory");
    let search = stash_persistence::DailyLog::current_path(&mount.join("logs/search"));
    assert!(
        fs::read_to_string(search)?.contains("query=\"still served\""),
        "a metrics failure disabled the independent search log"
    );
    Ok(())
}
