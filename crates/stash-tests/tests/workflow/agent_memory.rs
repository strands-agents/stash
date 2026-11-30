//! An agent uses a real AgentCore Memory through Stash: it reads a fact that
//! hydration put in the mount, searches for one that hydration left out, and
//! its sessions go back to the memory as events, through the mount that its
//! workspace is attached to when each turn ends. A read, a search, and a
//! write-back run once for each harness, as `<scenario>::<harness>`. The move
//! of a workspace runs with Claude Code only, because it goes on with one
//! session, and the test resumes only a Claude Code session.

use std::fs;

use stash_tests::agent::Harness;
use stash_tests::mount::{Mount, SOURCE, Source, md_files, read_daily_logs};
use stash_tests::sync::{
    await_drained, cursor, state_dump, stream_dir, streams, unread_text, unsent_records,
};
use stash_tests::{agent, events, fixture, marker, memory_id, provision, test_memory_arn};

stash_tests::for_each_harness!(
    agent_recalls_a_fact_that_only_exists_in_the_mount,
    agent_searches_for_a_fact_that_hydration_left_out,
    a_finished_session_is_synced_to_the_backend,
);

// Read: a fact that hydration put in the mount.

const RECALL_QUESTION: &str = "What is the code name of the internal build dashboard? \
                        Answer with the code name only.";

fn await_code_name(mount: &mut Mount) {
    let dir = mount.namespace_dir(fixture::FACTS);
    mount.await_ready(&dir, |dir| {
        md_files(dir).iter().any(|path| {
            fs::read_to_string(path)
                .map(|text| text.contains(fixture::DASHBOARD_CODE_NAME))
                .unwrap_or(false)
        })
    });
}

fn agent_recalls_a_fact_that_only_exists_in_the_mount(harness: Harness) {
    stash_tests::init_logging();

    let Some(arn) = test_memory_arn() else {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
        return;
    };
    if !harness.ready() {
        return;
    }

    let mut mount = Mount::builder()
        .harness(harness)
        .source(Source::new(SOURCE, &arn).hydrating(fixture::ACTOR))
        .start();

    tracing::info!("the seeded code name is readable through the mount");
    await_code_name(&mut mount);

    tracing::info!("stash attach writes the steering block");
    let steering = mount.attach(&[]);

    tracing::info!("the agent answers from the mount");
    let session = harness.session(&mount, RECALL_QUESTION);

    assert!(
        session
            .answer
            .to_lowercase()
            .contains(fixture::DASHBOARD_CODE_NAME),
        "the agent did not report the seeded code name {:?}\n\
         --- agent transcript (exit {}) ---\n{}\n\
         --- mount tree ---\n{}\n\
         --- mount log ---\n{}\n\
         --- steering ---\n{}",
        fixture::DASHBOARD_CODE_NAME,
        session.code,
        session.transcript,
        mount.tree(),
        mount.log(),
        steering,
    );
}

// Search: a fact that hydration left out.

const SEARCH_QUESTION: &str = "Use `stash search` to find who the night watchman of the east \
                        breakwater is. Answer with the name only.";

fn await_facts(mount: &mut Mount) {
    let dir = mount.namespace_dir(fixture::FACTS);
    let expected = fixture::RECORDS
        .iter()
        .filter(|(ns, _)| *ns == fixture::FACTS)
        .count();
    mount.await_ready(&dir, |dir| md_files(dir).len() >= expected);
}

