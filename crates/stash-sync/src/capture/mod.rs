//! The transcript producer. A turn-end hook records where the transcript of
//! its stream is (`transcript.json`). The queue actor then reads the
//! transcript from the byte where it stopped, which the same file keeps, and
//! appends the turns that it found as one record. A detach of the session's
//! workspace from the mount closes the stream, so no read takes its text until
//! its next hook to the mount.

pub mod claude;
pub mod codex;
pub mod kiro;

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use stash_backend::{Role, SessionId, TrajectoryBatch, Turn, from_epoch_secs};

use crate::error::{Result, SyncError};
use crate::harness::Harness;
use crate::queue::{Queue, Record, read_json};

/// One record pulled from a transcript.
#[derive(Clone, Debug)]
pub struct CaptureRecord {
    pub role: Role,
    pub text: String,
    /// Epoch seconds.
    pub ts: f64,
    /// When the harness wrote the transcript entry, epoch seconds, or `None`
    /// when the entry has no timestamp that parses.
    pub written_at: Option<f64>,
    /// Per-record event discriminator, part of the turn's dedup id.
    pub event: String,
    /// The directory where the harness wrote the entry, when it records one:
    /// Claude Code does, for each entry.
    pub cwd: Option<PathBuf>,
}

/// `transcript.json` of a hook session: which harness wrote its transcript,
/// where the transcript is, and how far the queue actor has read it. Only the
/// queue actor writes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct TranscriptFile {
    harness: Harness,
    transcript: PathBuf,
    /// Transcript entries written before this are not sent, because the
    /// workspace was not attached to this mount then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<f64>,
    /// The canonical directory that the session runs in, when its hook says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<PathBuf>,
    /// The workspace of the session is detached from this mount
    /// ([`Queue::close_streams`]). A new hook opens the stream again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    closed: bool,
    #[serde(default)]
    read: ReadState,
}

/// How far the queue actor has read a transcript.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct ReadState {
    /// The byte after the last complete line read.
    offset: u64,
    /// The id of the last entry read, to find the place again when the
    /// harness rewrites the transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_id: Option<String>,
    /// The end of the stream's log when this was written. A record past it
    /// was appended by a read whose write of this file was lost.
    #[serde(default)]
    log_end: u64,
}

impl Queue {
    /// Record a turn-end hook of `harness`. `None` when the hook names no
    /// transcript to read.
    pub(crate) fn record_hook(
        &self,
        harness: Harness,
        payload: &Value,
        since: Option<f64>,
        cwd: Option<PathBuf>,
    ) -> Result<Option<SessionId>> {
        let Some(transcript) = harness.transcript().transcript_path(payload)? else {
            return Ok(None);
        };
        let stream = session_of(payload)?;
        let old = self.read_transcript_file(&stream)?;
        let file = TranscriptFile {
            harness,
            transcript,
            since,
            cwd,
            closed: false,
            read: old.as_ref().map(|old| old.read.clone()).unwrap_or_default(),
        };
        if old.as_ref() != Some(&file) {
            self.write_json(&self.transcript_file(&stream), &file)?;
        }
        Ok(Some(stream))
    }

    /// Read the transcript of each hook session past where the engine stopped.
    /// With extraction, each read updates the count of its session. A read
    /// that finds turns appends one [`Record::Turns`]. Returns whether any
    /// read appended.
    pub(crate) fn read_hooks(&self, now: f64) -> bool {
        let mut appended = false;
        for stream in self.streams() {
            match self.read_transcript(&stream, now) {
                Ok(read) => appended |= read,
                Err(error) => {
                    tracing::error!(
                        "sync: could not read the transcript of stream {stream}: {error}"
                    );
                }
            }
        }
        appended
    }

    /// Read each stream whose session runs inside `workspace` one last time,
    /// then close it, because the workspace is detached from this mount. The
    /// last read takes the text that the harness wrote after the last hook.
    /// Returns whether a read appended.
    pub(crate) fn close_streams(&self, workspace: &Path, now: f64) -> Result<bool> {
        let mut appended = false;
        for stream in self.streams() {
            let Some(file) = self.read_transcript_file(&stream)? else {
                continue;
            };
            if file.closed || !file.cwd.is_some_and(|cwd| cwd.starts_with(workspace)) {
                continue;
            }
            appended |= self.read_transcript(&stream, now)?;
            if let Some(mut file) = self.read_transcript_file(&stream)? {
                file.closed = true;
                self.write_json(&self.transcript_file(&stream), &file)?;
            }
        }
        Ok(appended)
    }

