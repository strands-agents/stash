//! A local MCP server for integration tests: Stash runs it as an `mcp`
//! source's `command`. It has five tools:
//!
//! - `echo` answers with its arguments, as one text block of JSON.
//! - `wait` answers as `echo` does, after `seconds` seconds, so a test can
//!   keep a call in flight.
//! - `reply` answers with its arguments as the whole result, so a test gives
//!   the exact result that it needs: text that is not JSON, more than one
//!   block, an image, `structuredContent`, or `isError`. For example
//!   `{"content": [{"type": "text", "text": "# Title"}], "isError": true}`.
//! - `exit` stops the server without an answer.
//! - `fail` declares an `outputSchema` and reports a failure (`isError`).
//!
//! Before each answer it writes a notice and a log line, as real servers do.
//!
//! Two flags change how it runs:
//!
//! - `--lock PATH` takes an exclusive lock on the file `PATH`, as a server
//!   that owns a port or a database does. While another process holds the
//!   lock, the server exits 1 at once. It keeps the lock for
//!   [`LOCK_KEPT`] after its stdin closes, so a client that does not wait for
//!   it to exit starts the next server while it still runs.
//! - `--slow-start SECONDS` answers `initialize` after `SECONDS` seconds, so a
//!   test can keep a mount `starting`.

use std::io::{BufRead, Write};
use std::time::Duration;

use serde_json::{Value, json};

/// How long a server with `--lock` runs after its stdin closes.
const LOCK_KEPT: Duration = Duration::from_secs(1);

fn main() {
    let (mut lock, mut slow_start) = (None, 0.0);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--lock" => lock = args.next(),
            "--slow-start" => {
                slow_start = args.next().and_then(|s| s.parse().ok()).unwrap_or_default();
            }
            other => panic!("mock-mcp-stdio: unknown argument {other:?}"),
        }
    }
    let held = lock.map(|path| {
        let file = std::fs::File::create(&path).unwrap();
        if file.try_lock().is_err() {
            eprintln!("mock-mcp-stdio: another server holds {path}");
            std::process::exit(1);
        }
        file
    });
    serve(Duration::from_secs_f64(slow_start));
    if held.is_some() {
        std::thread::sleep(LOCK_KEPT);
    }
}

/// Answer each request on stdin until it closes, or until the `exit` tool.
fn serve(slow_start: Duration) {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { return };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let result = match message["method"].as_str() {
            Some("initialize") => {
                std::thread::sleep(slow_start);
                json!({
                    "protocolVersion": message["params"]["protocolVersion"],
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "mock-mcp-stdio", "version": "1" },
                    "instructions": "Call echo before reply."
                })
            }
            Some("tools/list") => json!({ "tools": [
                { "name": "echo",
                  "description": "Answers with its arguments. It sends them back as one JSON text.",
                  "inputSchema": { "type": "object", "properties": { "x": { "type": "number" } } },
                  "annotations": { "readOnlyHint": true } },
                { "name": "wait", "description": "Answers with its arguments after `seconds` seconds.",
                  "inputSchema": { "type": "object",
                                   "properties": { "seconds": { "type": "number" } } } },
                { "name": "reply", "description": "Answers with its arguments as the result.",
                  "inputSchema": { "type": "object" } },
                { "name": "exit", "description": "Stops the server.",
                  "inputSchema": { "type": "object" } },
                { "name": "fail", "description": "Reports a failure, with a structured result.",
                  "inputSchema": { "type": "object" },
                  "outputSchema": { "type": "object",
                                    "properties": { "reason": { "type": "string" } } } }
            ] }),
            Some("tools/call") if message["params"]["name"] == "exit" => return,
            Some("tools/call") if message["params"]["name"] == "fail" => json!({
                "content": [{ "type": "text", "text": "the tool failed" }],
                "structuredContent": { "reason": "the tool failed" },
                "isError": true
            }),
            Some("tools/call") if message["params"]["name"] == "wait" => {
                let seconds = message["params"]["arguments"]["seconds"]
                    .as_f64()
                    .unwrap_or_default();
                std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
                json!({
                    "content": [{ "type": "text", "text": message["params"]["arguments"].to_string() }]
                })
            }
            Some("tools/call") if message["params"]["name"] == "reply" => {
                message["params"]["arguments"].clone()
            }
            Some("tools/call") => json!({
                "content": [{ "type": "text", "text": message["params"]["arguments"].to_string() }]
            }),
            _ => json!({}),
        };
        eprintln!("mock-mcp-stdio: answering {}", message["method"]);
        let notice = json!({ "jsonrpc": "2.0", "method": "notifications/message",
                             "params": { "level": "info", "data": "working" } });
        let answer = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        if writeln!(stdout, "{notice}\n{answer}")
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return;
        }
    }
}
