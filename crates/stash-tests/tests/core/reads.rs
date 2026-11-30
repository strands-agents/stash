//! Which files of the mount a turn of the agent read, as the read tracker finds
//! them in the tool calls of a Claude Code transcript. A read file is the most
//! recently used, so the next eviction keeps it. No agent runs, and the memory
//! is a `MockGateway`.

use std::fs;
use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stash_tests::init_logging;
use stash_tests::mock_gateway::{MockGateway, Record};
use stash_tests::mount::{Mount, SOURCE, md_files};
use stash_tests::search;
use stash_tests::sync::{fire_stop_hook, state_dump, stream_dir, write_transcript};

const NAMESPACE: &str = "/actor/e2e/facts/";
const SCOPE: &str = "actor/e2e/facts/*";
/// The smallest cap that a config takes.
const CAP_BYTES: usize = stash_config::defaults::CACHE_MAX_BYTES_MIN as usize;
const WORDS: [&str; 5] = ["alpha", "bravo", "charlie", "delta", "echo"];

/// A record of 22.5% of the cap: four fit, and a fifth evicts one, because an
/// eviction keeps 80% of the cap and the new record.
fn text(word: &str) -> String {
    format!(
        "The {word} service runs in region one. {}",
        "x".repeat(CAP_BYTES * 9 / 40)
    )
}

/// A mount that holds the records of the first four words, written by one
/// search each, oldest first, and the path of each.
fn full_mount(gateway: &MockGateway) -> (Mount, Vec<PathBuf>) {
    gateway.remember(
        WORDS
            .iter()
            .map(|word| Record {
                id: format!("mem-{word}"),
                namespace: NAMESPACE.to_string(),
                text: text(word),
                listed: false,
                answers: vec![word.to_string()],
            })
            .collect(),
    );
    let mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).hydrating(NAMESPACE))
        .cache_max_bytes(CAP_BYTES)
        .start();
    mount.await_state("ready");
    let paths = WORDS[..4]
        .iter()
        .map(|word| {
            let report = search::json(&mount, &search::path(SCOPE), word);
            let hits = search::hit_paths(&report);
            assert_eq!(hits.len(), 1, "{report}");
            PathBuf::from(&hits[0])
        })
        .collect();
    (mount, paths)
}

/// Runs the Stop hook of a Claude Code turn whose one tool call is `tool` with
/// `input`, and waits until the read tracker has read the turn.
fn a_turn_calls(mount: &Mount, session: &str, tool: &str, input: Value) {
    let transcript = mount.project().join(format!("{session}.jsonl"));
    write_transcript(
        &transcript,
        &[
            json!({"type": "user", "uuid": "u1", "promptSource": "typed",
                   "message": {"content": "Where does the alpha service run?"}}),
            json!({"type": "assistant", "uuid": "a1", "message": {"content": [
                {"type": "tool_use", "id": "t1", "name": tool, "input": input},
            ]}}),
            json!({"type": "user", "uuid": "r1", "toolUseResult": {}, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "region one"},
            ]}}),
            json!({"type": "assistant", "uuid": "a2",
                   "message": {"content": [{"type": "text", "text": "In region one."}]}}),
        ],
    );
    let hook = fire_stop_hook(mount, session, &transcript);
    assert_eq!(hook.code, 0, "{}", hook.text);
    await_read_tracker(mount, session);
}

