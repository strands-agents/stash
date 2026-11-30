//! What `stash compact` prints and how it exits, against a real daemon.

mod binary;
mod common;
mod ready;

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{run_local, scratch_dir};

fn new_root() -> io::Result<std::path::PathBuf> {
    let root = scratch_dir();
    std::fs::create_dir_all(root.join("control"))?;
    std::fs::set_permissions(root.join("control"), std::fs::Permissions::from_mode(0o700))?;
    Ok(root)
}

#[test]
fn compact_with_no_daemon_exits_1_and_starts_no_daemon() -> io::Result<()> {
    let root = new_root()?;

    let (code, text) = run_local(&root, &["compact", "team", "--target-percent", "50"])?;

    assert_eq!(code, 1, "{text}");
    assert!(text.contains("the daemon is not running"), "{text}");
    assert!(
        !root.join("data/daemon.lock").exists(),
        "no daemon was started"
    );
    std::fs::remove_dir_all(root)
}

#[test]
fn compact_reports_what_a_serving_mount_holds_and_refuses_an_unknown_mount() -> io::Result<()> {
    let root = new_root()?;
    let config = root.join("stash.toml");
    std::fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\ncache_max_bytes = 10485760\n",
            root.join("mnt").display().to_string()
        ),
    )?;
    let cli = |args: &[&str]| run_local(&root, args);
    let (code, started) = cli(&["daemon", "start"])?;
    assert_eq!(code, 0, "{started}");
    let compacted = serve_and_compact(&root, &config);
    let (code, stopped) = cli(&["daemon", "stop"])?;
    assert_eq!(code, 0, "{stopped}");

    let [
        (by_percent, percent_text),
        (to_zero, zero_text),
        (by_default, default_text),
        (by_age, age_text),
        (both, both_text),
        (unknown, unknown_text),
    ] = compacted?;
    assert_eq!(by_percent, 0, "{percent_text}");
    assert_eq!(
        percent_text,
        "Compacted \"team\"\n  removed: 0 files (0 B)\n  \
         directory consumption: 0% (0 B of 10 MiB)\n"
    );
    assert_eq!(to_zero, 0, "{zero_text}");
    assert_eq!(by_default, 0, "{default_text}");
    assert_eq!(by_age, 0, "{age_text}");
    assert!(age_text.contains("removed: 0 files"), "{age_text}");
    assert_eq!(both, 1, "{both_text}");
    assert_eq!(unknown, 1, "{unknown_text}");
    assert!(
        unknown_text.contains("no mount named \"other\""),
        "{unknown_text}"
    );
    std::fs::remove_dir_all(root)
}

/// Create mount `team` from `config`, wait until it serves, and compact it by
/// percent, to 0%, with no target, by age, by percent and age together, and by
/// the name of no mount.
fn serve_and_compact(root: &Path, config: &Path) -> io::Result<[(i32, String); 6]> {
    let cli = |args: &[&str]| run_local(root, args);
    let config = config.display().to_string();
    let (code, created) = cli(&["create", "team", "--config", &config])?;
    if code != 0 {
        return Err(io::Error::other(created));
    }
    ready::await_ready(cli, "team")?;
    Ok([
        cli(&["compact", "team", "--target-percent", "50"])?,
        cli(&["compact", "team", "--target-percent", "0"])?,
        cli(&["compact", "team"])?,
        cli(&["compact", "team", "--older-than", "7d"])?,
        cli(&[
            "compact",
            "team",
            "--older-than",
            "7d",
            "--target-percent",
            "50",
        ])?,
        cli(&["compact", "other"])?,
    ])
}