    pub(crate) fn read_transcript(&self, stream: &SessionId, now: f64) -> Result<bool> {
        self.read_transcript_with(stream, now, false)
    }

    /// Read the transcript named by a hook before acknowledging that hook.
    /// Unlike a background scan, this is an error when the transcript is gone:
    /// a successful hook must mean that its complete records are in the log.
    pub(crate) fn capture_transcript(&self, stream: &SessionId, now: f64) -> Result<bool> {
        self.read_transcript_with(stream, now, true)
    }

    fn read_transcript_with(
        &self,
        stream: &SessionId,
        now: f64,
        transcript_required: bool,
    ) -> Result<bool> {
        let Some(mut file) = self.read_transcript_file(stream)? else {
            return Ok(false);
        };
        if file.closed {
            return Ok(false);
        }
        let reader = file.harness.transcript();
        let mut position = self.read_position(stream, file.read.clone())?;
        let length = match fs::metadata(&file.transcript) {
            Ok(metadata) => metadata.len(),
            // The harness has not written the transcript yet.
            Err(error) if error.kind() == io::ErrorKind::NotFound && !transcript_required => {
                return Ok(false);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(SyncError::Capture(format!(
                    "transcript {} is no longer available",
                    file.transcript.display()
                )));
            }
            Err(error) => return Err(error.into()),
        };
        let rewritten = length < position.offset;
        if rewritten {
            position.offset = resume_after(&*reader, &file.transcript, &position)?;
        }
        let (entries, offset) = complete_lines(&file.transcript, position.offset)?;
        if offset == position.offset && !rewritten {
            return Ok(false);
        }
        let turns = turns_of(
            &*reader,
            &entries,
            stream,
            file.since,
            file.cwd.as_deref(),
            now,
        );
        let last_id = entries
            .iter()
            .rev()
            .find_map(|entry| reader.entry_id(entry))
            .map(str::to_owned)
            .or(position.last_id);
        drop(entries);
        // The count keeps its own offset, so it takes only the text that no
        // tool-end hook counted. A count that fails costs at most one request,
        // so the turns still go.
        if self.extraction
            && let Err(error) =
                self.count_text(stream, file.harness, &file.transcript, file.since, now)
        {
            tracing::error!("sync: could not count the read of stream {stream}: {error}");
        }
        let appended = !turns.is_empty();
        if appended {
            let record = Record::Turns {
                appended_at: now,
                read_to: offset,
                batch: TrajectoryBatch::new(stream.clone(), turns),
            };
            self.append(stream, &record)?;
        }
        file.read = ReadState {
            offset,
            last_id,
            log_end: self.log_end(stream)?,
        };
        self.write_json(&self.transcript_file(stream), &file)?;
        Ok(appended)
    }

    /// Whether `stream` is a hook session whose transcript still exists.
    pub(crate) fn has_transcript(&self, stream: &SessionId) -> io::Result<bool> {
        let file = self
            .read_transcript_file(stream)
            .map_err(io::Error::other)?;
        Ok(file.is_some_and(|file| file.transcript.exists()))
    }

    /// Whether the transcript of `stream` has text the engine has not read.
    /// The text of a closed stream is not this mount's.
    pub(crate) fn unread_text(&self, stream: &SessionId) -> io::Result<bool> {
        let Some(file) = self
            .read_transcript_file(stream)
            .map_err(io::Error::other)?
            .filter(|file| !file.closed)
        else {
            return Ok(false);
        };
        let length = match fs::metadata(&file.transcript) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let offset = self
            .read_position(stream, file.read)
            .map_err(io::Error::other)?
            .offset;
        Ok(length != offset)
    }

    fn read_transcript_file(&self, stream: &SessionId) -> Result<Option<TranscriptFile>> {
        Ok(read_json(&self.transcript_file(stream))?)
    }