fn agent_searches_for_a_fact_that_hydration_left_out(harness: Harness) {
    stash_tests::init_logging();

    let Some(arn) = test_memory_arn() else {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
        return;
    };
    if !harness.ready() {
        return;
    }

    let late = fixture::late_test(&marker());
    let mut mount = Mount::builder()
        .harness(harness)
        .source(
            Source::new(SOURCE, &arn)
                .hydrating(fixture::FACTS)
                .hydrating(fixture::PREFERENCES)
                .hydrating_at_most(&late, 0),
        )
        .start();

    tracing::info!("hydration populates the browsable namespaces");
    await_facts(&mut mount);

    // The record goes in after hydration, so no standing profile search of the
    // mount can have put it on disk: those run over every configured namespace
    // at mount time, whatever a record says. `attach` warms the mount from the
    // prose of the project, and the project of this test has none, so that
    // warm-up asks nothing either. Keep it that way: a `README.md` here would
    // search the memory and could load this record before the agent starts.
    tracing::info!("the searched record goes in after the mount is warm");
    let memory = memory_id(&arn);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the write")
        .block_on(async {
            provision::seed_one(memory, &late, fixture::LATE_RECORD).await?;
            provision::await_searchable(memory, &late, fixture::LATE_RECORD).await
        })
        .expect("write the searched record and wait for it");

    tracing::info!("stash attach writes the steering block");
    let steering = mount.attach(&[]);

    let before: Vec<String> = md_files(&mount.namespace_dir(&late))
        .iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .collect();
    assert!(
        !before
            .iter()
            .any(|text| text.contains(fixture::NIGHT_WATCHMAN)),
        "the searched record is on disk before the agent asked for it: {before:?}"
    );

    tracing::info!("the agent searches and answers");
    let session = harness.session(&mount, SEARCH_QUESTION);
    let searches = read_daily_logs(&mount.mount_dir().join("logs/search")).unwrap_or_default();

    let report = format!(
        "--- agent transcript (exit {}) ---\n{}\n\
         --- searches ---\n{}\n\
         --- mount tree ---\n{}\n\
         --- mount log ---\n{}\n\
         --- steering ---\n{}",
        session.code,
        session.transcript,
        searches,
        mount.tree(),
        mount.log(),
        steering,
    );

    assert!(
        searches.contains("hits="),
        "the agent never ran `stash search`\n{report}"
    );
    assert!(
        searches.lines().any(|line| !line.contains("hits=0")),
        "the agent searched, but every search retrieved nothing\n{report}"
    );
    let read_back: Vec<String> = md_files(&mount.namespace_dir(&late))
        .iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .collect();
    assert!(
        read_back
            .iter()
            .any(|text| text.contains(fixture::NIGHT_WATCHMAN)),
        "search results should land in the mount and be readable, but {} holds {read_back:?}\n{report}",
        mount.namespace_dir(&late).display()
    );

    assert!(
        session
            .answer
            .to_lowercase()
            .contains(fixture::NIGHT_WATCHMAN),
        "the agent did not report the searched name {:?}\n{report}",
        fixture::NIGHT_WATCHMAN
    );
}

// Write-back: the sessions of the agent reach the memory.

const ACTOR: &str = "ci_reader";

/// A plain task that has the marker in its answer. A bare "reply with exactly
/// <token>" reads as a canary, and the model can refuse it as a prompt
/// injection.
fn prompt(marker: &str) -> String {
    format!(
        "Name a fixture for a sync test. Use the name {marker}, and reply with one sentence that has the name."
    )
}

