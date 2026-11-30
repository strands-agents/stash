use std::collections::{HashMap, HashSet};

use serde_json::Value;
use stash_backend::{Role, ToolCall};

use std::path::PathBuf;

use crate::capture::{CaptureRecord, Transcript, entry_time, runs_note_save, stop_transcript_path};
use crate::error::Result;

/// Claude's `hook_event_name` for the event we wire.
const STOP_EVENT: &str = "Stop";
/// The `promptSource` values that mark a genuine human prompt.
const REAL_PROMPT_SOURCES: [&str; 3] = ["typed", "queued", "sdk"];

/// Reads Claude Code JSONL transcripts.
pub struct ClaudeTranscript;

impl Transcript for ClaudeTranscript {
    fn transcript_path(&self, payload: &Value) -> Result<Option<PathBuf>> {
        stop_transcript_path(payload)
    }

    fn entry_id<'a>(&self, entry: &'a Value) -> Option<&'a str> {
        entry.get("uuid").and_then(Value::as_str)
    }

    fn capture_records(&self, entries: &[Value], ts: f64) -> Vec<CaptureRecord> {
        let names = tool_names(entries);
        let notes = note_saves(entries);
        entries
            .iter()
            .flat_map(|entry| entry_to_records(entry, ts, &names, &notes))
            .collect()
    }

    fn saves_a_note(&self, entries: &[Value]) -> bool {
        !note_saves(entries).is_empty()
    }
}

fn is_sidechain(entry: &Value) -> bool {
    entry.get("isSidechain") == Some(&Value::Bool(true))
}

/// The `tool_use` blocks of the main agent in `entries`.
fn tool_use_blocks(entries: &[Value]) -> impl Iterator<Item = &Value> {
    entries
        .iter()
        .filter(|entry| !is_sidechain(entry))
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("assistant"))
        .flat_map(content_blocks)
        .filter(|block| block_type(block) == Some("tool_use"))
}

/// The id of each `tool_use` block in `entries` that runs `stash note save`.
fn note_saves(entries: &[Value]) -> HashSet<&str> {
    tool_use_blocks(entries)
        .filter(|block| is_note_save(block))
        .filter_map(|block| block.get("id")?.as_str())
        .collect()
}

fn is_note_save(block: &Value) -> bool {
    block
        .get("input")
        .and_then(|input| input.get("command"))
        .and_then(Value::as_str)
        .is_some_and(runs_note_save)
}

/// The name of each `tool_use` block in `entries`, by its id. A `tool_result`
/// names its request only by that id.
fn tool_names(entries: &[Value]) -> HashMap<&str, &str> {
    tool_use_blocks(entries)
        .filter_map(|block| Some((block.get("id")?.as_str()?, block.get("name")?.as_str()?)))
        .collect()
}

fn entry_to_records(
    entry: &Value,
    ts: f64,
    names: &HashMap<&str, &str>,
    notes: &HashSet<&str>,
) -> Vec<CaptureRecord> {
    if is_sidechain(entry) {
        return Vec::new();
    }

    let mut turns = Vec::new();
    match entry.get("type").and_then(Value::as_str) {
        Some("user") => {
            turns.extend(tool_results(entry, names, notes).map(|text| (Role::Tool, text)));
            turns.extend(user_prompt_text(entry).map(|text| (Role::User, text)));
        }
        Some("assistant") => {
            turns.extend(assistant_text(entry).map(|text| (Role::Assistant, text)));
            turns.extend(tool_uses(entry).map(|text| (Role::Tool, text)));
        }
        _ => {}
    }

    let written_at = entry_time(entry);
    // The shell's directory when the entry was written, which a later `cd`
    // in the session can change.
    let cwd = entry.get("cwd").and_then(Value::as_str).map(PathBuf::from);
    turns
        .into_iter()
        .map(|(role, text)| CaptureRecord {
            role,
            text,
            ts,
            written_at,
            event: STOP_EVENT.to_string(),
            cwd: cwd.clone(),
        })
        .collect()
}

