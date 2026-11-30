//! `stash compact`, and the eviction that a mount runs by itself when it is
//! full: what each removes, and what stays. The memory is a `MockGateway`, so
//! the tests need no AWS.

use std::fs;
use std::thread::sleep;
use std::time::Duration;

use stash_tests::init_logging;
use stash_tests::mock_gateway::{MockGateway, Record};
use stash_tests::mount::{Mount, SOURCE, md_files};
use stash_tests::search;

const NAMESPACE: &str = "/actor/e2e/facts/";
const SCOPE: &str = "actor/e2e/facts/*";

/// A record of `NAMESPACE` that a listing returns, so the mount loads it when
/// it starts.
fn listed(id: &str, text: &str) -> Record {
    Record {
        id: id.to_string(),
        namespace: NAMESPACE.to_string(),
        text: text.to_string(),
        listed: true,
        answers: Vec::new(),
    }
}

/// A record of `NAMESPACE` that only a search for `word` finds.
fn found_by(id: &str, text: &str, word: &str) -> Record {
    Record {
        id: id.to_string(),
        namespace: NAMESPACE.to_string(),
        text: text.to_string(),
        listed: false,
        answers: vec![word.to_string()],
    }
}

/// A mount on `gateway` that loads `NAMESPACE` when it starts, once it holds
/// `files` records.
fn mount_holding(gateway: &MockGateway, files: usize) -> Mount {
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).hydrating(NAMESPACE))
        .start();
    let dir = mount.namespace_dir(NAMESPACE);
    mount.await_ready(&dir, |dir| md_files(dir).len() >= files);
    mount
}

/// The size of each record file of `NAMESPACE`, summed.
fn record_bytes(mount: &Mount) -> u64 {
    md_files(&mount.namespace_dir(NAMESPACE))
        .iter()
        .map(|path| fs::metadata(path).map_or(0, |metadata| metadata.len()))
        .sum()
}

/// The text of each record file of `NAMESPACE`, sorted.
fn bodies(mount: &Mount) -> Vec<String> {
    let mut bodies: Vec<String> = md_files(&mount.namespace_dir(NAMESPACE))
        .iter()
        .map(|path| fs::read_to_string(path).unwrap_or_default())
        .collect();
    bodies.sort();
    bodies
}

#[test]
fn compact_to_zero_percent_removes_every_record_and_a_search_brings_one_back() {
    init_logging();
    let gateway = MockGateway::start();
    gateway.remember(vec![
        listed("mem-1", "The deploy runs at noon."),
        listed("mem-2", "The build cache lives in S3."),
        listed("mem-3", "Lunch is on Friday."),
    ]);
    let mount = mount_holding(&gateway, 3);

    let out = mount.cli_bare(&["compact", mount.name(), "--target-percent", "0"]);
    assert_eq!(
        out.code,
        0,
        "{}\n--- mount log ---\n{}",
        out.text,
        mount.log()
    );
    assert!(
        out.text.contains(&format!("Compacted {:?}", mount.name())),
        "{}",
        out.text
    );
    assert!(out.text.contains("removed: 3 files"), "{}", out.text);
    assert!(
        md_files(&mount.namespace_dir(NAMESPACE)).is_empty(),
        "no record file stays\n{}",
        mount.tree()
    );
    assert!(
        mount.mount_point().join("_sources/memory.md").is_file(),
        "the page of the source stays\n{}",
        mount.tree()
    );

    // A removed record is not lost: a search finds it again and writes it back.
    gateway.remember(vec![found_by(
        "mem-1",
        "The deploy runs at noon.",
        "deploy",
    )]);
    let report = search::json(&mount, &search::path(SCOPE), "deploy");
    assert_eq!(search::hit_paths(&report).len(), 1, "{report}");
    assert!(
        bodies(&mount)
            .iter()
            .any(|body| body.contains("The deploy runs at noon.")),
        "{}",
        mount.tree()
    );
}

