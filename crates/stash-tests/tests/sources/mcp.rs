//! An `mcp` source: any MCP server, whose tools the mount shows as files. Most
//! tests use a `MockGateway` or the `mock-mcp-stdio` server, so they need no AWS.
//! The tests at the end run real MCP servers of the kinds that users connect,
//! each as a local `command`: AWS Documentation, fetch, and Playwright. They
//! read real remote data, so they need the network, `uvx`, `npx`, and
//! Playwright's Chromium. The last ones connect to the AgentCore Gateways that
//! CI makes for each run as remote MCP servers, over their `url`: one checks
//! SigV4 (`STASH_TEST_GATEWAY_URL`), the other checks a bearer token that a
//! real identity provider issues (`STASH_TEST_JWT_GATEWAY_URL` and the
//! `STASH_TEST_JWT_*` provider). They need AWS credentials.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use stash_tests::mock_gateway::{MockGateway, TOKEN, Tool};
use stash_tests::mount::{Mount, Source, scratch_dir};
use stash_tests::{init_logging, provision, skip_unless_ci, test_gateway_url};

const NAME: &str = "issues";

fn tool(name: &str) -> Tool {
    Tool {
        name: name.to_string(),
        payload: json!({}),
        answers: Vec::new(),
        miss: json!({}),
    }
}

fn mount_on(server: &MockGateway) -> Mount {
    let mut mount = Mount::builder()
        .source(Source::mcp(NAME, &server.mcp_url()).bearer())
        .start();
    let page = mount.mount_point().join(format!("_sources/{NAME}.md"));
    mount.await_ready(&page, |file| file.is_file());
    mount
}

#[test]
fn an_mcp_source_shows_each_tool_of_its_server_as_a_file_by_its_own_name() {
    init_logging();
    let server = MockGateway::start();
    server.serve(vec![tool("issues___search"), tool("Get Issue")]);

    let mount = mount_on(&server);

    let tools = mount.mount_point().join(format!("mcp/{NAME}/_tools"));
    let mut found: Vec<String> = fs::read_dir(&tools)
        .unwrap_or_else(|e| panic!("list {}: {e}\n{}", tools.display(), mount.tree()))
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    assert_eq!(
        found,
        ["Get_Issue.json", "issues___search.json"],
        "an mcp source keeps each name whole, with no target prefix to strip\n{}",
        mount.tree()
    );
    let schema: Value =
        serde_json::from_slice(&fs::read(tools.join("Get_Issue.json")).unwrap()).unwrap();
    assert_eq!(schema["name"], "Get Issue", "the file keeps the real name");

    let page = fs::read_to_string(mount.mount_point().join(format!("_sources/{NAME}.md"))).unwrap();
    assert!(page.contains("Type: mcp\n"), "{page}");
    assert!(
        page.contains("- Get Issue() (_tools/Get_Issue.json)\n"),
        "{page}"
    );
    assert!(
        !page.contains("Search:"),
        "an mcp source has no search: {page}"
    );

    let calls = server.calls();
    let methods: Vec<&str> = calls.iter().map(|call| call.method.as_str()).collect();
    assert_eq!(
        methods.get(..3),
        Some(&["initialize", "notifications/initialized", "tools/list"][..]),
        "the handshake comes before the first call: {methods:?}"
    );
    for call in &calls {
        assert_eq!(
            call.authorization.as_deref(),
            Some(format!("Bearer {TOKEN}").as_str())
        );
    }
}

#[test]
fn an_mcp_source_whose_server_is_down_fails_alone_and_says_why() {
    init_logging();
    let server = MockGateway::start();
    server.serve(vec![tool("search")]);
    let down = "http://127.0.0.1:9/mcp";

    let mut mount = Mount::builder()
        .source(Source::mcp(NAME, &server.mcp_url()).bearer())
        .source(Source::mcp("down", down))
        .start();
    let page = mount.mount_point().join("_sources/down.md");
    mount.await_ready(&page, |file| file.is_file());

    let failed = fs::read_to_string(&page).unwrap();
    assert!(failed.contains("Status: failed"), "{failed}");
    assert!(
        failed.contains("Reason: down: "),
        "the page names the cause: {failed}"
    );
    assert!(
        mount
            .mount_point()
            .join(format!("mcp/{NAME}/_tools/search.json"))
            .is_file(),
        "the other source still serves\n{}",
        mount.tree()
    );
    let listed = mount.cli_bare(&["tool", "list", mount.name()]);
    assert_eq!(
        listed.code, 0,
        "the other source lists a tool: {}",
        listed.text
    );
    assert!(
        listed.text.contains("down (mcp): not started (") && listed.text.contains("TOOL "),
        "tool list names the source that did not start: {}",
        listed.text
    );
}

/// A mount whose MCP source `down` cannot start, beside the notes plugin of
/// the Python SDK, which starts and has no tools, so the mount serves.
fn mount_with_its_mcp_source_down() -> Mount {
    let notes = crate::plugin::notes_folder();
    let mut mount = Mount::builder()
        .source(Source::plugin(
            "notes",
            &crate::plugin::notes_keys(&notes, ""),
        ))
        .source(Source::mcp("down", "http://127.0.0.1:9/mcp"))
        .start();
    let page = mount.mount_point().join("_sources/down.md");
    mount.await_ready(&page, |file| file.is_file());
    mount
}

#[test]
fn stash_tool_list_of_a_mount_whose_only_mcp_source_is_down_exits_1_and_says_why_on_stderr() {
    init_logging();
    let mount = mount_with_its_mcp_source_down();

    let out = stash_tests::stash_command()
        .args(["tool", "list", mount.name()])
        .env("STASH_DATA_ROOT", mount.data_root())
        .env("STASH_CONTROL_ROOT", mount.control_root())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    assert_eq!(stdout, format!("mount {} has no tools\n", mount.name()));
    assert!(stderr.contains("down (mcp): not started ("), "{stderr}");
}

/// The tools that `stash mcp` of `mount` lists, and the answer of its
/// `status` tool for the mount.
fn list_and_ask_status(mount: &Mount) -> (Vec<Value>, Value) {
    let input: String = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "status", "arguments": { "name": mount.name() } } }),
    ]
    .iter()
    .map(|message| format!("{message}\n"))
    .collect();

    let out = mount.cli_with_input(&["mcp", mount.name()], input.as_bytes(), None);

    let answers: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("each stdout line is one JSON-RPC message"))
        .collect();
    let by_id = |id: i64| {
        answers
            .iter()
            .find(|answer| answer["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no answer {id} in {answers:?}"))
    };
    let listed = by_id(1)["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("tools/list gave no tools: {}", by_id(1)));
    (listed, by_id(2)["result"].clone())
}

