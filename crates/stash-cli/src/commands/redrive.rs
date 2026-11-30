use stash_daemon::configuration;
use stash_daemon::home::StashHome;
use stash_sync::Queue;
use stash_sync::{RedriveResult, redrive};

use crate::RedriveArgs;
use crate::output::{ERROR, field};
use anstyle::Style;

pub fn run(args: RedriveArgs, home: &StashHome) -> i32 {
    let result = match args.name {
        Some(name) => redrive_named(home, &name),
        None => redrive_every_mount(home),
    };

    match result {
        Ok(report) => {
            field("redriven_records", report.moved);
            let style = if report.failed == 0 {
                Style::new()
            } else {
                ERROR
            };
            field(
                "redrive_errors",
                format_args!("{style}{}{style:#}", report.failed),
            );
            if report.failed == 0 { 0 } else { 1 }
        }
        Err(error) => {
            tracing::error!("redrive: {error}");
            1
        }
    }
}

fn redrive_named(home: &StashHome, name: &str) -> Result<RedriveResult, String> {
    let config = super::mount_config(home, name)?;
    if config.writes_back().next().is_none() {
        return Err(format!("no source of mount {name:?} writes back"));
    }
    Ok(redrive_mount(home, name))
}

fn redrive_every_mount(home: &StashHome) -> Result<RedriveResult, String> {
    let names = configuration::mount_names(home).map_err(|error| error.to_string())?;
    let mut report = RedriveResult::default();
    for name in names {
        match redrive_catalog_entry(home, &name) {
            Ok(mount) => report.add(mount),
            Err(error) => {
                tracing::error!("redrive: mount {name:?}: {error}");
                report.failed += 1;
            }
        }
    }
    Ok(report)
}

fn redrive_catalog_entry(home: &StashHome, name: &str) -> Result<RedriveResult, String> {
    // A mount that waits for `bind` has no writer yet.
    let Some(configuration::Resolution::Ready(config)) =
        configuration::resolve_named(home, name).map_err(|error| error.to_string())?
    else {
        return Ok(RedriveResult::default());
    };
    Ok(match config.writes_back().next() {
        Some(_) => redrive_mount(home, name),
        None => RedriveResult::default(),
    })
}

/// Give the groups and the notes in each writer's `terminal/` back to that
/// writer only, through its `redrive/`.
fn redrive_mount(home: &StashHome, name: &str) -> RedriveResult {
    redrive(&Queue::new(home.mount_dir(name)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn configure(home: &StashHome, name: &str, mount: &Path, memory: &str) {
        let file = home.mount_config_file(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let config = format!(
            "version = 1\nmount_point = {:?}\n\n\
             [sources.memory]\nkind = \"agentcore-memory\"\n\
             arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/{memory}\"\n\
             auth = {{ sigv4 = {{}} }}\n\
             write.trajectory.actor = \"actor-1\"\n",
            mount.display().to_string()
        );
        std::fs::write(file, config).unwrap();
    }

    /// A group that `writer` of `mount` gave up on, in its `terminal/`.
    fn terminal(home: &StashHome, mount: &str, writer: &str) -> PathBuf {
        std::fs::create_dir_all(home.mount_dir(mount)).unwrap();
        let queue = Queue::new(home.mount_dir(mount));
        let terminal = queue.terminal_dir(writer);
        std::fs::create_dir_all(&terminal).unwrap();
        let file = terminal.join("s1-0-0.json");
        std::fs::write(&file, b"{}").unwrap();
        file
    }

    #[test]
    fn redrive_without_a_name_covers_each_writer_of_each_mount_and_tolerates_bad_entries() {
        let root = std::env::temp_dir().join(format!("stash-redrive-all-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::new(root.join("home")).unwrap();
        configure(&home, "team", &root.join("team"), "team-abcdefghij");
        configure(&home, "other", &root.join("other"), "other-abcdefghij");
        let redriven = [
            terminal(&home, "team", "memory"),
            terminal(&home, "team", "second"),
            terminal(&home, "other", "memory"),
        ];
        // A folder with no config is not a mount, so redrive leaves it alone.
        let unconfigured = terminal(&home, "gone", "memory");
        let broken = home.mount_config_file("broken");
        std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
        std::fs::write(broken, "context: [not a mount").unwrap();
        std::fs::write(home.mounts_dir().join(".DS_Store"), "").unwrap();
        // A mount that waits for `bind` is skipped, not counted as an error.
        configure(
            &home,
            "pending",
            &root.join("pending"),
            "pending-abcdefghij",
        );
        let template = std::fs::read_to_string(home.mount_config_file("pending")).unwrap();
        let template = template.replace("actor-1", "${actorId}");
        std::fs::write(home.mount_config_file("pending"), template).unwrap();
        let waiting = terminal(&home, "pending", "memory");

        let report = redrive_every_mount(&home).unwrap();

        assert_eq!(
            report,
            RedriveResult {
                moved: 3,
                failed: 1,
            }
        );
        assert!(redriven.iter().all(|path| !path.exists()));
        for writer in ["memory", "second"] {
            let redrive = home
                .mount_dir("team")
                .join("writers")
                .join(writer)
                .join("redrive");
            assert_eq!(std::fs::read_dir(redrive).unwrap().count(), 1, "{writer}");
        }
        assert!(unconfigured.exists());
        assert!(waiting.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_named_redrive_moves_only_that_mounts_records() {
        let root = std::env::temp_dir().join(format!("stash-redrive-one-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::new(root.join("home")).unwrap();
        configure(&home, "team", &root.join("team"), "team-abcdefghij");
        configure(&home, "other", &root.join("other"), "other-abcdefghij");
        let mine = terminal(&home, "team", "memory");
        let theirs = terminal(&home, "other", "memory");

        assert_eq!(redrive_named(&home, "team").unwrap().moved, 1);
        assert!(!mine.exists());
        assert!(theirs.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_mount_whose_one_source_takes_only_notes_is_redriven() {
        let root = std::env::temp_dir().join(format!("stash-redrive-notes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::new(root.join("home")).unwrap();
        configure(&home, "team", &root.join("team"), "team-abcdefghij");
        let file = home.mount_config_file("team");
        let notes_only = std::fs::read_to_string(&file).unwrap().replace(
            "write.trajectory.actor = \"actor-1\"",
            "write.notes.namespace = \"/notes/a/\"",
        );
        std::fs::write(&file, notes_only).unwrap();
        let named = terminal(&home, "team", "memory");

        let report = redrive_named(&home, "team").unwrap();
        let every = terminal(&home, "team", "memory");
        let all = redrive_every_mount(&home).unwrap();

        let _ = std::fs::remove_dir_all(root);
        assert_eq!((report.moved, report.failed), (1, 0));
        assert_eq!((all.moved, all.failed), (1, 0));
        assert!(!named.exists() && !every.exists());
    }

    #[test]
    fn a_mount_that_writes_nothing_back_is_not_redriven() {
        let root =
            std::env::temp_dir().join(format!("stash-redrive-read-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::new(root.join("home")).unwrap();
        configure(&home, "team", &root.join("team"), "team-abcdefghij");
        let file = home.mount_config_file("team");
        let read_only = std::fs::read_to_string(&file)
            .unwrap()
            .replace("write.trajectory.actor = \"actor-1\"\n", "");
        std::fs::write(&file, read_only).unwrap();
        let left = terminal(&home, "team", "memory");

        assert_eq!(
            redrive_named(&home, "team").unwrap_err(),
            "no source of mount \"team\" writes back"
        );
        assert_eq!(
            redrive_every_mount(&home).unwrap(),
            RedriveResult::default()
        );
        assert!(left.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
