//! `stash update`: a new config for a mount, which the daemon applies to that
//! mount only. Each source is a `mock-mcp-stdio` server or a `MockGateway`
//! memory, so these tests need no AWS.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stash_tests::mock_gateway::{MockGateway, turns};
use stash_tests::mount::{Mount, SOURCE, Source};
use stash_tests::sync::{
    assistant, await_drained, fire_stop_hook, state_dump, terminal_files, user,
    write_terminal_by_hand, write_transcript,
};
use stash_tests::{Output, init_logging};

const BODY: &str = "## Key facts\n- Run `make lint` before `make test-unit`.\n";

/// How long the call in flight on the updated mount takes. It is shorter
/// than the 5 seconds that an update gives a call, so the call gets its
/// answer.
const CALL_SECONDS: u64 = 4;

#[test]
fn an_update_restarts_only_its_mount_and_the_other_mount_serves_during_and_after_it() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("kept", program, &[]))
        .source(Source::mcp_command("gone", program, &[]))
        .extraction()
        .start();
    for source in ["kept", "gone"] {
        let page = mount.mount_point().join(format!("_sources/{source}.md"));
        mount.await_ready(&page, |file| file.is_file());
    }
    let mut other = Mount::builder()
        .source(Source::mcp_command("other", program, &[]))
        .beside(&mount)
        .start();
    let page = other.mount_point().join("_sources/other.md");
    other.await_ready(&page, |file| file.is_file());
    let (_, kept_result, _) = mount.tool_call("kept", "echo", &json!({ "x": 1 }));
    let (_, gone_result, _) = mount.tool_call("gone", "echo", &json!({ "x": 2 }));
    let saved = mount.cli_with_input(
        &["note", "save", mount.name(), "--topic", "Build steps"],
        BODY.as_bytes(),
        None,
    );
    assert!(saved.status.success(), "{saved:?}");
    let note = mount.mount_point().join("local/memories/build-steps.md");
    let project = mount.project().display().to_string();
    let attached = mount.cli_bare(&["attach", mount.name(), &project]);
    assert_eq!(attached.code, 0, "{}", attached.text);
    let pid_file = mount.data_root().join("daemon.pid");
    let pid = fs::read_to_string(&pid_file).unwrap();
    let config = fs::read_to_string(mount.config()).unwrap();
    let new = mount.config().with_file_name("new.toml");
    fs::write(&new, config.replace("[sources.gone]", "[sources.added]")).unwrap();
    let new = new.to_string_lossy().into_owned();
    let echo = |mount: &Mount, source: &str, x: u32| {
        let input = format!(r#"{{"x": {x}}}"#);
        let address = format!("{source}/echo");
        mount.cli_within(
            &["tool", "call", mount.name(), &address, "--input", &input],
            Duration::from_secs(30),
        )
    };

    let seconds = format!(r#"{{"seconds": {CALL_SECONDS}}}"#);
    let (waited, updated, during) = std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            mount.cli_bare(&[
                "tool",
                "call",
                mount.name(),
                "kept/wait",
                "--input",
                &seconds,
            ])
        });
        // The call is in flight before the update stops the mount.
        sleep(Duration::from_secs(1));
        let updating = scope.spawn(|| mount.cli_bare(&["update", mount.name(), "--config", &new]));
        mount.await_state("starting");
        let during = echo(&other, "other", 4);
        assert!(
            !updating.is_finished(),
            "the update still waits for the call in flight of its mount"
        );
        (waiting.join().unwrap(), updating.join().unwrap(), during)
    });

    assert_eq!(
        updated.code,
        0,
        "{}\n--- mount log ---\n{}",
        updated.text,
        mount.log()
    );
    assert!(
        updated
            .text
            .contains(&format!("mount {} is updated", mount.name())),
        "{}",
        updated.text
    );
    assert_eq!(
        fs::read_to_string(&pid_file).unwrap(),
        pid,
        "the daemon did not restart"
    );
    assert_eq!(
        waited.code, 0,
        "the call in flight got its answer: {}",
        waited.text
    );
    let (served, took) = during;
    assert_eq!(served.code, 0, "{}", served.text);
    assert!(served.text.contains(r#"{"x":4}"#), "{}", served.text);
    assert!(
        took < Duration::from_secs(CALL_SECONDS),
        "the other mount answered during the update in {took:?}"
    );
    let (called, _) = echo(&mount, "added", 3);
    assert_eq!(called.code, 0, "{}", called.text);
    assert!(called.text.contains(r#"{"x":3}"#), "{}", called.text);
    let (after, _) = echo(&other, "other", 5);
    assert_eq!(after.code, 0, "{}", after.text);
    assert!(after.text.contains(r#"{"x":5}"#), "{}", after.text);
    assert!(
        !mount.mount_point().join("mcp/gone").exists() && !gone_result.exists(),
        "the files of the removed source are gone\n{}",
        mount.tree()
    );
    assert!(
        kept_result.join("call_metadata.json").is_file(),
        "the kept source keeps its files\n{}",
        mount.tree()
    );
    assert_eq!(fs::read_to_string(&note).unwrap(), BODY, "the note stays");
    let steering = fs::read_to_string(mount.project().join("CLAUDE.md")).unwrap();
    assert!(
        steering.contains("`added`") && !steering.contains("`gone`"),
        "the steering names the new sources: {steering}"
    );
    mount.stop_daemon();
}

/// Write `text` as the new config of `mount`, and run `stash update` with it.
fn update_to(mount: &Mount, text: &str) -> Output {
    let new = mount.config().with_file_name("new.toml");
    fs::write(&new, text).unwrap();
    mount.cli_bare(&["update", mount.name(), "--config", &new.to_string_lossy()])
}

/// How long the slow source of the starting mount takes to start.
const SLOW_START_SECONDS: &str = "5";

#[test]
fn an_update_of_a_starting_mount_waits_for_its_start_and_then_applies() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command(
            "slow",
            program,
            &["--slow-start", SLOW_START_SECONDS],
        ))
        .start();
    mount.await_state("starting");
    let config = fs::read_to_string(mount.config()).unwrap();
    let new = format!("{config}description = \"new\"\n");

    let updated = update_to(&mount, &new);

    assert_eq!(
        updated.code,
        0,
        "{}\n--- mount log ---\n{}",
        updated.text,
        mount.log()
    );
    assert!(
        updated
            .text
            .contains(&format!("mount {} is updated", mount.name())),
        "{}",
        updated.text
    );
    let stored = mount.mount_dir().join("config.toml");
    assert_eq!(fs::read_to_string(stored).unwrap(), new);
    mount.stop_daemon();
}

#[test]
fn an_update_with_no_daemon_starts_one_and_it_serves_the_new_config() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("kept", program, &[]))
        .start();
    let page = mount.mount_point().join("_sources/kept.md");
    mount.await_ready(&page, |file| file.is_file());
    mount.stop_daemon();
    let config = fs::read_to_string(mount.config()).unwrap();
    let new = format!("{config}description = \"new\"\n");

    let updated = update_to(&mount, &new);

    assert_eq!(
        updated.code,
        0,
        "{}\n--- mount log ---\n{}",
        updated.text,
        mount.log()
    );
    assert!(
        updated
            .text
            .contains(&format!("mount {} is updated", mount.name())),
        "{}",
        updated.text
    );
    let stored = mount.mount_dir().join("config.toml");
    assert_eq!(fs::read_to_string(stored).unwrap(), new);
    mount.await_state("ready");
    mount.stop_daemon();
}

#[test]
fn a_changed_local_server_has_exited_before_its_new_process_starts() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let lock = stash_tests::mount::scratch_dir().join("server.lock");
    let lock = lock.to_string_lossy();
    let mut mount = Mount::builder()
        .source(Source::mcp_command("locked", program, &["--lock", &lock]))
        .start();
    let page = mount.mount_point().join("_sources/locked.md");
    mount.await_ready(&page, |file| file.is_file());
    let config = fs::read_to_string(mount.config()).unwrap();
    let old_args = format!("args = [\"--lock\", {lock:?}]");
    let new_args = format!("args = [\"--lock\", {lock:?}, \"--slow-start\", \"0\"]");
    assert!(config.contains(&old_args), "{config}");

    let updated = update_to(&mount, &config.replace(&old_args, &new_args));

    assert_eq!(
        updated.code,
        0,
        "{}\n--- mount log ---\n{}",
        updated.text,
        mount.log()
    );
    assert!(
        !updated.text.contains("did not start"),
        "the new server found the old one still holding the lock\n{}\n--- mount log ---\n{}",
        updated.text,
        mount.log()
    );
    let (called, _) = mount.cli_within(
        &[
            "tool",
            "call",
            mount.name(),
            "locked/echo",
            "--input",
            r#"{"x": 1}"#,
        ],
        Duration::from_secs(30),
    );
    assert_eq!(called.code, 0, "{}", called.text);
    assert!(called.text.contains(r#"{"x":1}"#), "{}", called.text);
    mount.stop_daemon();
}

#[test]
fn an_update_prints_each_source_that_did_not_start_with_its_reason_and_exits_0() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("kept", program, &[]))
        .start();
    let page = mount.mount_point().join("_sources/kept.md");
    mount.await_ready(&page, |file| file.is_file());
    let missing = stash_tests::mount::scratch_dir().join("no-such-server");
    let config = fs::read_to_string(mount.config()).unwrap();
    let broken = format!(
        "{config}\n[sources.broken]\nkind = \"mcp\"\ncommand = {:?}\n",
        missing.to_string_lossy()
    );

    let updated = update_to(&mount, &broken);

    assert_eq!(updated.code, 0, "{}", updated.text);
    let lines: Vec<&str> = updated
        .text
        .lines()
        .filter(|line| line.contains("did not start"))
        .collect();
    assert_eq!(lines.len(), 1, "{}", updated.text);
    assert!(
        lines[0].starts_with("source broken did not start: ")
            && lines[0].contains("could not start"),
        "{}",
        updated.text
    );
    assert!(
        updated
            .text
            .contains(&format!("mount {} is updated", mount.name())),
        "{}",
        updated.text
    );
    mount.stop_daemon();
}