fn content_blocks(entry: &Value) -> &[Value] {
    entry
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn block_type(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

fn tool_uses(entry: &Value) -> impl Iterator<Item = String> + '_ {
    content_blocks(entry)
        .iter()
        .filter(|block| block_type(block) == Some("tool_use") && !is_note_save(block))
        .filter_map(|block| {
            ToolCall::ToolUse {
                name: block.get("name").and_then(Value::as_str).map(str::to_owned),
                input: block.get("input").cloned().unwrap_or(Value::Null),
            }
            .to_json()
        })
}

/// The output keeps the `text` parts of a block's content and drops images and
/// tool references.
fn tool_results<'a>(
    entry: &'a Value,
    names: &'a HashMap<&str, &str>,
    notes: &'a HashSet<&str>,
) -> impl Iterator<Item = String> + 'a {
    content_blocks(entry)
        .iter()
        .filter(|block| block_type(block) == Some("tool_result"))
        .filter(|block| {
            !block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .is_some_and(|id| notes.contains(id))
        })
        .filter_map(|block| {
            let output = match block.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter(|part| block_type(part) == Some("text"))
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            ToolCall::ToolResult {
                name: block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .and_then(|id| names.get(id))
                    .map(|name| (*name).to_owned()),
                // The Messages API reads a missing `is_error` as false.
                is_error: Some(
                    block
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
                output,
            }
            .to_json()
        })
}

/// A genuine user prompt: not meta, not a tool result, from a supported prompt
/// source. `sdk` is how Claude labels customer prompts supplied through
/// non-interactive `claude -p` sessions. Returns the joined text, or `None` if it
/// is none of those. The reason of a `Stop` hook that blocks is a meta entry.
fn user_prompt_text(entry: &Value) -> Option<String> {
    if entry.get("isMeta") == Some(&Value::Bool(true)) {
        return None;
    }
    if entry.get("toolUseResult").is_some() {
        return None;
    }
    let source = entry
        .get("promptSource")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !REAL_PROMPT_SOURCES.contains(&source) {
        return None;
    }
    let content = entry.get("message").and_then(|m| m.get("content"));
    text_from_content(content)
}

/// The assistant turn's text: `text` blocks joined by newline. `tool_use`
/// blocks become `TOOL` turns ([`tool_uses`]), and `thinking` blocks are dropped.
fn assistant_text(entry: &Value) -> Option<String> {
    let content = entry.get("message").and_then(|m| m.get("content"));
    text_from_content(content)
}

/// Extract text from a Claude `content` field, which is either a bare string or
/// a list of typed blocks (we keep `type == "text"`).
fn text_from_content(content: Option<&Value>) -> Option<String> {
    match content {
        Some(Value::String(s)) => non_empty(s.trim()),
        Some(Value::Array(blocks)) => {
            let joined = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            non_empty(joined.trim())
        }
        _ => None,
    }
}

