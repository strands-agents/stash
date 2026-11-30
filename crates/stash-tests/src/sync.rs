use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::mount::{Mount, walk};
use crate::{Output, stash_command};

/// The longest that a turn can wait to be sent, and a margin. The engine can
/// first read a turn at its next scan of the transcripts. A group of fewer
/// than `min_records` then waits until its newest record is `idle` old, and
/// the send takes up to `send_time_limit`.
fn drain_timeout() -> Duration {
    let sync = stash_sync::SyncOptions::default();
    let grouping = stash_backend::Grouping::default();
    sync.scan_interval + grouping.idle + sync.send_time_limit + Duration::from_secs(30)
}
const SETTLE: Duration = Duration::from_secs(6);

pub fn user(uuid: &str, text: &str) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "promptSource": "typed",
        "message": { "content": text },
    })
}

pub fn assistant(uuid: &str, text: &str) -> Value {
    json!({
        "type": "assistant",
        "uuid": uuid,
        "message": { "content": [{ "type": "text", "text": text }] },
    })
}

pub fn write_transcript(path: &Path, entries: &[Value]) {
    fs::write(path, jsonl(entries))
        .unwrap_or_else(|e| panic!("write transcript {}: {e}", path.display()));
}

pub fn append_transcript(path: &Path, entries: &[Value]) {
    append_raw(path, &jsonl(entries));
}

pub fn append_raw(path: &Path, text: &str) {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap_or_else(|e| panic!("open transcript {}: {e}", path.display()));
    file.write_all(text.as_bytes())
        .unwrap_or_else(|e| panic!("append to transcript {}: {e}", path.display()));
}

pub fn fire_stop_hook(mount: &Mount, session: &str, transcript: &Path) -> Output {
    let payload = json!({
        "hook_event_name": "Stop",
        "session_id": session,
        "cwd": mount.project().to_string_lossy(),
        "transcript_path": transcript.to_string_lossy(),
    });
    fire_turn_end_hook(mount, "claude", &payload)
}

/// Runs the turn-end hook of the harness `source` with `payload`, as that
/// harness does at the end of a turn.
pub fn fire_turn_end_hook(mount: &Mount, source: &str, payload: &Value) -> Output {
    let mut child = stash_command()
        .args([
            "hook",
            "--event",
            "turn-end",
            "--source",
            source,
            "--name",
            mount.name(),
        ])
        .env("STASH_DATA_ROOT", mount.data_root())
        .env("STASH_CONTROL_ROOT", mount.control_root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stash hook");

    child
        .stdin
        .take()
        .expect("the hook's stdin is piped")
        .write_all(payload.to_string().as_bytes())
        .expect("write the hook payload");

    let out = child.wait_with_output().expect("wait for stash hook");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));

    Output {
        code: out.status.code().expect("the hook was killed by a signal"),
        text,
    }
}

/// Whether the transcript of this session has text the daemon has not read.
pub fn unread_text(mount: &Mount, session: &str) -> bool {
    let file = session_json(mount, session, "transcript.json");
    // As `Queue::unread_text`: the text of a closed stream is not this mount's.
    if file.get("closed") == Some(&Value::Bool(true)) {
        return false;
    }
    let Some(transcript) = file.get("transcript").and_then(Value::as_str) else {
        return false;
    };
    let length = fs::metadata(transcript).map_or(0, |metadata| metadata.len());
    let offset = file
        .pointer("/read/offset")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    length != offset
}

/// The records of this session that some writer has not sent yet.
pub fn unsent_records(mount: &Mount, session: &str) -> u64 {
    let end = files_in(&stream_dir(mount, session).join("log"))
        .iter()
        .filter_map(|path| path.file_stem()?.to_str()?.parse::<u64>().ok())
        .max()
        .map_or(0, |seq| seq + 1);
    let sent = files_in(&stream_dir(mount, session).join("cursors"))
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("writer_"))
        })
        .filter_map(|path| {
            let cursor: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
            cursor.get("next")?.as_u64()
        })
        .min()
        .unwrap_or(0);
    end.saturating_sub(sent)
}

/// The groups of this session that a writer gave up on, in its `terminal/` or
/// `redrive/`.
pub fn terminal_files(mount: &Mount, session: &str) -> Vec<PathBuf> {
    let Ok(writers) = fs::read_dir(mount.mount_dir().join("writers")) else {
        return Vec::new();
    };
    let prefix = format!("{session}-");
    let mut found: Vec<PathBuf> = writers
        .filter_map(Result::ok)
        .flat_map(|writer| {
            let mut files = files_in(&writer.path().join("terminal"));
            files.extend(files_in(&writer.path().join("redrive")));
            files
        })
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
        })
        .collect();
    found.sort();
    found
}