#[test]
fn the_status_tool_of_stash_mcp_names_an_mcp_source_that_is_down_as_not_started() {
    init_logging();
    let mount = mount_with_its_mcp_source_down();

    let (listed, status) = list_and_ask_status(&mount);

    assert!(
        listed.iter().any(|tool| tool["name"] == "status"),
        "a mount with no tools still lists status: {listed:?}"
    );
    assert_eq!(status["isError"], Value::Null, "{status}");
    let text = status["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("down (mcp): not started ("), "{text}");
}

#[test]
fn stash_mcp_of_a_mount_that_failed_because_its_only_source_is_down_lists_status_and_it_says_why() {
    init_logging();
    let mount = Mount::builder()
        .source(Source::mcp("down", "http://127.0.0.1:9/mcp"))
        .start();
    mount.await_state("failed");

    let (listed, status) = list_and_ask_status(&mount);

    let names: Vec<&Value> = listed.iter().map(|tool| &tool["name"]).collect();
    assert_eq!(names, ["search", "status"], "{listed:?}");
    let tools = stash_tests::stash_command()
        .args(["tool", "list", mount.name()])
        .env("STASH_DATA_ROOT", mount.data_root())
        .env("STASH_CONTROL_ROOT", mount.control_root())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&tools.stderr);
    assert_eq!(tools.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("no source started: down: "),
        "tool list names the source that did not start, and why: {stderr}"
    );
    let text = status["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("state: failed") && text.contains("no source started: down"),
        "{status}"
    );
}

#[test]
fn stash_tool_list_lists_each_sources_tools_by_address_with_its_file() {
    init_logging();
    let server = MockGateway::start();
    // A knowledge-base source starts only when its target has the tool that its
    // search calls, `Retrieve`.
    server.serve(vec![
        tool("issues___search"),
        tool("Get Issue"),
        tool("issues___Retrieve"),
    ]);
    let mut mount = Mount::builder()
        .source(Source::mcp(NAME, &server.mcp_url()).bearer())
        .source(
            Source::gateway("kb", "bedrock-knowledge-bases", &server.mcp_url(), "issues").bearer(),
        )
        .start();
    for page in [NAME, "kb"] {
        let page = mount.mount_point().join(format!("_sources/{page}.md"));
        mount.await_ready(&page, |file| file.is_file());
    }
    let at = mount.mount_point().display().to_string();

    let all = mount.cli_bare(&["tool", "list", mount.name()]);
    assert_eq!(all.code, 0, "{}", all.text);
    assert!(all.text.starts_with("TOOL "), "{}", all.text);
    for (address, file) in [
        (
            format!("{NAME}/issues___search "),
            format!("  {at}/mcp/{NAME}/_tools/issues___search.json"),
        ),
        (
            format!("{NAME}/Get Issue "),
            format!("  {at}/mcp/{NAME}/_tools/Get_Issue.json"),
        ),
        (
            "kb/search ".to_string(),
            format!("  {at}/gateway/bedrock-knowledge-bases/kb/_tools/search.json"),
        ),
    ] {
        assert!(
            all.text
                .lines()
                .any(|line| line.starts_with(&address) && line.ends_with(&file)),
            "no row for {address:?} in:\n{}",
            all.text
        );
    }

    let kb = mount.cli_bare(&["tool", "list", mount.name(), "--source", "kb"]);
    assert_eq!(kb.code, 0, "{}", kb.text);
    assert!(!kb.text.contains(&format!("{NAME}/")), "{}", kb.text);

    let missing = mount.cli_bare(&["tool", "list", mount.name(), "--source", "nope"]);
    assert_ne!(missing.code, 0, "{}", missing.text);
    assert!(
        missing.text.contains("serves no source \"nope\""),
        "{}",
        missing.text
    );

    let no_mount = mount.cli_bare(&["tool", "list", "no-such-mount"]);
    assert_ne!(no_mount.code, 0, "{}", no_mount.text);
    assert!(
        no_mount
            .text
            .contains("no mount named \"no-such-mount\" is serving"),
        "{}",
        no_mount.text
    );
}

#[test]
fn stash_tool_call_writes_the_result_into_the_mount_and_prints_it() {
    init_logging();
    let server = MockGateway::start();
    server.serve(vec![Tool {
        name: "issues___search".to_string(),
        payload: json!({ "total_count": 1, "items": [{ "number": 7, "title": "bug" }] }),
        answers: Vec::new(),
        miss: json!({}),
    }]);
    let mount = mount_on(&server);

    let called = mount.cli_bare(&[
        "tool",
        "call",
        mount.name(),
        &format!("{NAME}/issues___search"),
        "--input",
        r#"{"q": "bug"}"#,
    ]);

    assert_eq!(called.code, 0, "{}", called.text);
    assert!(
        !called.text.contains("items: 1 × {number, title}"),
        "a result that prints whole needs no preview line: {}",
        called.text
    );
    let dir = mount
        .newest_call_folder()
        .unwrap_or_else(|| panic!("no folder for:\n{}", called.text));
    assert!(
        dir.starts_with(
            mount
                .mount_point()
                .join(format!("mcp/{NAME}/_tools_results/issues___search"))
        ),
        "{}",
        dir.display()
    );
    let text = fs::read_to_string(dir.join("content/1.json")).unwrap();
    assert!(
        called.text.trim_end().ends_with(text.trim_end()),
        "a small text result prints under the listing:\n{}",
        called.text
    );
    let result: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result["items"][0]["number"], 7);
    let metadata: Value =
        serde_json::from_slice(&fs::read(dir.join("call_metadata.json")).unwrap()).unwrap();
    assert_eq!(metadata["input"], json!({ "q": "bug" }));
    assert_eq!(
        server.calls_to("issues___search"),
        [json!({ "q": "bug" })],
        "the tool is called one time, with the input"
    );

    let unknown = mount.cli_bare(&["tool", "call", mount.name(), &format!("{NAME}/delete")]);
    assert_ne!(unknown.code, 0, "{}", unknown.text);
    assert!(
        unknown.text.contains("no tool is named delete"),
        "{}",
        unknown.text
    );
    let bad = mount.cli_bare(&[
        "tool",
        "call",
        mount.name(),
        &format!("{NAME}/issues___search"),
        "--input",
        "[1]",
    ]);
    assert_ne!(bad.code, 0, "{}", bad.text);
    assert_eq!(
        server.calls_to("issues___search").len(),
        1,
        "a refused call calls nothing"
    );
}

