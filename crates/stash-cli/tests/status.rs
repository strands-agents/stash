//! What `stash status` prints and how it exits, against a real daemon.

mod binary;
mod common;
mod scratch;

use std::io;

use common::{local_command, run_local, scratch_dir};
use scratch::Removed;

#[test]
fn status_of_a_mount_that_does_not_exist_exits_1_and_says_so_only_on_stderr() -> io::Result<()> {
    let root = scratch_dir();
    let _removed_at_the_end = Removed(root.clone());
    std::fs::create_dir_all(&root)?;
    let control = root.join("control");
    let (code, text) = run_local(&root, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let status = local_command(&root, &[("STASH_CONTROL_ROOT", &control)])
        .args(["status", "nosuch"])
        .output();
    let (code, text) = run_local(&root, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");

    let status = status?;
    let (stdout, stderr) = (
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr),
    );
    assert_eq!(status.status.code(), Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains(r#"mount "nosuch" does not exist"#),
        "{stderr}"
    );
    assert!(stdout.is_empty(), "{stdout}");
    Ok(())
}
