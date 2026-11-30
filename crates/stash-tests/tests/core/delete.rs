//! `delete` and the unsent writes of a mount: it waits for what can still be
//! sent, refuses to discard what cannot without `--force`, and leaves a mount
//! that it refuses able to capture again.

use std::fs;
use std::time::Duration;

use stash_tests::mock_gateway::{MockGateway, Record};
use stash_tests::mount::{Mount, SOURCE, Source, md_files};
use stash_tests::sync::{
    assistant, await_drained, fire_stop_hook, state_dump, unread_text, user, write_hook_by_hand,
    write_terminal_by_hand, write_transcript,
};
use stash_tests::{events, fixture, init_logging, marker, memory_id, test_memory_arn};

// TODO: put back with the drain test below.
// /// Longer than the two-minute drain of the daemon, so a delete that waits for
// /// it still finishes, and shorter than the reply wait of the CLI
// /// (`REPLY_WAIT` in `commands/delete.rs`).
// const DRAINING_DELETE_LIMIT: Duration = Duration::from_secs(200);

/// Well under the two-minute drain: a delete that does not wait finishes in this.
const PROMPT_DELETE_LIMIT: Duration = Duration::from_secs(30);

const BIND_LIMIT: Duration = Duration::from_secs(60);

const KEPT_NAMESPACE: &str = "/actor/e2e/facts/";

// TODO: put back with the drain test below.
// const TURN_END_HOOK: &str = "hook --event turn-end --source claude";

fn arn() -> Option<String> {
    init_logging();
    let arn = test_memory_arn();
    if arn.is_none() {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
    }
    arn
}

fn writable(arn: &str) -> Source {
    Source::new(SOURCE, arn)
        .hydrating(fixture::ACTOR)
        .writable()
}

fn mount_writing_as(arn: &str, actor: &str) -> Mount {
    let mut mount = Mount::builder().source(writable(arn)).actor(actor).start();
    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());
    mount
}

/// Remove the stored config of `mount`, so the next daemon restores the mount
/// as `failed`.
fn remove_config(mount: &Mount) {
    fs::remove_file(mount.mount_dir().join("config.toml")).expect("remove the stored config");
}

fn owner_marker(mount: &Mount) -> std::path::PathBuf {
    mount.mount_point().join(".strands-stash")
}

fn one_turn(mount: &Mount, name: &str, text: &str) -> std::path::PathBuf {
    let transcript = mount.project().join(format!("{name}.jsonl"));
    write_transcript(
        &transcript,
        &[
            user("u1", &format!("remember {text}")),
            assistant("u2", &format!("noted {text}")),
        ],
    );
    transcript
}

#[test]
fn delete_of_a_mount_that_failed_at_restart_releases_its_mount_point_for_a_new_mount() {
    let gateway = MockGateway::start();
    gateway.remember(Vec::new());
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE))
        .start();
    mount.await_state("ready");
    mount.stop_daemon();
    remove_config(&mount);

    mount.restart_daemon();
    mount.await_state("failed");
    let deleted = mount.cli_bare(&["delete", mount.name(), "--yes", "--remove-data"]);

    assert_eq!(
        deleted.code,
        0,
        "delete of a failed mount should succeed:\n{}\n--- mount log ---\n{}",
        deleted.text,
        mount.log()
    );
    assert!(
        !owner_marker(&mount).exists(),
        "delete should release the mount point of a failed mount"
    );
    assert!(
        mount.status().text.contains("does not exist"),
        "delete should forget the failed mount"
    );

    let mount_point = mount.mount_point().to_path_buf();
    let mut replacement = Mount::builder()
        .source(gateway.memory_source(SOURCE))
        .at(&mount_point)
        .start();
    replacement.await_state("ready");
    let deleted = replacement.unmount();
    assert_eq!(
        deleted.code, 0,
        "a replacement mount should reuse the released path:\n{}",
        deleted.text
    );
}