    /// Where the next read of `stream` starts, from the saved `read`. A crash
    /// between an append and the write of `transcript.json` leaves a turns
    /// record past `log_end`; its `read_to` is where the read reached, so the
    /// text is not read twice. A note saved after the crash can follow it.
    fn read_position(&self, stream: &SessionId, mut read: ReadState) -> Result<ReadState> {
        let end = self.log_end(stream)?;
        if end > read.log_end
            && let Some(read_to) = self
                .read_records(stream, read.log_end, (end - read.log_end) as usize)?
                .into_iter()
                .rev()
                .find_map(|(_, record)| match record {
                    Record::Turns { read_to, .. } => Some(read_to),
                    _ => None,
                })
        {
            read.offset = read_to;
            read.log_end = end;
        }
        Ok(read)
    }
}

/// The turns of `entries`, without those written before the attach. A
/// `TOOL` turn keeps the directory of its entry, or else `session_cwd`, the
/// directory that the session's hook named.
fn turns_of(
    reader: &dyn Transcript,
    entries: &[Value],
    stream: &SessionId,
    since: Option<f64>,
    session_cwd: Option<&Path>,
    now: f64,
) -> Vec<Turn> {
    reader
        .capture_records(entries, now)
        .iter()
        .filter(|record| after_attach(record, since))
        .filter_map(|record| {
            let cwd = if record.role == Role::Tool {
                record.cwd.as_deref().or(session_cwd).map(Path::to_path_buf)
            } else {
                None
            };
            Some(to_turn(stream, record)?.with_cwd(cwd))
        })
        .collect()
}

/// Whether `record` was written at or after `since`, the attach time. A record
/// with no time is kept: a turn that cannot be dated is not dropped.
pub(crate) fn after_attach(record: &CaptureRecord, since: Option<f64>) -> bool {
    !since
        .zip(record.written_at)
        .is_some_and(|(since, written)| written < since)
}

pub(crate) fn session_of(payload: &Value) -> Result<SessionId> {
    payload
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| SyncError::Config("hook payload has no session_id".into()))
        .and_then(|id| SessionId::try_from(id).map_err(SyncError::Config))
}

/// `record` as a turn, or `None` when its text is empty or only whitespace.
fn to_turn(stream: &SessionId, record: &CaptureRecord) -> Option<Turn> {
    if record.text.trim().is_empty() {
        return None;
    }
    Some(Turn::new(
        record.role,
        record.text.clone(),
        from_epoch_secs(record.ts),
        turn_id(stream, &record.event, &record.text),
    ))
}

/// The id of a turn, the same each time its entry is read: the non-empty
/// parts of `(stream, event, sha256(text)[:16])` joined by `#`. It is part of
/// the content key, so a change to it makes each resend a new event.
fn turn_id(stream: &SessionId, event: &str, text: &str) -> String {
    let short: String = Sha256::digest(text.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    [stream.as_str(), event, &short]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("#")
}

/// The entries of the complete lines of `path` from byte `from` on, and the
/// byte after the last one. A last line with no newline is still being
/// written, so it waits for the next read. A line that does not parse is
/// passed over.
pub(crate) fn complete_lines(path: &Path, from: u64) -> io::Result<(Vec<Value>, u64)> {
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let complete = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    bytes.truncate(complete);
    let entries = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    Ok((entries, from + complete as u64))
}

/// Where to read again in a transcript that the harness rewrote, because it is
/// now shorter than the offset: after the line of the last entry read. When
/// that entry is gone, the read goes on from the end, and the text not read
/// before the rewrite is not sent.
fn resume_after(reader: &dyn Transcript, path: &Path, read: &ReadState) -> Result<u64> {
    let bytes = fs::read(path)?;
    let mut end_of_line = 0u64;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        end_of_line += line.len() as u64;
        let found = serde_json::from_slice::<Value>(line)
            .ok()
            .is_some_and(|entry| reader.entry_id(&entry) == read.last_id.as_deref());
        if found && read.last_id.is_some() {
            return Ok(end_of_line);
        }
    }
    tracing::warn!(
        "sync: {} was rewritten without the last entry read; reading on from its end",
        path.display()
    );
    Ok(bytes.len() as u64)
}

