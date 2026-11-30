//! What `stash create` prints for the harnesses of a config.

mod binary;
mod common;
mod scratch;

use std::fs;
use std::io;

use common::run_local;
use scratch::Removed;

#[test]
fn a_create_for_codex_prints_no_codex_step() -> io::Result<()> {
    let state = common::scratch_dir();
    let _removed_at_the_end = Removed(state.clone());
    fs::create_dir_all(&state)?;
    let config = state.join("stash.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\nharnesses = [\"codex\"]\n",
            state.join("mnt").display().to_string()
        ),
    )?;
    let config = config.display().to_string();

    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let (code, created) = run_local(&state, &["create", "demo", "--config", &config])?;
    let (stopped, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(stopped, 0, "daemon stop failed:\n{text}");

    assert_eq!(code, 0, "create failed:\n{created}");
    assert!(
        !created.contains("unix_sockets") && !created.contains("control.sock"),
        "create printed a Codex step:\n{created}"
    );
    Ok(())
}
