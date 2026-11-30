//! The confirmation of `stash delete`, answered through a pseudo-terminal.

mod binary;
mod common;
mod pty;

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{run_local, scratch_dir};

/// A delete with no terminal to ask on, and no `--yes`, refuses, and the mount
/// stays.
#[test]
fn a_delete_with_no_terminal_and_no_yes_refuses_and_keeps_the_mount() -> io::Result<()> {
    let root = Root::new()?;
    create(&root.0)?;

    let (code, text) = run_local(&root.0, &["delete", "team"])?;

    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains("confirmation requires a terminal; pass --yes to delete"),
        "{text}"
    );
    assert_status(&root.0, 0)?;
    Ok(())
}

/// A delete asks before it deletes, says that the files and the data stay, and
/// a `n` keeps the mount.
#[test]
fn a_delete_that_the_user_declines_keeps_the_mount() -> io::Result<()> {
    let root = Root::new()?;
    create(&root.0)?;

    let mut delete = pty::Wizard::start(&["delete", "team"], &root.0)?;
    delete.answer("Continue? [y/N]", b"n\r")?;
    let code = delete.finished()?;

    let screen = delete.screen().to_string();
    assert_eq!(code, 0, "{screen}");
    assert!(
        screen.contains("Delete mount \"team\"? Its files in ")
            && screen.contains("and its data stay"),
        "{screen}"
    );
    assert!(!screen.contains("Deleted"), "{screen}");
    assert_status(&root.0, 0)?;
    Ok(())
}

/// A delete with `--remove-data` warns that it removes each file of the mount
/// point, and a `y` deletes the mount and its data.
#[test]
fn a_delete_with_remove_data_that_the_user_confirms_warns_and_removes_the_mount_and_its_data()
-> io::Result<()> {
    let root = Root::new()?;
    create(&root.0)?;
    let data = root.0.join("data/mounts/team");
    assert!(data.is_dir(), "the mount has data before the delete");

    let mut delete = pty::Wizard::start(&["delete", "team", "--remove-data"], &root.0)?;
    delete.answer("Continue? [y/N]", b"y\r")?;
    let code = delete.finished()?;

    let screen = delete.screen().to_string();
    assert_eq!(code, 0, "{screen}");
    assert!(
        screen.contains("Delete mount \"team\" and remove its data")
            && screen.contains("Warning: the delete removes every file in ")
            && screen.contains("Deleted \"team\""),
        "{screen}"
    );
    assert!(!data.exists(), "the data of the mount stayed");
    assert_status(&root.0, 1)?;
    Ok(())
}

/// `stash status team` exits `code`: 0 while the mount exists, 1 once it does
/// not.
fn assert_status(root: &Path, code: i32) -> io::Result<()> {
    let (exit, text) = run_local(root, &["status", "team"])?;
    assert_eq!(exit, code, "{text}");
    Ok(())
}

/// Make the mount `team`, which waits for `bind`, so the daemon runs and the
/// mount makes no backend.
fn create(root: &Path) -> io::Result<()> {
    let config = root.join("team.toml");
    std::fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\nharnesses = [\"claude\"]\n\n\
             [sources.memory]\nkind = \"agentcore-memory\"\n\
             arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij\"\n\
             auth = {{ sigv4 = {{}} }}\nwrite.trajectory.actor = \"${{actorId}}\"\n",
            root.join("mnt").display().to_string()
        ),
    )?;
    let (code, text) = run_local(
        root,
        &["create", "team", "--config", &config.display().to_string()],
    )?;
    assert_eq!(code, 0, "{text}");
    Ok(())
}

/// A scratch root whose control directory has the mode that a control root
/// needs. Its drop stops the daemon of the root and removes the root, also
/// when the test fails.
struct Root(std::path::PathBuf);

impl Root {
    fn new() -> io::Result<Root> {
        let root = scratch_dir();
        std::fs::create_dir_all(root.join("control"))?;
        std::fs::set_permissions(root.join("control"), std::fs::Permissions::from_mode(0o700))?;
        Ok(Root(root))
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = run_local(&self.0, &["daemon", "stop"]);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