/// Waits until the read tracker's cursor of `session` is past each record of
/// its log.
fn await_read_tracker(mount: &Mount, session: &str) {
    let stream = stream_dir(mount, session);
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let end = fs::read_dir(stream.join("log"))
            .map(|entries| entries.count() as u64)
            .unwrap_or(0);
        let next = fs::read(stream.join("cursors/reader_signals.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|cursor| cursor["next"].as_u64())
            .unwrap_or(0);
        if end > 0 && next >= end {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the read tracker did not read {session}\n{}",
            state_dump(mount)
        );
        sleep(Duration::from_millis(250));
    }
}

/// The search of the fifth word writes its record, and the mount evicts one.
fn evict_one(mount: &Mount) {
    let before = md_files(&mount.namespace_dir(NAMESPACE)).len();
    let report = search::json(mount, &search::path(SCOPE), WORDS[4]);
    assert_eq!(search::hit_paths(&report).len(), 1, "{report}");
    assert_eq!(
        md_files(&mount.namespace_dir(NAMESPACE)).len(),
        before,
        "the fifth record takes the place of one\n{}",
        mount.tree()
    );
}

#[test]
fn a_record_that_the_agent_cats_is_kept_and_the_next_oldest_is_evicted() {
    init_logging();
    let gateway = MockGateway::start();
    let (mount, paths) = full_mount(&gateway);

    let command = format!("cat '{}'", paths[0].display());
    a_turn_calls(&mount, "reads-cat", "Bash", json!({ "command": command }));
    evict_one(&mount);

    assert!(
        paths[0].is_file(),
        "the read record stays\n{}",
        mount.tree()
    );
    assert!(
        !paths[1].exists(),
        "the least recently used record goes\n{}",
        mount.tree()
    );
}

#[test]
fn a_record_that_the_read_tool_reads_is_kept_and_the_next_oldest_is_evicted() {
    init_logging();
    let gateway = MockGateway::start();
    let (mount, paths) = full_mount(&gateway);

    let file = paths[0].display().to_string();
    a_turn_calls(&mount, "reads-tool", "Read", json!({ "file_path": file }));
    evict_one(&mount);

    assert!(
        paths[0].is_file(),
        "the read record stays\n{}",
        mount.tree()
    );
    assert!(!paths[1].exists(), "{}", mount.tree());
}

#[test]
fn a_listing_of_the_folder_reads_no_record_so_the_oldest_is_evicted() {
    init_logging();
    let gateway = MockGateway::start();
    let (mount, paths) = full_mount(&gateway);

    let folder = mount.namespace_dir(NAMESPACE).display().to_string();
    let command = format!("ls -la '{folder}'");
    a_turn_calls(&mount, "reads-ls", "Bash", json!({ "command": command }));
    evict_one(&mount);

    assert!(
        !paths[0].exists(),
        "ls shows names, not the record\n{}",
        mount.tree()
    );
    assert!(paths[1].is_file(), "{}", mount.tree());
}

/// The command line of a turn, from the paths of the records, oldest first,
/// and their folder.
type CommandLine = Box<dyn Fn(&[PathBuf], &str) -> String>;

/// The index, oldest first, of the one record of the four that the eviction
/// after a turn whose one tool call runs `command` in a shell removes.
fn evicted_after(command: impl Fn(&[PathBuf], &str) -> String, session: &str) -> usize {
    let gateway = MockGateway::start();
    let (mount, paths) = full_mount(&gateway);
    let folder = mount.namespace_dir(NAMESPACE).display().to_string();
    let line = command(&paths, &folder);
    a_turn_calls(&mount, session, "Bash", json!({ "command": line }));
    evict_one(&mount);
    let gone: Vec<usize> = (0..paths.len()).filter(|&i| !paths[i].exists()).collect();
    assert_eq!(gone.len(), 1, "{line}: one record goes\n{}", mount.tree());
    gone[0]
}

#[test]
fn each_shell_form_that_shows_a_record_reads_it_and_one_that_shows_names_reads_none() {
    init_logging();
    let file = |paths: &[PathBuf], i: usize| format!("'{}'", paths[i].display());
    // `(what, the command line, the record that goes)`: a read record stays,
    // so the oldest that no command read goes.
    let cases: Vec<(&str, CommandLine, usize)> = vec![
        (
            "a for loop over two records",
            Box::new(move |p, _| {
                format!(
                    "for f in {} {}; do cat \"$f\"; done",
                    file(p, 0),
                    file(p, 1)
                )
            }),
            2,
        ),
        (
            "a glob that names one record",
            Box::new(|_, folder| format!("cat '{folder}'/*alpha*")),
            1,
        ),
        (
            "head with a line count, in a pipe after another command",
            Box::new(move |p, _| format!("cd /tmp && head -n 3 {} | wc -l", file(p, 0))),
            1,
        ),
        (
            "an input redirect",
            Box::new(move |p, _| format!("wc -l < {}", file(p, 0))),
            1,
        ),
        (
            "a command inside $(...)",
            Box::new(move |p, _| format!("echo \"$(cat {})\"", file(p, 0))),
            1,
        ),
        (
            "a variable assignment and a timeout before the command",
            Box::new(move |p, _| format!("LANG=C timeout 5 tail -n 1 {}", file(p, 0))),
            1,
        ),
        (
            "sed that prints a line",
            Box::new(move |p, _| format!("sed -n 1p {}", file(p, 0))),
            1,
        ),
        (
            "grep that lists only the names of the files",
            Box::new(|_, folder| format!("grep -rl alpha '{folder}'")),
            0,
        ),
    ];

    let mut wrong = Vec::new();
    for (n, (what, command, expected)) in cases.iter().enumerate() {
        let evicted = evicted_after(command, &format!("reads-shell-{n}"));
        if evicted != *expected {
            wrong.push(format!("{what}: record {evicted} went, not {expected}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
