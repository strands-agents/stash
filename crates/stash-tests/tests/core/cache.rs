//! The cache of a mount: what its byte cap holds, how long a record stays
//! as it was fetched, and when a record is fetched again or leaves the mount.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stash_tests::mock_gateway::{MockGateway, Record};
use stash_tests::mount::{Mount, SOURCE, Source, md_files};
use stash_tests::sync::{fire_stop_hook, state_dump, stream_dir, write_transcript};
use stash_tests::{fixture, init_logging, marker, memory_id, provision, search, test_memory_arn};

/// The smallest cap that a config takes.
const CAP_BYTES: usize = stash_config::defaults::CACHE_MAX_BYTES_MIN as usize;

fn arn() -> Option<String> {
    init_logging();
    let arn = test_memory_arn();
    if arn.is_none() {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
    }
    arn
}

fn texts_in(namespace: &str) -> Vec<&'static str> {
    fixture::RECORDS
        .iter()
        .filter(|(ns, _)| *ns == namespace)
        .map(|(_, text)| *text)
        .collect()
}

fn bodies_in(dir: &Path) -> Vec<String> {
    let mut bodies: Vec<String> = md_files(dir)
        .iter()
        .map(|path| fs::read_to_string(path).unwrap_or_default())
        .collect();
    bodies.sort();
    bodies
}

fn await_files(mount: &mut Mount, namespace: &str) {
    let dir = mount.namespace_dir(namespace);
    let expected = texts_in(namespace).len();
    mount.await_ready(&dir, |dir| md_files(dir).len() >= expected);
}

#[test]
fn a_byte_cap_bounds_the_files_a_mount_holds() {
    init_logging();
    // Five records of 22.5% of the cap each, which the mount loads when it
    // starts: they do not all fit.
    let texts: Vec<String> = ["alpha", "bravo", "charlie", "delta", "echo"]
        .map(|word| format!("The {word} record. {}", "x".repeat(CAP_BYTES * 9 / 40)))
        .into();
    let gateway = MockGateway::start();
    gateway.remember(
        texts
            .iter()
            .enumerate()
            .map(|(n, text)| Record {
                id: format!("mem-{n}"),
                namespace: NAMESPACE.to_string(),
                text: text.clone(),
                listed: true,
                // Only a search for its ID finds it, so the searches of the
                // hydration do not each bring back every record.
                answers: vec![format!("mem-{n}")],
            })
            .collect(),
    );
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).hydrating(NAMESPACE))
        .cache_max_bytes(CAP_BYTES)
        .start();
    let dirs = [mount.namespace_dir(NAMESPACE)];
    let files = |dirs: &[std::path::PathBuf]| -> Vec<std::path::PathBuf> {
        dirs.iter().flat_map(|dir| md_files(dir)).collect()
    };
    let root = mount.source_dir();
    mount.await_ready(&root, |_| !files(&dirs).is_empty());
    // The export writes the tree in another process; measure once the files
    // on disk stop changing, not at the first one.
    let snapshot = || -> Vec<(std::path::PathBuf, u64)> {
        files(&dirs)
            .into_iter()
            .map(|path| {
                let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                (path, len)
            })
            .collect()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut last = snapshot();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let now = snapshot();
        if now == last || std::time::Instant::now() > deadline {
            break;
        }
        last = now;
    }

    // The cap is too small for every record, so the cache evicts records,
    // and an evicted record leaves the tree: what is on disk fits in the cap.
    let held = files(&dirs);
    let bytes: u64 = held
        .iter()
        .map(|path| fs::metadata(path).unwrap().len())
        .sum();
    assert!(
        bytes <= CAP_BYTES as u64,
        "{bytes} bytes of records exceed the {CAP_BYTES}-byte cap\n{}",
        mount.tree()
    );
    assert!(
        held.len() < texts.len(),
        "the cap holds every record, so it no longer tests eviction\n{}",
        mount.tree()
    );
    // What stays reads back as a whole record.
    for path in &held {
        let body = fs::read_to_string(path).unwrap_or_default();
        assert!(
            texts.iter().any(|text| body.contains(text.as_str())),
            "{} is not a whole record\n{}",
            path.display(),
            mount.tree()
        );
    }
}

