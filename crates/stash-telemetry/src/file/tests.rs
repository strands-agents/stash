use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::{Duration, UNIX_EPOCH};

use super::*;
use crate::testing::scratch;

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn a_new_file_is_private_and_takes_whole_lines() {
    let path = scratch("file-new").join("metrics.jsonl");

    let file = open(&path).unwrap();
    append(&file, b"{\"a\":1}\n").unwrap();
    append(&file, b"{\"a\":2}\n").unwrap();

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"a\":1}\n{\"a\":2}\n"
    );
    assert_eq!(mode(&path), 0o600);
}

#[test]
fn a_file_that_exists_with_a_wider_mode_is_made_private() {
    let path = scratch("file-mode").join("metrics.jsonl");
    std::fs::write(&path, "{\"a\":0}\n").unwrap();
    std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();

    open(&path).unwrap();

    assert_eq!(mode(&path), 0o600);
}

#[test]
fn a_symlink_in_place_of_the_file_is_refused_and_its_target_is_not_touched() {
    let root = scratch("file-link");
    let target = root.join("elsewhere");
    std::fs::write(&target, "keep\n").unwrap();
    let link = root.join("metrics.jsonl");
    symlink(&target, &link).unwrap();

    let error = open(&link).unwrap_err();

    assert_ne!(error.kind(), io::ErrorKind::NotFound, "{error}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep\n");
}

#[test]
fn a_line_after_a_torn_line_starts_on_its_own_line() {
    let path = scratch("file-torn").join("metrics.jsonl");
    std::fs::write(&path, "{\"a\":1}\n{\"torn").unwrap();

    let file = open(&path).unwrap();
    append(&file, b"{\"a\":2}\n").unwrap();

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"a\":1}\n{\"torn\n{\"a\":2}\n"
    );
}

#[test]
fn a_folder_that_is_gone_is_not_made_again() {
    let root = scratch("file-gone");
    let folder = root.join("mount");

    let error = open(&folder.join("metrics.jsonl")).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(!folder.exists());
}

#[test]
fn a_late_write_cannot_reach_a_new_file_of_the_same_name() {
    let path = scratch("file-late").join("metrics.jsonl");
    let old = open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let new = open(&path).unwrap();

    append(&old, b"{\"old\":1}\n").unwrap();

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "",
        "the new file is clean"
    );
    drop(new);
}

#[test]
fn compaction_cannot_reach_a_replacement_mount_after_its_ownership_check() {
    let root = scratch("file-compaction-generation");
    let mount = root.join("mount");
    let directory = mount.join("metrics");
    let path = directory.join("metrics.jsonl");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(&path, b"{\"old\":1}\n").unwrap();
    let now = UNIX_EPOCH + Duration::from_secs(20 * 24 * 60 * 60);
    let file = MetricsFile::open_at(&path, now).unwrap();
    let mut state = file.state.lock().unwrap();

    file.compact_if_due_with(&mut state, now, || {
        std::fs::remove_dir_all(&mount).unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&path, b"{\"new\":1}\n").unwrap();
    });

    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"{\"new\":1}\n",
        "the stale writer remains confined to its opened directory generation"
    );
}

#[test]
fn an_append_reopens_the_replacement_after_a_published_compaction() {
    let path = scratch("file-reopen").join("metrics.jsonl");
    let file = open(&path).unwrap();
    append(&file, b"{\"first\":1}\n").unwrap();
    stash_persistence::write_atomic_in_existing_dir(&path, b"{\"compacted\":1}\n").unwrap();
    let mut state = file.state.lock().unwrap();
    let error = file
        .finish_rewrite(
            &mut state,
            Err((io::Error::other("parent sync failed"), true)),
        )
        .unwrap_err();
    drop(state);
    assert_eq!(error.to_string(), "parent sync failed");

    append(&file, b"{\"second\":1}\n").unwrap();

    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "{\"compacted\":1}\n{\"second\":1}\n"
    );
}

