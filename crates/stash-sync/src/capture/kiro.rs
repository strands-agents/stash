//! Kiro's `Stop` hook fires once per turn. The conversation lives at
//! `~/.kiro/sessions/<workspace hash>/<session_id>/messages.jsonl`. Each line is
//! `{"id": …, "timestamp": …, "payload": {"type": …, "content": …}}`. We map
//! `user` → USER, `assistant` → ASSISTANT, and `tool_call` and `tool_result` →
//! TOOL, skipping notes and turn markers. The cursor key is `id`.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use std::path::PathBuf;

use stash_backend::{Role, SessionId, ToolCall};

use crate::capture::{CaptureRecord, Transcript, entry_time, runs_note_save};
use crate::error::{Result, SyncError};
use crate::notes::REQUEST_START;

/// Kiro's `hook_event_name` for the event we wire.
const STOP_EVENT: &str = "Stop";

pub struct KiroTranscript {
    /// `~/.kiro/sessions`, which holds one folder for each workspace.
    streams_dir: std::path::PathBuf,
}

impl Default for KiroTranscript {
    fn default() -> Self {
        let home = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        KiroTranscript {
            streams_dir: home.join(".kiro/sessions"),
        }
    }
}

impl KiroTranscript {
    pub fn with_sessions_dir(dir: impl Into<std::path::PathBuf>) -> Self {
        KiroTranscript {
            streams_dir: dir.into(),
        }
    }

    /// The session's transcript. The workspace folder name is a hash that Kiro
    /// computes, so look in each folder; a session id is unique across them.
    fn transcript(&self, session_id: &SessionId) -> Result<std::path::PathBuf> {
        std::fs::read_dir(&self.streams_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|workspace| {
                workspace
                    .path()
                    .join(session_id.as_str())
                    .join("messages.jsonl")
            })
            .find(|path| path.is_file())
            .ok_or_else(|| {
                SyncError::Capture(format!(
                    "no transcript for Kiro session {session_id} under {}",
                    self.streams_dir.display()
                ))
            })
    }
}

impl Transcript for KiroTranscript {
    /// The transcript of a `Stop` hook. Another event, such as the `stop` of
    /// Kiro's v2 engine, names nothing to read.
    fn transcript_path(&self, payload: &Value) -> Result<Option<PathBuf>> {
        if payload.get("hook_event_name").and_then(Value::as_str) != Some(STOP_EVENT) {
            return Ok(None);
        }
        let session_id = payload
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if session_id.is_empty() {
            return Ok(None);
        }
        self.transcript(&SessionId::try_from(session_id).map_err(SyncError::Config)?)
            .map(Some)
    }

    fn entry_id<'a>(&self, entry: &'a Value) -> Option<&'a str> {
        entry_id(entry)
    }

    fn capture_records(&self, entries: &[Value], ts: f64) -> Vec<CaptureRecord> {
        let names = tool_names(entries);
        let notes = note_saves(entries);
        entries
            .iter()
            .filter_map(|entry| entry_to_record(entry, ts, &names, &notes))
            .collect()
    }

    fn saves_a_note(&self, entries: &[Value]) -> bool {
        !note_saves(entries).is_empty()
    }
}

/// The `toolCallId` of each `tool_call` in `entries` whose `command` runs
/// `stash note save`.
fn note_saves(entries: &[Value]) -> HashSet<&str> {
    entries
        .iter()
        .filter_map(|entry| entry.get("payload"))
        .filter(|payload| payload.get("type").and_then(Value::as_str) == Some("tool_call"))
        .filter(|payload| {
            payload
                .get("args")
                .and_then(|args| args.get("command"))
                .and_then(Value::as_str)
                .is_some_and(runs_note_save)
        })
        .filter_map(|payload| payload.get("toolCallId")?.as_str())
        .collect()
}

