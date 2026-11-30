use stash_tests::mount::{Mount, SOURCE, Source};
// TODO: import `append_raw` again with the partial-line test below.
use stash_tests::sync::{
    append_transcript, assistant, await_drained, cursor, fire_stop_hook, settle, state_dump,
    terminal_files, unread_text, unsent_records, user, write_transcript,
};
use stash_tests::{events, fixture, init_logging, marker, memory_id, test_memory_arn};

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

#[tokio::test]
async fn a_stopped_session_reaches_the_backend() {
    let Some(arn) = arn() else { return };
    let marker = marker();
    let actor = format!("sync_basic_{marker}");
    let session = "basic";

    let mount = mount_writing_as(&arn, &actor);
    let transcript = mount.project().join("basic.jsonl");
    write_transcript(
        &transcript,
        &[
            user("u1", &format!("remember {marker}")),
            assistant("u2", &format!("noted {marker}")),
        ],
    );

    let hook = fire_stop_hook(&mount, session, &transcript);
    assert_eq!(hook.code, 0, "stash hook failed:\n{}", hook.text);

    await_drained(&mount, session);

    let seen = events::await_event_containing(memory_id(&arn), &actor, &marker)
        .await
        .expect("list the synced events");

    assert!(
        seen.iter().any(|text| text.contains(&marker)),
        "no synced event contains {marker:?}\n--- events seen ---\n{}\n\
         --- sync state ---\n{}\n--- mount log ---\n{}",
        seen.join("\n"),
        state_dump(&mount),
        mount.log(),
    );
    assert_eq!(
        cursor(&mount, session).as_deref(),
        Some("u2"),
        "the cursor should sit on the last transcript entry\n--- sync state ---\n{}",
        state_dump(&mount),
    );
    assert!(
        terminal_files(&mount, session).is_empty(),
        "a good session should quarantine nothing\n--- sync state ---\n{}",
        state_dump(&mount),
    );
}

#[tokio::test]
async fn a_session_batches_its_turns_into_one_ordered_event() {
    // Batch size is a fixed code default (50), so a session of six turns fits in
    // a single event. The coverage here is that batching preserves transcript
    // order and roles.
    let Some(arn) = arn() else { return };
    let marker = marker();
    let actor = format!("sync_batch_{marker}");
    let session = "batch";

    let mount = mount_writing_as(&arn, &actor);
    let transcript = mount.project().join("batch.jsonl");
    let entries: Vec<_> = (1..=6)
        .map(|n| {
            let uuid = format!("u{n}");
            let text = format!("{marker} {n}");
            if n % 2 == 1 {
                user(&uuid, &text)
            } else {
                assistant(&uuid, &text)
            }
        })
        .collect();
    write_transcript(&transcript, &entries);

    fire_stop_hook(&mount, session, &transcript);
    await_drained(&mount, session);

    let seen = events::await_events(memory_id(&arn), &actor, 1)
        .await
        .expect("list the synced events");

    assert_eq!(
        seen.len(),
        1,
        "the default batch size holds all six turns in one event, got {:#?}\n--- mount log ---\n{}",
        events::lines(&seen),
        mount.log(),
    );

    let turns: Vec<&str> = seen[0].iter().map(|turn| turn.text.as_str()).collect();
    assert_eq!(
        turns,
        [
            format!("{marker} 1"),
            format!("{marker} 2"),
            format!("{marker} 3"),
            format!("{marker} 4"),
            format!("{marker} 5"),
            format!("{marker} 6"),
        ],
        "the event should carry its turns in transcript order",
    );

    for turn in seen.iter().flatten() {
        let n: usize = turn
            .text
            .rsplit(' ')
            .next()
            .and_then(|tail| tail.parse().ok())
            .unwrap_or_else(|| panic!("unexpected turn text {:?}", turn.text));
        let role = if n % 2 == 1 { "USER" } else { "ASSISTANT" };
        assert!(
            turn.is(role),
            "turn {n} should be a {role} turn, got {:?}",
            turn.role,
        );
    }

    assert_eq!(cursor(&mount, session).as_deref(), Some("u6"));
}

#[tokio::test]
async fn a_restart_does_not_resend_committed_turns() {
    let Some(arn) = arn() else { return };
    let marker = marker();
    let actor = format!("sync_restart_{marker}");
    let session = "restart";

    let mut mount = mount_writing_as(&arn, &actor);
    let transcript = mount.project().join("restart.jsonl");
    write_transcript(
        &transcript,
        &[
            user("u1", &format!("{marker} one")),
            assistant("u2", &format!("{marker} two")),
        ],
    );

    fire_stop_hook(&mount, session, &transcript);
    await_drained(&mount, session);

    let before = events::await_events(memory_id(&arn), &actor, 1)
        .await
        .expect("list the synced events");
    assert_eq!(
        before.len(),
        1,
        "two turns in one stop batch into a single event, got {:#?}",
        events::lines(&before),
    );

    mount.restart();
    settle();

    let after = events::events_for(memory_id(&arn), &actor)
        .await
        .expect("list the synced events");
    assert_eq!(
        after.len(),
        1,
        "a restart should resend nothing, got {:#?}\n--- sync state ---\n{}",
        events::lines(&after),
        state_dump(&mount),
    );
    assert_eq!(
        cursor(&mount, session).as_deref(),
        Some("u2"),
        "the cursor should survive a restart",
    );
    assert!(!unread_text(&mount, session));

    append_transcript(&transcript, &[user("u3", &format!("{marker} three"))]);
    fire_stop_hook(&mount, session, &transcript);
    await_drained(&mount, session);

    let grown = events::await_events(memory_id(&arn), &actor, 2)
        .await
        .expect("list the synced events");
    assert_eq!(
        grown.len(),
        2,
        "a new stop adds one event, got {:#?}",
        events::lines(&grown),
    );
    for text in ["one", "two", "three"] {
        assert_eq!(
            events::occurrences(&grown, &format!("{marker} {text}")),
            1,
            "{text:?} should have been sent exactly once, got {:#?}",
            events::lines(&grown),
        );
    }
    assert_eq!(cursor(&mount, session).as_deref(), Some("u3"));
}