/// A harness-specific transcript reader.
pub trait Transcript: Send + Sync {
    /// The transcript that a turn-end hook `payload` names, or `None` when the
    /// hook names nothing to read.
    fn transcript_path(&self, payload: &Value) -> Result<Option<PathBuf>>;
    /// The id of a transcript entry, or `None` for an entry that has none.
    fn entry_id<'a>(&self, entry: &'a Value) -> Option<&'a str>;
    /// The records of `entries`, new entries of the transcript. `ts` is the
    /// time of a turn whose entry has none. A `stash note save` call, its
    /// result, and the request for a note give no record.
    fn capture_records(&self, entries: &[Value], ts: f64) -> Vec<CaptureRecord>;
    /// Whether `entries`, new entries of the transcript, hold a
    /// `stash note save` call of the main agent.
    fn saves_a_note(&self, entries: &[Value]) -> bool;
}

// shortcut: a reader finds the id of a `stash note save` call only in
// the entries of its own read, so a scan between the call and its result sends
// the result as a TOOL turn; keep the open call ids in `notes.json` if that
// shows in the logs.
/// Whether the shell `command` runs `stash note save`: the word
/// `stash`, or a path that ends in `/stash`, then `note save`. A
/// quoted mention, as in `grep "stash note save"`, does not run it.
pub(crate) fn runs_note_save(command: &str) -> bool {
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'))
        .filter(|word| !word.is_empty())
        .collect();
    words.windows(3).any(|window| {
        matches!(window, [program, "note", "save"]
            if *program == "stash" || program.ends_with("/stash"))
    })
}

/// The `transcript_path` of a `Stop` payload, as Claude and Codex send it.
/// Another event names nothing to read.
pub(crate) fn stop_transcript_path(payload: &Value) -> Result<Option<PathBuf>> {
    if payload.get("hook_event_name").and_then(Value::as_str) != Some("Stop") {
        return Ok(None);
    }
    transcript_path_of(payload)
        .map(Some)
        .ok_or_else(|| SyncError::Capture("Stop payload missing 'transcript_path'".into()))
}