#[test]
fn compact_older_than_removes_only_the_records_that_came_in_before_the_age() {
    init_logging();
    let gateway = MockGateway::start();
    // A search for "cache" finds only the new record, so it does not place
    // the old one again.
    gateway.remember(vec![
        Record {
            answers: vec!["noon".to_string()],
            ..listed("mem-old", "The deploy runs at noon.")
        },
        found_by("mem-new", "The build cache lives in S3.", "cache"),
    ]);
    let mount = mount_holding(&gateway, 1);

    // The age counts from when the daemon placed each record, so the test
    // waits past the shortest age that the command takes, one minute.
    sleep(Duration::from_secs(65));
    let report = search::json(&mount, &search::path(SCOPE), "cache");
    assert_eq!(search::hit_paths(&report).len(), 1, "{report}");
    assert_eq!(bodies(&mount).len(), 2, "{}", mount.tree());

    let out = mount.cli_bare(&["compact", mount.name(), "--older-than", "1m"]);
    assert_eq!(
        out.code,
        0,
        "{}\n--- mount log ---\n{}",
        out.text,
        mount.log()
    );
    assert!(out.text.contains("removed: 1 file "), "{}", out.text);
    let left = bodies(&mount);
    assert_eq!(left.len(), 1, "{}", mount.tree());
    assert!(
        left[0].contains("The build cache lives in S3."),
        "the record that the search wrote a moment ago stays: {left:?}"
    );
}

#[test]
fn compact_of_a_mount_with_no_daemon_exits_1_and_says_so() {
    init_logging();
    let gateway = MockGateway::start();
    gateway.remember(vec![listed("mem-1", "The deploy runs at noon.")]);
    let mut mount = mount_holding(&gateway, 1);
    mount.stop_daemon();

    let out = mount.cli_bare(&["compact", mount.name()]);
    assert_eq!(out.code, 1, "{}", out.text);
    assert!(
        out.text.contains("the daemon is not running"),
        "{}",
        out.text
    );
    assert_eq!(
        bodies(&mount).len(),
        1,
        "nothing is removed\n{}",
        mount.tree()
    );
}

#[test]
fn a_full_mount_evicts_its_oldest_records_and_keeps_the_one_a_search_just_wrote() {
    // The smallest cap that a config takes, with room for four records of 22.5%
    // of it, so the later searches go over it.
    const CAP_BYTES: usize = stash_config::defaults::CACHE_MAX_BYTES_MIN as usize;
    let words = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"];
    let text = |word: &str| {
        format!(
            "The {word} service runs in region one. {}",
            "x".repeat(CAP_BYTES * 9 / 40)
        )
    };
    init_logging();
    let gateway = MockGateway::start();
    gateway.remember(
        words
            .iter()
            .map(|word| found_by(&format!("mem-{word}"), &text(word), word))
            .collect(),
    );
    let mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).hydrating(NAMESPACE))
        .cache_max_bytes(CAP_BYTES)
        .start();
    mount.await_state("ready");

    for word in words {
        let report = search::json(&mount, &search::path(SCOPE), word);
        assert_eq!(search::hit_paths(&report).len(), 1, "{report}");
        let held = bodies(&mount);
        assert!(
            held.iter().any(|body| body.contains(&text(word))),
            "the record that the search for {word} wrote stays\n{}",
            mount.tree()
        );
        let bytes = record_bytes(&mount);
        assert!(
            bytes <= CAP_BYTES as u64,
            "{bytes} bytes of records after the search for {word} exceed the \
             {CAP_BYTES}-byte budget\n{}",
            mount.tree()
        );
    }

    let held = bodies(&mount);
    assert!(
        held.len() < words.len(),
        "the budget holds every record, so nothing was evicted\n{}",
        mount.tree()
    );
    assert!(
        !held.iter().any(|body| body.contains(&text(words[0]))),
        "the least recently used record leaves first\n{}",
        mount.tree()
    );
}
