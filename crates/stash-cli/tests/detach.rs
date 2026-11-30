//! What `stash detach` prints and how it exits, against a real daemon.

mod binary;
mod common;

use std::fs;
use std::io;

use common::{local_command, output_text, run_local, scratch_dir};

#[test]
fn detach_of_a_missing_directory_fails_and_says_that_detach_takes_a_directory() -> io::Result<()> {
    let state = scratch_dir();
    fs::create_dir_all(&state)?;
    let missing = state.join("nosuchdir");

    let (code, text) = run_local(&state, &["detach", &missing.to_string_lossy()])?;

    assert_eq!(code, 1, "{text}");
    assert!(text.contains("no such directory:"), "{text}");
    assert!(
        text.contains("to remove a mount, use `stash delete`"),
        "{text}"
    );
    assert!(!text.contains("Detached"), "{text}");
    let _ = fs::remove_dir_all(&state);
    Ok(())
}

#[test]
fn detach_of_a_directory_that_was_never_attached_says_so_and_changes_nothing() -> io::Result<()> {
    let state = scratch_dir();
    let never = state.join("never");
    fs::create_dir_all(never.join(".claude"))?;
    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");

    let (code, named) = run_local(&state, &["detach", &never.to_string_lossy()])?;
    let control = state.join("control");
    let here = local_command(&state, &[("STASH_CONTROL_ROOT", &control)])
        .arg("detach")
        .current_dir(&never)
        .output()?;
    let left = fs::read_dir(&never)?.count();
    let _ = run_local(&state, &["daemon", "stop"]);
    let _ = fs::remove_dir_all(&state);

    assert_eq!(code, 0, "{named}");
    assert!(named.contains("not attached"), "{named}");
    assert!(named.contains("run `stash status <mount>`"), "{named}");
    assert!(!named.contains("Detached"), "{named}");
    let here_text = output_text(&here);
    assert_eq!(here.status.code(), Some(0), "{here_text}");
    assert!(
        here_text.contains("not attached"),
        "with no directory, detach takes the current one: {here_text}"
    );
    assert_eq!(
        left, 1,
        "detach changed nothing, and the empty .claude of the user stays"
    );
    Ok(())
}

#[test]
fn detach_of_a_workspace_folder_that_was_removed_forgets_its_route() -> io::Result<()> {
    let state = scratch_dir();
    let workspace = state.join("proj");
    fs::create_dir_all(&workspace)?;
    let config = state.join("m.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\nharnesses = [\"claude\"]\n",
            state.join("mnt")
        ),
    )?;
    let workspace = fs::canonicalize(&workspace)?;
    let path = workspace.to_string_lossy().to_string();

    let (code, text) = run_local(
        &state,
        &["create", "m", "--config", &config.to_string_lossy()],
    )?;
    assert_eq!(code, 0, "create failed:\n{text}");
    let (code, text) = run_local(&state, &["attach", "m", &path])?;
    assert_eq!(code, 0, "attach failed:\n{text}");
    let (_, attached) = run_local(&state, &["status", "m"])?;
    fs::remove_dir_all(&workspace)?;
    let (code, detached) = run_local(&state, &["detach", &path])?;
    let (_, after) = run_local(&state, &["status", "m"])?;
    let _ = run_local(&state, &["daemon", "stop"]);
    let _ = fs::remove_dir_all(&state);

    assert!(attached.contains(&path), "{attached}");
    assert_eq!(code, 1, "{detached}");
    assert!(detached.contains("no such directory:"), "{detached}");
    assert!(
        !after.contains(&path),
        "the route of the removed folder is gone:\n{after}"
    );
    Ok(())
}

#[test]
fn detach_that_removes_nothing_and_cannot_read_a_hook_file_fails() -> io::Result<()> {
    let state = scratch_dir();
    let folder = state.join("broken");
    fs::create_dir_all(folder.join(".claude"))?;
    fs::write(folder.join(".claude/settings.local.json"), "not json")?;
    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");

    let (code, text) = run_local(&state, &["detach", &folder.to_string_lossy()])?;
    let _ = run_local(&state, &["daemon", "stop"]);
    let _ = fs::remove_dir_all(&state);

    assert_eq!(code, 1, "{text}");
    assert!(text.contains("could not detach"), "{text}");
    Ok(())
}