/// The `toolName` of each `tool_call` in `entries`, by its `toolCallId`. A
/// `tool_result` names its call only by that id.
fn tool_names(entries: &[Value]) -> HashMap<&str, &str> {
    entries
        .iter()
        .filter_map(|entry| entry.get("payload"))
        .filter(|payload| payload.get("type").and_then(Value::as_str) == Some("tool_call"))
        .filter_map(|payload| {
            Some((
                payload.get("toolCallId")?.as_str()?,
                payload.get("toolName")?.as_str()?,
            ))
        })
        .collect()
}

fn entry_id(entry: &Value) -> Option<&str> {
    entry.get("id").and_then(Value::as_str)
}

fn entry_to_record(
    entry: &Value,
    ts: f64,
    names: &HashMap<&str, &str>,
    notes: &HashSet<&str>,
) -> Option<CaptureRecord> {
    let payload = entry.get("payload")?;
    if payload
        .get("toolCallId")
        .and_then(Value::as_str)
        .is_some_and(|id| notes.contains(id))
    {
        return None;
    }
    let (role, text) = match payload.get("type").and_then(Value::as_str) {
        // shortcut: it is not known how Kiro writes the standard error of a
        // `Stop` hook that exits 1, so each user entry that holds the request
        // is left out; match only that entry when a Kiro session shows it.
        Some("user") => (
            Role::User,
            message_text(payload).filter(|text| !text.contains(REQUEST_START))?,
        ),
        Some("assistant") => (Role::Assistant, message_text(payload)?),
        Some("tool_call") => (
            Role::Tool,
            ToolCall::ToolUse {
                name: payload
                    .get("toolName")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                input: payload.get("args").cloned().unwrap_or(Value::Null),
            }
            .to_json()?,
        ),
        Some("tool_result") => (Role::Tool, tool_result(payload, names)?),
        _ => return None, // agent_note, turn_end, …
    };

    Some(CaptureRecord {
        cwd: None,
        role,
        text,
        ts,
        written_at: entry_time(entry),
        event: STOP_EVENT.to_string(),
    })
}