#[test]
fn a_local_server_lists_its_tools_answers_a_call_and_starts_again_after_it_exits() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("stdio", program, &[]))
        .start();
    let page = mount.mount_point().join("_sources/stdio.md");
    mount.await_ready(&page, |file| file.is_file());

    let tools = mount.cli_bare(&["tool", "list", mount.name()]);
    assert_eq!(tools.code, 0, "{}", tools.text);
    // The listing pads each name to the longest one, so a row is its address,
    // then its description after some spaces.
    let listed = |address: &str, description: &str| {
        tools.text.lines().any(|line| {
            line.strip_prefix(address)
                .is_some_and(|rest| rest.trim_start().starts_with(description))
        })
    };
    for (address, description) in [
        ("stdio/echo", "Answers with its arguments."),
        ("stdio/reply", "Answers with its arguments as the result."),
        ("stdio/exit", "Stops the server."),
    ] {
        assert!(listed(address, description), "{}", tools.text);
    }

    let echoed = mount.cli_bare(&[
        "tool",
        "call",
        mount.name(),
        "stdio/echo",
        "--input",
        r#"{"x": 1}"#,
    ]);
    assert_eq!(echoed.code, 0, "{}", echoed.text);
    assert!(
        echoed.text.contains("{\"x\":1}"),
        "the result prints: {}",
        echoed.text
    );

    let exited = mount.cli_bare(&["tool", "call", mount.name(), "stdio/exit"]);
    assert_eq!(exited.code, 0, "the tool was called: {}", exited.text);
    assert!(exited.text.contains("error: "), "{}", exited.text);
    assert!(exited.text.contains("exited"), "{}", exited.text);

    let again = mount.cli_bare(&[
        "tool",
        "call",
        mount.name(),
        "stdio/echo",
        "--input",
        r#"{"y": 2}"#,
    ]);
    assert_eq!(again.code, 0, "{}", again.text);
    assert!(
        again.text.contains("{\"y\":2}"),
        "the server starts again for the next call: {}",
        again.text
    );
}