#[test]
fn an_update_to_a_variable_with_no_value_waits_for_bind_and_the_bind_serves_the_new_config() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("kept", program, &[]))
        .start();
    let page = mount.mount_point().join("_sources/kept.md");
    mount.await_ready(&page, |file| file.is_file());
    let project = mount.project().display().to_string();
    let attached = mount.cli_bare(&["attach", mount.name(), &project]);
    assert_eq!(attached.code, 0, "{}", attached.text);
    let config = fs::read_to_string(mount.config()).unwrap();

    let updated = update_to(&mount, &format!("{config}description = \"${{team}}\"\n"));

    assert_eq!(updated.code, 0, "{}", updated.text);
    let waits = format!(
        "mount {:?} waits for its config values; run `stash bind {} --set team=VALUE`",
        mount.name(),
        mount.name()
    );
    assert!(updated.text.contains(&waits), "{}", updated.text);
    assert!(
        updated.text.contains(&format!(
            "after the bind, run `stash attach {}` again",
            mount.name()
        )),
        "{}",
        updated.text
    );
    mount.await_state("pending_config_resolution");
    let bound = mount.cli_bare(&["bind", mount.name(), "--set", "team=Team tools"]);
    assert_eq!(bound.code, 0, "{}", bound.text);
    mount.await_state("ready");
    mount.await_ready(&page, |file| {
        fs::read_to_string(file).is_ok_and(|text| text.contains("Team tools"))
    });
    mount.stop_daemon();
}