/// The `transcript_path` of a hook `payload` of Claude Code or Codex.
pub(crate) fn transcript_path_of(payload: &Value) -> Option<PathBuf> {
    payload
        .get("transcript_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// The RFC 3339 `timestamp` field of a transcript entry, in epoch seconds.
pub(crate) fn entry_time(entry: &serde_json::Value) -> Option<f64> {
    let text = entry.get("timestamp")?.as_str()?;
    let time =
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()?;
    Some(time.unix_timestamp() as f64 + f64::from(time.nanosecond()) / 1e9)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;
    use crate::notes::tests::tool_end_payload;
    use crate::queue::tests::{cleanup, scratch, texts, transcript};
    use serde_json::json;

    #[test]
    fn a_tool_turn_keeps_the_directory_of_its_entry_or_else_of_its_session() {
        let queue = scratch();
        let path = queue.root().join("s-cwd.jsonl");
        let lines = [
            json!({"type": "user", "uuid": "u0", "promptSource": "typed", "cwd": "/w/sub",
                   "message": {"content": "read a"}}),
            json!({"type": "assistant", "uuid": "a1", "cwd": "/w/sub",
                   "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash",
                                            "input": {"command": "cat a.md"}}]}}),
            json!({"type": "user", "uuid": "r1",
                   "message": {"content": [{"type": "tool_result", "tool_use_id": "t1",
                                            "content": "# A"}]}}),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, text).unwrap();
        let payload = json!({"hook_event_name": "Stop", "session_id": "s-cwd",
                             "transcript_path": path.to_string_lossy()});
        let stream = queue
            .record_hook(Harness::Claude, &payload, None, Some(PathBuf::from("/w")))
            .unwrap()
            .unwrap();

        queue.capture_transcript(&stream, 10.0).unwrap();
        let records = queue.read_records(&stream, 0, 10).unwrap();
        let cwds: Vec<(Role, Option<PathBuf>)> = records
            .iter()
            .flat_map(|(_, record)| record.batch().unwrap().turns.iter())
            .map(|turn| (turn.role, turn.cwd.clone()))
            .collect();
        cleanup(&queue);

        assert_eq!(
            cwds,
            [
                (Role::User, None),
                (Role::Tool, Some(PathBuf::from("/w/sub"))),
                (Role::Tool, Some(PathBuf::from("/w"))),
            ],
            "only a tool turn has a directory: its entry's, or else the hook's"
        );
    }

    fn hook(queue: &Queue, payload: &Value) -> SessionId {
        queue
            .record_hook(Harness::Claude, payload, None, None)
            .unwrap()
            .unwrap()
    }

    fn prompt(uuid: &str, text: &str) -> String {
        format!(
            "{}\n",
            json!({"type": "user", "uuid": uuid, "promptSource": "typed", "message": {"content": text}})
        )
    }

    fn transcript_path(payload: &Value) -> PathBuf {
        PathBuf::from(payload["transcript_path"].as_str().unwrap())
    }

    #[test]
    fn a_hook_is_recorded_at_once_and_its_turns_are_read_later() {
        let queue = scratch();
        let payload = transcript(&queue, "s1", &["hello"]);

        let stream = hook(&queue, &payload);
        assert!(texts(&queue, &stream).is_empty(), "the hook reads nothing");

        queue.read_hooks(2.0);
        assert_eq!(texts(&queue, &stream), [["hello"]]);
        cleanup(&queue);
    }

    #[test]
    fn only_a_hook_that_changes_the_source_writes_it() {
        let queue = scratch();
        let payload = transcript(&queue, "s1", &["hello"]);
        let stream = hook(&queue, &payload);
        let file = queue.transcript_file(&stream);
        let first = std::fs::metadata(&file).unwrap().ino();

        hook(&queue, &payload);
        assert_eq!(
            std::fs::metadata(&file).unwrap().ino(),
            first,
            "not written again"
        );

        queue
            .record_hook(Harness::Claude, &payload, Some(5.0), None)
            .unwrap();
        assert_ne!(
            std::fs::metadata(&file).unwrap().ino(),
            first,
            "a new attach time is written"
        );
        cleanup(&queue);
    }

    #[test]
    fn a_hook_that_changes_the_source_keeps_where_the_read_stopped() {
        let queue = scratch();
        let payload = transcript(&queue, "s1", &["hello"]);
        let stream = hook(&queue, &payload);
        queue.read_hooks(2.0);
        let read = queue.read_transcript_file(&stream).unwrap().unwrap().read;
        assert_ne!(read, ReadState::default(), "the read is saved");

        queue
            .record_hook(Harness::Claude, &payload, Some(5.0), None)
            .unwrap();

        let file = queue.read_transcript_file(&stream).unwrap().unwrap();
        assert_eq!(file.since, Some(5.0));
        assert_eq!(file.read, read);
        cleanup(&queue);
    }

    #[test]
    fn a_hook_that_names_no_transcript_records_nothing() {
        let queue = scratch();
        let other = json!({"hook_event_name": "PreToolUse", "session_id": "s1"});

        assert_eq!(
            queue
                .record_hook(Harness::Claude, &other, None, None)
                .unwrap(),
            None
        );
        assert!(queue.streams().is_empty());
        cleanup(&queue);
    }

    #[test]
    fn each_read_appends_only_the_lines_after_the_offset() {
        let queue = scratch();
        let stream = hook(&queue, &transcript(&queue, "s1", &["one"]));
        queue.read_hooks(2.0);

        hook(&queue, &transcript(&queue, "s1", &["one", "two"]));
        queue.read_hooks(4.0);
        queue.read_hooks(5.0);

        assert_eq!(texts(&queue, &stream), [["one"], ["two"]]);
        cleanup(&queue);
    }

    fn hook_in(queue: &Queue, payload: &Value, cwd: &str) -> SessionId {
        queue
            .record_hook(Harness::Claude, payload, None, Some(cwd.into()))
            .unwrap()
            .unwrap()
    }

    fn append(payload: &Value, line: &str) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(transcript_path(payload))
            .unwrap();
        std::io::Write::write_all(&mut file, line.as_bytes()).unwrap();
    }

    #[test]
    fn a_closed_stream_is_not_read_until_its_next_hook() {
        let queue = scratch();
        let payload = transcript(&queue, "s1", &["one"]);
        let stream = hook_in(&queue, &payload, "/w/project");
        queue.read_hooks(2.0);

        queue.close_streams(Path::new("/w"), 3.0).unwrap();
        // The session goes on, and its hooks go to another mount.
        append(&payload, &prompt("u2", "two"));
        queue.read_hooks(4.0);
        assert_eq!(texts(&queue, &stream), [["one"]]);
        assert!(
            !queue.unread_text(&stream).unwrap(),
            "the text of a closed stream is not this mount's"
        );

        hook_in(&queue, &payload, "/w/project");
        queue.read_hooks(5.0);
        assert_eq!(texts(&queue, &stream), [["one"], ["two"]]);
        cleanup(&queue);
    }

    #[test]
    fn a_close_reads_what_the_harness_wrote_after_the_hook_and_only_inside_its_workspace() {
        let queue = scratch();
        let inside = transcript(&queue, "s1", &["one"]);
        let outside = transcript(&queue, "s2", &["other"]);
        let stream = hook_in(&queue, &inside, "/w");
        let other = hook_in(&queue, &outside, "/x");
        queue.read_hooks(2.0);
        append(&inside, &prompt("u2", "late"));

        queue.close_streams(Path::new("/w"), 3.0).unwrap();

        assert_eq!(texts(&queue, &stream), [["one"], ["late"]]);
        append(&outside, &prompt("u3", "more"));
        queue.read_hooks(4.0);
        assert_eq!(texts(&queue, &other), [["other"], ["more"]]);
        cleanup(&queue);
    }

    #[test]
    fn a_line_still_being_written_waits_for_the_next_read() {
        let queue = scratch();
        let payload = transcript(&queue, "s1", &["done"]);
        let path = transcript_path(&payload);
        let partial = prompt("u9", "late");
        let (head, tail) = partial.split_at(10);
        std::fs::write(&path, format!("{}{head}", prompt("u0", "done"))).unwrap();
        let stream = hook(&queue, &payload);

        queue.read_hooks(2.0);
        assert_eq!(texts(&queue, &stream), [["done"]]);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, tail.as_bytes()).unwrap();
        queue.read_hooks(3.0);
        assert_eq!(texts(&queue, &stream), [["done"], ["late"]]);
        cleanup(&queue);
    }

    #[test]
    fn the_next_engine_reads_what_the_last_one_left_unread() {
        let queue = scratch();
        let stream = hook(&queue.clone(), &transcript(&queue, "s1", &["hello"]));

        // A new queue over the same folder stands for the next daemon.
        let next = queue.clone();
        next.read_hooks(2.0);

        assert_eq!(texts(&next, &stream), [["hello"]]);
        cleanup(&queue);
    }

    #[test]
    fn a_crash_between_the_append_and_the_offset_reads_nothing_twice() {
        let queue = scratch();
        let stream = hook(&queue, &transcript(&queue, "s1", &["hello"]));
        let before = std::fs::read(queue.transcript_file(&stream)).unwrap();
        queue.read_hooks(2.0);
        // The record is in the log, and the write of the read position is lost.
        std::fs::write(queue.transcript_file(&stream), before).unwrap();

        queue.read_hooks(3.0);

        assert_eq!(texts(&queue, &stream), [["hello"]]);
        cleanup(&queue);
    }

    #[test]
    fn a_note_saved_after_a_crash_between_the_append_and_the_offset_reads_nothing_twice() {
        let queue = scratch();
        let stream = hook(&queue, &transcript(&queue, "s1", &["hello"]));
        let before = std::fs::read(queue.transcript_file(&stream)).unwrap();
        queue.read_hooks(2.0);
        std::fs::write(queue.transcript_file(&stream), before).unwrap();
        let note = stash_backend::NoteCopy {
            store: "store".into(),
            name: "s1/build".into(),
            text: "a note".into(),
            saved_at: std::time::UNIX_EPOCH,
        };
        queue.append_note(&stream, note, 2.5).unwrap();

        queue.read_hooks(3.0);

        let turns: Vec<_> = queue
            .read_records(&stream, 0, 100)
            .unwrap()
            .into_iter()
            .filter_map(|(_, record)| record.batch().map(|batch| batch.turns.len()))
            .collect();
        assert_eq!(turns, [1]);
        cleanup(&queue);
    }

    #[test]
    fn a_rewritten_transcript_resumes_after_the_last_entry_read() {
        let queue = scratch();
        let long = "a long first prompt ".repeat(20);
        let payload = transcript(&queue, "s1", &[long.trim_end()]);
        let stream = hook(&queue, &payload);
        queue.read_hooks(2.0);

        // Shorter than before, with the last entry read still in it.
        let rewritten = format!("{}{}", prompt("u0", "short"), prompt("u1", "after"));
        std::fs::write(transcript_path(&payload), rewritten).unwrap();
        queue.read_hooks(3.0);

        assert_eq!(texts(&queue, &stream), [[long.trim_end()], ["after"]]);
        cleanup(&queue);
    }

    #[test]
    fn a_rewritten_transcript_without_the_last_entry_read_goes_on_from_its_end() {
        let queue = scratch();
        let long = "a long first prompt ".repeat(20);
        let payload = transcript(&queue, "s1", &[long.trim_end()]);
        let stream = hook(&queue, &payload);
        queue.read_hooks(2.0);

        std::fs::write(transcript_path(&payload), prompt("x1", "lost")).unwrap();
        queue.read_hooks(3.0);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(transcript_path(&payload))
            .unwrap();
        std::io::Write::write_all(&mut file, prompt("x2", "kept").as_bytes()).unwrap();
        queue.read_hooks(4.0);

        assert_eq!(texts(&queue, &stream), [[long.trim_end()], ["kept"]]);
        cleanup(&queue);
    }

    #[test]
    fn a_turn_written_before_the_attach_is_not_appended() {
        let queue = scratch();
        let path = queue.root().join("s1.jsonl");
        let lines = [
            json!({"type": "user", "uuid": "u1", "promptSource": "typed",
                   "timestamp": "2025-12-31T23:00:00.000Z", "message": {"content": "before"}}),
            json!({"type": "user", "uuid": "u2", "promptSource": "typed",
                   "timestamp": "2026-01-01T00:01:00.000Z", "message": {"content": "after"}}),
        ];
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, body).unwrap();
        let payload = json!({"hook_event_name": "Stop", "session_id": "s1",
                             "transcript_path": path.to_string_lossy()});
        let attached_at = 1_767_225_600.0; // 2026-01-01T00:00:00Z

        let stream = queue
            .record_hook(Harness::Claude, &payload, Some(attached_at), None)
            .unwrap()
            .unwrap();
        queue.read_hooks(2.0);

        assert_eq!(texts(&queue, &stream), [["after"]]);
        cleanup(&queue);
    }

    /// An assistant entry with `chars` characters of text.
    fn answer(uuid: &str, chars: usize) -> String {
        format!(
            "{}\n",
            json!({"type": "assistant", "uuid": uuid,
                   "message": {"content": [{"type": "text", "text": "x".repeat(chars)}]}})
        )
    }

    fn count(queue: &Queue, stream: &SessionId) -> crate::notes::NotesCount {
        queue.read_notes_count(stream).unwrap().unwrap()
    }

    #[test]
    fn the_count_survives_a_restart_of_the_daemon() {
        let queue = scratch().with_extraction(true);
        let payload = transcript(&queue, "s1", &["one"]);
        append(&payload, &answer("a1", 180_000));
        let stream = hook(&queue, &payload);
        queue.read_hooks(2.0);

        // A new queue over the same folder stands for the next daemon.
        let next = Queue::new(queue.root()).with_extraction(true);
        next.read_hooks(3.0);
        let tokens = count(&next, &stream).tokens;
        let due = next.take_request(&stream, 3.0).unwrap();

        cleanup(&queue);
        assert_eq!(tokens, 45_000, "the next daemon counts no text twice");
        assert!(due.is_some(), "the count of the last daemon still counts");
    }

    #[test]
    fn the_turn_end_capture_does_not_count_the_text_again() {
        let queue = scratch().with_extraction(true);
        let payload = tool_end_payload(
            &queue,
            &[json!({"type": "user", "uuid": "u1",
            "promptSource": "typed", "message": {"content": "x".repeat(400)}})],
        );
        queue
            .tool_end(Harness::Claude, &payload, None, 1.0)
            .unwrap();
        let mut stop = payload.clone();
        stop["hook_event_name"] = json!("Stop");

        let stream = hook(&queue, &stop);
        queue.capture_transcript(&stream, 2.0).unwrap();

        let tokens = count(&queue, &stream).tokens;
        let turns = texts(&queue, &stream);
        cleanup(&queue);
        assert_eq!(tokens, 100, "the tool-end hook counted the prompt");
        assert_eq!(
            turns,
            [["x".repeat(400)]],
            "the capture still sends the turn"
        );
    }

    #[test]
    fn the_count_is_written_before_the_turns_are_appended() {
        let queue = scratch().with_extraction(true);
        let payload = transcript(&queue, "s1", &["one"]);
        append(&payload, &answer("a1", 400));
        let stream = hook(&queue, &payload);
        // A log folder that cannot be written makes the append fail.
        std::os::unix::fs::symlink(queue.root().join("absent"), queue.log_dir(&stream)).unwrap();

        assert!(queue.capture_transcript(&stream, 2.0).is_err());

        assert_eq!(count(&queue, &stream).updated_at, 2.0);
        cleanup(&queue);
    }

    #[test]
    fn a_count_that_does_not_parse_does_not_stop_the_turns() {
        let queue = scratch().with_extraction(true);
        let payload = transcript(&queue, "s1", &["one"]);
        let stream = hook(&queue, &payload);
        std::fs::write(queue.notes_file(&stream), br#"{"tokens": -1}"#).unwrap();

        assert!(queue.capture_transcript(&stream, 2.0).unwrap());

        assert_eq!(texts(&queue, &stream), [["one"]]);
        cleanup(&queue);
    }

    #[test]
    fn a_read_that_finds_nothing_new_does_not_write_the_count() {
        let queue = scratch().with_extraction(true);
        let payload = transcript(&queue, "s1", &["one"]);
        append(&payload, &answer("a1", 400));
        let stream = hook(&queue, &payload);
        queue.read_hooks(2.0);
        let first = std::fs::metadata(queue.notes_file(&stream)).unwrap().ino();

        queue.read_hooks(3.0);
        append(
            &payload,
            r#"{"type": "system", "uuid": "s9", "subtype": "stop_hook_summary"}"#,
        );
        queue.read_hooks(4.0);

        assert_eq!(
            std::fs::metadata(queue.notes_file(&stream)).unwrap().ino(),
            first
        );
        assert_eq!(count(&queue, &stream).updated_at, 2.0);
        cleanup(&queue);
    }

    #[test]
    fn a_note_save_command_runs_only_as_a_command() {
        for command in [
            "stash note save team --topic x",
            "cd /w && ~/.cargo/bin/stash note save team --topic x <<'EOF'",
            "true;stash note save team",
        ] {
            assert!(runs_note_save(command), "{command}");
        }
        for command in [
            "grep -rn \"stash note save\" docs",
            "stash notes write team --topic x",
            "mystash note save team",
        ] {
            assert!(!runs_note_save(command), "{command}");
        }
    }

    fn record(text: &str) -> CaptureRecord {
        CaptureRecord {
            role: Role::User,
            text: text.to_string(),
            ts: 1.0,
            written_at: None,
            cwd: None,
            event: "evt".to_string(),
        }
    }

    fn session(value: &str) -> SessionId {
        SessionId::try_from(value).unwrap()
    }

    #[test]
    fn turn_id_shape_is_stable() {
        let id = turn_id(&session("sess"), "evt", "hello");
        // sha256("hello") = 2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824
        assert_eq!(id, "sess#evt#2cf24dba5fb0a30e");
    }

    #[test]
    fn empty_parts_are_dropped_not_left_as_bare_separators() {
        // An empty event must NOT yield a double `#`, or the id — and with it the
        // idempotency token — diverges.
        assert_eq!(
            turn_id(&session("sess"), "", "hello"),
            "sess#2cf24dba5fb0a30e"
        );
    }

    #[test]
    fn empty_text_is_dropped() {
        assert!(to_turn(&session("s"), &record("   ")).is_none());
    }

    #[test]
    fn normalizes_and_assigns_id() {
        let turn = to_turn(&session("s"), &record("hi")).unwrap();
        assert_eq!(turn.text, "hi");
        assert_eq!(turn.id, turn_id(&session("s"), "evt", "hi"));
    }
}
