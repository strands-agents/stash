//! The notes of a mount, at `/local/memories/`, and its scratchpad. Most mounts
//! have no source, or the mock gateway as their source, so they need no AWS.
//! The copy tests need a memory, and the last test runs a model: a real Claude
//! Code session on Bedrock.

use std::fs;
use std::path::PathBuf;

use aws_sdk_bedrockagentcore::types::{MemoryContent, MemoryRecordMetadataValue};
use serde_json::{Value, json};
use stash_sync::Harness;
use stash_sync::notes::SAVE_NOTE_TOOL;
use stash_tests::mock_gateway::MockGateway;
use stash_tests::mount::{Mount, SOURCE, Source, md_files};
use stash_tests::{agent, init_logging, marker, memory_id, provision, search, test_memory_arn};

const BODY: &str = "## Key facts\n- Run `make lint` before `make test-unit`.\n";

/// A mount with no source, once it serves its local store.
fn serving(mut mount: Mount) -> Mount {
    let page = mount.mount_point().join("_sources/local.md");
    mount.await_ready(&page, |file| file.is_file());
    mount
}

/// Save `body` as a new note `Build steps`, and give the path of its file in
/// the mount.
fn save_note(mount: &Mount, body: &str) -> PathBuf {
    note_save(mount, body, "Saved")
}

/// Save `body` as the note `Build steps`, which the session already has, and
/// give the path of its file in the mount.
fn replace_note(mount: &Mount, body: &str) -> PathBuf {
    note_save(mount, body, "Replaced")
}

/// Run `stash note save` of `body` as the note `Build steps`, which prints
/// `said` and the path of the note.
fn note_save(mount: &Mount, body: &str, said: &str) -> PathBuf {
    let out = mount.cli_with_input(
        &["note", "save", mount.name(), "--topic", "Build steps"],
        body.as_bytes(),
        None,
    );
    let note = mount.mount_point().join("local/memories/build-steps.md");
    let line = format!("{said} {}", note.display());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && text.lines().any(|printed| printed == line),
        "`stash note save` prints `{said}` and the path of the note, got {}:\n{text}\n\
         --- mount log ---\n{}",
        out.status,
        mount.log()
    );
    note
}

#[test]
fn a_note_saved_with_stash_note_save_shows_at_local_memories() {
    init_logging();
    let mount = serving(Mount::builder().extraction().start());

    let note = save_note(&mount, BODY);

    let shown = fs::read_to_string(&note).unwrap_or_else(|e| {
        panic!(
            "read {}: {e}\n--- mount tree ---\n{}",
            note.display(),
            mount.tree()
        )
    });
    assert_eq!(shown, BODY);
    assert!(
        !mount.mount_dir().join("local").exists(),
        "the note file is the note, and the data root keeps no copy"
    );
}

/// The answers of `stash mcp` to a `tools/list`, and to a `save_note` call
/// of the note `Build steps`, by their ids 1 and 2. Claude Code gives the
/// server the session `s-1`.
fn mcp_list_and_save(mount: &Mount) -> (Value, Value) {
    let input: String = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": SAVE_NOTE_TOOL,
                            "arguments": { "topic": "Build steps", "body": BODY } } }),
    ]
    .iter()
    .map(|message| format!("{message}\n"))
    .collect();
    let out = mount.cli_with_input(
        &["mcp", mount.name()],
        input.as_bytes(),
        Some((Harness::Claude, "s-1")),
    );
    let answers: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("each stdout line is one JSON-RPC message"))
        .collect();
    let by_id = |id: i64| {
        answers
            .iter()
            .find(|answer| answer["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no answer {id} in {answers:?}\n{}", mount.log()))
    };
    (by_id(1), by_id(2))
}