/// The id of the last transcript entry that the daemon read for this session.
pub fn cursor(mount: &Mount, session: &str) -> Option<String> {
    Some(
        session_json(mount, session, "transcript.json")
            .pointer("/read/last_id")?
            .as_str()?
            .to_string(),
    )
}

fn session_json(mount: &Mount, session: &str, file: &str) -> Value {
    fs::read(stream_dir(mount, session).join(file))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null)
}

pub fn await_drained(mount: &Mount, session: &str) {
    let timeout = drain_timeout();
    let deadline = Instant::now() + timeout;

    while unread_text(mount, session) || unsent_records(mount, session) > 0 {
        assert!(
            Instant::now() < deadline,
            "the sync daemon did not consume {session}'s queue within {}s\
             \n--- sync state ---\n{}\n--- mount log ---\n{}",
            timeout.as_secs(),
            state_dump(mount),
            mount.log(),
        );
        sleep(Duration::from_millis(250));
    }
}

pub fn settle() {
    sleep(SETTLE);
}

pub fn state_dump(mount: &Mount) -> String {
    let root = state_root(mount);
    let mut files = Vec::new();
    walk(&root, &mut files);
    files.sort();

    if files.is_empty() {
        return format!("{} is empty", root.display());
    }
    files
        .iter()
        .map(|path| match fs::read_to_string(path) {
            Ok(body) => format!("{}\n{body}", path.display()),
            Err(e) => format!("{} (unreadable: {e})", path.display()),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn jsonl(entries: &[Value]) -> String {
    entries.iter().map(|entry| format!("{entry}\n")).collect()
}

/// The write-back folders of this mount: `streams/` and `writers/`.
fn state_root(mount: &Mount) -> PathBuf {
    mount.mount_dir()
}

/// `mounts/<name>/streams/<session>/`: the log and cursors of one session.
pub fn stream_dir(mount: &Mount, session: &str) -> PathBuf {
    mount.mount_dir().join("streams").join(session)
}

/// The names of the session folders of this mount, sorted.
pub fn streams(mount: &Mount) -> Vec<String> {
    let Ok(entries) = fs::read_dir(mount.mount_dir().join("streams")) else {
        return Vec::new();
    };
    let mut found: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    found.sort();
    found
}

/// The `terminal/` of writer `sink` of this mount.
pub fn terminal_dir(mount: &Mount, sink: &str) -> PathBuf {
    mount
        .mount_dir()
        .join("writers")
        .join(sink)
        .join("terminal")
}

/// Write `bytes` into `dir` as `name`, through a hidden temporary file, so the
/// sync engine never reads a part of it.
pub fn write_queued_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    fs::create_dir_all(dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
    let temp = dir.join(format!(".{name}.tmp"));
    let path = dir.join(name);
    fs::write(&temp, bytes).unwrap_or_else(|e| panic!("write {}: {e}", temp.display()));
    fs::rename(&temp, &path).unwrap_or_else(|e| panic!("rename to {}: {e}", path.display()));
    path
}

/// Record a Claude `Stop` hook of `session` that the daemon has not read
/// yet, as the daemon records the first hook of a session.
pub fn write_hook_by_hand(mount: &Mount, session: &str, transcript: &Path) -> PathBuf {
    let source = json!({
        "harness": "claude",
        "transcript": transcript.to_string_lossy(),
    });
    write_queued_file(
        &stream_dir(mount, session),
        "transcript.json",
        source.to_string().as_bytes(),
    )
}

/// Put a group in the `terminal/` of writer `sink` for `session`, as the sync
/// engine writes it when the store refuses a group.
pub fn write_terminal_by_hand(mount: &Mount, session: &str, sink: &str, text: &str) -> PathBuf {
    let now = unix_secs();
    let group = json!({
        "stream": session,
        "first": 0,
        "last": 0,
        "records": [{
            "kind": "turns",
            "appended_at": now,
            "read_to": 0,
            "batch": {
                "session": session,
                "turns": [{
                    "role": "USER",
                    "text": text,
                    "at": { "secs_since_epoch": now as u64, "nanos_since_epoch": 0 },
                    "id": format!("handmade{}", unix_nanos()),
                }],
            },
        }],
        "error": "made by the test",
        "failed_at": now,
    });
    write_queued_file(
        &terminal_dir(mount, sink),
        &format!("{session}-{:020}-{:020}.json", 0, 0),
        serde_json::to_vec_pretty(&group)
            .expect("serialize the terminal group")
            .as_slice(),
    )
}

fn unix_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after the unix epoch")
        .as_nanos()
}

fn unix_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after the unix epoch")
        .as_secs_f64()
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            !path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
        })
        .collect();
    found.sort();
    found
}