#[test]
fn stash_mcp_lists_each_source_tool_as_an_mcp_tool_and_a_call_saves_its_result_in_the_mount() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("stdio", program, &[]))
        .start();
    let page = mount.mount_point().join("_sources/stdio.md");
    mount.await_ready(&page, |file| file.is_file());
    let line = |message: Value| format!("{message}\n").into_bytes();
    // The call comes before any list, and two bad lines come before the last
    // requests, which must still get their answers.
    let input = [
        line(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                     "params": { "protocolVersion": "2025-06-18", "capabilities": {},
                                 "clientInfo": { "name": "test", "version": "1" } } })),
        line(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
        line(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                     "params": { "name": "stdio__echo", "arguments": { "x": 1 } } })),
        b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\",\"params\":\"\xe9\"}\n".to_vec(),
        line(json!([{ "jsonrpc": "2.0", "id": 6, "method": "ping" }])),
        line(json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" })),
        line(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })),
        line(json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                     "params": { "name": "stdio__nope", "arguments": {} } })),
        line(json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                     "params": { "name": "search",
                                 "arguments": { "query": "deploy", "path": ["/mcp/stdio/*"] } } })),
        line(json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                     "params": { "name": "stdio__fail", "arguments": {} } })),
    ]
    .concat();

    let out = mount.cli_with_input(&["mcp", mount.name()], &input, None);

    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("each stdout line is one JSON-RPC message"))
        .collect();
    let by_id = |id: i64| {
        answers
            .iter()
            .find(|answer| answer["id"] == id)
            .unwrap_or_else(|| panic!("no answer {id} in {answers:?}"))
    };
    assert_eq!(
        answers.len(),
        9,
        "a notification gets no answer: {answers:?}"
    );
    assert_eq!(by_id(1)["result"]["serverInfo"]["name"], "stash");
    assert_eq!(
        by_id(7)["error"]["code"],
        -32602,
        "a name that a working list does not have is an error, and nothing is called"
    );
    let instructions = by_id(1)["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("serves (stdio). Prefer them"),
        "the instructions name the servers and say why to prefer the tools: {instructions}"
    );
    assert!(
        instructions
            .ends_with("The instructions of the `stdio` server:\n\nCall echo before reply."),
        "the instructions end with what the server said about itself: {instructions}"
    );
    assert_eq!(
        by_id(4)["result"],
        json!({}),
        "a bad line does not end the session"
    );
    let codes: Vec<&Value> = answers
        .iter()
        .filter(|answer| answer["id"].is_null())
        .map(|answer| &answer["error"]["code"])
        .collect();
    assert_eq!(
        codes,
        [&json!(-32700), &json!(-32600)],
        "bytes that are not UTF-8 are not JSON, and a batch is not one message"
    );

    let tools = by_id(2)["result"]["tools"].as_array().unwrap();
    assert_eq!(tools[0]["name"], "search", "the search tool comes first");
    let searched = &by_id(8)["result"];
    assert!(searched.get("isError").is_none(), "{searched}");
    let text = searched["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("/mcp/stdio/*"),
        "the answer is what `stash search` prints for the path: {text}"
    );
    let echo = tools
        .iter()
        .find(|tool| tool["name"] == "stdio__echo")
        .unwrap();
    assert!(
        echo["description"]
            .as_str()
            .unwrap()
            .starts_with("Answers with its arguments. It sends them back as one JSON text."),
        "the whole description, from the tool's file in the mount: {echo}"
    );
    assert_eq!(
        echo["inputSchema"],
        json!({ "type": "object", "properties": { "x": { "type": "number" } } })
    );
    assert_eq!(echo["annotations"], json!({ "readOnlyHint": true }));
    assert!(
        tools.iter().any(|tool| tool["name"] == "stdio__exit"),
        "{tools:?}"
    );

    let text = by_id(3)["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("{\"x\":1}"),
        "a call before any list finds its tool, and shows as tool call prints it: {text}"
    );
    assert!(
        !text.contains("call_metadata.json"),
        "a whole answer prints no folder lines: {text}"
    );
    assert!(
        mount
            .newest_call_folder()
            .is_some_and(|folder| folder.join("call_metadata.json").is_file()),
        "the call is saved in the mount: {text}"
    );
    assert_eq!(by_id(3)["result"]["isError"], false, "{}", by_id(3));

    let fail = tools
        .iter()
        .find(|tool| tool["name"] == "stdio__fail")
        .unwrap();
    assert!(
        fail.get("outputSchema").is_none(),
        "the answers are text, so no tool declares an output schema: {fail}"
    );
    let failed = &by_id(9)["result"];
    assert_eq!(
        failed["isError"], true,
        "a failure that the tool reports: {failed}"
    );
    assert!(failed.get("structuredContent").is_none(), "{failed}");
    let text = failed["content"][0]["text"].as_str().unwrap();
    let folder = text.lines().next().unwrap().trim().trim_end_matches('/');
    assert!(
        Path::new(folder).join("call_metadata.json").is_file(),
        "the failed result is saved in the mount: {text}"
    );
    mount.stop_daemon();
}

#[test]
fn attach_adds_the_stash_mcp_server_by_default_and_no_mcp_takes_it_out() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("stdio", program, &[]))
        .start();
    let page = mount.mount_point().join("_sources/stdio.md");
    mount.await_ready(&page, |file| file.is_file());
    let project = mount.project().to_string_lossy().into_owned();
    let servers = mount.project().join(".mcp.json");
    let steering = mount.project().join("CLAUDE.md");

    let attached = mount.cli_bare(&["attach", mount.name(), &project]);

    assert_eq!(attached.code, 0, "{}", attached.text);
    let config = fs::read_to_string(&servers)
        .unwrap_or_else(|e| panic!("no {}: {e}\n{}", servers.display(), attached.text));
    let config: Value = serde_json::from_str(&config).unwrap();
    assert_eq!(
        config["mcpServers"]["stash"]["args"],
        json!(["mcp", mount.name()]),
        "a plain attach adds the server: {config}"
    );
    let text = fs::read_to_string(&steering).unwrap();
    assert!(text.contains("mcp__stash__search"), "{text}");

    let again = mount.cli_bare(&["attach", mount.name(), &project, "--no-mcp"]);

    assert_eq!(again.code, 0, "{}", again.text);
    assert!(
        !servers.exists(),
        "a re-attach with --no-mcp removes the server and its empty file"
    );
    let text = fs::read_to_string(&steering).unwrap();
    assert!(
        !text.contains("mcp__stash__") && text.contains("stash search"),
        "the steering names the commands again: {text}"
    );
    mount.stop_daemon();
}

/// Run `stash ARGS` for `mount` with a fake `claude` first on the `PATH`, and
/// with `config_dir` as `CLAUDE_CONFIG_DIR`. The fake writes a line to a log:
/// its `HOME`, its `CLAUDE_CONFIG_DIR`, and its arguments, with a tab between
/// them. Then it exits with `code`. Returns the exit code, the output, and the
/// log.
fn with_fake_claude(
    mount: &Mount,
    config_dir: Option<&Path>,
    code: i32,
    args: &[&str],
) -> (i32, String, String) {
    use std::os::unix::fs::PermissionsExt;
    let bin = mount.state().join("bin");
    let log = mount.state().join("claude.log");
    fs::create_dir_all(&bin).unwrap();
    let script = bin.join("claude");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\t%s\\t%s\\n' \"$HOME\" \"$CLAUDE_CONFIG_DIR\" \"$*\" >> '{}'\nexit {code}\n",
        log.display()
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut command = stash_tests::stash_command();
    if let Some(dir) = config_dir {
        command.env("CLAUDE_CONFIG_DIR", dir);
    }
    let out = command
        .args(args)
        .current_dir(mount.state())
        .env("PATH", path)
        .env("STASH_DATA_ROOT", mount.data_root())
        .env("STASH_CONTROL_ROOT", mount.control_root())
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let logged = fs::read_to_string(&log).unwrap_or_default();
    (out.status.code().unwrap(), text, logged)
}

/// The `HOME`, the `CLAUDE_CONFIG_DIR`, and the arguments of one call that
/// [`with_fake_claude`] logged.
fn claude_call(line: &str) -> (&str, &str, &str) {
    let mut fields = line.splitn(3, '\t');
    let mut next = || fields.next().unwrap_or_default();
    (next(), next(), next())
}

/// The calls that can change Claude's MCP configuration.
fn claude_actions(logged: &str) -> impl DoubleEndedIterator<Item = (&str, &str, &str)> {
    logged
        .lines()
        .map(claude_call)
        .filter(|(_, _, arguments)| *arguments != "--version")
}

#[test]
fn a_global_claude_attach_adds_the_user_server_with_the_claude_cli_and_detach_removes_it() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("stdio", program, &[]))
        .start();
    mount.await_ready(&mount.mount_point().join("_sources/stdio.md"), |file| {
        file.is_file()
    });
    // Off Runtime, the user home of a global attach is the parent of the data root.
    let home = mount.state().to_path_buf();
    let steering = home.join(".claude/CLAUDE.md");

    // An empty CLAUDE_CONFIG_DIR is not set.
    let (code, text, logged) = with_fake_claude(
        &mount,
        Some(Path::new("")),
        0,
        &["attach", mount.name(), "--global"],
    );

    assert_eq!(code, 0, "{text}");
    let (claude_home, config_dir, added) = claude_actions(&logged).next().unwrap_or_default();
    assert_eq!(
        (fs::canonicalize(claude_home).unwrap(), config_dir),
        (fs::canonicalize(&home).unwrap(), ""),
        "`claude` writes the `.claude.json` that attach reads, not the one of the user"
    );
    let entry: Value = serde_json::from_str(
        added
            .strip_prefix("mcp add-json --scope user stash ")
            .unwrap_or_else(|| panic!("attach runs `claude mcp add-json`: {logged:?}\n{text}")),
    )
    .unwrap();
    assert_eq!(entry["args"], json!(["mcp", mount.name()]), "{entry}");
    let written = fs::read_to_string(&steering).unwrap();
    assert!(written.contains("mcp__stash__search"), "{written}");

    // What `claude mcp add-json` writes, so that detach finds the entry.
    let config = json!({ "mcpServers": { "stash": entry } });
    fs::write(home.join(".claude.json"), config.to_string()).unwrap();
    let (code, text, logged) = with_fake_claude(&mount, None, 0, &["detach", "--global"]);

    assert_eq!(code, 0, "{text}");
    assert_eq!(
        claude_actions(&logged)
            .last()
            .map(|(_, _, arguments)| arguments),
        Some("mcp remove --scope user stash"),
        "detach runs `claude mcp remove`:\n{text}"
    );
    mount.stop_daemon();
}

#[test]
fn a_global_claude_attach_with_claude_config_dir_writes_each_file_there_and_detach_removes_them() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("stdio", program, &[]))
        .start();
    mount.await_ready(&mount.mount_point().join("_sources/stdio.md"), |file| {
        file.is_file()
    });
    let home = mount.state().to_path_buf();
    let config_dir = home.join("claude-config");
    let settings = config_dir.join("settings.json");
    let steering = config_dir.join("CLAUDE.md");

    let (code, text, logged) = with_fake_claude(
        &mount,
        Some(&config_dir),
        0,
        &["attach", mount.name(), "--global"],
    );

    assert_eq!(code, 0, "{text}");
    let hooks = fs::read_to_string(&settings).unwrap_or_default();
    assert!(
        hooks.contains("--event turn-end --source claude"),
        "the hooks are in CLAUDE_CONFIG_DIR: {hooks:?}\n{text}"
    );
    let written = fs::read_to_string(&steering).unwrap_or_default();
    assert!(
        written.contains("mcp__stash__search"),
        "the steering is in CLAUDE_CONFIG_DIR: {written:?}"
    );
    assert!(
        !home.join(".claude").exists(),
        "attach writes nothing in ~/.claude"
    );
    let (_, claude_config_dir, added) = claude_actions(&logged).next().unwrap_or_default();
    assert_eq!(
        Path::new(claude_config_dir),
        config_dir,
        "`claude` writes the `.claude.json` of CLAUDE_CONFIG_DIR: {logged:?}"
    );
    let entry: Value = serde_json::from_str(
        added
            .strip_prefix("mcp add-json --scope user stash ")
            .unwrap_or_else(|| panic!("attach runs `claude mcp add-json`: {logged:?}\n{text}")),
    )
    .unwrap();

    // What `claude mcp add-json` writes, so that detach finds the entry.
    let config = json!({ "mcpServers": { "stash": entry } });
    fs::write(config_dir.join(".claude.json"), config.to_string()).unwrap();
    let (code, text, logged) =
        with_fake_claude(&mount, Some(&config_dir), 0, &["detach", "--global"]);

    assert_eq!(code, 0, "{text}");
    let (_, claude_config_dir, removed) = claude_actions(&logged).last().unwrap_or_default();
    assert_eq!(
        (Path::new(claude_config_dir), removed),
        (config_dir.as_path(), "mcp remove --scope user stash"),
        "detach runs `claude mcp remove` on the `.claude.json` of CLAUDE_CONFIG_DIR:\n{text}"
    );
    assert!(
        !settings.exists() && !steering.exists(),
        "detach removes the hooks and the steering, and each file that held only them"
    );

    let args = ["attach", mount.name(), "--global"];
    let (code, text, _) = with_fake_claude(&mount, Some(&config_dir), 0, &args);
    assert_eq!(code, 0, "{text}");
    let args = ["delete", mount.name(), "--yes"];
    let (code, text, _) = with_fake_claude(&mount, Some(&config_dir), 0, &args);

    assert_eq!(code, 0, "{text}");
    assert!(
        !settings.exists() && !steering.exists(),
        "delete removes the hooks and the steering of the global route:\n{text}"
    );
    mount.stop_daemon();
}

#[test]
fn a_global_claude_attach_only_warns_when_the_claude_cli_fails_or_the_server_is_not_ours() {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command("stdio", program, &[]))
        .start();
    mount.await_ready(&mount.mount_point().join("_sources/stdio.md"), |file| {
        file.is_file()
    });
    // Off Runtime, the user home of a global attach is the parent of the data root.
    let home = mount.state().to_path_buf();

    let theirs =
        json!({ "mcpServers": { "stash": { "command": "/their/stash", "args": ["serve"] } } });
    fs::write(home.join(".claude.json"), theirs.to_string()).unwrap();

    let (code, text, logged) =
        with_fake_claude(&mount, None, 0, &["attach", mount.name(), "--global"]);

    assert_eq!(
        code, 0,
        "a server that Stash did not add only warns:\n{text}"
    );
    assert!(text.contains("that Stash did not add"), "{text}");
    assert!(
        !text.contains("claude mcp add"),
        "`claude` refuses a second server of that name, so attach names no command:\n{text}"
    );
    assert!(
        claude_actions(&logged).next().is_none(),
        "attach runs no Claude MCP mutation: {logged:?}"
    );

    // An entry of Stash's own for another mount, which a failed remove keeps.
    let earlier = json!({ "mcpServers": { "stash": {
        "type": "stdio", "command": "/old/bin/stash", "args": ["mcp", "other"]
    } } });
    fs::write(home.join(".claude.json"), earlier.to_string()).unwrap();

    let (code, text, logged) =
        with_fake_claude(&mount, None, 1, &["attach", mount.name(), "--global"]);

    assert_eq!(code, 0, "a failed remove only warns:\n{text}");
    assert!(
        logged.ends_with("\tmcp remove --scope user stash\n"),
        "the remove fails, so no add runs: {logged:?}"
    );
    assert!(
        text.contains("`claude mcp remove --scope user stash`, then attach again"),
        "attach says how to take out the server of the earlier attach:\n{text}"
    );

    fs::remove_file(home.join(".claude.json")).unwrap();
    let (code, text, _) = with_fake_claude(&mount, None, 1, &["attach", mount.name(), "--global"]);

    assert_eq!(code, 0, "a failed `claude` only warns:\n{text}");
    assert!(
        text.contains("claude mcp add --scope user stash"),
        "attach prints the command that adds the server:\n{text}"
    );
    let written = fs::read_to_string(home.join(".claude/CLAUDE.md")).unwrap();
    assert!(
        !written.contains("mcp__stash__") && written.contains("stash search"),
        "with no server, the steering names the commands: {written}"
    );
    mount.stop_daemon();
}

#[test]
fn a_tool_call_result_survives_a_daemon_restart_and_a_delete_removes_it() {
    init_logging();
    let server = MockGateway::start();
    server.serve(vec![Tool {
        name: "issues___search".to_string(),
        payload: json!({ "items": [{ "number": 7 }] }),
        answers: Vec::new(),
        miss: json!({}),
    }]);
    let mut mount = mount_on(&server);
    let called = mount.cli_bare(&[
        "tool",
        "call",
        mount.name(),
        &format!("{NAME}/issues___search"),
    ]);
    assert_eq!(called.code, 0, "{}", called.text);
    let dir = mount
        .newest_call_folder()
        .unwrap_or_else(|| panic!("no folder for:\n{}", called.text));

    mount.stop_daemon();
    mount.restart_daemon();
    mount.await_state("ready");

    let result: Value = serde_json::from_slice(
        &fs::read(dir.join("content/1.json")).expect("the result is there after the restart"),
    )
    .unwrap();
    assert_eq!(result["items"][0]["number"], 7);
    let deleted = mount.unmount();
    assert_eq!(deleted.code, 0, "{}", deleted.text);
    assert!(!dir.exists(), "a delete removes the result");
}

/// A page of the AWS documentation that the web servers below read: public,
/// stable, and with no credentials.
const AWS_PAGE: &str = "https://docs.aws.amazon.com/AmazonS3/latest/userguide/Welcome.html";

/// The Python that `uvx` runs the Python servers on.
const UV_PYTHON: &str = "3.12";

/// Whether `program` runs.
fn runs(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// A mount whose only source is the server that `program` runs with `args`.
/// Its tools are listed when the mount is ready. A server that did not start
/// fails the test here, with the reason that its `_sources` page gives.
fn mount_on_server(name: &'static str, program: &str, args: &[&str]) -> Mount {
    let mut mount = Mount::builder()
        .source(Source::mcp_command(name, program, args))
        .start();
    let page = mount.mount_point().join(format!("_sources/{name}.md"));
    mount.await_ready(&page, |file| file.is_file());
    let text = fs::read_to_string(&page).unwrap_or_default();
    assert!(
        !text.contains("Status: failed"),
        "the {name} server did not start:\n{text}\n--- mount log ---\n{}",
        mount.log()
    );
    mount
}

/// The `type` of each block that the metadata lists, in order.
fn block_types(meta: &Value) -> Vec<String> {
    meta["content"]
        .as_array()
        .unwrap_or_else(|| panic!("no content in {meta}"))
        .iter()
        .map(|block| block["type"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// Asserts that the source started and lists each of `tools` with its schema
/// file.
fn assert_lists(mount: &Mount, source: &str, tools: &[&str]) {
    let status = mount.status();
    assert!(
        status.text.contains(&format!("{source} (mcp): started")),
        "{}",
        status.text
    );
    let listed = mount.cli_bare(&["tool", "list", mount.name()]);
    assert_eq!(listed.code, 0, "{}", listed.text);
    for tool in tools {
        assert!(
            listed.text.contains(&format!("{source}/{tool} ")),
            "the server lists {tool}:\n{}",
            listed.text
        );
        let schema = mount
            .mount_point()
            .join(format!("mcp/{source}/_tools/{tool}.json"));
        assert!(
            schema.is_file(),
            "no {}\n{}",
            schema.display(),
            mount.tree()
        );
    }
}

macro_rules! require {
    ($program:literal) => {
        if !runs($program) {
            skip_unless_ci(concat!($program, " on PATH"));
            return;
        }
    };
}

// AWS Documentation: the AWS Labs server, which reads the public AWS docs.

const AWS_DOCUMENTATION: &str = "aws-documentation";
const AWS_DOCUMENTATION_PACKAGE: &str = "awslabs.aws-documentation-mcp-server==1.2.5";
/// A page that is not in the AWS docs, which the server refuses to read. It
/// checks the domain first, so the test never fetches the page.
const NOT_AN_AWS_DOCS_PAGE: &str = "https://github.com/strands-agents";

fn mount_on_aws_documentation() -> Mount {
    mount_on_server(
        AWS_DOCUMENTATION,
        "uvx",
        &["--python", UV_PYTHON, AWS_DOCUMENTATION_PACKAGE],
    )
}

#[test]
fn aws_documentation_reads_a_real_page_once_though_the_server_sends_it_twice() {
    init_logging();
    require!("uvx");
    let mount = mount_on_aws_documentation();
    assert_lists(
        &mount,
        AWS_DOCUMENTATION,
        &["read_documentation", "search_documentation"],
    );

    // A FastMCP server sends a tool's return value twice: as a text block, and
    // as `structuredContent` that wraps the same text as `{"result": text}`.
    // Stash unwraps the copy, finds it equal, and keeps the text alone.
    let (_, folder, meta) = mount.tool_call(
        AWS_DOCUMENTATION,
        "read_documentation",
        &json!({ "url": AWS_PAGE }),
    );
    assert_eq!(block_types(&meta), ["text"], "{meta}");
    assert_eq!(meta["is_error"], false, "{meta}");
    assert_eq!(
        meta["structured"],
        Value::Null,
        "the copy is dropped: {meta}"
    );
    assert!(
        !folder.join("content/structured.json").exists(),
        "no second copy\n{}",
        mount.tree()
    );
    // The page is Markdown, so its file says so.
    let page = fs::read_to_string(folder.join("content/1.md")).unwrap();
    assert!(page.contains("What is Amazon S3?"), "{page}");
}

#[test]
fn aws_documentation_search_returns_ranked_pages_of_the_aws_docs() {
    init_logging();
    require!("uvx");
    let mount = mount_on_aws_documentation();

    let (_, folder, meta) = mount.tool_call(
        AWS_DOCUMENTATION,
        "search_documentation",
        &json!({ "search_phrase": "S3 bucket naming rules", "limit": 2 }),
    );
    assert_eq!(meta["is_error"], false, "{meta}");
    // Here the server sends the results as JSON text, and as the same object in
    // `structuredContent`, not wrapped. Stash parses the text, finds it equal,
    // and keeps the text alone.
    assert_eq!(block_types(&meta), ["text"], "{meta}");
    assert_eq!(
        meta["structured"],
        Value::Null,
        "the copy is dropped: {meta}"
    );
    assert!(
        !folder.join("content/structured.json").exists(),
        "no second copy\n{}",
        mount.tree()
    );
    // The results are JSON, so the file keeps the server's bytes as `.json`.
    let results: Value =
        serde_json::from_slice(&fs::read(folder.join("content/1.json")).unwrap()).unwrap();
    let hits = results["search_results"]
        .as_array()
        .unwrap_or_else(|| panic!("no search_results in {results}"));
    assert!(!hits.is_empty(), "{results}");
    for hit in hits {
        let url = hit["url"].as_str().unwrap_or_default();
        assert!(url.starts_with("https://docs.aws.amazon.com/"), "{hit}");
    }
}

#[test]
fn an_aws_documentation_error_is_a_called_tool_with_its_reason() {
    init_logging();
    require!("uvx");
    let mount = mount_on_aws_documentation();

    // The server reads only the AWS docs, and refuses any other URL.
    let (out, folder, meta) = mount.tool_call(
        AWS_DOCUMENTATION,
        "read_documentation",
        &json!({ "url": NOT_AN_AWS_DOCS_PAGE }),
    );
    // The server reports the error in the result, so the call itself succeeds:
    // it exits 0, and the folder keeps the reason.
    let reason = "supported domains";
    assert!(out.text.contains(reason), "{}", out.text);
    assert_eq!(meta["is_error"], true, "{meta}");
    let text = fs::read_to_string(folder.join("content/1.txt")).unwrap();
    assert!(text.contains(reason), "the folder keeps the reason: {text}");
}

// fetch: the MCP project's reference server, which reads any web page.

const FETCH: &str = "mcp-server-fetch";
const FETCH_PACKAGE: &str = "mcp-server-fetch==2026.11.4";

#[test]
fn fetch_reads_a_real_web_page_as_one_markdown_file() {
    init_logging();
    require!("uvx");
    let mount = mount_on_server(FETCH, "uvx", &["--python", UV_PYTHON, FETCH_PACKAGE]);
    assert_lists(&mount, FETCH, &["fetch"]);

    // A plain text result: one block, and no `structuredContent` at all.
    let (_, folder, meta) = mount.tool_call(FETCH, "fetch", &json!({ "url": AWS_PAGE }));
    assert_eq!(block_types(&meta), ["text"], "{meta}");
    assert_eq!(meta["is_error"], false, "{meta}");
    assert_eq!(meta["structured"], Value::Null, "{meta}");
    let page = fs::read_to_string(folder.join("content/1.md")).unwrap();
    assert!(page.contains(&format!("Contents of {AWS_PAGE}")), "{page}");
    assert!(page.contains("What is Amazon S3?"), "{page}");

    tracing::info!("a tool that the server does not have: nothing is called");
    let unknown = mount.cli_bare(&[
        "tool",
        "call",
        mount.name(),
        &format!("{FETCH}/no-such-tool"),
    ]);
    assert_ne!(unknown.code, 0, "{}", unknown.text);
    assert!(
        unknown.text.contains("no tool is named no-such-tool"),
        "{}",
        unknown.text
    );
}

// Playwright: Microsoft's server, which drives a real browser.

const PLAYWRIGHT: &str = "playwright";
/// The server, pinned. CI installs the browser with the Playwright that this
/// release uses (see `e2e.yml`), so bump both together.
const PLAYWRIGHT_PACKAGE: &str = "@playwright/mcp@0.0.85";

/// The oldest Node.js that Playwright runs on; on an older one the server
/// exits at its start.
const PLAYWRIGHT_NODE_MAJOR: u32 = 20;

/// The major version of the Node.js on `PATH`, if any.
fn node_major() -> Option<u32> {
    let out = Command::new("node").arg("--version").output().ok()?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .trim_start_matches('v')
        .split('.')
        .next()?
        .parse()
        .ok()
}

/// Whether Playwright's Chromium is installed in its default cache.
fn chromium_installed() -> bool {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let caches = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH")
        .map(|path| vec![PathBuf::from(path)])
        .unwrap_or_else(|| {
            vec![
                home.join("Library/Caches/ms-playwright"),
                home.join(".cache/ms-playwright"),
            ]
        });
    caches.iter().any(|cache| {
        fs::read_dir(cache).is_ok_and(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().starts_with("chromium"))
        })
    })
}

/// A mount on the server, in a headless browser that has the AWS page open.
/// The server writes its own copies of what it captures to `--output-dir`, so
/// that folder is the test's own, not the daemon's working directory.
fn mount_on_playwright() -> Mount {
    let output = scratch_dir();
    let output = output.to_string_lossy().into_owned();
    let mount = mount_on_server(
        PLAYWRIGHT,
        "npx",
        &[
            "-y",
            PLAYWRIGHT_PACKAGE,
            "--headless",
            "--isolated",
            "--browser",
            "chromium",
            "--output-dir",
            &output,
        ],
    );
    let (_, _, meta) = mount.tool_call(PLAYWRIGHT, "browser_navigate", &json!({ "url": AWS_PAGE }));
    assert_eq!(meta["is_error"], false, "{meta}");
    mount
}

macro_rules! require_playwright {
    () => {
        require!("npx");
        if !node_major().is_some_and(|major| major >= PLAYWRIGHT_NODE_MAJOR) {
            skip_unless_ci(&format!("Node.js {PLAYWRIGHT_NODE_MAJOR} or later"));
            return;
        }
        if !chromium_installed() {
            skip_unless_ci("Playwright's Chromium");
            return;
        }
    };
}

#[test]
fn a_screenshot_of_a_real_page_is_a_png_file_beside_its_text() {
    init_logging();
    require_playwright!();
    let mount = mount_on_playwright();
    assert_lists(
        &mount,
        PLAYWRIGHT,
        &["browser_take_screenshot", "browser_snapshot"],
    );

    let (_, folder, meta) = mount.tool_call(PLAYWRIGHT, "browser_take_screenshot", &json!({}));
    assert_eq!(
        block_types(&meta),
        ["text", "image"],
        "the blocks keep their order: {meta}"
    );
    let image = &meta["content"][1];
    // The server's: a screenshot is a PNG.
    assert_eq!(image["mimeType"], "image/png", "{meta}");
    // Stash's: the block's place names the file, and its type the extension.
    assert_eq!(image["file"], "content/2.png", "{meta}");
    let bytes = fs::read(folder.join("content/2.png")).unwrap();
    // Every PNG file starts with these fixed bytes (`0x89 P N G`); base64 text
    // would start with `iVBO` instead.
    assert!(
        bytes.starts_with(&[0x89, b'P', b'N', b'G']),
        "the image is decoded, not base64"
    );
    assert_eq!(image["bytes"], bytes.len(), "{meta}");
}

#[test]
fn a_large_snapshot_of_a_real_page_is_a_file_and_the_output_is_its_start() {
    init_logging();
    require_playwright!();
    let mount = mount_on_playwright();

    // The page's accessibility tree is tens of kilobytes. Stash keeps all of
    // it in the file and prints a short start, so the agent reads only what
    // it needs instead of taking the whole page into its context.
    let (out, folder, meta) = mount.tool_call(PLAYWRIGHT, "browser_snapshot", &json!({}));
    assert_eq!(block_types(&meta), ["text"], "{meta}");
    let snapshot = fs::read_to_string(folder.join("content/1.md")).unwrap();
    assert!(
        snapshot.len() > 20_000,
        "a whole page: {} bytes",
        snapshot.len()
    );
    assert!(
        snapshot.contains("Amazon S3"),
        "the snapshot is of the AWS page"
    );
    assert_eq!(meta["content"][0]["bytes"], snapshot.len(), "{meta}");
    assert!(
        (4_000..=5_700).contains(&out.text.chars().count()) && out.text.len() < snapshot.len(),
        "the output should be a short start of the snapshot: {} of {} bytes",
        out.text.len(),
        snapshot.len()
    );
}

// The AgentCore Gateway of the run, as a remote MCP server: a `url` that
// checks SigV4 (its authorizer is `AWS_IAM`), whose web-search target answers
// a real search.

const GATEWAY: &str = "gateway";
const WEB_QUERY: &str = "Rust programming language official website";

/// The MCP endpoint of the run's gateway.
fn gateway_mcp_url() -> Option<String> {
    init_logging();
    let Some(url) = test_gateway_url() else {
        skip_unless_ci("STASH_TEST_GATEWAY_URL");
        return None;
    };
    Some(format!("{}/mcp", url.trim_end_matches('/')))
}

/// A mount whose only source is the gateway, with `source`'s auth, once the
/// source's `_sources` page says whether it started.
fn mount_on_gateway(source: Source) -> (Mount, String) {
    await_gateway_page(Mount::builder().source(source).start())
}

/// A mount of `source` alone, once it failed because `source` did not start,
/// and the status of the mount.
fn failed_on_gateway(source: Source) -> (Mount, String) {
    let mount = Mount::builder().source(source).start();
    mount.await_state("failed");
    let status = mount.status().text;
    (mount, status)
}

/// `mount`, once the `_sources` page of its gateway source says whether it
/// started, and that page.
fn await_gateway_page(mut mount: Mount) -> (Mount, String) {
    let page = mount.mount_point().join(format!("_sources/{GATEWAY}.md"));
    mount.await_ready(&page, |file| file.is_file());
    let text = fs::read_to_string(&page).unwrap_or_default();
    (mount, text)
}

#[test]
fn an_mcp_source_with_sigv4_calls_a_tool_of_a_real_remote_server() {
    let Some(url) = gateway_mcp_url() else {
        return;
    };
    let (mount, page) = mount_on_gateway(Source::mcp(GATEWAY, &url).signed());
    assert!(!page.contains("Status: failed"), "{page}");

    // A plain MCP source strips no target prefix: `<target>___WebSearch`.
    let tool = provision::WEB_SEARCH
        .exposed_tool()
        .expect("a web-search tool");
    let (out, folder, meta) = mount.tool_call(
        GATEWAY,
        &tool,
        &json!({ "query": WEB_QUERY, "maxResults": 3 }),
    );
    assert_eq!(meta["is_error"], false, "{meta}");
    let saved: Vec<PathBuf> = fs::read_dir(folder.join("content"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let text: String = saved
        .iter()
        .filter_map(|file| fs::read_to_string(file).ok())
        .collect();
    assert!(
        text.contains("https://"),
        "the search names its pages: {saved:?}\n{}",
        out.text
    );
}

#[test]
fn an_mcp_source_with_a_bearer_token_that_the_server_refuses_fails_with_access_denied() {
    let Some(url) = gateway_mcp_url() else {
        return;
    };
    // The gateway checks SigV4, so it refuses the bearer token of the test.
    let (mount, status) = failed_on_gateway(Source::mcp(GATEWAY, &url).bearer());
    assert!(status.contains("access denied"), "{status}");
    let log = mount.log();
    assert!(
        !status.contains(TOKEN) && !log.contains(TOKEN),
        "no status or log shows the token\n{status}\n{log}"
    );
}

#[test]
fn an_mcp_source_with_no_auth_on_a_sigv4_server_fails_with_access_denied() {
    let Some(url) = gateway_mcp_url() else {
        return;
    };
    let (_mount, status) = failed_on_gateway(Source::mcp(GATEWAY, &url));
    assert!(status.contains("access denied"), "{status}");
}

// The gateway of the run whose authorizer is `CUSTOM_JWT`: it accepts only an
// access token of the test client of a real identity provider, a Cognito user
// pool, and its web-search target answers a real search.

/// The MCP endpoint of the JWT gateway, and its identity provider.
fn jwt_gateway() -> Option<(String, provision::Jwt)> {
    init_logging();
    let url = std::env::var("STASH_TEST_JWT_GATEWAY_URL")
        .ok()
        .filter(|url| !url.is_empty());
    let (Some(url), Some(jwt)) = (url, provision::Jwt::from_env()) else {
        skip_unless_ci("STASH_TEST_JWT_GATEWAY_URL and STASH_TEST_JWT_*");
        return None;
    };
    Some((format!("{}/mcp", url.trim_end_matches('/')), jwt))
}

/// A new access token of the test client.
fn access_token(jwt: &provision::Jwt) -> String {
    tokio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(jwt.token())
        .unwrap_or_else(|e| panic!("get an access token: {e}"))
}

/// `token` with one character of its signature changed, so a JWT authorizer
/// refuses it. Not the last character: some of its bits are padding.
fn tampered(token: &str) -> String {
    let at = token.len() - 10;
    let changed = if &token[at..=at] == "A" { "B" } else { "A" };
    format!("{}{changed}{}", &token[..at], &token[at + 1..])
}

/// A file that holds `token`, with mode 600, as a token file should have.
fn token_file(token: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let file = scratch_dir().join("token");
    fs::write(&file, token).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    file
}

/// Call the web-search tool of the gateway `source` and return its output.
fn web_search(mount: &Mount) -> stash_tests::Output {
    let tool = provision::WEB_SEARCH
        .exposed_tool()
        .expect("a web-search tool");
    let input = scratch_dir().join("input.json");
    fs::write(
        &input,
        json!({ "query": WEB_QUERY, "maxResults": 3 }).to_string(),
    )
    .unwrap();
    mount.cli_bare(&[
        "tool",
        "call",
        mount.name(),
        &format!("{GATEWAY}/{tool}"),
        "--input-file",
        &input.to_string_lossy(),
    ])
}

/// Assert that `out` is a web search that the gateway answered. A call that
/// the server refuses also exits 0, and prints `error: `.
fn assert_searched(mount: &Mount, out: &stash_tests::Output, what: &str) {
    assert_eq!(out.code, 0, "{what}: {}", out.text);
    assert!(!out.text.contains("error: "), "{what}: {}", out.text);
    // A whole answer prints no folder lines, so the folder is the newest call.
    let folder = mount
        .newest_call_folder()
        .unwrap_or_else(|| panic!("{what}: no result folder for:\n{}", out.text));
    let text: String = fs::read_dir(folder.join("content"))
        .unwrap_or_else(|e| panic!("{what}: {e}"))
        .filter_map(|entry| fs::read_to_string(entry.unwrap().path()).ok())
        .collect();
    assert!(
        text.contains("https://"),
        "{what}: the search names its pages"
    );
}

#[test]
fn an_mcp_source_with_a_bearer_token_in_a_file_calls_a_tool_of_a_real_remote_server() {
    let Some((url, jwt)) = jwt_gateway() else {
        return;
    };
    let token = access_token(&jwt);
    let file = token_file(&token);
    let (mount, page) = mount_on_gateway(Source::mcp(GATEWAY, &url).bearer_file(&file));
    assert!(!page.contains("Status: failed"), "{page}");

    let out = web_search(&mount);
    assert_searched(&mount, &out, "valid");
    let log = mount.log();
    assert!(
        !page.contains(&token) && !out.text.contains(&token) && !log.contains(&token),
        "no page, output, or log shows the token"
    );
}

#[test]
fn an_mcp_source_with_no_bearer_token_on_a_jwt_server_fails_with_access_denied() {
    let Some((url, _)) = jwt_gateway() else {
        return;
    };
    let (_mount, status) = failed_on_gateway(Source::mcp(GATEWAY, &url));
    assert!(status.contains("access denied"), "{status}");
}

#[test]
fn an_mcp_source_with_a_tampered_bearer_token_fails_with_access_denied() {
    let Some((url, jwt)) = jwt_gateway() else {
        return;
    };
    let forged = tampered(&access_token(&jwt));
    let file = token_file(&forged);
    let (mount, status) = failed_on_gateway(Source::mcp(GATEWAY, &url).bearer_file(&file));
    assert!(status.contains("access denied"), "{status}");
    assert!(
        !status.contains(&forged) && !mount.log().contains(&forged),
        "no status or log shows the token"
    );
}

#[test]
fn a_new_bearer_token_in_the_file_takes_effect_on_the_next_call_with_no_restart() {
    let Some((url, jwt)) = jwt_gateway() else {
        return;
    };
    let token = access_token(&jwt);
    let file = token_file(&token);
    let (mount, page) = mount_on_gateway(Source::mcp(GATEWAY, &url).bearer_file(&file));
    assert!(!page.contains("Status: failed"), "{page}");
    assert_searched(&mount, &web_search(&mount), "valid");

    fs::write(&file, tampered(&token)).unwrap();
    let refused = web_search(&mount);
    // The tool was called, and the server refused it.
    assert_eq!(refused.code, 0, "tampered: {}", refused.text);
    assert!(
        refused.text.contains("error: access denied"),
        "tampered: {}",
        refused.text
    );

    fs::write(&file, &token).unwrap();
    assert_searched(&mount, &web_search(&mount), "valid again");
}

#[test]
fn an_mcp_source_with_a_bearer_token_in_the_daemons_environment_calls_a_tool_of_a_real_remote_server()
 {
    let Some((url, jwt)) = jwt_gateway() else {
        return;
    };
    let token = access_token(&jwt);
    // `Source::bearer` reads the token from an environment variable of the
    // daemon, which here holds the real token instead of the mock one.
    let (mount, page) = await_gateway_page(
        Mount::builder()
            .bearer_token(&token)
            .source(Source::mcp(GATEWAY, &url).bearer())
            .start(),
    );
    assert!(
        !page.contains("Status: failed"),
        "{page}\n--- mount log ---\n{}",
        mount.log()
    );

    let out = web_search(&mount);
    assert_searched(&mount, &out, "valid");
    let log = mount.log();
    assert!(
        !page.contains(&token) && !out.text.contains(&token) && !log.contains(&token),
        "no page, output, or log shows the token"
    );
}