// TODO: put this test back when `Queue::unread_text` ignores a last line that
// has no newline yet. Today that line counts as unread text forever, so
// `await_drained` never returns, and `UnsentWrites::count` counts the stream as
// queued, which refuses `delete --remove-data`.
// #[tokio::test]
// async fn a_partial_trailing_line_still_syncs_the_complete_turns() {
//     let Some(arn) = arn() else { return };
//     let marker = marker();
//     let actor = format!("sync_partial_{marker}");
//     let session = "partial";
//
//     let mount = mount_writing_as(&arn, &actor);
//     let transcript = mount.project().join("partial.jsonl");
//     write_transcript(
//         &transcript,
//         &[
//             user("u1", &format!("{marker} one")),
//             assistant("u2", &format!("{marker} two")),
//         ],
//     );
//     append_raw(&transcript, "{\"type\":\"user\",\"uuid\":\"u3\"");
//
//     fire_stop_hook(&mount, session, &transcript);
//     await_drained(&mount, session);
//
//     let seen = events::await_events(memory_id(&arn), &actor, 1)
//         .await
//         .expect("list the synced events");
//     assert_eq!(
//         seen.len(),
//         1,
//         "`batch_size: 50` should hold both turns in one event, got {:#?}",
//         events::lines(&seen),
//     );
//     assert_eq!(
//         events::texts(&seen),
//         [format!("{marker} one"), format!("{marker} two")],
//         "a partial trailing line should not cost the complete turns",
//     );
//     assert_eq!(
//         cursor(&mount, session).as_deref(),
//         Some("u2"),
//         "the cursor should sit on the last parseable entry",
//     );
//     assert!(
//         terminal_files(&mount, session).is_empty(),
//         "a partial line is skipped, not quarantined\n--- sync state ---\n{}",
//         state_dump(&mount),
//     );
//
//     let next_session = "partial_next";
//     let next = mount.project().join("partial_next.jsonl");
//     write_transcript(&next, &[user("v1", &format!("{marker} after"))]);
//     fire_stop_hook(&mount, next_session, &next);
//     await_drained(&mount, next_session);
//
//     let all = events::await_events(memory_id(&arn), &actor, 2)
//         .await
//         .expect("list the synced events");
//     assert_eq!(
//         events::occurrences(&all, &format!("{marker} after")),
//         1,
//         "the daemon should still serve the next session, got {:#?}\n--- mount log ---\n{}",
//         events::lines(&all),
//         mount.log(),
//     );
// }

#[tokio::test]
async fn a_missing_transcript_appends_nothing_and_does_not_block_the_queue() {
    let Some(arn) = arn() else { return };
    let marker = marker();
    let actor = format!("sync_missing_{marker}");
    let session = "missing";

    let mount = mount_writing_as(&arn, &actor);
    let absent = mount.project().join("absent.jsonl");

    // A transcript that is gone before its append fails the hook, which then
    // acknowledges nothing (`crates/stash-sync/AGENTS.md`).
    let hook = fire_stop_hook(&mount, session, &absent);
    assert_eq!(
        hook.code, 1,
        "a hook whose transcript is gone fails:\n{}",
        hook.text
    );
    assert!(
        hook.text.contains("is no longer available"),
        "the hook says why:\n{}",
        hook.text
    );
    await_drained(&mount, session);

    // The read failed, so no record was appended and no writer has anything.
    assert!(
        terminal_files(&mount, session).is_empty(),
        "nothing reached a writer\n--- sync state ---\n{}",
        state_dump(&mount),
    );
    assert_eq!(
        unsent_records(&mount, session),
        0,
        "an unreadable transcript appends no record\n--- sync state ---\n{}",
        state_dump(&mount),
    );
    assert_eq!(
        cursor(&mount, session),
        None,
        "nothing was sent, so nothing should have been committed",
    );
    assert!(!unread_text(&mount, session));

    let next_session = "missing_next";
    let next = mount.project().join("missing_next.jsonl");
    write_transcript(&next, &[user("v1", &format!("{marker} after"))]);
    fire_stop_hook(&mount, next_session, &next);
    await_drained(&mount, next_session);

    let seen = events::await_events(memory_id(&arn), &actor, 1)
        .await
        .expect("list the synced events");
    assert_eq!(
        seen.len(),
        1,
        "only the readable session should have written an event, got {:#?}",
        events::lines(&seen),
    );
    assert_eq!(events::occurrences(&seen, &format!("{marker} after")), 1);
}