#[tokio::test]
async fn a_backend_change_is_not_seen_while_the_record_is_cached() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::builder()
        .source(Source::new(SOURCE, &arn).hydrating(fixture::CACHE_TEST))
        .start();
    await_files(&mut mount, fixture::CACHE_TEST);

    let dir = mount.namespace_dir(fixture::CACHE_TEST);
    let cached = bodies_in(&dir);
    assert_eq!(cached.len(), 1, "\n{}", mount.tree());

    let record = provision::record_in(memory_id(&arn), fixture::CACHE_TEST)
        .await
        .expect("the seeded cache-test record");

    let rewritten = format!("The release checklist moved to {}.", marker());
    provision::mutate_and_await(memory_id(&arn), &record, &rewritten)
        .await
        .expect("rewrite the record and see it through GetMemoryRecord");

    assert_eq!(
        bodies_in(&dir),
        cached,
        "a cached record must keep serving the body it cached, not {rewritten:?}\n{}",
        mount.tree()
    );
}

// A record whose refresh interval ends is fetched again, and its file follows
// the memory. The memory is a `MockGateway`, so these need no AWS.

const NAMESPACE: &str = "/actor/e2e/facts/";

fn deploy_record(text: &str) -> Record {
    Record {
        id: "mem-deploy".to_string(),
        namespace: NAMESPACE.to_string(),
        text: text.to_string(),
        listed: true,
        answers: Vec::new(),
    }
}

#[test]
fn a_record_whose_refresh_interval_ends_is_fetched_again_and_its_file_follows_the_memory() {
    init_logging();
    let gateway = MockGateway::start();
    gateway.remember(vec![deploy_record("The deploy runs at noon.")]);
    let mut mount = Mount::builder()
        .source(
            gateway
                .memory_source(SOURCE)
                .hydrating(NAMESPACE)
                .refresh_interval(1),
        )
        .start();
    let dir = mount.namespace_dir(NAMESPACE);
    mount.await_ready(&dir, |dir| md_files(dir).len() == 1);
    let file = md_files(&dir).remove(0);
    let first = fs::read_to_string(&file).unwrap();
    assert!(first.starts_with("The deploy runs at noon."), "{first}");

    gateway.remember(vec![deploy_record("The deploy runs at one.")]);

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let now = fs::read_to_string(&file).unwrap_or_default();
        if now.starts_with("The deploy runs at one.") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the file did not follow the memory: {now}\n{}\n{}",
            mount.tree(),
            mount.log()
        );
        sleep(Duration::from_millis(250));
    }
    assert!(
        gateway
            .gateway_calls()
            .iter()
            .any(|call| call.http_method == "GET" && call.path.ends_with("/mem-deploy")),
        "the refresh got the record by its id"
    );
}

// `expiry_interval_seconds`: a file of a source leaves the mount once that
// long passed since its last write or read, and a refresh does not count as
// either.

const SCOPE: &str = "actor/e2e/facts/*";
const TEXT: &str = "The deploy runs at noon.";

/// A mount whose memory source loads one record when it starts, with
/// `source` changing the source, and the file of that record.
fn mount_with_one_record(
    gateway: &MockGateway,
    source: impl Fn(Source) -> Source,
) -> (Mount, PathBuf) {
    gateway.remember(vec![Record {
        id: "mem-deploy".to_string(),
        namespace: NAMESPACE.to_string(),
        text: TEXT.to_string(),
        listed: true,
        answers: Vec::new(),
    }]);
    let mut mount = Mount::builder()
        .source(source(gateway.memory_source(SOURCE).hydrating(NAMESPACE)))
        .start();
    let dir = mount.namespace_dir(NAMESPACE);
    mount.await_ready(&dir, |dir| md_files(dir).len() == 1);
    let file = md_files(&dir).remove(0);
    (mount, file)
}