/// The write-back actor that the mount starts with.
const WRITES_TO: &str = "update-writer-before";
/// The actor that an update moves the trajectory to.
const MOVED_TO: &str = "update-writer-after";
/// The text of the group that the store refused, which no writer may send
/// after the destination moves.
const GAVE_UP: &str = "a batch that the old destination refused";

/// A write that a destination refused stays on disk. When an update moves that
/// kind to another destination, the writer must not send it there: it belongs
/// to the old destination, and `stash redrive` would deliver it to the new one.
/// So the update takes it off the queue, into `dequeued/`, which nothing sends.
#[test]
fn an_update_that_moves_the_trajectory_dequeues_a_failed_write_and_nothing_sends_it() {
    init_logging();
    let gateway = MockGateway::start();
    let source = "mem";
    let mut mount = Mount::builder()
        .source(gateway.memory_source(source).writable())
        .actor(WRITES_TO)
        .start();
    let source_dir = mount.source_dir_in(source);
    mount.await_ready(&source_dir, |dir| dir.is_dir());

    let failed = write_terminal_by_hand(&mount, "gave_up", source, GAVE_UP);
    assert!(
        failed.is_file(),
        "{} should hold the group",
        failed.display()
    );

    let config = fs::read_to_string(mount.config()).unwrap();
    assert!(
        config.contains(WRITES_TO),
        "the mount should write back as {WRITES_TO}:\n{config}"
    );
    let updated = update_to(&mount, &config.replace(WRITES_TO, MOVED_TO));
    assert_eq!(updated.code, 0, "{}", updated.text);
    assert!(
        updated.text.contains("turns"),
        "the update should report that the turns move:\n{}",
        updated.text
    );

    assert!(
        !failed.exists(),
        "the failed group stayed in terminal/: {}",
        failed.display()
    );
    let dequeued = mount
        .mount_dir()
        .join("writers")
        .join(source)
        .join("dequeued");
    let moved: Vec<String> = fs::read_dir(&dequeued)
        .unwrap_or_else(|e| panic!("read {}: {e}", dequeued.display()))
        .filter_map(Result::ok)
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .collect();
    assert!(
        moved.iter().any(|text| text.contains(GAVE_UP)),
        "{} should hold the refused group, holds {moved:?}",
        dequeued.display()
    );

    let redriven = mount.cli_bare(&["redrive", mount.name()]);
    assert!(
        redriven.text.contains("redriven_records: 0"),
        "a redrive must find no group to send to the new destination: {}",
        redriven.text
    );
    mount.stop_daemon();
}