fn message_text(payload: &Value) -> Option<String> {
    let text = payload.get("content").and_then(Value::as_str)?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn tool_result(payload: &Value, names: &HashMap<&str, &str>) -> Option<String> {
    let output = match payload.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    ToolCall::ToolResult {
        name: payload
            .get("toolCallId")
            .and_then(Value::as_str)
            .and_then(|id| names.get(id))
            .map(|name| (*name).to_owned()),
        is_error: payload
            .get("success")
            .and_then(Value::as_bool)
            .map(|success| !success),
        output,
    }
    .to_json()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch() -> std::path::PathBuf {
        use crate::clock::WallClock;
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let uniq = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!(
            "acm-kiro-{}-{uniq}",
            crate::clock::SystemClock.unix_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_session(dir: &std::path::Path, session_id: &str, lines: &[Value]) {
        let folder = dir.join("7e40783e29a536e4").join(session_id);
        std::fs::create_dir_all(&folder).unwrap();
        let body: String = lines.iter().map(|v| format!("{v}\n")).collect();
        std::fs::write(folder.join("messages.jsonl"), body).unwrap();
    }

    /// The entries of one turn, in the order Kiro writes them.
    fn turn() -> Vec<Value> {
        vec![
            json!({"id": "n1", "timestamp": "2026-10-21T15:17:39.743Z",
                   "payload": {"type": "agent_note", "content": "context"}}),
            json!({"id": "u1", "timestamp": "2026-10-21T15:17:39.742Z",
                   "payload": {"type": "user", "content": "Reply with just: ok"}}),
            json!({"id": "c1-call", "timestamp": "2026-10-21T15:17:39.800Z",
                   "payload": {"type": "tool_call", "toolCallId": "c1", "toolName": "shell",
                               "args": {"command": "ls"}, "status": "completed"}}),
            json!({"id": "c1-result", "timestamp": "2026-10-21T15:17:40.100Z",
                   "payload": {"type": "tool_result", "toolCallId": "c1",
                               "content": "a.txt", "success": true}}),
            json!({"id": "a1-say", "timestamp": "2026-10-21T15:17:40.888Z",
                   "payload": {"type": "assistant", "content": "ok"}}),
            json!({"id": "t1-turn-end", "timestamp": "2026-10-21T15:17:40.949Z",
                   "payload": {"type": "turn_end"}}),
        ]
    }

    fn stop(session_id: &str) -> Value {
        json!({"hook_event_name": "Stop", "session_id": session_id, "cwd": "/private/tmp/ws"})
    }

    #[test]
    fn a_stop_reads_the_user_assistant_and_tool_entries_with_their_ids_and_timestamps() {
        let recs = KiroTranscript::default().capture_records(&turn(), 9.0);

        assert_eq!(recs.len(), 4);
        assert_eq!(recs[0].role, Role::User);
        assert_eq!(recs[0].text, "Reply with just: ok");
        assert_eq!(recs[0].written_at, Some(1_792_595_859.742));
        assert_eq!(recs[0].event, "Stop");
        assert_eq!(recs[1].role, Role::Tool);
        assert_eq!(
            recs[1].text,
            r#"{"type":"tool_use","name":"shell","input":{"command":"ls"}}"#
        );
        assert_eq!(recs[2].role, Role::Tool);
        assert_eq!(
            recs[2].text,
            r#"{"type":"tool_result","name":"shell","is_error":false,"output":"a.txt"}"#
        );
        assert_eq!(recs[3].role, Role::Assistant);
        assert_eq!(recs[3].text, "ok");
    }

    #[test]
    fn a_note_save_call_sends_no_tool_turn() {
        let entries = [
            json!({"id": "c1-call", "payload": {"type": "tool_call", "toolCallId": "c1",
                   "toolName": "shell", "status": "completed",
                   "args": {"command": "stash note save team --topic x <<'EOF'\nbody\nEOF"}}}),
            json!({"id": "c1-result", "payload": {"type": "tool_result", "toolCallId": "c1",
                   "content": "/home/alice/ctx/team/local/memories/x.md", "success": true}}),
            json!({"id": "a1-say", "payload": {"type": "assistant", "content": "Noted."}}),
        ];
        let reader = KiroTranscript::default();

        let recs = reader.capture_records(&entries, 0.0);

        let texts: Vec<_> = recs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["Noted."]);
        assert!(reader.saves_a_note(&entries));
    }

    #[test]
    fn the_request_of_the_capture_hook_sends_no_turn() {
        let text = crate::notes::Request.text();
        let entries = [
            json!({"id": "u1", "payload": {"type": "user", "content": text}}),
            json!({"id": "u2", "payload": {"type": "user",
                   "content": format!("Hook agentcore-context-sync failed: {text}")}}),
        ];
        assert!(
            KiroTranscript::default()
                .capture_records(&entries, 0.0)
                .is_empty()
        );
    }

    #[test]
    fn a_stop_names_its_transcript_and_another_event_names_nothing() {
        let dir = scratch();
        write_session(&dir, "sess_1", &turn());
        let src = KiroTranscript::with_sessions_dir(&dir);
        let found = src.transcript_path(&stop("sess_1")).unwrap().unwrap();
        assert!(
            found.ends_with("sess_1/messages.jsonl"),
            "{}",
            found.display()
        );
        // `stop` is what the v2 engine sends; its sessions are not synced.
        for event in ["UserPromptSubmit", "stop"] {
            let payload = json!({"hook_event_name": event, "session_id": "sess_1"});
            assert_eq!(src.transcript_path(&payload).unwrap(), None, "{event}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_transcript_is_an_error_not_an_empty_turn() {
        let dir = scratch();
        let src = KiroTranscript::with_sessions_dir(&dir);
        assert!(src.transcript_path(&stop("sess_absent")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_traversal_in_a_session_id() {
        let dir = scratch();
        let src = KiroTranscript::with_sessions_dir(&dir);
        assert!(matches!(
            src.transcript_path(&stop("../outside")),
            Err(SyncError::Config(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