fn non_empty(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tool_result_entry_is_not_a_prompt_and_a_tool_use_block_is_not_assistant_text() {
        let entries = [
            json!({"type": "user", "uuid": "u1", "promptSource": "typed",
                       "message": {"content": "hello"}}),
            // tool result masquerading as a user entry — dropped
            json!({"type": "user", "uuid": "u2", "promptSource": "typed",
                       "toolUseResult": {}, "message": {"content": "x"}}),
            json!({"type": "assistant", "uuid": "u3",
            "message": {"content": [
                {"type": "text", "text": "hi there"},
                {"type": "tool_use", "name": "bash"}
            ]}}),
        ];
        let recs = ClaudeTranscript.capture_records(&entries, 5.0);

        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].role, Role::User);
        assert_eq!(recs[0].text, "hello");
        assert_eq!(recs[0].event, "Stop");
        assert_eq!(recs[0].ts, 5.0);
        assert_eq!(recs[1].role, Role::Assistant);
        assert_eq!(recs[1].text, "hi there");
        assert_eq!(recs[2].role, Role::Tool);
    }

    #[test]
    fn a_tool_request_and_its_result_are_tool_turns_that_name_the_tool() {
        let entries = [
            json!({"type": "assistant", "uuid": "a1", "message": {"content": [
                {"type": "text", "text": "listing"},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}
            ]}}),
            json!({"type": "user", "uuid": "r1", "toolUseResult": {}, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "a\nb"}
            ]}}),
            json!({"type": "user", "uuid": "r2", "toolUseResult": {}, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "is_error": true,
                 "content": [{"type": "text", "text": "one"},
                             {"type": "image", "source": {}},
                             {"type": "text", "text": "two"}]}
            ]}}),
        ];
        let recs = ClaudeTranscript.capture_records(&entries, 0.0);

        let turns: Vec<_> = recs.iter().map(|r| (r.role, r.text.as_str())).collect();
        assert_eq!(
            turns,
            [
                (Role::Assistant, "listing"),
                (
                    Role::Tool,
                    r#"{"type":"tool_use","name":"Bash","input":{"command":"ls"}}"#
                ),
                (
                    Role::Tool,
                    r#"{"type":"tool_result","name":"Bash","is_error":false,"output":"a\nb"}"#
                ),
                (
                    Role::Tool,
                    r#"{"type":"tool_result","name":"Bash","is_error":true,"output":"one\ntwo"}"#
                ),
            ]
        );
    }

    #[test]
    fn a_sidechain_entry_sends_no_turn_and_no_tool_turn() {
        let entries = [
            json!({"type": "assistant", "uuid": "a1", "isSidechain": true, "message": {"content": [
                {"type": "text", "text": "subagent"},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}
            ]}}),
            json!({"type": "user", "uuid": "r1", "isSidechain": true, "toolUseResult": {},
                   "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "a"}
            ]}}),
        ];
        assert!(ClaudeTranscript.capture_records(&entries, 0.0).is_empty());
    }

    #[test]
    fn keeps_sdk_user_prompts_from_non_interactive_sessions() {
        let entries = [
            json!({
                "type": "user",
                "uuid": "u1",
                "promptSource": "sdk",
                "isSidechain": false,
                "message": {
                    "role": "user",
                    "content": "Use the mounted Stash memory."
                }
            }),
            json!({
                "type": "assistant",
                "uuid": "u2",
                "isSidechain": false,
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "done"}]
                }
            }),
        ];
        let recs = ClaudeTranscript.capture_records(&entries, 5.0);

        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].role, Role::User);
        assert_eq!(recs[0].text, "Use the mounted Stash memory.");
        assert_eq!(recs[1].role, Role::Assistant);
        assert_eq!(recs[1].text, "done");
    }

    /// The entries of a note turn: the call of `stash note save`, its
    /// result, and the last answer.
    fn note_turn(command: &str) -> Vec<Value> {
        vec![
            json!({"type": "assistant", "uuid": "a1", "message": {"content": [
                {"type": "tool_use", "id": "toolu_1", "name": "Bash",
                 "input": {"command": command, "description": "Write a note"}}
            ]}}),
            json!({"type": "user", "uuid": "r1", "toolUseResult": {}, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "toolu_1",
                 "content": "/home/alice/ctx/team/local/memories/build-steps.md"}
            ]}}),
            json!({"type": "assistant", "uuid": "a2", "message": {"content": [
                {"type": "text", "text": "Noted."}
            ]}}),
        ]
    }

    #[test]
    fn a_note_save_call_sends_no_tool_turn() {
        let save = "stash note save team --topic \"Build steps\" <<'EOF'\n## Key facts\n\
                    - Run make lint\nEOF";
        let entries = note_turn(save);

        let recs = ClaudeTranscript.capture_records(&entries, 0.0);

        let turns: Vec<_> = recs.iter().map(|r| (r.role, r.text.as_str())).collect();
        assert_eq!(turns, [(Role::Assistant, "Noted.")]);
        assert!(ClaudeTranscript.saves_a_note(&entries));

        let other = note_turn("grep -rn \"stash note save\" docs");
        assert_eq!(
            ClaudeTranscript.capture_records(&other, 0.0).len(),
            3,
            "a command that only names it is a tool turn"
        );
        assert!(!ClaudeTranscript.saves_a_note(&other));
    }

    #[test]
    fn the_request_of_the_tool_end_hook_sends_no_turn() {
        // Claude Code writes the `additionalContext` of a hook as an
        // attachment entry.
        let entries = [json!({
            "type": "attachment", "uuid": "c1", "isSidechain": false,
            "attachment": {"type": "hook_additional_context",
                           "content": [crate::notes::REQUEST_START],
                           "hookName": "PostToolUse:Read", "toolUseID": "toolu_1",
                           "hookEvent": "PostToolUse"}
        })];
        assert!(ClaudeTranscript.capture_records(&entries, 0.0).is_empty());
    }

    #[test]
    fn a_stop_names_its_transcript_and_another_event_names_nothing() {
        let stop =
            json!({"hook_event_name": "Stop", "session_id": "s1", "transcript_path": "/t.jsonl"});
        assert_eq!(
            ClaudeTranscript.transcript_path(&stop).unwrap(),
            Some(PathBuf::from("/t.jsonl"))
        );
        let other = json!({"hook_event_name": "PreToolUse", "session_id": "s1"});
        assert_eq!(ClaudeTranscript.transcript_path(&other).unwrap(), None);
        let no_path = json!({"hook_event_name": "Stop", "session_id": "s1"});
        assert!(ClaudeTranscript.transcript_path(&no_path).is_err());
    }
}
