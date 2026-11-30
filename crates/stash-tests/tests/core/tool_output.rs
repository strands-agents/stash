//! What `stash tool call` prints of a result, and what it keeps of it, whatever
//! the source: the mock server's `echo` answers with a JSON text block of its
//! input, and its `reply` answers with the whole result that it is given. Each
//! test checks both sides: the output is shorter than the server's reply, and
//! the files keep what the server sent.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use stash_tests::init_logging;
use stash_tests::mount::{Mount, Source};

/// The name of the mock server's source in each test's mount.
const SOURCE: &str = "mock";

/// Starts a mount whose only source is the mock MCP server, and waits until it is up.
fn mount_on_mock() -> Mount {
    init_logging();
    let program = env!("CARGO_BIN_EXE_mock-mcp-stdio");
    let mut mount = Mount::builder()
        .source(Source::mcp_command(SOURCE, program, &[]))
        .start();
    let page = mount.mount_point().join(format!("_sources/{SOURCE}.md"));
    mount.await_ready(&page, |file| file.is_file());
    mount
}

/// The names of the files that a call saved in `content/`, sorted, such as `["1.txt", "2.png"]`.
fn saved_files(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder.join("content"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The text that the mock's `echo` answers with: `input` as compact JSON, its keys in order.
fn echo_text(input: &Value) -> String {
    input.to_string()
}

/// The size in bytes of what an agent would read if it called `echo` itself, with no Stash.
fn direct_reply_size(input: &Value) -> usize {
    json!({ "content": [{ "type": "text", "text": echo_text(input) }] })
        .to_string()
        .len()
}

/// `{"items": [n records], "total_count": n}`: `id` and `title` differ in each
/// record, and the other four fields are the same in all.
fn issue_records(n: u64) -> Value {
    let items: Vec<Value> = (1..=n)
        .map(|id| {
            json!({ "id": id, "title": format!("issue {id}"), "state": "open",
                    "repo": "strands-agents/stash", "labels": ["bug"], "assignee": null })
        })
        .collect();
    json!({ "items": items, "total_count": n })
}

/// A markdown text of `sections` sections, each a `# Section N` heading and a paragraph.
fn markdown_document(sections: usize) -> String {
    (1..=sections)
        .map(|i| {
            format!(
                "# Section {i}\n\n{}\n",
                "Some words about the topic. ".repeat(30)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One text block of an MCP result, for a result that a test gives the mock's `reply`.
fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// The content metrics of the mock's tool calls: the bytes that the server
/// sent, the bytes that `tool call` printed, and the tokens that the difference
/// saves. It stops the daemon, which writes its last snapshot to
/// `metrics/metrics.jsonl` of the mount.
fn content_metrics(mount: &mut Mount) -> (u64, u64, f64) {
    mount.stop_daemon();
    let file = mount.mount_dir().join("metrics/metrics.jsonl");
    let text = fs::read_to_string(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
    let snapshot: Value = serde_json::from_str(text.lines().last().expect("a snapshot")).unwrap();
    let point = |name: &str| -> Value {
        let metrics = snapshot["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
            .as_array()
            .expect("the metrics of the snapshot");
        let metric = metrics
            .iter()
            .find(|metric| metric["name"] == name)
            .unwrap_or_else(|| panic!("no {name} in {text}"));
        let points = metric["sum"]["dataPoints"].as_array().unwrap();
        assert_eq!(points.len(), 1, "{name}: one series, of the one call");
        let labels: Vec<(&str, &str)> = points[0]["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|label| {
                (
                    label["key"].as_str().unwrap(),
                    label["value"]["stringValue"].as_str().unwrap(),
                )
            })
            .collect();
        for label in [
            ("stash.operation", "tool_call"),
            ("stash.source.kind", "mcp"),
            ("stash.source.name", SOURCE),
        ] {
            assert!(
                labels.contains(&label),
                "{name}: no {label:?} in {labels:?}"
            );
        }
        points[0].clone()
    };
    let bytes = |name: &str| -> u64 { point(name)["asInt"].as_str().unwrap().parse().unwrap() };
    (
        bytes("stash.content.retrieved"),
        bytes("stash.content.surfaced"),
        point("stash.content.estimated_tokens_deferred")["asDouble"]
            .as_f64()
            .unwrap(),
    )
}

// JSON: `echo`

/// The table is under a quarter of the server's direct reply.
#[test]
fn a_json_list_of_records_under_20k_characters_prints_as_a_shorter_table_that_keeps_every_value() {
    let mut mount = mount_on_mock();
    let input = issue_records(50);
    let (out, folder, _) = mount.tool_call(SOURCE, "echo", &input);

    // The server's side: the file is the reply's text, byte for byte.
    let stored = fs::read_to_string(folder.join("content/1.json")).unwrap();
    assert_eq!(
        stored,
        echo_text(&input),
        "the file keeps the server's bytes"
    );

    // Stash's side: the field names once, the four fields that every record
    // shares once, then one line for each record, and the field outside them.
    assert!(
        out.text.contains("[table of the JSON, every value kept:"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains(
            r#"items[50]{assignee,id,labels,repo,state,title} same {"assignee":null,"labels":["bug"],"repo":"strands-agents/stash","state":"open"}"#
        ),
        "{}",
        out.text
    );
    for id in 1..=50 {
        assert!(
            out.text.contains(&format!("\n[{id},\"issue {id}\"]\n")),
            "record {id}: {}",
            out.text
        );
    }
    assert!(out.text.contains("total_count: 50"), "{}", out.text);
    let raw = direct_reply_size(&input);
    assert!(
        out.text.len() * 4 < raw,
        "the table is {} bytes, a reply of {raw} bytes",
        out.text.len()
    );

    // The metrics count what the server sent, what the call printed, and a
    // quarter of the difference as the tokens that the table saves.
    let (retrieved, surfaced, deferred) = content_metrics(&mut mount);
    assert_eq!(
        retrieved,
        stored.len() as u64,
        "retrieved: the bytes of the file"
    );
    assert_eq!(
        surfaced,
        out.text.len() as u64,
        "surfaced: the bytes that the call printed"
    );
    assert_eq!(deferred, (retrieved - surfaced) as f64 / 4.0);
}

#[test]
fn a_json_list_that_a_table_would_shorten_by_under_300_characters_prints_as_it_is() {
    let mount = mount_on_mock();
    let input = issue_records(3);
    let (out, _, _) = mount.tool_call(SOURCE, "echo", &input);

    // A table must save at least 300 characters; three records save less.
    assert!(!out.text.contains("[table of the JSON"), "{}", out.text);
    assert!(out.text.contains(&echo_text(&input)), "{}", out.text);
}

/// A table of the first rows fills the room, and says how many rows it leaves out.
#[test]
fn a_json_list_of_records_a_little_over_20k_characters_prints_its_first_rows_as_a_table() {
    let mount = mount_on_mock();
    let input = issue_records(2000);
    let (out, folder, _) = mount.tool_call(SOURCE, "echo", &input);

    let stored = fs::read_to_string(folder.join("content/1.json")).unwrap();
    assert_eq!(stored, echo_text(&input), "the file keeps the whole answer");

    let dir = folder.display().to_string();
    for line in [
        "items[2000]{assignee,id,labels,repo,state,title} same ".to_string(),
        "\n[1,\"issue 1\"]\n".to_string(),
        " more records of items\n".to_string(),
        "total_count: 2000".to_string(),
        format!(
            "  {dir}/\n  call_metadata.json  content/1.json\n[partial view, the whole answer is in the folder above:\n  content/1.json: "
        ),
        "; search .items with jq]".to_string(),
    ] {
        assert!(out.text.contains(&line), "no {line:?} in:\n{}", out.text);
    }
    assert!(out.text.len() < 16_000, "{} bytes", out.text.len());
    assert!(
        !out.text.contains("[preview: 2000 records"),
        "the cut table shows a third of itself, so no card: {}",
        out.text
    );
}

/// The summary is under 2% of the server's direct reply, and names the file to read with jq.
#[test]
fn a_json_list_of_records_far_over_20k_characters_prints_as_a_summary_of_its_fields() {
    let mount = mount_on_mock();
    let input = issue_records(20_000);
    let (out, folder, _) = mount.tool_call(SOURCE, "echo", &input);

    let stored = fs::read_to_string(folder.join("content/1.json")).unwrap();
    assert_eq!(stored, echo_text(&input), "the file keeps the whole answer");

    // A card of the records: the fields, those that every record shares, the
    // range of each other one, the fields outside the records, and how to read
    // the rest of the file.
    for line in [
        "[preview: 20000 records in .items]",
        "fields: assignee, id, labels, repo, state, title",
        r#"outside the records: {"total_count":20000}"#,
        r#"same in every record: assignee=null, labels=["bug"], repo="strands-agents/stash", state="open""#,
        "id: 20000 distinct, 1 … 20000",
        "; search .items with jq]",
    ] {
        assert!(out.text.contains(line), "no {line:?} in:\n{}", out.text);
    }
    assert!(
        out.text.starts_with(&format!("  {}/\n", folder.display()))
            && out.text.contains("\n  content/1.json: "),
        "the card names the folder and the file: {}",
        out.text
    );
    let raw = direct_reply_size(&input);
    assert!(
        out.text.len() * 50 < raw,
        "the card is {} bytes, a reply of {raw} bytes",
        out.text.len()
    );
}

/// The limit counts the line break that the output adds, so 20,000 prints a preview.
#[test]
fn a_result_of_19999_characters_prints_whole_and_one_of_20001_prints_a_preview() {
    let mount = mount_on_mock();
    // The limit counts the text with the line break that ends it, which the
    // output adds when the text has none. So a result of 19,999 characters with
    // no line break is the longest that prints whole, though the docs say 20,000.
    // `{"s":""}` is 8 characters, so these echo as 19,999 and 20,001.
    let within = json!({ "s": "x".repeat(19_999 - 8) });
    let over = json!({ "s": "x".repeat(20_001 - 8) });
    assert_eq!(echo_text(&within).chars().count(), 19_999);

    let (whole, _, _) = mount.tool_call(SOURCE, "echo", &within);
    assert!(
        whole.text.contains(&echo_text(&within)),
        "a result within the limit prints whole"
    );
    assert!(!whole.text.contains("[preview"), "{}", whole.text);

    let (preview, _, _) = mount.tool_call(SOURCE, "echo", &over);
    assert!(preview.text.contains("[preview"), "{}", preview.text);
    assert!(
        !preview.text.contains(&echo_text(&over)),
        "one character more prints a preview"
    );
}

#[test]
fn a_json_answer_with_an_error_that_the_tool_did_not_flag_prints_possible_error() {
    let mount = mount_on_mock();
    let input = json!({ "error": { "code": "NotFound", "message": "no such issue" } });
    let (out, _, meta) = mount.tool_call(SOURCE, "echo", &input);

    // The tool did not flag it, so it is a success that the JSON calls a failure.
    assert_eq!(meta["is_error"], false, "{meta}");
    assert!(
        out.text
            .lines()
            .any(|line| line.starts_with("possible error:")),
        "{}",
        out.text
    );
}

#[test]
fn a_json_answer_with_a_next_page_token_prints_how_to_get_the_next_page() {
    let mount = mount_on_mock();
    let mut input = issue_records(5);
    input["nextToken"] = json!("abc123");
    let (out, _, _) = mount.tool_call(SOURCE, "echo", &input);

    let last = out.text.lines().last().unwrap_or_default();
    assert!(
        last.contains("nextToken") && last.contains("abc123"),
        "{}",
        out.text
    );
}

// Other results: `reply`

/// The output is a short start of about 5,000 characters, and names a sed command, not jq.
#[test]
fn a_markdown_text_over_20k_characters_prints_its_outline_and_start() {
    let mount = mount_on_mock();
    let doc = markdown_document(39);
    let (out, folder, _) =
        mount.tool_call(SOURCE, "reply", &json!({ "content": [text_block(&doc)] }));

    assert_eq!(saved_files(&folder), ["1.md"], "markdown is a .md");
    assert_eq!(
        fs::read_to_string(folder.join("content/1.md")).unwrap(),
        doc
    );
    assert!(
        out.text.contains("outline (line: heading):"),
        "{}",
        out.text
    );
    assert!(out.text.contains("  1: # Section 1\n"), "{}", out.text);
    assert!(out.text.contains("  77: # Section 20\n"), "{}", out.text);
    // Plain text is read with sed; only JSON needs jq.
    assert!(out.text.contains("sed -n 'FROM,TOp'"), "{}", out.text);
    assert!(!out.text.contains("jq "), "{}", out.text);
    assert!(
        (4_000..=5_700).contains(&out.text.chars().count()) && out.text.len() < doc.len(),
        "{} of {} bytes",
        out.text.len(),
        doc.len()
    );
}

/// The output is a short start of about 5,000 characters.
#[test]
fn a_plain_text_over_20k_characters_with_no_heading_prints_its_start() {
    let mount = mount_on_mock();
    let plain = "Plain words with no heading. ".repeat(1000);
    let (out, folder, _) =
        mount.tool_call(SOURCE, "reply", &json!({ "content": [text_block(&plain)] }));

    assert_eq!(saved_files(&folder), ["1.txt"]);
    assert!(!out.text.contains("outline"), "{}", out.text);
    assert!(
        out.text.contains("Plain words with no heading."),
        "{}",
        out.text
    );
    // One line of text: read by columns, since `sed` would print the whole line.
    assert!(out.text.contains("cut -c FROM-TO"), "{}", out.text);
    assert!(
        (4_000..=5_700).contains(&out.text.chars().count()) && out.text.len() < plain.len(),
        "{} of {} bytes",
        out.text.len(),
        plain.len()
    );
}

#[test]
fn a_result_of_several_files_prints_files_under_2k_characters_whole_and_stays_under_20k() {
    let mount = mount_on_mock();
    let mid = "x".repeat(1_500);
    let big = "y".repeat(30_000);
    let result = json!({ "content": [text_block("small one"), text_block(&mid), text_block(&markdown_document(39)), text_block(&big)] });
    let (out, folder, _) = mount.tool_call(SOURCE, "reply", &result);

    assert_eq!(saved_files(&folder), ["1.txt", "2.txt", "3.md", "4.txt"]);
    assert!(
        out.text.contains("content/1.txt:\nsmall one\n"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains(&format!("content/2.txt:\n{mid}\n")),
        "2,000 characters or less print whole"
    );
    assert!(out.text.contains("content/3.md:\n[preview"), "{}", out.text);
    assert!(!out.text.contains(&big), "a long file prints a preview");
    // The output after the listing stays within INLINE_LIMIT, 20,000 characters.
    assert!(
        out.text.chars().count() < 21_000,
        "{} characters",
        out.text.chars().count()
    );
}

/// Also when FastMCP wraps it as `{"result": ...}`.
#[test]
fn structured_content_that_repeats_the_text_is_saved_once() {
    let mount = mount_on_mock();
    // As the text's JSON, and as FastMCP wraps it, {"result": ...}.
    for (result, file) in [
        (
            json!({ "content": [text_block(r#"{"a":1,"b":[1,2]}"#)], "structuredContent": { "a": 1, "b": [1, 2] } }),
            "1.json",
        ),
        (
            json!({ "content": [text_block("hello")], "structuredContent": { "result": "hello" } }),
            "1.txt",
        ),
    ] {
        let (_, folder, meta) = mount.tool_call(SOURCE, "reply", &result);
        assert_eq!(saved_files(&folder), [file], "one copy of {result}");
        assert_eq!(meta["structured"], Value::Null, "{meta}");
    }
}

#[test]
fn structured_content_that_differs_from_the_text_is_saved_beside_it() {
    let mount = mount_on_mock();
    let result =
        json!({ "content": [text_block("a summary")], "structuredContent": { "rows": [1, 2, 3] } });
    let (out, folder, meta) = mount.tool_call(SOURCE, "reply", &result);

    assert_eq!(saved_files(&folder), ["1.txt", "structured.json"]);
    assert_eq!(
        meta["structured"]["file"], "content/structured.json",
        "{meta}"
    );
    let kept: Value =
        serde_json::from_slice(&fs::read(folder.join("content/structured.json")).unwrap()).unwrap();
    assert_eq!(kept, json!({ "rows": [1, 2, 3] }));
    assert!(out.text.contains("a summary"), "{}", out.text);
}

#[test]
fn a_result_that_the_tool_flags_as_an_error_prints_its_reason_and_exits_0() {
    let mount = mount_on_mock();
    let result = json!({ "content": [text_block("the database is down")], "isError": true });
    let (out, _, meta) = mount.tool_call(SOURCE, "reply", &result);

    assert_eq!(meta["is_error"], true, "{meta}");
    assert!(
        out.text
            .contains("[the tool reported an error]\nthe database is down"),
        "{}",
        out.text
    );
}

#[test]
fn an_image_block_is_saved_as_a_png_and_prints_as_one_line() {
    let mount = mount_on_mock();
    // A 1×1 PNG.
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let result = json!({ "content": [text_block("a chart"), { "type": "image", "data": png, "mimeType": "image/png" }] });
    let (out, folder, _) = mount.tool_call(SOURCE, "reply", &result);

    assert_eq!(saved_files(&folder), ["1.txt", "2.png"]);
    let bytes = fs::read(folder.join("content/2.png")).unwrap();
    assert_eq!(
        &bytes[..8],
        b"\x89PNG\r\n\x1a\n",
        "the file is the decoded image"
    );
    assert!(out.text.contains("[image/png, 70 B: open "), "{}", out.text);
    assert!(
        !out.text.contains(png),
        "the output does not hold the base64"
    );
}

#[test]
fn a_resource_link_is_saved_as_a_link_file_and_not_fetched() {
    let mount = mount_on_mock();
    let link = json!({ "type": "resource_link", "uri": "https://example.com/report.pdf",
                       "name": "report.pdf", "mimeType": "application/pdf" });
    let (_, folder, _) = mount.tool_call(SOURCE, "reply", &json!({ "content": [link] }));

    assert_eq!(saved_files(&folder), ["1__report.pdf.link.json"]);
    let kept: Value =
        serde_json::from_slice(&fs::read(folder.join("content/1__report.pdf.link.json")).unwrap())
            .unwrap();
    assert_eq!(kept["fetched"], false, "{kept}");
    assert_eq!(kept["uri"], "https://example.com/report.pdf", "{kept}");
}

#[test]
fn a_resource_block_is_saved_under_the_name_of_its_uri_or_else_of_its_type() {
    let mount = mount_on_mock();
    // A 1×1 PNG.
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let csv = "region,total\nnorth,3\n";
    let result = json!({ "content": [
        { "type": "resource", "resource": { "uri": "file:///reports/q3.csv", "mimeType": "text/csv", "text": csv } },
        { "type": "resource", "resource": { "mimeType": "image/png", "blob": png } },
        { "type": "resource_link", "uri": "https://example.com/files/summary.txt" },
    ] });
    let (out, folder, _) = mount.tool_call(SOURCE, "reply", &result);

    assert_eq!(
        saved_files(&folder),
        ["1__q3.csv", "2.png", "3__summary.txt.link.json"],
        "a resource is named from its URI, else from its type, and a link with no name from its URI"
    );
    assert_eq!(
        fs::read_to_string(folder.join("content/1__q3.csv")).unwrap(),
        csv
    );
    let bytes = fs::read(folder.join("content/2.png")).unwrap();
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "the blob is decoded");
    assert!(
        out.text.contains(&format!("content/1__q3.csv:\n{csv}")),
        "{}",
        out.text
    );
    assert!(out.text.contains("[image/png, 70 B: open "), "{}", out.text);
}

#[test]
fn a_json_object_of_records_keyed_by_id_prints_as_a_table_keyed_by_name() {
    let mount = mount_on_mock();
    let mut issues = serde_json::Map::new();
    for i in 1..=40 {
        issues.insert(
            format!("bug-{i}"),
            json!({ "state": "open", "repo": "strands-agents/stash", "title": format!("issue {i}"), "labels": ["bug"] }),
        );
    }
    let input = json!({ "issues": issues });
    let (out, folder, _) = mount.tool_call(SOURCE, "echo", &input);

    assert!(
        out.text.contains(
            r#"issues{40}{labels,repo,state,title} same {"labels":["bug"],"repo":"strands-agents/stash","state":"open"}"#
        ),
        "{}",
        out.text
    );
    for i in 1..=40 {
        assert!(
            out.text
                .contains(&format!("\n\"bug-{i}\":[\"issue {i}\"]\n")),
            "record bug-{i}: {}",
            out.text
        );
    }
    assert_eq!(
        fs::read_to_string(folder.join("content/1.json")).unwrap(),
        echo_text(&input),
        "the file keeps the server's bytes"
    );
}

#[test]
fn a_server_that_exits_in_a_call_says_so_and_the_next_call_starts_it_again() {
    let mount = mount_on_mock();
    let (out, _, _) = mount.tool_call(SOURCE, "exit", &json!({}));
    assert!(
        out.text.contains("error: service unavailable (")
            && out.text.contains("mock-mcp-stdio exited)"),
        "{}",
        out.text
    );

    let input = json!({ "after": "the exit" });
    let (out, _, _) = mount.tool_call(SOURCE, "echo", &input);
    assert!(out.text.contains(&echo_text(&input)), "{}", out.text);
}