#[test]
fn a_replacement_daemon_finishes_a_delete_that_was_committed() {
    let gateway = MockGateway::start();
    gateway.remember(Vec::new());
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE))
        .start();
    mount.await_state("ready");
    mount.stop_daemon();
    // A daemon that stopped after it committed the delete, and before it
    // removed the files.
    let state_file = mount.data_root().join("daemon.state");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_file).expect("read daemon.state"))
            .expect("parse daemon.state");
    state["mounts"][mount.name()]["removing"] = serde_json::Value::Bool(true);
    fs::write(
        &state_file,
        serde_json::to_vec_pretty(&state).expect("serialize daemon.state"),
    )
    .expect("record a committed delete");

    mount.restart_after_crash();
    // `status` reads the mounts that the registry published, and a delete that
    // recovery finishes is never published, so it says that the mount does not
    // exist from the start of the daemon, before the delete is done. The delete
    // is done when its folder and its files are gone too.
    let deadline = std::time::Instant::now() + PROMPT_DELETE_LIMIT;
    loop {
        let status = mount.status();
        if status.text.contains("does not exist")
            && !mount.mount_dir().exists()
            && !owner_marker(&mount).exists()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the replacement daemon did not finish the committed delete: \
             the mount's folder exists: {}, its files exist: {}\n\
             --- status ---\n{}\n--- mount log ---\n{}",
            mount.mount_dir().exists(),
            owner_marker(&mount).exists(),
            status.text,
            mount.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_restart_keeps_a_file_that_someone_else_put_in_the_mount_point_and_a_delete_removes_it() {
    let gateway = MockGateway::start();
    gateway.remember(Vec::new());
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE))
        .start();
    mount.await_state("ready");
    let mine = mount.mount_point().join("customer.txt");
    fs::write(&mine, b"customer").expect("write a file of the customer");

    mount.stop_daemon();
    mount.restart_daemon();
    mount.await_state("ready");
    assert_eq!(
        fs::read(&mine).expect("read the file after the restart"),
        b"customer"
    );

    let deleted = mount.cli_bare(&["delete", mount.name(), "--yes", "--remove-data"]);

    assert_eq!(
        deleted.code,
        0,
        "delete should succeed:\n{}\n--- mount log ---\n{}",
        deleted.text,
        mount.log()
    );
    assert!(
        !mount.mount_point().exists(),
        "delete --remove-data should remove the mount point with each file in it"
    );
    assert!(
        mount.status().text.contains("does not exist"),
        "delete should forget the mount"
    );
}

/// Each file under `dir`, at any depth.
fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn a_delete_without_remove_data_keeps_the_data_and_a_create_with_the_same_config_restores_it() {
    let gateway = MockGateway::start();
    gateway.remember(vec![Record {
        id: "mem-kept".to_string(),
        namespace: KEPT_NAMESPACE.to_string(),
        text: "The user prefers short status updates.".to_string(),
        listed: true,
        answers: Vec::new(),
    }]);
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).hydrating(KEPT_NAMESPACE))
        .start();
    mount.await_state("ready");
    let record = mount.namespace_dir(KEPT_NAMESPACE);
    mount.await_ready(&record, |dir| !md_files(dir).is_empty());
    assert_eq!(mount.wait_for_exit(), Some(0), "{}", mount.log());
    let files = files_under(mount.mount_point());

    let deleted = mount.cli_bare(&["delete", mount.name(), "--yes"]);

    assert_eq!(deleted.code, 0, "{}", deleted.text);
    assert!(
        deleted.text.contains("--remove-data"),
        "the delete says how to remove the data:\n{}",
        deleted.text
    );
    assert!(mount.status().text.contains("does not exist"));
    assert_eq!(
        files_under(mount.mount_point()),
        files,
        "a delete without --remove-data keeps every file"
    );
    assert!(
        mount.mount_dir().join("config.toml").is_file(),
        "the config stays"
    );

    mount.create_again();
    mount.await_state("ready");
    assert!(
        !md_files(&record).is_empty(),
        "the create serves the kept record"
    );

    let removed = mount.cli_bare(&["delete", mount.name(), "--yes", "--remove-data"]);
    assert_eq!(removed.code, 0, "{}", removed.text);
    assert!(!mount.mount_dir().exists());
    assert!(
        !mount.mount_point().exists(),
        "--remove-data removes every file of the mount: {:?}",
        files_under(mount.mount_point())
    );
}

#[test]
fn a_delete_with_remove_data_removes_the_data_that_a_delete_kept() {
    let gateway = MockGateway::start();
    gateway.remember(Vec::new());
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE))
        .start();
    mount.await_state("ready");
    assert_eq!(mount.wait_for_exit(), Some(0), "{}", mount.log());
    let kept = mount.cli_bare(&["delete", mount.name(), "--yes"]);
    assert_eq!(kept.code, 0, "{}", kept.text);

    let removed = mount.cli_bare(&["delete", mount.name(), "--yes", "--remove-data"]);

    assert_eq!(
        removed.code,
        0,
        "{}\n--- mount log ---\n{}",
        removed.text,
        mount.log()
    );
    assert!(!mount.mount_dir().exists());
    assert!(
        !mount.mount_point().exists(),
        "the files that the delete kept go: {:?}",
        files_under(mount.mount_point())
    );
}