/// The Claude Code transcript of each session of `mount`.
fn transcripts(mount: &Mount) -> String {
    streams(mount)
        .iter()
        .map(|session| format!("{session}\n{}", agent::transcript_of(session)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn init_installs_the_hook(mount: &Mount, harness: Harness) {
    mount.attach(&[]);
    let file = mount.project().join(harness.hook_file());
    let hooks = fs::read_to_string(&file).unwrap_or_else(|e| {
        panic!(
            "init reported success but {} is unreadable: {e}",
            file.display()
        )
    });
    let turn_end = format!("--event turn-end --source {}", harness.name());
    assert!(
        hooks.contains("Stop") && hooks.contains(&turn_end),
        "init should have installed the Stop hook, got:\n{hooks}"
    );
}

/// The turn of an agent session goes into `mounts/<name>/streams/<id>/pending/`,
/// then through `sinks/<source>/outbox/`, to the memory. The order of the two
/// steps is pinned by the unit test
/// `a_captured_turn_is_in_the_outbox_before_its_input_goes_and_a_crash_between_loses_nothing`;
/// here the folders that each step makes show that the turn went through both.
fn a_finished_session_is_synced_to_the_backend(harness: Harness) {
    stash_tests::init_logging();

    let Some(arn) = test_memory_arn() else {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
        return;
    };
    if !harness.ready() {
        return;
    }

    let mut mount = Mount::builder()
        .harness(harness)
        .source(
            Source::new(SOURCE, &arn)
                .hydrating(fixture::ACTOR)
                .writable(),
        )
        .actor(ACTOR)
        .start();

    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());

    tracing::info!("stash attach installs the Stop hook");
    init_installs_the_hook(&mount, harness);

    let marker = marker();

    tracing::info!("the agent runs a session");
    let session = harness.session(&mount, &prompt(&marker));
    assert!(
        session.answer.to_lowercase().contains(&marker),
        "the agent did not say {marker:?}, so there is nothing to sync\n{}",
        session.transcript
    );

    tracing::info!("the session reaches the backend as an event");
    let seen = tokio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(events::await_event_containing(
            memory_id(&arn),
            ACTOR,
            &marker,
        ))
        .expect("list the synced events");

    assert!(
        seen.iter()
            .any(|text| text.to_lowercase().contains(&marker)),
        "no synced event contains {marker:?}\n\
         --- events seen ---\n{}\n\
         --- sync state ---\n{}\n\
         --- mount log ---\n{}\n\
         --- transcript ---\n{}",
        seen.join("\n"),
        sync_state(&mount),
        mount.log(),
        session.transcript,
    );

    tracing::info!("the turn went through the session queue of this mount, and nothing is left");
    let found = streams(&mount);
    assert_eq!(
        found.len(),
        1,
        "one agent session makes one session folder under the mount\n--- sync state ---\n{}",
        state_dump(&mount),
    );
    let stream = &found[0];
    await_drained(&mount, stream);
    assert!(
        stream_dir(&mount, stream).join("log").is_dir(),
        "the engine appends the turn to the log of the session\n--- sync state ---\n{}",
        state_dump(&mount),
    );
    assert!(
        stream_dir(&mount, stream)
            .join("cursors")
            .join(format!("writer_{SOURCE}.json"))
            .is_file(),
        "the writer {SOURCE:?} keeps its cursor in the session\n--- sync state ---\n{}",
        state_dump(&mount),
    );
    assert!(
        !unread_text(&mount, stream) && unsent_records(&mount, stream) == 0,
        "a sent turn leaves no unread hook and no unsent record\n--- sync state ---\n{}",
        state_dump(&mount),
    );
    assert!(
        cursor(&mount, stream).is_some(),
        "a sent turn moves the cursor of the session\n--- sync state ---\n{}",
        state_dump(&mount),
    );
}

/// One agent session goes on while its workspace moves from mount A to mount
/// B. The hook of each turn names the mount that the workspace is attached to
/// when the turn ends, so the turn goes into the session folder of that mount
/// only, and that mount sends it.
#[tokio::test]
async fn a_workspace_moved_to_another_mount_sends_its_next_turns_through_that_mount() {
    stash_tests::init_logging();

    let Some(arn) = test_memory_arn() else {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
        return;
    };
    if agent::claude_bin().is_none() {
        tracing::info!("skipping: claude is not on PATH");
        return;
    }

    let tag = marker();
    let actor_a = format!("move_a_{tag}");
    let actor_b = format!("move_b_{tag}");
    let writable = || {
        Source::new(SOURCE, &arn)
            .hydrating(fixture::ACTOR)
            .writable()
    };
    let mut a = Mount::builder().source(writable()).actor(&actor_a).start();
    let source_a = a.source_dir();
    a.await_ready(&source_a, |dir| dir.is_dir());
    let mut b = Mount::builder()
        .source(writable())
        .actor(&actor_b)
        .beside(&a)
        .start();
    let source_b = b.source_dir();
    b.await_ready(&source_b, |dir| dir.is_dir());

    let workspace = a.project().to_string_lossy().into_owned();
    let out = a.cli_bare(&["attach", a.name(), &workspace]);
    assert_eq!(out.code, 0, "attach to A failed:\n{}", out.text);

    tracing::info!("the first turn ends while the workspace is attached to A");
    let before = format!("{tag}before");
    let (answer, session) = agent::ask_in_session(&a, &prompt(&before), None);
    assert!(
        answer.text.to_lowercase().contains(&before),
        "the agent did not say {before:?}\n{}",
        answer.text
    );
    assert_eq!(
        streams(&a),
        std::slice::from_ref(&session),
        "the first turn goes into the session folder of A\n--- sync state of A ---\n{}",
        state_dump(&a),
    );
    assert!(
        streams(&b).is_empty(),
        "B gets no turn while the workspace is attached to A\n--- sync state of B ---\n{}",
        state_dump(&b),
    );
    await_drained(&a, &session);
    let cursor_of_a = cursor(&a, &session);
    let seen = events::await_event_containing(memory_id(&arn), &actor_a, &before)
        .await
        .expect("list the events of A");
    assert!(
        seen.iter()
            .any(|text| text.to_lowercase().contains(&before)),
        "A did not send the first turn\n--- events of A ---\n{}\n--- mount log ---\n{}\n\
         --- transcript ---\n{}",
        seen.join("\n"),
        a.log(),
        transcripts(&a),
    );

    tracing::info!("the workspace moves from A to B");
    let out = a.cli_bare(&["detach", &workspace]);
    assert_eq!(out.code, 0, "detach from A failed:\n{}", out.text);
    let out = b.cli_bare(&["attach", b.name(), &workspace]);
    assert_eq!(out.code, 0, "attach to B failed:\n{}", out.text);

    tracing::info!("the next turn of the same session ends while it is attached to B");
    let after = format!("{tag}after");
    let (answer, resumed) = agent::ask_in_session(&a, &prompt(&after), Some(&session));
    assert!(
        answer.text.to_lowercase().contains(&after),
        "the agent did not say {after:?}\n{}",
        answer.text
    );
    assert_eq!(
        resumed, session,
        "the second turn must belong to the same agent session"
    );
    assert_eq!(
        streams(&b),
        std::slice::from_ref(&session),
        "the turn after the move goes into the session folder of B\n--- sync state of B ---\n{}",
        state_dump(&b),
    );
    await_drained(&b, &session);
    let seen = events::await_event_containing(memory_id(&arn), &actor_b, &after)
        .await
        .expect("list the events of B");
    assert!(
        seen.iter().any(|text| text.to_lowercase().contains(&after)),
        "B did not send the turn after the move\n--- events of B ---\n{}\n--- mount log ---\n{}\n\
         --- transcript ---\n{}",
        seen.join("\n"),
        b.log(),
        transcripts(&b),
    );
    let events_of_b = events::events_for(memory_id(&arn), &actor_b)
        .await
        .expect("list the events of B");
    assert_eq!(
        events::occurrences(&events_of_b, &before),
        0,
        "B must not send the turn from before the attach, which A sent, got {:#?}",
        events::lines(&events_of_b),
    );

    assert!(
        !unread_text(&a, &session) && unsent_records(&a, &session) == 0,
        "A gets no turn after the move\n--- sync state of A ---\n{}",
        state_dump(&a),
    );
    assert_eq!(
        cursor(&a, &session),
        cursor_of_a,
        "the cursor of A stays on the first turn"
    );
    let events_of_a = events::events_for(memory_id(&arn), &actor_a)
        .await
        .expect("list the events of A");
    assert_eq!(
        events::occurrences(&events_of_a, &after),
        0,
        "A must not send the turn after the move, got {:#?}",
        events::lines(&events_of_a),
    );
}

fn sync_state(mount: &Mount) -> String {
    let root = mount.data_root();
    let mut lines = Vec::new();
    walk(&root, &mut lines);
    lines.sort();
    if lines.is_empty() {
        format!("{} is empty", root.display())
    } else {
        lines.join("\n")
    }
}

fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path.display().to_string());
        }
    }
}