// What an update does to what a source writes back: turns and notes that
// start, stop, or move, what each line of the update says, and where the
// queued and the failed writes go.

/// A mount on `gateway` with one memory source, `memory`, whose table has
/// the extra lines `write`, once it serves.
fn mount_writing(gateway: &MockGateway, write: &str, extraction: bool) -> Mount {
    let mut builder = Mount::builder().source(gateway.memory_source(SOURCE));
    if extraction {
        builder = builder.extraction();
    }
    let mut mount = builder.start();
    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());
    if write.is_empty() {
        return mount;
    }
    // The builder writes no write keys without an actor, so the first config
    // with them comes through an update.
    let out = update_with(&mount, |text| with_write(text, write));
    assert_eq!(out.code, 0, "{}", out.text);
    mount
}

/// `text`, the config of a mount, with `write` as the write keys of its
/// memory source, in place of the ones that it has.
fn with_write(text: &str, write: &str) -> String {
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with("write."))
        .collect();
    let mut out = String::new();
    for line in kept {
        out.push_str(line);
        out.push('\n');
        if line == format!("[sources.{SOURCE}]") {
            out.push_str(write);
        }
    }
    out
}

/// Runs `stash update` of `mount` with its config changed by `change`.
fn update_with(mount: &Mount, change: impl Fn(&str) -> String) -> Output {
    let text = fs::read_to_string(mount.config()).unwrap();
    static UPDATES: AtomicUsize = AtomicUsize::new(0);
    let n = UPDATES.fetch_add(1, Ordering::Relaxed);
    let new = mount.config().with_extension(format!("{n}.toml"));
    let changed = change(&text);
    fs::write(&new, &changed).unwrap();
    // The next update starts from this text.
    fs::write(mount.config(), &changed).unwrap();
    mount.cli_bare(&["update", mount.name(), "--config", &new.to_string_lossy()])
}

/// Captures one turn of `session` that says `marker`.
fn a_turn(mount: &Mount, session: &str, marker: &str) {
    let transcript = mount.project().join(format!("{session}.jsonl"));
    write_transcript(
        &transcript,
        &[
            user(&format!("{marker}-u"), &format!("Remember {marker}.")),
            assistant(&format!("{marker}-a"), &format!("Noted {marker}.")),
        ],
    );
    let hook = fire_stop_hook(mount, session, &transcript);
    assert_eq!(hook.code, 0, "{}", hook.text);
}

fn await_terminal(mount: &Mount, session: &str) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while terminal_files(mount, session).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the writer did not give up on the group\n{}\n{}",
            state_dump(mount),
            mount.log()
        );
        sleep(Duration::from_millis(250));
    }
}

/// The files that an update set aside for the writer of the memory source.
fn dequeued(mount: &Mount) -> Vec<PathBuf> {
    fs::read_dir(
        mount
            .mount_dir()
            .join("writers")
            .join(SOURCE)
            .join("dequeued"),
    )
    .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
    .unwrap_or_default()
}

/// The text of each turn that the memory took for `actor`.
fn texts_for(gateway: &MockGateway, actor: &str) -> Vec<String> {
    gateway
        .events()
        .iter()
        .filter(|event| event["actorId"] == actor)
        .flat_map(turns)
        .map(|(_, text)| text)
        .collect()
}

fn line_of<'a>(out: &'a Output, label: &str) -> &'a str {
    out.text
        .lines()
        .find(|line| line.contains(label))
        .unwrap_or_else(|| panic!("no line of {label:?}:\n{}", out.text))
}