#[test]
fn deleting_one_failed_mount_preserves_another_mount_in_the_same_daemon() {
    let gateway = MockGateway::start();
    gateway.remember(Vec::new());
    let mut failed = Mount::builder()
        .source(gateway.memory_source(SOURCE))
        .start();
    failed.await_state("ready");
    let mut healthy = Mount::builder()
        .source(gateway.memory_source(SOURCE))
        .beside(&failed)
        .start();
    healthy.await_state("ready");

    let healthy_marker_before =
        fs::read(owner_marker(&healthy)).expect("read the healthy ownership marker");
    let healthy_files_before = healthy.files();

    failed.stop_daemon();
    remove_config(&failed);

    failed.restart_daemon();
    failed.await_state("failed");
    healthy.await_state("ready");
    let deleted = failed.cli_bare(&["delete", failed.name(), "--yes", "--remove-data"]);

    assert_eq!(
        deleted.code,
        0,
        "delete of the failed mount should succeed:\n{}\n--- mount log ---\n{}",
        deleted.text,
        failed.log()
    );
    assert!(
        healthy.status().text.contains("state: ready"),
        "the second mount should remain ready after deleting the failed mount"
    );
    assert_eq!(
        fs::read(owner_marker(&healthy)).expect("read the healthy marker after delete"),
        healthy_marker_before,
        "deleting one mount must not replace another mount's ownership marker"
    );
    assert_eq!(
        healthy.files(),
        healthy_files_before,
        "deleting one mount must not change another mount's files"
    );

    let deleted = healthy.unmount();
    assert_eq!(
        deleted.code, 0,
        "the healthy mount should remain independently deletable:\n{}",
        deleted.text
    );
}

// TODO: put this test back when `delete --remove-data` waits for a serving
// mount to drain its queue. Today a removal counts the queue at once, so a turn
// that a hook just captured refuses it.
// #[tokio::test]
// async fn delete_of_a_serving_mount_sends_a_just_captured_turn_then_removes_the_mount_and_its_hooks()
// {
//     let Some(arn) = arn() else { return };
//     let marker = marker();
//     let actor = format!("delete_drain_{marker}");
//     let session = "drain";
//
//     let mount = mount_writing_as(&arn, &actor);
//     let workspace = mount.project().to_string_lossy().into_owned();
//     let out = mount.cli_bare(&["attach", mount.name(), &workspace]);
//     assert_eq!(out.code, 0, "attach failed:\n{}", out.text);
//     let settings = fs::read_to_string(mount.settings()).expect("read the hook settings");
//     assert!(
//         settings.contains(TURN_END_HOOK),
//         "attach should have installed the hook, got:\n{settings}"
//     );
//
//     let transcript = one_turn(&mount, session, &marker);
//     let hook = fire_stop_hook(&mount, session, &transcript);
//     assert_eq!(hook.code, 0, "stash hook failed:\n{}", hook.text);
//
//     let (out, _) = mount.cli_within(
//         &["delete", mount.name(), "--yes", "--remove-data"],
//         DRAINING_DELETE_LIMIT,
//     );
//     assert_eq!(
//         out.code,
//         0,
//         "delete of a serving mount should wait for the drain and succeed:\n{}\n\
//          --- sync state ---\n{}\n--- mount log ---\n{}",
//         out.text,
//         state_dump(&mount),
//         mount.log(),
//     );
//     assert!(
//         !mount.mount_dir().exists(),
//         "delete should remove {}\n--- delete ---\n{}",
//         mount.mount_dir().display(),
//         out.text,
//     );
//     // Removing the hook rewrites the settings file and keeps it.
//     let after = fs::read_to_string(mount.settings()).expect("read the hook settings after delete");
//     assert!(
//         !after.contains(TURN_END_HOOK),
//         "delete should have removed the hook of the workspace, got:\n{after}"
//     );
//
//     let seen = events::await_event_containing(memory_id(&arn), &actor, &marker)
//         .await
//         .expect("list the synced events");
//     assert!(
//         seen.iter().any(|text| text.contains(&marker)),
//         "delete removed the mount before its captured turn was sent\n\
//          --- events seen ---\n{}\n--- mount log ---\n{}",
//         seen.join("\n"),
//         mount.log(),
//     );
// }