/// `delete` sweeps the workspaces attached to the mount: their steering block
/// and hook entry are removed as the mount goes away, so nothing is left
/// pointing at a mount that no longer exists.
#[tokio::test]
async fn delete_detaches_the_mounts_workspaces() {
    stash_tests::init_logging();

    let Some(arn) = test_memory_arn() else {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
        return;
    };

    let mut mount = Mount::builder()
        .source(
            Source::new(SOURCE, &arn)
                .hydrating(fixture::ACTOR)
                .writable(),
        )
        .actor(ACTOR)
        .start();

    // Wait for the projection to be serving before attaching to it.
    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());

    // Attach the workspace, which checks that the integration files exist.
    mount.attach(&[]);
    let steering = mount.project().join("CLAUDE.md");
    let settings_before = fs::read_to_string(mount.settings()).unwrap();
    assert!(
        settings_before.contains("--event turn-end --source claude"),
        "attach should have installed the hook, got:\n{settings_before}"
    );

    // Delete the mount — its `unmount` helper runs `stash delete --yes`.
    mount.unmount();

    // The steering block is gone (the whole file, since it held only our block),
    // and the hook entry is cleared from settings.local.json.
    assert!(
        !steering.exists(),
        "delete should have removed the steering file {}",
        steering.display()
    );
    if let Ok(settings_after) = fs::read_to_string(mount.settings()) {
        assert!(
            !settings_after.contains("--event turn-end --source claude"),
            "delete should have removed the hook, got:\n{settings_after}"
        );
    }
}