#[test]
fn turns_that_stop_are_not_sent_and_their_failed_write_is_set_aside() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_writing(
        &gateway,
        "write.trajectory.actor = \"alice\"\nwrite.notes.namespace = \"/notes/alice/\"\n",
        true,
    );
    gateway.fail_events(usize::MAX, "400 Bad Request");
    a_turn(&mount, "stops", "apple");
    await_terminal(&mount, "stops");
    gateway.fail_events(0, "200 OK");
    let before = gateway.events().len();

    // The writer stays, for the notes, and its turns stop.
    let out = update_with(&mount, |text| {
        with_write(text, "write.notes.namespace = \"/notes/alice/\"\n")
    });
    assert_eq!(out.code, 0, "{}", out.text);
    let line = line_of(&out, "memory turns");
    assert!(
        line.trim_start().starts_with('-')
            && line.contains("stops: no queued write; 1 failed write goes to dequeued/"),
        "{line}"
    );
    assert_eq!(dequeued(&mount).len(), 1, "{}", state_dump(&mount));

    a_turn(&mount, "after", "banana");
    sleep(Duration::from_secs(5));
    assert_eq!(
        gateway.events().len(),
        before,
        "no turn goes after the turns stop"
    );
}

#[test]
fn turns_that_start_on_a_new_writer_send_only_the_turns_after_the_update() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_writing(&gateway, "", false);
    a_turn(&mount, "before", "apple");

    let out = update_with(&mount, |text| {
        with_write(text, "write.trajectory.actor = \"alice\"\n")
    });
    assert_eq!(out.code, 0, "{}", out.text);
    let line = line_of(&out, "memory turns");
    assert!(
        line.contains("+") && line.contains("starts with the writes after the update"),
        "{line}"
    );

    a_turn(&mount, "after", "banana");
    await_drained(&mount, "after");
    sleep(Duration::from_secs(2));
    let alice = texts_for(&gateway, "alice");
    assert!(
        alice.iter().any(|text| text.contains("banana")),
        "{alice:?}"
    );
    assert!(
        !alice.iter().any(|text| text.contains("apple")),
        "a turn from before the update is not sent: {alice:?}"
    );
}

/// Turns that start on a writer that already writes the notes also send the
/// turns that the writer queued before the update: the capture of the notes
/// queued them, and they go with the writes after the update.
#[test]
fn turns_that_start_on_a_writer_of_notes_also_send_the_turns_queued_before_the_update() {
    init_logging();
    let gateway = MockGateway::start();
    let notes = "write.notes.namespace = \"/notes/alice/\"\n";
    let mount = mount_writing(&gateway, notes, true);
    a_turn(&mount, "before", "apple");

    let out = update_with(&mount, |text| {
        with_write(
            text,
            &format!("{notes}write.trajectory.actor = \"alice\"\n"),
        )
    });
    assert_eq!(out.code, 0, "{}", out.text);
    let line = line_of(&out, "memory turns");
    assert!(
        line.contains("+")
            && line.contains("starts: 1 queued write from before the update also goes"),
        "{line}\n{}",
        out.text
    );
    assert!(
        !out.text.contains("memory notes"),
        "the notes do not change\n{}",
        out.text
    );

    a_turn(&mount, "after", "banana");
    await_drained(&mount, "before");
    await_drained(&mount, "after");
    let alice = texts_for(&gateway, "alice");
    for word in ["apple", "banana"] {
        assert!(
            alice.iter().any(|text| text.contains(word)),
            "{word}: {alice:?}"
        );
    }
}