/// Waits until `file` is gone, at most `limit`, and gives how long it took.
fn await_gone(mount: &Mount, file: &Path, limit: Duration) -> Duration {
    let start = Instant::now();
    while file.exists() {
        assert!(
            start.elapsed() < limit,
            "{} did not leave the mount in {limit:?}\n{}",
            file.display(),
            mount.tree()
        );
        sleep(Duration::from_millis(100));
    }
    start.elapsed()
}

/// Runs the Stop hook of a Claude Code turn that `cat`s `file`, and waits
/// until the read tracker has read the turn.
fn a_turn_reads(mount: &Mount, file: &Path) {
    let session = "expiry-read";
    let transcript = mount.project().join(format!("{session}.jsonl"));
    write_transcript(
        &transcript,
        &[
            json!({"type": "user", "uuid": "u1", "promptSource": "typed",
                   "message": {"content": "When does the deploy run?"}}),
            json!({"type": "assistant", "uuid": "a1", "message": {"content": [
                {"type": "tool_use", "id": "t1", "name": "Bash",
                 "input": {"command": format!("cat '{}'", file.display())}},
            ]}}),
            json!({"type": "user", "uuid": "r1", "toolUseResult": {}, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": TEXT},
            ]}}),
            json!({"type": "assistant", "uuid": "a2",
                   "message": {"content": [{"type": "text", "text": "At noon."}]}}),
        ],
    );
    let hook = fire_stop_hook(mount, session, &transcript);
    assert_eq!(hook.code, 0, "{}", hook.text);
    let stream = stream_dir(mount, session);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let end = fs::read_dir(stream.join("log")).map_or(0, |entries| entries.count() as u64);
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
            "the read tracker did not read the turn\n{}",
            state_dump(mount)
        );
        sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_record_leaves_the_mount_once_its_expiry_interval_ends_and_a_search_brings_it_back() {
    init_logging();
    let gateway = MockGateway::start();
    // The mount writes the file after it starts, so the file cannot leave
    // sooner than its expiry after this.
    let started = Instant::now();
    let (mount, file) = mount_with_one_record(&gateway, |source| source.expiry_interval(2));

    await_gone(&mount, &file, Duration::from_secs(30));
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(2),
        "the file left {took:?} after the mount started, before its 2 s expiry"
    );

    let report = search::json(&mount, &search::path(SCOPE), "deploy");
    assert_eq!(search::hit_paths(&report).len(), 1, "{report}");
    assert!(
        fs::read_to_string(&file).is_ok_and(|text| text.starts_with(TEXT)),
        "the search writes the record again\n{}",
        mount.tree()
    );
}

#[test]
fn a_read_of_a_record_starts_its_expiry_again() {
    init_logging();
    let gateway = MockGateway::start();
    let expiry = Duration::from_secs(4);
    let (mount, file) = mount_with_one_record(&gateway, |source| source.expiry_interval(4));
    let placed = Instant::now();

    sleep(Duration::from_secs(2));
    a_turn_reads(&mount, &file);
    let read = Instant::now();

    // Past the expiry of the write, before the expiry of the read.
    let check = placed + expiry + Duration::from_secs(1);
    assert!(
        check < read + expiry,
        "the read came too late to check: {:?} after the write",
        read - placed
    );
    sleep(check.saturating_duration_since(Instant::now()));
    assert!(
        file.exists(),
        "the read kept the file past the expiry of its write\n{}",
        mount.tree()
    );

    await_gone(&mount, &file, Duration::from_secs(30));
}

#[test]
fn a_refresh_does_not_keep_a_record_past_its_expiry() {
    init_logging();
    let gateway = MockGateway::start();
    // A refresh each second, and an expiry after 3 s: a refresh that counted
    // as a write would keep the file in the mount.
    let (mount, file) = mount_with_one_record(&gateway, |source| {
        source.refresh_interval(1).expiry_interval(3)
    });

    await_gone(&mount, &file, Duration::from_secs(30));
    assert!(
        gateway
            .gateway_calls()
            .iter()
            .any(|call| call.http_method == "GET" && call.path.ends_with("/mem-deploy")),
        "the record was refreshed before it left"
    );
}
