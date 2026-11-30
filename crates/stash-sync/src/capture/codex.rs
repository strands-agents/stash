//! Codex's Stop hook can point at a JSONL transcript. The on-disk format is not
//! documented as stable, so this reader stays intentionally narrow: it reads
//! only `response_item` entries. It keeps `user` and `assistant` messages,
//! `function_call` and `custom_tool_call` with their outputs, and
//! `web_search_call`. It ignores `tool_search_call`, the duplicated `event_msg`
//! stream, and harness scaffolding.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use stash_backend::{Role, ToolCall};

use std::path::PathBuf;

use crate::capture::{CaptureRecord, Transcript, entry_time, runs_note_save, stop_transcript_path};
use crate::error::Result;

const STOP_EVENT: &str = "Stop";
/// `<hook_prompt …>` holds the reason of a `Stop` hook that blocks.
/// `# AGENTS.md instructions for <folder>` holds the project's `AGENTS.md`,
/// with the steering of `attach`.
const SYNTHETIC_USER_PREFIXES: [&str; 7] = [
    "# AGENTS.md instructions for ",
    "<environment_context>",
    "<permissions instructions>",
    "<collaboration_mode>",
    "<plugins_instructions>",
    "<skills_instructions>",
    "<hook_prompt",
];

pub struct CodexTranscript;

impl Transcript for CodexTranscript {
    fn transcript_path(&self, payload: &Value) -> Result<Option<PathBuf>> {
        stop_transcript_path(payload)
    }

    fn entry_id<'a>(&self, entry: &'a Value) -> Option<&'a str> {
        message_id(entry)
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

/// The `call_id` of each `function_call` in `entries` whose command runs
/// `stash note save`. `exec_command` gives the command as `cmd`, and
/// `shell` as the words of `command`.
fn note_saves(entries: &[Value]) -> HashSet<&str> {
    entries
        .iter()
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("response_item"))
        .filter_map(|entry| entry.get("payload"))
        .filter(|payload| payload.get("type").and_then(Value::as_str) == Some("function_call"))
        .filter(|payload| {
            let arguments = arguments(payload);
            let command = match (arguments.get("cmd"), arguments.get("command")) {
                (Some(Value::String(cmd)), _) => cmd.clone(),
                (_, Some(Value::Array(words))) => words
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => return false,
            };
            runs_note_save(&command)
        })
        .filter_map(|payload| payload.get("call_id")?.as_str())
        .collect()
}

/// The name of each tool call in `entries`, by its `call_id`. An output names
/// its call only by that id.
fn tool_names(entries: &[Value]) -> HashMap<&str, String> {
    entries
        .iter()
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("response_item"))
        .filter_map(|entry| entry.get("payload"))
        .filter(|payload| {
            matches!(
                payload.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            )
        })
        .filter_map(|payload| Some((payload.get("call_id")?.as_str()?, tool_name(payload)?)))
        .collect()
}

/// A namespaced tool is `<namespace>__<name>`, as Claude Code names an MCP tool
/// `mcp__<server>__<tool>`.
fn tool_name(payload: &Value) -> Option<String> {
    let name = payload.get("name")?.as_str()?;
    Some(match payload.get("namespace").and_then(Value::as_str) {
        Some(namespace) => format!("{namespace}__{name}"),
        None => name.to_string(),
    })
}

fn message_id(entry: &Value) -> Option<&str> {
    entry
        .get("payload")
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
}

fn entry_to_record(
    entry: &Value,
    ts: f64,
    names: &HashMap<&str, String>,
    notes: &HashSet<&str>,
) -> Option<CaptureRecord> {
    if entry.get("type").and_then(Value::as_str) != Some("response_item") {
        return None;
    }

    let payload = entry.get("payload")?;
    if payload
        .get("call_id")
        .and_then(Value::as_str)
        .is_some_and(|id| notes.contains(id))
    {
        return None;
    }
    let (role, text) = match payload.get("type").and_then(Value::as_str)? {
        "message" => message_turn(payload)?,
        "function_call" => tool_use(tool_name(payload), &arguments(payload))?,
        "custom_tool_call" => tool_use(
            tool_name(payload),
            payload.get("input").unwrap_or(&Value::Null),
        )?,
        "web_search_call" => tool_use(
            Some("web_search".to_string()),
            payload.get("action").unwrap_or(&Value::Null),
        )?,
        "function_call_output" | "custom_tool_call_output" => tool_result(payload, names)?,
        _ => return None,
    };
    // An entry with no id is not one that this reader knows.
    message_id(entry)?;

    Some(CaptureRecord {
        cwd: None,
        role,
        text,
        ts,
        written_at: entry_time(entry),
        event: STOP_EVENT.to_string(),
    })
}

fn message_turn(payload: &Value) -> Option<(Role, String)> {
    let (role, user_message) = match payload.get("role").and_then(Value::as_str) {
        Some("user") => (Role::User, true),
        Some("assistant") => (Role::Assistant, false),
        _ => return None,
    };

    let text = extract_text(payload.get("content"), user_message)?;
    if user_message && is_synthetic_user_message(&text) {
        return None;
    }
    Some((role, text))
}

