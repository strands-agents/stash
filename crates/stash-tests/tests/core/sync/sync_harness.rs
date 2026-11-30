//! What the turn-end hook of Claude Code, Kiro, and Codex sends to the memory,
//! from a session file that the test writes in the format of that harness. No
//! harness runs, and the memory is a `MockGateway`, so the tests need no AWS.

use std::fs;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

use serde_json::{Value, json};
use stash_tests::init_logging;
use stash_tests::mock_gateway::{MockGateway, turns};
use stash_tests::mount::{Mount, SOURCE, scratch_dir};
use stash_tests::sync::{
    await_drained, fire_stop_hook, fire_turn_end_hook, state_dump, write_transcript,
};

const ACTOR: &str = "harness-sync";

// The turn of each test, in the format of its harness: the user asks, the
// agent runs a tool and saves a note, then answers.
const PROMPT: &str = "Which files are here?";
const LIST: &str = "ls";
const LISTED: &str = "a.txt";
const NOTE_SAVE: &str = "stash note save --topic files";
const REPLY: &str = "Only a.txt.";

/// A mount that writes each session back to the memory of `gateway`, with a
/// daemon whose `HOME` is `home`.
fn writing_mount(gateway: &MockGateway, home: &Path) -> Mount {
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).writable())
        .actor(ACTOR)
        .home(home)
        .start();
    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());
    mount
}

/// Waits until the daemon has written the session back, then returns each
/// `(role, text)` that the memory received.
fn turns_the_memory_received(
    mount: &Mount,
    gateway: &MockGateway,
    session: &str,
) -> Vec<(String, String)> {
    await_drained(mount, session);
    sleep(Duration::from_secs(2));
    gateway
        .events()
        .iter()
        .filter(|event| event["actorId"] == ACTOR)
        .flat_map(turns)
        .collect()
}

/// The `type`, the `name`, and the `input` or `output` of a `TOOL` turn.
fn tool(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// Asserts that `received` is the turn of each test: the prompt, the call of
/// `tool_name` with `input`, its result, and the reply, with nothing else.
/// `is_error` is what the result says of a failure, if the harness records it.
/// `left_out` names what the session holds that write-back leaves out.
fn assert_the_turn(
    mount: &Mount,
    received: &[(String, String)],
    tool_name: &str,
    input: &Value,
    is_error: Option<bool>,
    left_out: &str,
) {
    let roles: Vec<&str> = received.iter().map(|(role, _)| role.as_str()).collect();
    assert_eq!(
        roles,
        ["USER", "TOOL", "TOOL", "ASSISTANT"],
        "{left_out} are left out: {received:?}\n{}",
        state_dump(mount)
    );
    assert_eq!(received[0].1, PROMPT);
    let call = tool(&received[1].1);
    assert_eq!(call["type"], "tool_use", "{call}");
    assert_eq!(call["name"], tool_name, "{call}");
    assert_eq!(&call["input"], input, "{call}");
    let result = tool(&received[2].1);
    assert_eq!(result["type"], "tool_result", "{result}");
    assert_eq!(
        result["name"], tool_name,
        "the result names its call's tool: {result}"
    );
    assert_eq!(result["output"], LISTED, "{result}");
    assert_eq!(
        result.get("is_error").and_then(Value::as_bool),
        is_error,
        "{result}"
    );
    assert_eq!(received[3].1, REPLY);
}

#[test]
fn a_claude_code_turn_is_written_back_with_its_tool_call_and_without_its_scaffolding() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = writing_mount(&gateway, &scratch_dir());
    let session = "claude-session-1";

    let transcript = mount.project().join("claude.jsonl");
    write_transcript(
        &transcript,
        &[
            json!({"type": "user", "uuid": "u0", "isMeta": true,
                   "message": {"content": "Caveat: the messages below were generated"}}),
            json!({"type": "user", "uuid": "u1", "promptSource": "typed",
                   "message": {"content": PROMPT}}),
            json!({"type": "assistant", "uuid": "a1", "message": {"content": [
                {"type": "thinking", "thinking": "list them"},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": LIST}},
            ]}}),
            json!({"type": "user", "uuid": "r1", "toolUseResult": {}, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": LISTED},
            ]}}),
            json!({"type": "assistant", "uuid": "a2", "message": {"content": [
                {"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": NOTE_SAVE}},
            ]}}),
            json!({"type": "user", "uuid": "r2", "toolUseResult": {}, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t2", "content": "saved"},
            ]}}),
            json!({"type": "assistant", "uuid": "s1", "isSidechain": true,
                   "message": {"content": [{"type": "text", "text": "a subagent's reply"}]}}),
            json!({"type": "assistant", "uuid": "a3",
                   "message": {"content": [{"type": "text", "text": REPLY}]}}),
        ],
    );

    let hook = fire_stop_hook(&mount, session, &transcript);
    assert_eq!(hook.code, 0, "{}", hook.text);

    let received = turns_the_memory_received(&mount, &gateway, session);
    assert_the_turn(
        &mount,
        &received,
        "Bash",
        &json!({"command": LIST}),
        Some(false),
        "the meta message, the thinking, the subagent, and the note save",
    );
}

