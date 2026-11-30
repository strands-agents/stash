//! Where a captured turn is kept: under the mount that the hook names, in
//! `mounts/<name>/streams/<id>/`, and only when that mount can write it back.

use std::time::{Duration, Instant};

use stash_tests::mock_gateway::MockGateway;
use stash_tests::mount::{Mount, SOURCE, Source};
use stash_tests::sync::{
    assistant, fire_stop_hook, state_dump, stream_dir, streams, terminal_dir, user,
    write_queued_file, write_transcript,
};
use stash_tests::{fixture, init_logging, marker, test_memory_arn};

/// A well-formed memory ARN that no test sends to: a pending mount never builds
/// its backend.
const UNUSED_ARN: &str = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij";

const PENDING_CREATE_LIMIT: Duration = Duration::from_secs(60);

fn arn() -> Option<String> {
    init_logging();
    let arn = test_memory_arn();
    if arn.is_none() {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
    }
    arn
}

fn mount_writing_as(arn: &str, actor: &str) -> Mount {
    let mut mount = Mount::builder()
        .source(
            Source::new(SOURCE, arn)
                .hydrating(fixture::ACTOR)
                .writable(),
        )
        .actor(actor)
        .start();
    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());
    mount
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
fn a_hook_with_the_daemon_stopped_exits_1_and_starts_no_daemon() {
    init_logging();
    let gateway = MockGateway::start();
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).writable())
        .start();
    mount.await_state("ready");
    mount.stop_daemon();

    let session = "stopped";

    let transcript = one_turn(&mount, session, "no daemon");
    let hook = fire_stop_hook(&mount, session, &transcript);
    assert_eq!(
        hook.code, 1,
        "the hook must fail with no daemon:\n{}",
        hook.text
    );
    assert!(
        streams(&mount).is_empty(),
        "the hook starts no daemon, so no turn is queued\n--- sync state ---\n{}",
        state_dump(&mount),
    );
}

#[test]
fn a_hook_after_a_daemon_crash_exits_1_and_starts_no_daemon() {
    init_logging();
    let gateway = MockGateway::start();
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).writable())
        .start();
    mount.await_state("ready");
    mount.crash_daemon();

    let session = "crash";

    let transcript = one_turn(&mount, session, "no daemon");
    let hook = fire_stop_hook(&mount, session, &transcript);
    assert_eq!(
        hook.code, 1,
        "the hook must fail with no daemon:\n{}",
        hook.text
    );
    assert!(
        streams(&mount).is_empty(),
        "the hook starts no daemon, so no turn is queued\n--- sync state ---\n{}",
        state_dump(&mount),
    );
}

#[test]
fn a_clean_daemon_stop_preserves_an_existing_sync_queue() {
    let Some(arn) = arn() else { return };
    let actor = format!("layout_stop_queue_{}", marker());
    let session = "stop_queue";

    let mut mount = mount_writing_as(&arn, &actor);
    let record = write_queued_file(
        &terminal_dir(&mount, SOURCE),
        &format!("{session}-0-0.json"),
        b"{\"reason\":\"preserve across restart\"}\n",
    );

    mount.stop_daemon();
    assert!(
        record.is_file(),
        "clean stop must preserve an existing durable sync record"
    );

    mount.restart_daemon();
    mount.await_state("ready");
    assert!(
        record.is_file(),
        "automatic restoration must preserve an existing terminal sync record"
    );
}

/// The environment of this test is the binary only: a pending mount does not
/// reach AWS, so the test needs no memory and never skips.
#[test]
fn a_pending_mount_captures_nothing_and_its_hook_exits_0() {
    init_logging();
    let marker = marker();
    let session = "pending";

    let mut mount = Mount::builder()
        .source(
            Source::new(SOURCE, UNUSED_ARN)
                .writable()
                .with_actor("${actorId}"),
        )
        .start();
    let started = Instant::now();
    let created = mount.wait_for_exit();
    assert!(
        started.elapsed() < PENDING_CREATE_LIMIT,
        "create of a pending mount took {:?}",
        started.elapsed()
    );
    assert_eq!(
        created,
        Some(0),
        "create of a pending mount should exit 0\n--- mount log ---\n{}",
        mount.log()
    );
    let status = mount.status();
    assert!(
        status.text.contains("state: pending_config_resolution"),
        "the mount should wait for `bind`:\n{}",
        status.text
    );

    let transcript = one_turn(&mount, session, &marker);
    let hook = fire_stop_hook(&mount, session, &transcript);
    assert_eq!(
        hook.code, 0,
        "a hook for a pending mount must not fail the turn:\n{}",
        hook.text
    );
    assert!(
        streams(&mount).is_empty(),
        "a pending mount captures no turn\n--- sync state ---\n{}",
        state_dump(&mount),
    );
}

#[test]
fn a_read_only_mount_captures_the_turn_for_its_read_tracker_and_its_hook_exits_0() {
    let Some(arn) = arn() else { return };
    let marker = marker();
    let session = "read_only";

    let mut mount = Mount::start(&arn);
    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());

    let transcript = one_turn(&mount, session, &marker);
    let hook = fire_stop_hook(&mount, session, &transcript);
    assert_eq!(
        hook.code, 0,
        "a hook for a read-only mount must not fail the turn:\n{}",
        hook.text
    );
    let cursors = stream_dir(&mount, session).join("cursors");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !cursors.join("reader_signals.json").is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    // The daemon writes a cursor to a temporary file first, which is not a
    // cursor, so the names leave it out.
    let names: Vec<String> = std::fs::read_dir(&cursors)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| !name.starts_with('.') && !name.ends_with(".tmp"))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        names,
        ["reader_signals.json"],
        "the read tracker reads the turn, and no writer has a cursor\n--- sync state ---\n{}",
        state_dump(&mount),
    );
}
