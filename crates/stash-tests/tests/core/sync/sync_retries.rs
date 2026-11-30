//! What write-back does when the memory fails a write: it sends the same group
//! again after a failure that can pass, and after one that cannot it keeps the
//! group until `stash redrive` gives it back. The memory is a `MockGateway`,
//! so the tests need no AWS.

use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;
use stash_tests::init_logging;
use stash_tests::mock_gateway::{MockGateway, turns};
use stash_tests::mount::{Mount, SOURCE};
use stash_tests::sync::{
    assistant, await_drained, fire_stop_hook, state_dump, terminal_files, unsent_records, user,
    write_transcript,
};

const ACTOR: &str = "sync-retries";

/// A mount that writes each session back to the memory of `gateway`, and one
/// turn of `session` that it captured.
fn a_captured_turn(gateway: &MockGateway, session: &str) -> Mount {
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).writable())
        .actor(ACTOR)
        .start();
    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());
    let transcript = mount.project().join(format!("{session}.jsonl"));
    write_transcript(
        &transcript,
        &[
            user("u1", "Where is the deploy log?"),
            assistant("u2", "In the deploy folder."),
        ],
    );
    let hook = fire_stop_hook(&mount, session, &transcript);
    assert_eq!(hook.code, 0, "{}", hook.text);
    mount
}

/// The body of each write of an event of this test's actor, also one that
/// failed.
fn writes(gateway: &MockGateway) -> Vec<Value> {
    gateway
        .events()
        .into_iter()
        .filter(|event| event["actorId"] == ACTOR)
        .collect()
}

#[test]
fn a_write_that_the_memory_fails_for_a_while_is_sent_again_with_the_same_turns() {
    init_logging();
    let gateway = MockGateway::start();
    gateway.fail_events(2, "503 Service Unavailable");
    let session = "retry-503";
    let mount = a_captured_turn(&gateway, session);

    await_drained(&mount, session);

    let sent = writes(&gateway);
    assert!(
        sent.len() >= 3,
        "two failed writes, then one that the memory took: {} writes\n{}",
        sent.len(),
        state_dump(&mount)
    );
    let first = turns(&sent[0]);
    assert_eq!(
        first,
        [
            ("USER".to_string(), "Where is the deploy log?".to_string()),
            ("ASSISTANT".to_string(), "In the deploy folder.".to_string()),
        ]
    );
    for write in &sent {
        assert_eq!(turns(write), first, "each write sends the same group");
        assert_eq!(
            write["clientToken"], sent[0]["clientToken"],
            "with the same token, so the memory keeps one copy"
        );
    }
}

#[test]
fn a_write_that_the_memory_refuses_waits_in_terminal_until_redrive_sends_it() {
    init_logging();
    let gateway = MockGateway::start();
    gateway.fail_events(usize::MAX, "400 Bad Request");
    let session = "refused-400";
    let mount = a_captured_turn(&gateway, session);

    let deadline = Instant::now() + Duration::from_secs(120);
    while terminal_files(&mount, session).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the writer did not give up on the group\n{}\n{}",
            state_dump(&mount),
            mount.log()
        );
        sleep(Duration::from_millis(250));
    }
    let refused = writes(&gateway).len();
    assert!(refused >= 1, "{}", state_dump(&mount));

    gateway.fail_events(0, "200 OK");
    // With no name, `redrive` takes each mount of the data root, which holds
    // this mount only. The tests of notes and of update name the mount.
    let out = mount.cli_bare(&["redrive"]);
    assert_eq!(out.code, 0, "{}\n{}", out.text, mount.log());
    // The queue counts a refused group as done, so the wait is for the writer
    // to take the group from `redrive/` at its next scan, and send it.
    let deadline = Instant::now() + Duration::from_secs(120);
    while !terminal_files(&mount, session).is_empty() || writes(&gateway).len() <= refused {
        assert!(
            Instant::now() < deadline,
            "redrive did not send the group again\n{}\n{}",
            state_dump(&mount),
            mount.log()
        );
        sleep(Duration::from_millis(250));
    }

    let sent = writes(&gateway);
    assert_eq!(
        turns(sent.last().unwrap()),
        [
            ("USER".to_string(), "Where is the deploy log?".to_string()),
            ("ASSISTANT".to_string(), "In the deploy folder.".to_string()),
        ]
    );
}

/// A turn that the memory keeps failing stays in the queue on disk. When the
/// daemon is killed then, the daemon that starts after it sends the turn once,
/// with the token of the writes before the kill, so the memory keeps one copy.
#[test]
fn a_turn_queued_when_the_daemon_is_killed_is_sent_once_after_the_restart() {
    init_logging();
    let gateway = MockGateway::start();
    gateway.fail_events(usize::MAX, "503 Service Unavailable");
    let session = "crash-queued";
    let mut mount = a_captured_turn(&gateway, session);

    let deadline = Instant::now() + Duration::from_secs(60);
    while writes(&gateway).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the writer sent nothing\n{}",
            state_dump(&mount)
        );
        sleep(Duration::from_millis(250));
    }
    mount.crash_daemon();
    let before = writes(&gateway);
    assert!(
        unsent_records(&mount, session) > 0,
        "the turn is still queued after the kill\n{}",
        state_dump(&mount)
    );

    gateway.fail_events(0, "200 OK");
    mount.restart_after_crash();
    await_drained(&mount, session);

    let after = writes(&gateway)[before.len()..].to_vec();
    assert_eq!(
        after.len(),
        1,
        "one write after the restart: {after:#?}\n{}",
        state_dump(&mount)
    );
    assert_eq!(
        turns(&after[0]),
        [
            ("USER".to_string(), "Where is the deploy log?".to_string()),
            ("ASSISTANT".to_string(), "In the deploy folder.".to_string()),
        ]
    );
    assert_eq!(
        after[0]["clientToken"], before[0]["clientToken"],
        "the write after the restart has the token of the writes before it"
    );
}