#[test]
fn a_kiro_turn_is_written_back_with_its_tool_call_and_without_its_notes() {
    init_logging();
    let gateway = MockGateway::start();
    // The daemon finds a Kiro session at
    // `~/.kiro/sessions/<workspace hash>/<session>/`.
    let home = scratch_dir();
    let mount = writing_mount(&gateway, &home);
    let session = "kiro-session-1";

    let folder = home.join(".kiro/sessions/7e40783e29a536e4").join(session);
    fs::create_dir_all(&folder).unwrap();
    let at = "2026-10-21T15:17:39.742Z";
    write_transcript(
        &folder.join("messages.jsonl"),
        &[
            json!({"id": "n1", "timestamp": at,
                   "payload": {"type": "agent_note", "content": "context"}}),
            json!({"id": "u1", "timestamp": at,
                   "payload": {"type": "user", "content": PROMPT}}),
            json!({"id": "c1-call", "timestamp": at,
                   "payload": {"type": "tool_call", "toolCallId": "c1", "toolName": "shell",
                               "args": {"command": LIST}, "status": "completed"}}),
            json!({"id": "c1-result", "timestamp": at,
                   "payload": {"type": "tool_result", "toolCallId": "c1",
                               "content": LISTED, "success": true}}),
            json!({"id": "c2-call", "timestamp": at,
                   "payload": {"type": "tool_call", "toolCallId": "c2", "toolName": "shell",
                               "args": {"command": NOTE_SAVE}}}),
            json!({"id": "c2-result", "timestamp": at,
                   "payload": {"type": "tool_result", "toolCallId": "c2",
                               "content": "saved", "success": true}}),
            json!({"id": "a1", "timestamp": at,
                   "payload": {"type": "assistant", "content": REPLY}}),
            json!({"id": "t1", "timestamp": at, "payload": {"type": "turn_end"}}),
        ],
    );

    let payload = json!({
        "hook_event_name": "Stop",
        "session_id": session,
        "cwd": mount.project().to_string_lossy(),
    });
    let hook = fire_turn_end_hook(&mount, "kiro", &payload);
    assert_eq!(hook.code, 0, "{}", hook.text);

    let received = turns_the_memory_received(&mount, &gateway, session);
    assert_the_turn(
        &mount,
        &received,
        "shell",
        &json!({"command": LIST}),
        Some(false),
        "the agent note, the turn end, and the note save",
    );
}

#[test]
fn a_codex_turn_is_written_back_with_its_tool_call_and_without_its_scaffolding() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = writing_mount(&gateway, &scratch_dir());
    let session = "codex-session-1";

    let item = |payload: Value| json!({"type": "response_item", "payload": payload});
    // Codex sends the arguments of a call as JSON text.
    let arguments = |command: Value| json!({"command": command}).to_string();
    let transcript = mount.project().join("codex.jsonl");
    write_transcript(
        &transcript,
        &[
            json!({"type": "session_meta", "payload": {"session_id": session}}),
            item(json!({"type": "message", "role": "developer", "id": "m0",
                        "content": [{"type": "input_text", "text": "rules"}]})),
            item(json!({"type": "message", "role": "user", "id": "m1",
                        "content": [{"type": "input_text", "text": "<environment_context>\ncwd"}]})),
            item(json!({"type": "message", "role": "user", "id": "m2",
                        "content": [{"type": "input_text", "text": PROMPT}]})),
            json!({"type": "event_msg", "payload": {"type": "user_message", "message": PROMPT}}),
            item(
                json!({"type": "function_call", "id": "f1", "call_id": "c1", "name": "shell",
                        "arguments": arguments(json!([LIST]))}),
            ),
            item(
                json!({"type": "function_call_output", "id": "f1-out", "call_id": "c1",
                        "output": LISTED}),
            ),
            item(
                json!({"type": "function_call", "id": "f2", "call_id": "c2", "name": "shell",
                        "arguments": arguments(json!(["bash", "-lc", NOTE_SAVE]))}),
            ),
            item(
                json!({"type": "function_call_output", "id": "f2-out", "call_id": "c2",
                        "output": "saved"}),
            ),
            item(json!({"type": "message", "role": "assistant", "id": "m3",
                        "content": [{"type": "output_text", "text": REPLY}]})),
        ],
    );

    let payload = json!({
        "hook_event_name": "Stop",
        "session_id": session,
        "cwd": mount.project().to_string_lossy(),
        "transcript_path": transcript.to_string_lossy(),
    });
    let hook = fire_turn_end_hook(&mount, "codex", &payload);
    assert_eq!(hook.code, 0, "{}", hook.text);

    let received = turns_the_memory_received(&mount, &gateway, session);
    assert_the_turn(
        &mount,
        &received,
        "shell",
        &json!({"command": [LIST]}),
        None,
        "the developer and context messages, the event copy, and the note save",
    );
}