#[test]
fn a_line_after_a_write_that_failed_half_way_starts_on_its_own_line() {
    let dir = scratch("file-halfway");
    let path = dir.join("metrics.jsonl");
    let file = open(&path).unwrap();
    // What a full disk leaves behind: the start of a line, with no end.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"torn\":")
        .unwrap();

    append(&file, b"{\"whole\":1}\n").unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "{\"torn\":\n{\"whole\":1}\n");
}

#[test]
fn a_short_policy_compacts_expired_metrics_at_its_interval() {
    let path = scratch("file-retention").join("metrics.jsonl");
    let now = UNIX_EPOCH + Duration::from_secs(20 * 24 * 60 * 60);
    let old = metric_line(Duration::from_secs(15 * 24 * 60 * 60));
    let recent = metric_line(Duration::from_secs(19 * 24 * 60 * 60));
    std::fs::write(&path, [old.as_slice(), recent.as_slice()].concat()).unwrap();
    let policy = RetentionPolicy {
        retention: Duration::from_secs(2 * 24 * 60 * 60),
        compaction_interval: Duration::from_secs(1),
        retry_interval: Duration::from_secs(1),
    };

    let file = MetricsFile::open_at_with_policy(&path, now, policy).unwrap();
    assert!(
        std::fs::read(&path)
            .unwrap()
            .windows(old.len())
            .any(|window| window == old),
        "opening the writer does not compact on the mount-readiness path"
    );
    file.append_at(b"{\"kept\":\"first append\"}\n", now)
        .unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains(&String::from_utf8(old).unwrap()), "{text}");
    assert!(text.contains(&String::from_utf8(recent).unwrap()), "{text}");
    assert!(text.contains("\"kept\":\"first append\""), "{text}");
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .count(),
        2,
        "metrics retain one canonical file and its compaction marker"
    );
}

#[test]
fn a_reopen_uses_the_persisted_compaction_interval() {
    let path = scratch("file-compaction-marker").join("metrics.jsonl");
    let now = UNIX_EPOCH + Duration::from_secs(20 * 24 * 60 * 60);
    let policy = RetentionPolicy {
        retention: Duration::from_secs(2 * 24 * 60 * 60),
        compaction_interval: Duration::from_secs(24 * 60 * 60),
        retry_interval: Duration::from_secs(60),
    };
    let file = MetricsFile::open_at_with_policy(&path, now, policy).unwrap();
    file.append_at(&metric_line(Duration::from_secs(20 * 24 * 60 * 60)), now)
        .unwrap();
    drop(file);

    let expired = metric_line(Duration::from_secs(15 * 24 * 60 * 60));
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&expired)
        .unwrap();
    let before_due = now + Duration::from_secs(12 * 60 * 60);
    let file = MetricsFile::open_at_with_policy(&path, before_due, policy).unwrap();
    file.append_at(b"{\"before\":\"due\"}\n", before_due)
        .unwrap();
    assert!(
        std::fs::read(&path)
            .unwrap()
            .windows(expired.len())
            .any(|window| window == expired),
        "reopening before the persisted interval must not compact"
    );

    let due = now + Duration::from_secs(24 * 60 * 60);
    file.append_at(b"{\"at\":\"due\"}\n", due).unwrap();
    assert!(
        !std::fs::read(&path)
            .unwrap()
            .windows(expired.len())
            .any(|window| window == expired),
        "the first append at the persisted deadline compacts"
    );
}

fn metric_line(at: Duration) -> Vec<u8> {
    format!(
        "{{\"resourceMetrics\":[{{\"scopeMetrics\":[{{\"metrics\":[{{\"name\":\"requests\",\
         \"sum\":{{\"dataPoints\":[{{\"timeUnixNano\":\"{}\",\"asInt\":\"1\"}}],\
         \"aggregationTemporality\":1,\"isMonotonic\":true}}}}]}}]}}]}}\n",
        at.as_nanos()
    )
    .into_bytes()
}

#[test]
fn a_metric_without_a_timestamp_is_retained() {
    let line = metric_line(Duration::ZERO);

    assert!(retain(&line, 1));
}