fn tool_use(name: Option<String>, input: &Value) -> Option<(Role, String)> {
    let text = ToolCall::ToolUse {
        name,
        input: input.clone(),
    }
    .to_json()?;
    Some((Role::Tool, text))
}

fn arguments(payload: &Value) -> Value {
    match payload.get("arguments") {
        Some(Value::String(text)) => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.clone()))
        }
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

/// Codex records no error flag for an output, so the turn has no `is_error`.
fn tool_result(payload: &Value, names: &HashMap<&str, String>) -> Option<(Role, String)> {
    let output = match payload.get("output") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let name = payload
        .get("call_id")
        .and_then(Value::as_str)
        .and_then(|id| names.get(id))
        .cloned();
    let text = ToolCall::ToolResult {
        name,
        is_error: None,
        output,
    }
    .to_json()?;
    Some((Role::Tool, text))
}

fn extract_text(content: Option<&Value>, user_message: bool) -> Option<String> {
    match content {
        Some(Value::String(text)) => non_empty(text.trim()),
        Some(Value::Array(blocks)) => {
            let block_type = if user_message {
                "input_text"
            } else {
                "output_text"
            };
            let joined = blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some(block_type))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            non_empty(joined.trim())
        }
        _ => None,
    }
}

fn is_synthetic_user_message(text: &str) -> bool {
    let trimmed = text.trim_start();
    SYNTHETIC_USER_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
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
    fn keeps_response_item_user_and_assistant_messages() {
        let entries = [
            json!({"type": "session_meta", "payload": {"session_id": "s1"}}),
            json!({"type": "event_msg", "payload": {"role": "assistant", "text": "duplicate"}}),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "id": "msg_1",
                    "content": [{"type": "input_text", "text": "hello"}]
                }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "id": "msg_2",
                    "content": [
                        {"type": "output_text", "text": "hi"},
                        {"type": "tool_call", "text": "ignored"}
                    ]
                }
            }),
        ];
        let recs = CodexTranscript.capture_records(&entries, 7.0);

        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].role, Role::User);
        assert_eq!(recs[0].text, "hello");
        assert_eq!(recs[0].event, "Stop");
        assert_eq!(recs[0].ts, 7.0);
        assert_eq!(recs[1].role, Role::Assistant);
        assert_eq!(recs[1].text, "hi");
    }

    #[test]
    fn a_record_carries_the_time_its_entry_was_written() {
        let entries = [json!({
            "timestamp": "2026-01-01T00:01:00.500Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "id": "msg_1",
                "content": [{"type": "input_text", "text": "hello"}]
            }
        })];
        let recs = CodexTranscript.capture_records(&entries, 7.0);

        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].written_at, Some(1_767_225_660.5));
    }

    #[test]
    fn skips_developer_and_synthetic_user_scaffolding() {
        let entries = [
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "developer",
                    "id": "msg_dev",
                    "content": [{"type": "input_text", "text": "rules"}]
                }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "id": "msg_env",
                    "content": [{"type": "input_text", "text": "<environment_context>\nfoo"}]
                }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "id": "msg_ok",
                    "content": [{"type": "output_text", "text": "answer"}]
                }
            }),
        ];
        let recs = CodexTranscript.capture_records(&entries, 0.0);

        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].text, "answer");
    }

    /// Codex gives the project's `AGENTS.md`, which holds the steering of
    /// `attach`, to the model as the first user message of a session.
    #[test]
    fn the_agents_md_that_codex_sends_as_a_user_message_is_not_a_user_turn() {
        let entries = [json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "id": "msg_agents",
                "content": [
                    {"type": "input_text",
                     "text": "# AGENTS.md instructions for /work\n\n<INSTRUCTIONS>\nsteering\n</INSTRUCTIONS>"},
                    {"type": "input_text", "text": "<environment_context>\n  <cwd>/work</cwd>"}
                ]
            }
        })];

        assert!(CodexTranscript.capture_records(&entries, 0.0).is_empty());
    }

    #[test]
    fn a_user_message_that_only_starts_like_the_agents_md_heading_is_a_user_turn() {
        let entries = [json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "id": "msg_question",
                "content": [{"type": "input_text", "text": "# AGENTS.md instructions are stale, fix them"}]
            }
        })];

        let records = CodexTranscript.capture_records(&entries, 0.0);

        assert_eq!(records.len(), 1);
    }

    #[test]
    fn skips_messages_without_ids() {
        let entries = [
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "missing id"}]
                }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "id": "msg_2",
                    "content": [{"type": "output_text", "text": "kept"}]
                }
            }),
        ];
        let recs = CodexTranscript.capture_records(&entries, 0.0);

        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].text, "kept");
    }

    #[test]
    fn tool_calls_and_their_outputs_are_tool_turns_that_name_the_tool() {
        let entries = [
            json!({"type": "response_item", "payload": {
                    "type": "function_call", "id": "fc_1", "call_id": "c1",
                    "name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}}),
            json!({"type": "response_item", "payload": {
                    "type": "function_call_output", "id": "fo_1", "call_id": "c1",
                    "output": "a\nb"}}),
            json!({"type": "response_item", "payload": {
                    "type": "function_call", "id": "fc_2", "call_id": "c2",
                    "namespace": "mcp__builder", "name": "Search", "arguments": "not json"}}),
            json!({"type": "response_item", "payload": {
                    "type": "function_call_output", "id": "fo_2", "call_id": "c2",
                    "output": [{"type": "input_text", "text": "one"},
                               {"type": "input_image", "image_url": "x"},
                               {"type": "input_text", "text": "two"}]}}),
            json!({"type": "response_item", "payload": {
                    "type": "custom_tool_call", "id": "ct_1", "call_id": "c3",
                    "name": "apply_patch", "input": "*** Begin Patch"}}),
            json!({"type": "response_item", "payload": {
                    "type": "custom_tool_call_output", "id": "co_1", "call_id": "c3",
                    "output": "Done"}}),
            json!({"type": "response_item", "payload": {
                    "type": "web_search_call", "id": "ws_1",
                    "action": {"type": "search", "query": "rust"}}}),
        ];
        let recs = CodexTranscript.capture_records(&entries, 0.0);

        assert!(recs.iter().all(|r| r.role == Role::Tool));
        let texts: Vec<_> = recs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                r#"{"type":"tool_use","name":"exec_command","input":{"cmd":"ls"}}"#,
                r#"{"type":"tool_result","name":"exec_command","output":"a\nb"}"#,
                r#"{"type":"tool_use","name":"mcp__builder__Search","input":"not json"}"#,
                r#"{"type":"tool_result","name":"mcp__builder__Search","output":"one\ntwo"}"#,
                r#"{"type":"tool_use","name":"apply_patch","input":"*** Begin Patch"}"#,
                r#"{"type":"tool_result","name":"apply_patch","output":"Done"}"#,
                r#"{"type":"tool_use","name":"web_search","input":{"query":"rust","type":"search"}}"#,
            ]
        );
    }

    #[test]
    fn a_note_save_call_sends_no_tool_turn() {
        let call = |id: &str, call: &str, cmd: &str| {
            json!({"type": "response_item", "payload": {
                "type": "function_call", "id": id, "call_id": call, "name": "exec_command",
                "arguments": json!({"cmd": cmd, "workdir": "/w", "yield_time_ms": 1000}).to_string()}})
        };
        let output = |id: &str, call: &str| {
            json!({"type": "response_item", "payload": {
                "type": "function_call_output", "id": id, "call_id": call,
                "output": "/home/alice/ctx/team/local/memories/build-steps.md"}})
        };
        let entries = [
            call(
                "fc_1",
                "c1",
                "stash note save team --topic \"Build steps\" <<'EOF'\nx\nEOF",
            ),
            output("fo_1", "c1"),
            json!({"type": "response_item", "payload": {
                "type": "function_call", "id": "fc_2", "call_id": "c2", "name": "shell",
                "arguments": json!({"command": ["/usr/local/bin/stash", "note", "save",
                                                "team", "--topic", "x"]}).to_string()}}),
            output("fo_2", "c2"),
            call("fc_3", "c3", "ls"),
        ];

        let recs = CodexTranscript.capture_records(&entries, 0.0);

        let texts: Vec<_> = recs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                r#"{"type":"tool_use","name":"exec_command","input":{"cmd":"ls","workdir":"/w","yield_time_ms":1000}}"#
            ]
        );
        assert!(CodexTranscript.saves_a_note(&entries));
        assert!(!CodexTranscript.saves_a_note(&entries[4..]));
    }

    #[test]
    fn the_request_of_the_tool_end_hook_sends_no_turn() {
        // Codex adds the `additionalContext` of a hook as developer context.
        let entries = [json!({"type": "response_item", "payload": {
            "type": "message", "role": "developer", "id": "msg_1",
            "content": [{"type": "input_text", "text": crate::notes::REQUEST_START}]
        }})];
        assert!(CodexTranscript.capture_records(&entries, 0.0).is_empty());
    }

    #[test]
    fn a_stop_names_its_transcript_and_another_event_names_nothing() {
        let stop =
            json!({"hook_event_name": "Stop", "session_id": "s1", "transcript_path": "/r.jsonl"});
        assert_eq!(
            CodexTranscript.transcript_path(&stop).unwrap(),
            Some(PathBuf::from("/r.jsonl"))
        );
        let other = json!({"hook_event_name": "PreToolUse", "session_id": "s1"});
        assert_eq!(CodexTranscript.transcript_path(&other).unwrap(), None);
        let no_path = json!({"hook_event_name": "Stop", "session_id": "s1"});
        assert!(matches!(
            CodexTranscript.transcript_path(&no_path),
            Err(crate::SyncError::Capture(msg)) if msg == "Stop payload missing 'transcript_path'"
        ));
    }
}