#[test]
fn stash_mcp_lists_save_note_only_with_extraction_and_a_call_saves_the_note() {
    init_logging();
    let named = |list: &Value| {
        list["result"]["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == SAVE_NOTE_TOOL))
    };
    let with = serving(Mount::builder().extraction().start());
    let without = serving(Mount::builder().start());

    let (list, saved) = mcp_list_and_save(&with);
    let (plain, refused) = mcp_list_and_save(&without);

    let note = with.mount_point().join("local/memories/s-1/build-steps.md");
    assert!(named(&list), "{list}");
    assert!(
        !named(&plain),
        "without extraction, the agent is not told to save notes: {plain}"
    );
    assert_eq!(
        refused["result"]["isError"],
        Value::Bool(true),
        "without extraction, a call of save_note is refused: {refused}"
    );
    assert_eq!(saved["result"]["isError"], Value::Null, "{saved}");
    assert_eq!(
        saved["result"]["content"][0]["text"],
        format!("Saved {}", note.display()),
        "the answer is the line of `stash note save`"
    );
    assert_eq!(fs::read_to_string(&note).unwrap_or_default(), BODY);
}

/// The exit code and the stdout of the ingest hook of a Strands app for batch
/// `seq` of session `s-1`, with one message of `chars` characters.
fn ingest(mount: &Mount, seq: u32, chars: usize) -> (Option<i32>, String) {
    let batch = json!({
        "version": stash_sync::ingest::INGEST_VERSION,
        "session_id": "s-1",
        "batch_id": format!("run-1:{seq}"),
        "source": "strands",
        "messages": [{ "id": format!("run-1#{seq}"), "role": "USER", "content": "a".repeat(chars) }],
    });
    let out = mount.cli_with_input(
        &[
            "hook",
            "--event",
            "ingest",
            "--source",
            "strands",
            "--name",
            mount.name(),
        ],
        batch.to_string().as_bytes(),
        None,
    );
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn the_ingest_hook_of_a_mount_with_no_writer_prints_the_request_when_a_note_is_due() {
    init_logging();
    let mount = serving(Mount::builder().extraction().start());

    // 90,000 characters are 22,500 tokens, and a note is due at 45,000.
    let first = ingest(&mount, 0, 90_000);
    let second = ingest(&mount, 1, 90_000);

    assert_eq!(
        first,
        (Some(0), String::new()),
        "the mount takes the batch, and no note is due yet: {}",
        mount.log()
    );
    assert_eq!(second.0, Some(0), "{}", mount.log());
    assert!(
        second.1.starts_with("Notes checkpoint: ")
            && second
                .1
                .contains("the Note-taking section of your instructions"),
        "the hook prints the request for its mount, as plain text:\n{}\n{}",
        second.1,
        mount.log()
    );
}

#[test]
fn a_note_shows_again_after_daemon_stop_and_a_new_start() {
    init_logging();
    let mut mount = serving(Mount::builder().extraction().start());
    let note = save_note(&mount, BODY);
    let written = fs::read_to_string(&note).unwrap();

    mount.stop_daemon();
    mount.restart_daemon();
    mount.await_state("ready");

    assert_eq!(
        fs::read_to_string(&note).ok(),
        Some(written),
        "--- mount tree ---\n{}\n--- mount log ---\n{}",
        mount.tree(),
        mount.log()
    );
}

#[tokio::test]
async fn a_note_becomes_one_record_that_only_another_mount_shows() {
    init_logging();
    let Some(arn) = test_memory_arn() else {
        return;
    };
    let memory = memory_id(&arn);
    // New for each run, so that its listing holds only the copy of this run.
    let namespace = format!("/notes/{}/", marker());
    let saver = Source::new(SOURCE, &arn).taking_notes(&namespace);
    let a = serving(Mount::builder().extraction().source(saver).start());

    let note = save_note(&a, BODY);
    let records = provision::await_records_in(memory, &namespace, 1)
        .await
        .unwrap();
    let scope = search::path(&format!("{}*", namespace.trim_start_matches('/')));
    // The search of the memory can find a new record later than its listing.
    let mut report = search::json(&a, &scope, "build steps");
    for _ in 0..30 {
        if !search::hit_paths(&report).is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        report = search::json(&a, &scope, "build steps");
    }
    let own_copies = md_files(&a.namespace_dir(&namespace));
    let mut b = Mount::builder()
        .source(Source::new(SOURCE, &arn).hydrating(&namespace))
        .start();
    let shown_in_b = b.namespace_dir(&namespace);
    b.await_ready(&shown_in_b, |dir| !md_files(dir).is_empty());
    let shown: Vec<String> = md_files(&shown_in_b)
        .iter()
        .map(|file| fs::read_to_string(file).unwrap())
        .collect();
    for record in &records {
        provision::delete_record(memory, record.memory_record_id())
            .await
            .unwrap();
    }

    let text = fs::read_to_string(&note).unwrap();
    let store = fs::read_to_string(a.mount_dir().join("store-id")).unwrap();
    let key = format!("{store}:build-steps");
    let [record] = records.as_slice() else {
        panic!("one record in {namespace}, got {records:?}");
    };
    assert!(
        record.content() == Some(&MemoryContent::Text(text.clone())),
        "the record holds the note file, got {:?}",
        record.content()
    );
    assert_eq!(
        record
            .metadata()
            .and_then(|metadata| metadata.get("stash_key")),
        Some(&MemoryRecordMetadataValue::StringValue(key.clone()))
    );
    assert_eq!(
        search::hit_paths(&report),
        [note.display().to_string()],
        "a search hit on the copy names the note: {report}"
    );
    assert!(own_copies.is_empty(), "{own_copies:?}");
    let [copy] = shown.as_slice() else {
        panic!("one file in {}, got {shown:?}", shown_in_b.display());
    };
    assert!(copy.starts_with(text.trim_end()), "{copy}");
    assert!(copy.contains("stash_key") && copy.contains(&key), "{copy}");
}

#[tokio::test]
async fn a_second_save_of_a_note_updates_its_one_record() {
    init_logging();
    let Some(arn) = test_memory_arn() else {
        return;
    };
    let memory = memory_id(&arn);
    let namespace = format!("/notes/{}/", marker());
    let source = Source::new(SOURCE, &arn).taking_notes(&namespace);
    let mount = serving(Mount::builder().extraction().source(source).start());
    let newer = format!("{BODY}- Run `make test-e2e` last.\n");

    save_note(&mount, BODY);
    let first = provision::await_records_in(memory, &namespace, 1)
        .await
        .unwrap();
    let note = replace_note(&mount, &newer);
    let text = MemoryContent::Text(fs::read_to_string(&note).unwrap());
    // The listing can show an update later than the save.
    let mut records = first.clone();
    for _ in 0..30 {
        if records.iter().any(|record| record.content() == Some(&text)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        records = provision::await_records_in(memory, &namespace, 1)
            .await
            .unwrap();
    }
    for record in first.iter().chain(&records) {
        let _ = provision::delete_record(memory, record.memory_record_id()).await;
    }

    let ([before], [after]) = (first.as_slice(), records.as_slice()) else {
        panic!("one record in {namespace} after each save, got {first:?} and then {records:?}");
    };
    assert_eq!(
        after.memory_record_id(),
        before.memory_record_id(),
        "the second save updates the record of the first"
    );
    assert_eq!(
        after.content(),
        Some(&text),
        "the record holds the newer text"
    );
}

#[test]
fn a_note_copy_that_the_source_refuses_waits_in_terminal_until_redrive_sends_it() {
    init_logging();
    let gateway = MockGateway::start();
    gateway.refuse_records(true);
    let source = gateway.memory_source(SOURCE).taking_notes("/notes/e2e/");
    let mut mount = serving(Mount::builder().extraction().source(source).start());
    let writer = mount.mount_dir().join("writers").join(SOURCE);
    let holds = |dir: PathBuf| fs::read_dir(dir).is_ok_and(|mut files| files.next().is_some());

    let note = save_note(&mount, BODY);
    mount.await_path(&writer, |dir| holds(dir.join("terminal")));
    let refused = fs::read_dir(writer.join("terminal")).unwrap().count();
    gateway.refuse_records(false);
    let redrive = mount.cli_bare(&["redrive", mount.name()]);
    // The writer finds the redriven note at its next scan.
    mount.await_path(&writer, |dir| {
        !holds(dir.join("terminal")) && !holds(dir.join("redrive"))
    });

    let text = fs::read_to_string(&note).unwrap();
    let sent: Vec<Value> = gateway
        .calls()
        .into_iter()
        .filter(|call| call.path.ends_with("/memoryRecords/batchCreate"))
        .map(|call| call.body["records"][0]["content"]["text"].clone())
        .collect();
    assert_eq!(refused, 1, "the refused copy waits in terminal/");
    assert!(
        redrive.code == 0 && redrive.text.contains("redriven_records: 1"),
        "stash redrive gives the note back to its writer:\n{}",
        redrive.text
    );
    assert_eq!(
        sent,
        [json!(text), json!(text)],
        "the source gets the note once, and once more after the redrive"
    );
}

#[test]
fn the_agent_writes_in_the_scratchpad_and_its_files_stay_untracked_after_a_restart() {
    init_logging();
    let mut mount = serving(Mount::builder().start());
    let scratchpad = mount.mount_point().join("local/scratchpad");
    let draft = scratchpad.join("plan/draft.md");
    let made = scratchpad.is_dir();

    fs::create_dir_all(scratchpad.join("plan")).unwrap();
    fs::write(&draft, "step 1\n").unwrap();
    mount.stop_daemon();
    mount.restart_daemon();
    mount.await_state("ready");
    let later = fs::write(scratchpad.join("later.md"), "step 2\n");

    let projection = fs::read_to_string(mount.mount_dir().join("projection.json")).unwrap();
    let report = format!(
        "--- mount tree ---\n{}\n--- mount log ---\n{}",
        mount.tree(),
        mount.log()
    );
    assert!(made, "the mount makes its scratchpad\n{report}");
    assert_eq!(
        fs::read_to_string(&draft).ok().as_deref(),
        Some("step 1\n"),
        "a restart keeps the file of the agent\n{report}"
    );
    assert!(
        later.is_ok(),
        "the agent writes in the scratchpad after a restart: {later:?}"
    );
    assert!(
        !projection.contains("draft.md") && !projection.contains("later.md"),
        "Stash does not track the files of the scratchpad: {projection}"
    );
}

/// The hit paths of a `build steps` search of `scope` in `mount`, by an agent
/// of the Claude Code session `session`.
fn hits_in_session(mount: &Mount, scope: &str, session: &str) -> Vec<String> {
    let args = [
        "search",
        mount.name(),
        "build steps",
        "--path",
        scope,
        "--json",
    ];
    let out = mount.cli_with_input(&args, b"", Some((Harness::Claude, session)));
    let report = serde_json::Deserializer::from_slice(&out.stdout)
        .into_iter::<Value>()
        .next()
        .and_then(Result::ok)
        .unwrap_or_else(|| {
            panic!(
                "no json from stash search {scope}:\n{}\n--- mount log ---\n{}",
                String::from_utf8_lossy(&out.stderr),
                mount.log()
            )
        });
    search::hit_paths(&report)
}

#[tokio::test]
async fn a_search_leaves_out_the_notes_of_its_own_session() {
    init_logging();
    let Some(arn) = test_memory_arn() else {
        return;
    };
    let memory = memory_id(&arn);
    let namespace = format!("/notes/{}/", marker());
    let source = Source::new(SOURCE, &arn).taking_notes(&namespace);
    let mount = serving(Mount::builder().extraction().source(source).start());
    let save = ["note", "save", mount.name(), "--topic", "Build steps"];

    let saved = mount.cli_with_input(&save, BODY.as_bytes(), Some((Harness::Claude, "s-1")));
    let records = provision::await_records_in(memory, &namespace, 1)
        .await
        .unwrap();
    let scope = search::path(&format!("{}*", namespace.trim_start_matches('/')));
    // The search of the memory can find a new record later than its listing.
    let mut other = hits_in_session(&mount, &scope, "s-2");
    for _ in 0..30 {
        if !other.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        other = hits_in_session(&mount, &scope, "s-2");
    }
    let own = hits_in_session(&mount, &scope, "s-1");
    for record in &records {
        provision::delete_record(memory, record.memory_record_id())
            .await
            .unwrap();
    }

    assert!(saved.status.success(), "{saved:?}");
    let note = mount
        .mount_point()
        .join("local/memories/s-1/build-steps.md");
    assert_eq!(
        other,
        [note.display().to_string()],
        "another session finds the note"
    );
    assert!(own.is_empty(), "its own session does not: {own:?}");
}

/// When the agent reads the files in full, the session gets more new text
/// than the due rule needs. So the tool-end hook of a later read asks for a
/// note. The transcript of Claude Code can lag behind its hooks, so the reads
/// come one at a time, and three of the four files hold more than N. Each file
/// holds a project fact that a later session needs, because the agent can skip
/// the request: it did, when the files held only codes and the prompt asked
/// for the codes and nothing else.
/// The prompt says the files go away and a later session takes over, because
/// the steering asks for no note when the agent only looks up what a source
/// still holds.
const PROMPT: &str = "Use the Read tool to read part1.txt, part2.txt, part3.txt, and part4.txt \
    in this directory, one at a time and each one whole. Do not use grep or Bash to read them. \
    Each file holds one line that starts with `FACT:`, a fact about the harbor project. Tell me \
    the four facts, one line each. These files are deleted when this session ends, and nothing \
    else records the facts. A later session will take over this work and needs all four facts.";

const FACTS: [&str; 4] = [
    "the harbor service builds only with `make harbor`; `cargo build` fails with error[E0463]",
    "the harbor tests need the lamp daemon to be stopped first, because both bind port 7311",
    "the lamp schedule is in `config/lamp.toml`, not in `src/`",
    "a pier deploy runs only from the `release` branch",
];

/// A file of about 16,000 tokens at 4 characters for each token, with one
/// `FACT:` line. The Read tool of Claude Code reads at most 25,000 tokens of
/// one file.
fn part(fact: &str) -> String {
    let mut text = String::new();
    for line in 0..800 {
        if line == 417 {
            text.push_str(&format!("FACT: {fact}\n"));
        }
        text.push_str(&format!(
            "line {line:04}: the north pier lamp keeps the harbor lit through the long night.\n"
        ));
    }
    text
}

/// Whether the agent saved a note before a tool-end hook asked for one, in the
/// order of the `stream-json` events of `transcript`.
fn saves_before_a_request(transcript: &str, mount: &str) -> bool {
    let save_tool = format!("mcp__stash__{SAVE_NOTE_TOOL}");
    let save_command = format!("stash note save {mount}");
    for event in transcript
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        if event["subtype"] == "hook_response"
            && event["hook_event"] == "PostToolUse"
            && event["stdout"]
                .as_str()
                .is_some_and(|out| out.contains("Notes checkpoint"))
        {
            return false;
        }
        let saves = (event["message"]["content"].as_array().into_iter().flatten()).any(|block| {
            block["type"] == "tool_use"
                && (block["name"] == save_tool.as_str()
                    || block["input"]["command"]
                        .as_str()
                        .is_some_and(|command| command.contains(&save_command)))
        });
        if saves {
            return true;
        }
    }
    false
}

#[test]
fn a_real_claude_code_session_gets_a_request_after_a_tool_call_and_saves_one_note() {
    init_logging();
    if agent::claude_bin().is_none() {
        tracing::info!("skipping: claude is not on PATH");
        return;
    }
    let mount = serving(Mount::builder().extraction().start());
    for (n, fact) in FACTS.iter().enumerate() {
        let file = mount.project().join(format!("part{}.txt", n + 1));
        fs::write(&file, part(fact)).unwrap();
    }
    let out = mount.cli_bare(&["attach", mount.name(), &mount.project().to_string_lossy()]);
    assert_eq!(out.code, 0, "stash attach failed:\n{}", out.text);

    let session = agent::session(&mount, PROMPT);

    // Claude Code gives `stash note save` its session ID, so the note is in a
    // session folder.
    let memories = mount.mount_point().join("local/memories");
    let notes: Vec<PathBuf> = fs::read_dir(&memories)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .flat_map(|session| md_files(&session.path()))
        .collect();
    let report = format!(
        "--- agent transcript (exit {}) ---\n{}\n--- mount tree ---\n{}\n--- mount log ---\n{}",
        session.code,
        session.transcript,
        mount.tree(),
        mount.log(),
    );
    tracing::info!("the agent ran on {}", session.model);
    assert_eq!(
        session.code, 0,
        "the agent did not finish cleanly\n{report}"
    );
    // The agent can save a note on its own before one is due. The save starts
    // the count again, so the request may not come, and then none is asked for.
    if saves_before_a_request(&session.transcript, mount.name()) {
        tracing::info!("the agent saved a note before a request, so no request is checked");
    } else {
        let tool_ends = session.hook_runs("PostToolUse");
        assert!(
            tool_ends.iter().any(|hook| hook.exit_code == Some(0)
                && hook.stdout.contains("\"additionalContext\"")
                && hook
                    .stdout
                    .contains("Notes checkpoint: update this session's notes now")),
            "a tool-end hook should give the request, got {tool_ends:?}\n{report}"
        );
    }
    assert!(
        !session.transcript.contains("\"decision\":\"block\""),
        "no hook blocks\n{report}"
    );
    assert!(
        session
            .tools
            .iter()
            .any(|tool| tool.name == format!("mcp__stash__{SAVE_NOTE_TOOL}")
                || tool.name == "Bash"
                    && tool
                        .target()
                        .contains(&format!("stash note save {}", mount.name()))),
        "the agent never called `{SAVE_NOTE_TOOL}` or ran `stash note save`\n{report}"
    );
    assert_eq!(
        notes.len(),
        1,
        "the agent should write one note in a session folder under {}\n{report}",
        memories.display()
    );
}

/// `stash note save` of a body whose sections do not fit exits 1, names the
/// sections that a note may have, and saves nothing.
#[test]
fn a_note_whose_sections_do_not_fit_is_refused_with_the_sections_a_note_may_have() {
    init_logging();
    let mount = serving(Mount::builder().extraction().start());
    let sections = "`## Key facts`, `## Workflows`, `## Decisions`, `## Diagnosis`";
    let cases = [
        (
            "## Steps\n- one\n",
            "the heading `## Steps` is not a section of a note",
        ),
        (
            "## Key facts\n- one\n## Key facts\n- two\n",
            "the body has `## Key facts` more than once",
        ),
        ("- one\n", "the body has no section"),
    ];
    for (body, reason) in cases {
        let out = mount.cli_with_input(
            &["note", "save", mount.name(), "--topic", "Build steps"],
            body.as_bytes(),
            None,
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.code() == Some(1) && text.contains(reason) && text.contains(sections),
            "{body:?}: exit {:?}, without {reason:?} and the sections\n{text}",
            out.status.code()
        );
    }
    let saved = fs::read_dir(mount.mount_point().join("local/memories"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(saved, 0, "a refused note saved a file\n{}", mount.tree());
}

/// A topic too long for a file name gives a cut slug that ends in a hash of
/// the topic, so two long topics that start the same get two files.
#[test]
fn a_long_topic_gives_a_cut_file_name_that_ends_in_a_hash_of_the_topic() {
    init_logging();
    let mount = serving(Mount::builder().extraction().start());
    let start = "How the release train of the build farm runs on each weekday of a sprint";
    let mut names = Vec::new();
    for topic in [
        format!("{start}, in the morning"),
        format!("{start}, in the evening"),
    ] {
        let out = mount.cli_with_input(
            &["note", "save", mount.name(), "--topic", &topic],
            BODY.as_bytes(),
            None,
        );
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let path = text
            .lines()
            .find_map(|line| line.strip_prefix("Saved "))
            .unwrap_or_else(|| {
                panic!(
                    "{topic}: no saved path\n{text}{}",
                    String::from_utf8_lossy(&out.stderr)
                )
            });
        let name = std::path::Path::new(path)
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(name.len() <= 64, "{name} is longer than a slug may be");
        assert!(
            name.starts_with("how-the-release-train-of-the-build-farm-runs-on-each-"),
            "{name}"
        );
        names.push(name);
    }
    assert_ne!(names[0], names[1], "two long topics gave one file name");
}