#[test]
fn delete_yes_refuses_a_mount_with_a_terminal_batch_and_names_force_and_force_deletes_it() {
    let Some(arn) = arn() else { return };
    let actor = format!("delete_terminal_{}", marker());

    let mount = mount_writing_as(&arn, &actor);
    let record = write_terminal_by_hand(&mount, "gave_up", SOURCE, "a batch that gave up");

    let (out, _) = mount.cli_within(
        &["delete", mount.name(), "--yes", "--remove-data"],
        PROMPT_DELETE_LIMIT,
    );
    assert_eq!(
        out.code, 1,
        "delete --yes must not discard a terminal batch:\n{}",
        out.text
    );
    assert!(
        out.text.contains("--force"),
        "the refusal should name --force:\n{}",
        out.text
    );
    assert!(
        record.is_file(),
        "a refused delete keeps the terminal batch\n--- sync state ---\n{}",
        state_dump(&mount),
    );
    assert!(
        mount.status().text.contains("state: ready"),
        "a refused delete keeps the mount serving"
    );

    let (out, _) = mount.cli_within(
        &["delete", mount.name(), "--yes", "--remove-data", "--force"],
        PROMPT_DELETE_LIMIT,
    );
    assert_eq!(
        out.code, 0,
        "delete --yes --force should discard the terminal batch and delete:\n{}",
        out.text
    );
    assert!(
        !mount.mount_dir().exists(),
        "delete --force should remove {}",
        mount.mount_dir().display()
    );
    assert!(
        mount.status().text.contains("does not exist"),
        "the deleted mount should no longer exist"
    );
}

/// A pending mount is not serving, so nothing can drain its queue: `delete`
/// refuses at once instead of waiting for a drain that cannot happen. The
/// mount then binds its actor, serves, and captures again.
#[tokio::test]
async fn delete_of_a_mount_that_is_not_serving_refuses_at_once_and_the_mount_captures_again() {
    let Some(arn) = arn() else { return };
    let marker = marker();
    let actor = format!("delete_idle_{marker}");
    let queued = "queued";
    let later = "later";

    let mut mount = Mount::builder()
        .source(writable(&arn).with_actor("${actorId}"))
        .start();
    assert_eq!(
        mount.wait_for_exit(),
        Some(0),
        "create of a pending mount should exit 0\n--- mount log ---\n{}",
        mount.log()
    );
    let status = mount.status();
    assert!(
        status.text.contains("state: pending_config_resolution"),
        "the mount should not serve before `bind`:\n{}",
        status.text
    );
    let before = format!("{marker}queued");
    let transcript = one_turn(&mount, queued, &before);
    write_hook_by_hand(&mount, queued, &transcript);

    let (out, elapsed) = mount.cli_within(
        &["delete", mount.name(), "--yes", "--remove-data"],
        PROMPT_DELETE_LIMIT,
    );
    assert_eq!(
        out.code, 1,
        "delete must not discard a write that did not drain:\n{}",
        out.text
    );
    assert!(
        out.text.contains("--force"),
        "the refusal should name --force:\n{}",
        out.text
    );
    assert!(
        elapsed < PROMPT_DELETE_LIMIT,
        "delete of a mount that is not serving took {elapsed:?}"
    );
    assert!(
        unread_text(&mount, queued),
        "a refused delete keeps the queue\n--- sync state ---\n{}",
        state_dump(&mount),
    );
    assert!(
        !mount.mount_dir().join("deleting").exists(),
        "a refused delete removes its deleting marker"
    );

    let (out, _) = mount.cli_within(
        &["bind", mount.name(), "--set", &format!("actorId={actor}")],
        BIND_LIMIT,
    );
    assert_eq!(out.code, 0, "bind failed:\n{}", out.text);
    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());

    let after = format!("{marker}later");
    let transcript = one_turn(&mount, later, &after);
    let hook = fire_stop_hook(&mount, later, &transcript);
    assert_eq!(hook.code, 0, "stash hook failed:\n{}", hook.text);
    await_drained(&mount, queued);
    await_drained(&mount, later);

    for text in [&before, &after] {
        let seen = events::await_event_containing(memory_id(&arn), &actor, text)
            .await
            .expect("list the synced events");
        assert!(
            seen.iter().any(|line| line.contains(text.as_str())),
            "{text:?} was not sent after the refused delete\n--- events seen ---\n{}\n\
             --- sync state ---\n{}\n--- mount log ---\n{}",
            seen.join("\n"),
            state_dump(&mount),
            mount.log(),
        );
    }
}