#[test]
fn notes_that_move_to_another_namespace_set_aside_their_records_file_and_failed_write() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_writing(
        &gateway,
        "write.notes.namespace = \"/notes/alice/\"\n",
        true,
    );
    let save = |topic: &str| {
        let out = mount.cli_with_input(
            &["note", "save", mount.name(), "--topic", topic],
            BODY.as_bytes(),
            None,
        );
        assert!(out.status.success(), "{out:?}");
    };
    // A note that the memory takes makes the records file, and one that it
    // refuses waits in terminal.
    save("Build steps");
    let records = mount
        .mount_dir()
        .join("writers")
        .join(SOURCE)
        .join("records.json");
    let deadline = Instant::now() + Duration::from_secs(120);
    while !records.is_file() {
        assert!(
            Instant::now() < deadline,
            "no records file\n{}",
            state_dump(&mount)
        );
        sleep(Duration::from_millis(250));
    }
    gateway.refuse_records(true);
    save("Release steps");
    let deadline = Instant::now() + Duration::from_secs(120);
    while !fs::read_dir(
        mount
            .mount_dir()
            .join("writers")
            .join(SOURCE)
            .join("terminal"),
    )
    .is_ok_and(|mut entries| entries.next().is_some())
    {
        assert!(
            Instant::now() < deadline,
            "the refused note did not wait in terminal\n{}",
            state_dump(&mount)
        );
        sleep(Duration::from_millis(250));
    }
    gateway.refuse_records(false);

    let out = update_with(&mount, |text| {
        with_write(text, "write.notes.namespace = \"/notes/bob/\"\n")
    });
    assert_eq!(out.code, 0, "{}", out.text);
    let line = line_of(&out, "memory notes");
    assert!(
        line.contains("~")
            && line.contains("moves:")
            && line.contains("1 failed write goes to dequeued/"),
        "{line}"
    );
    let aside: Vec<String> = dequeued(&mount)
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(
        aside.iter().any(|name| name == "records.json") && aside.len() == 2,
        "the records file and the failed write: {aside:?}"
    );

    let made = || -> Vec<Value> {
        gateway
            .calls()
            .into_iter()
            .filter(|call| call.path.ends_with("/memoryRecords/batchCreate"))
            .map(|call| call.body)
            .collect()
    };
    let before = made().len();
    save("Deploy steps");
    let deadline = Instant::now() + Duration::from_secs(120);
    while made().len() <= before {
        assert!(
            Instant::now() < deadline,
            "the new note was not sent\n{}",
            state_dump(&mount)
        );
        sleep(Duration::from_millis(250));
    }
    let last = made().pop().unwrap().to_string();
    assert!(last.contains("/notes/bob/"), "the new destination: {last}");
}

#[test]
fn an_update_of_only_the_text_or_the_harnesses_says_what_changed() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_writing(&gateway, "", false);

    // A comment does not change what the config says.
    let out = update_with(&mount, |text| format!("# a comment\n{text}"));
    assert_eq!(out.code, 0, "{}", out.text);
    assert!(out.text.contains("no change"), "{}", out.text);

    // A default value written out is a new text that changes nothing else.
    let out = update_with(&mount, |text| {
        text.replacen(
            "harnesses = ",
            "refresh_interval_seconds = 0\nharnesses = ",
            1,
        )
    });
    assert_eq!(out.code, 0, "{}", out.text);
    assert!(
        line_of(&out, "config").contains("a new text, with the same sources and writers"),
        "{}",
        out.text
    );

    let out = update_with(&mount, |text| {
        text.replace(
            "harnesses = [\"claude\"]",
            "harnesses = [\"claude\", \"kiro\"]",
        )
    });
    assert_eq!(out.code, 0, "{}", out.text);
    assert!(
        line_of(&out, "harnesses").contains("changed: run `stash attach` again in each workspace"),
        "{}",
        out.text
    );
}

#[test]
fn an_update_whose_only_source_cannot_start_applies_and_exits_1_with_why() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_writing(&gateway, "", false);

    let out = update_with(&mount, |text| {
        let head = text.split("\n[sources.").next().unwrap_or(text);
        format!("{head}\n[sources.broken]\nkind = \"mcp\"\ncommand = \"/no/such/server\"\n")
    });
    assert_eq!(out.code, 1, "{}", out.text);
    assert!(
        out.text.contains("applied, but the mount failed") && out.text.contains("/no/such/server"),
        "{}",
        out.text
    );
}

#[test]
fn an_update_cannot_change_the_mount_point_or_the_cache_budget() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = mount_writing(&gateway, "", false);
    let point = mount.mount_point().display().to_string();
    for (key, change) in [
        (
            "mount_point",
            Box::new(move |text: &str| text.replace(&point, &format!("{point}-moved")))
                as Box<dyn Fn(&str) -> String>,
        ),
        (
            "cache_max_bytes",
            Box::new(|text: &str| {
                text.replacen(
                    "harnesses = ",
                    "cache_max_bytes = 20000000\nharnesses = ",
                    1,
                )
            }),
        ),
    ] {
        let text = fs::read_to_string(mount.config()).unwrap();
        let out = update_with(&mount, &change);
        // A refused update leaves the stored config as it was.
        fs::write(mount.config(), &text).unwrap();
        assert_eq!(out.code, 1, "{key}: {}", out.text);
        assert!(
            out.text
                .contains(&format!("an update cannot change `{key}`")),
            "{}",
            out.text
        );
    }
}
