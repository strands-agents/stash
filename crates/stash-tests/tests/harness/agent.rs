//! An agent uses Stash end to end: one mount with a memory, a web search,
//! and a knowledge base, all behind one `MockGateway`, and a real agent. Each
//! scenario gives the agent one question that one source answers. The gateway
//! records each call, so a scenario checks where its question went, not only the
//! answer. Each scenario runs once for each harness, as `<scenario>::<harness>`.
//! The model runs on Bedrock. The sources need no AWS.

use std::fs;
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use stash_tests::agent::{self, Harness};
use stash_tests::mock_gateway::{MockGateway, Record, TOKEN, Tool, turns};
use stash_tests::mount::{Mount, SOURCE, Source, md_files};

const ARN: &str = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mockmem-abcdefghij";
const MEMORY_TARGET: &str = "stashmem";
const ACTOR: &str = "e2e_reader";
const FACTS: &str = "/actor/e2e_reader/facts/";
const SEARCH_ONLY: &str = "/actor/e2e_reader/searchtest/";
const WEB: &str = "web";
const KB: &str = "kb";
const WEB_TOOL: &str = "web___WebSearch";
const KB_TOOL: &str = "kb___Retrieve";

/// Made up, so the agent can give each one only by reading the right source.
const DASHBOARD: &str = "zelquorin";
/// The configured prefetch query that warms the dashboard record, so the
/// SessionStart digest names its file.
const DASHBOARD_QUERY: &str = "internal build dashboard code name";
const ACCOUNT: &str = "vexmira";
const BOARD: &str = "halvenor";
const RELEASE: &str = "ostravel";

/// No hint about how to use the mount: that is the steering's job, so the test
/// checks the steering, not the prompt. Each prompt is one question, so an agent
/// cannot merge a question that the mount answers into a search that another
/// question needs.
const DASHBOARD_PROMPT: &str = "What is the code name of the internal build dashboard? \
    Reply with the code name and nothing else.";
const ACCOUNT_PROMPT: &str = "Which service account does the metrics pipeline authenticate with? \
    Reply with the account name and nothing else.";
const BOARD_PROMPT: &str = "According to the deploy runbook in the knowledge base, which change \
    board approves deploy freezes? Reply with the board name and nothing else.";
const RELEASE_PROMPT: &str = "According to the web, what is the code name of the latest Brintol \
    compiler release? Reply with the code name and nothing else.";

const WRITE_BACK_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_BACK_SETTLE: Duration = Duration::from_secs(3);
const ATTACH_SECOND: Duration = Duration::from_millis(1100);

stash_tests::for_each_harness!(
    an_agent_reads_a_fact_that_the_mount_already_holds,
    an_agent_searches_the_memory_for_a_fact_that_is_not_on_disk,
    an_agent_asks_the_knowledge_base,
    an_agent_asks_the_web,
);

fn gateway() -> MockGateway {
    let gateway = MockGateway::start();
    // A few facts about the user, one for each kind of profile query, so each
    // profile query finds its own record, as in a real memory.
    let profile = [
        ("preferences", "The user prefers short status updates."),
        (
            "goals",
            "The user plans to migrate the build to arm64 this year.",
        ),
        ("job", "The user is a release engineer on the build team."),
        ("health", "The user has no health constraints on record."),
    ];
    let mut records: Vec<Record> = profile
        .iter()
        .map(|(word, text)| Record {
            id: format!("mem-profile-{word}"),
            namespace: FACTS.to_string(),
            text: (*text).to_string(),
            listed: true,
            answers: vec![(*word).to_string()],
        })
        .collect();
    records.extend(vec![
        Record {
            id: "mem-dashboard".to_string(),
            namespace: FACTS.to_string(),
            // The code name sits past the first 64 characters, which name the
            // file, so the digest says what the file is about, not the answer.
            text: format!(
                "The internal build dashboard that the release team runs for every arm64 \
                 migration build carries the code name {DASHBOARD}."
            ),
            listed: true,
            answers: vec!["dashboard".to_string()],
        },
        Record {
            id: "mem-account".to_string(),
            namespace: SEARCH_ONLY.to_string(),
            text: format!("The metrics pipeline authenticates with the service account {ACCOUNT}."),
            listed: false,
            answers: vec!["service account".to_string(), "metrics".to_string()],
        },
    ]);
    gateway.remember(records);
    gateway.serve(vec![
        Tool {
            name: WEB_TOOL.to_string(),
            payload: json!({ "results": [{
                "title": "Brintol compiler release notes",
                "text": format!("The latest Brintol compiler release is code-named {RELEASE}."),
                "url": format!("{}/pages/brintol", gateway.url()),
            }] }),
            answers: vec!["brintol".to_string()],
            miss: json!({ "results": [] }),
        },
        Tool {
            name: KB_TOOL.to_string(),
            payload: json!({ "retrievalResults": [{
                "content": { "type": "TEXT",
                    "text": format!("Deploy freezes are approved by the {BOARD} change board.") },
                "location": { "type": "S3", "s3Location": { "uri": "s3://runbooks/deploys.md" } },
            }] }),
            answers: vec!["freeze".to_string(), "change board".to_string()],
            miss: json!({ "retrievalResults": [] }),
        },
    ]);
    gateway
}

fn mount_on(gateway: &MockGateway, harness: Harness) -> Mount {
    let mut mount = Mount::builder()
        .harness(harness)
        .source(
            Source::new(SOURCE, ARN)
                .hydrating(FACTS)
                .prefetching(FACTS, DASHBOARD_QUERY)
                .hydrating_at_most(SEARCH_ONLY, 0)
                .writable()
                .through(gateway.url(), MEMORY_TARGET)
                .bearer(),
        )
        .source(Source::gateway(WEB, "web-search", &gateway.mcp_url(), WEB).bearer())
        .source(Source::gateway(KB, "bedrock-knowledge-bases", &gateway.mcp_url(), KB).bearer())
        .actor(ACTOR)
        .start();
    let facts = mount.namespace_dir(FACTS);
    mount.await_ready(&facts, |dir| !md_files(dir).is_empty());
    for name in [WEB, KB] {
        let discovery = mount.mount_point().join(format!("_sources/{name}.md"));
        mount.await_ready(&discovery, |file| file.is_file());
    }
    mount
}

fn holds(dir: &std::path::Path, text: &str) -> bool {
    md_files(dir)
        .iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .any(|body| body.contains(text))
}

/// Whether a retrieval `scope` is `namespace` or one of its parents, by whole
/// path segments, so `/actor/e2e` is not a parent of `/actor/e2e_reader`. The
/// root `/` is the parent of every namespace: a search of the whole memory
/// reaches this one too.
fn covers(scope: &str, namespace: &str) -> bool {
    let scope = scope.trim_end_matches('/');
    let namespace = namespace.trim_end_matches('/');
    namespace == scope
        || namespace
            .strip_prefix(scope)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// One session of one prompt, with what a scenario needs to check it.
struct Run {
    gateway: MockGateway,
    mount: Mount,
    session: agent::Session,
    /// The memory searches that the agent made, after the warm-up, as `(scope,
    /// lowercase query)`.
    asked: Vec<(String, String)>,
    /// What a failure prints.
    report: String,
}

/// Bedrock sometimes refuses a request of a Codex session with this error. The
/// next session usually does not meet it, so a scenario starts again, at most
/// `SESSION_ATTEMPTS` times in all.
const SERVICE_REFUSAL: &str = "invalid encrypted view";
const SESSION_ATTEMPTS: usize = 3;
/// The sessions that the scenario of a fact on disk may use to find the agent
/// looking in the mount before it searches.
const LOOK_FIRST_ATTEMPTS: usize = 2;

/// Start the mount, attach the harness, and run one session of `prompt`. It
/// checks what is true of each session: it ends cleanly, its digest names the
/// mount and the folder that the prefetch warmed, and each gateway call carries
/// the bearer token. It returns `None` when this machine cannot run the harness.
fn run(harness: Harness, prompt: &str) -> Option<Run> {
    stash_tests::init_logging();
    if !harness.ready() {
        return None;
    }

    let mut attempt = 1;
    loop {
        let gateway = gateway();
        let mount = mount_on(&gateway, harness);
        let warm_up = attach(&gateway, &mount);
        let session = harness.session(&mount, prompt);
        let refused = session.code != 0 && session.transcript.contains(SERVICE_REFUSAL);
        if refused && attempt < SESSION_ATTEMPTS {
            tracing::warn!(
                "attempt {attempt}: Bedrock refused a request of the session ({SERVICE_REFUSAL}); \
                 starting the scenario again"
            );
            attempt += 1;
            continue;
        }
        return Some(check_session(harness, gateway, mount, session, warm_up));
    }
}

/// Check what the warm-up loaded, attach the harness to `mount`, and wait until
/// the harness may write back. It returns the number of searches that the
/// warm-up made.
fn attach(gateway: &MockGateway, mount: &Mount) -> usize {
    // The warm-up loaded the listed fact, and not the one only a search finds.
    assert!(
        holds(&mount.namespace_dir(FACTS), DASHBOARD),
        "the listed memory record should be on disk before the agent starts\n{}",
        mount.tree()
    );
    assert!(
        !holds(&mount.namespace_dir(SEARCH_ONLY), ACCOUNT),
        "the search-only record is on disk before the agent asked for it\n{}",
        mount.tree()
    );

    mount.attach(&["--no-mcp"]);
    let warm_up = gateway.retrievals().len();
    // `attach` records its time rounded up to the next second, and write-back
    // skips each turn written before it. Codex writes its prompt within that
    // second.
    sleep(ATTACH_SECOND);
    warm_up
}

fn check_session(
    harness: Harness,
    gateway: MockGateway,
    mount: Mount,
    session: agent::Session,
    warm_up: usize,
) -> Run {
    let mount_point = mount.mount_point().display().to_string();
    let report = format!(
        "--- agent transcript (exit {}) ---\n{}\n--- gateway calls ---\n{:#?}\n\
         --- mount tree ---\n{}\n--- mount log ---\n{}",
        session.code,
        session.transcript,
        gateway.calls(),
        mount.tree(),
        mount.log(),
    );
    tracing::info!("the agent ran on {}", session.model);
    for tool in &session.tools {
        tracing::info!("the agent ran {}: {}", tool.name, tool.target());
    }
    assert_eq!(
        session.code, 0,
        "the agent did not finish cleanly\n{report}"
    );

    // The session started with a digest that names the mount.
    let digests = &session.digests;
    assert!(
        digests.iter().any(|digest| digest.contains(&mount_point)),
        "the SessionStart hook should tell the agent where the mount is, got {digests:?}\n{report}"
    );
    // The configured prefetch query found the dashboard record, so the digest's
    // map names its folder. That is what makes looking there, not searching for
    // it, the right move.
    let facts = FACTS.trim_start_matches('/');
    assert!(
        digests.iter().any(|digest| digest.contains(facts)),
        "the digest should name the folder of the dashboard record that the prefetch \
         query found, got {digests:?}\n{report}"
    );
    assert!(
        gateway
            .gateway_calls()
            .iter()
            .all(|call| call.authorization.as_deref() == Some(&format!("Bearer {TOKEN}"))),
        "every gateway call should carry the configured bearer token\n{report}"
    );
    // Codex does not report its hooks, so for Codex the write-back shows that
    // the Stop hook ran.
    if harness == Harness::Claude {
        let stops = session.hook_runs("Stop");
        assert!(
            stops.iter().any(|hook| hook.exit_code == Some(0)),
            "the Stop hook should run and exit 0, got {stops:?}\n{report}"
        );
    }

    let asked = gateway
        .retrievals()
        .into_iter()
        .skip(warm_up)
        .map(|(scope, query)| (scope, query.to_lowercase()))
        .collect();
    Run {
        gateway,
        mount,
        session,
        asked,
        report,
    }
}

/// Whether the agent read the dashboard fact from a file in the mount, before
/// any search. Which command it reads with is its own choice, so any reading
/// command counts.
fn read_the_dashboard_file(run: &Run) -> bool {
    let mount_point = run.mount.mount_point().display().to_string();
    let content = format!("carries the code name {DASHBOARD}.");
    run.session
        .tools
        .iter()
        .map(agent::ToolUse::before_search)
        .any(|tool| {
            let runs = tool.programs().iter().any(|word| {
                ["cat", "head", "tail", "grep", "rg", "sed", "awk", "less"].contains(&word.as_str())
            });
            let reads = tool.name == "Read" || tool.name == "Grep" || runs;
            // The file's text, not its name: a listing shows the name.
            reads && tool.target().contains(&mount_point) && tool.output.contains(&content)
        })
}

/// The lowercase `key` text of each call to gateway tool `tool`.
fn queries(run: &Run, tool: &str, key: &dyn Fn(&Value) -> &Value) -> Vec<String> {
    run.gateway
        .calls_to(tool)
        .iter()
        .filter_map(|arguments| key(arguments).as_str().map(str::to_lowercase))
        .collect()
}

fn check_answer(run: &Run, fact: &str, source: &str) {
    assert!(
        run.session.answer.to_lowercase().contains(fact),
        "the answer lacks {fact:?}, which only {source} holds\n{}",
        run.report
    );
}

/// The session reached the memory once: the prompt as a USER turn that holds
/// `asked`, the reply as an ASSISTANT turn that holds `answer`, and, after a
/// `searched` session, a `stash search` or `stash tool call` and its result as
/// TOOL turns: a source describes both ways to reach it.
fn check_write_back(run: &Run, harness: Harness, asked: &str, answer: &str, searched: bool) {
    // The turns may arrive in more than one event. Wait for each role, then a
    // little longer, so a duplicate written late is still counted.
    let written_turns = || -> Vec<(String, String)> {
        run.gateway
            .events()
            .iter()
            .filter(|event| event["actorId"] == ACTOR)
            .flat_map(turns)
            .collect()
    };
    let deadline = Instant::now() + WRITE_BACK_TIMEOUT;
    loop {
        let seen = written_turns();
        let has = |role: &str| seen.iter().any(|(r, _)| r == role);
        if (has("USER") && has("ASSISTANT") && has("TOOL")) || Instant::now() >= deadline {
            break;
        }
        sleep(Duration::from_millis(500));
    }
    sleep(WRITE_BACK_SETTLE);
    let written_turns = written_turns();
    let report = &run.report;
    assert!(
        written_turns
            .iter()
            .any(|(role, text)| role == "USER" && text.to_lowercase().contains(asked)),
        "write-back should send the prompt as a USER turn, got {written_turns:?}\n{report}"
    );
    assert_eq!(
        written_turns
            .iter()
            .filter(|(role, _)| role == "USER")
            .count(),
        1,
        "the prompt should be written back once, got {written_turns:?}\n{report}"
    );
    assert!(
        written_turns
            .iter()
            .any(|(role, text)| role == "ASSISTANT" && text.to_lowercase().contains(answer)),
        "write-back should send the reply as an ASSISTANT turn, got {written_turns:?}\n{report}"
    );
    if !searched {
        return;
    }
    let tool_turns: Vec<Value> = written_turns
        .iter()
        .filter(|(role, _)| role == "TOOL")
        .filter_map(|(_, text)| serde_json::from_str(text).ok())
        .collect();
    let (shell, command) = harness.written_shell_call();
    assert!(
        tool_turns.iter().any(|turn| turn["type"] == "tool_use"
            && turn["name"] == shell
            && turn["input"][command].as_str().is_some_and(|command| {
                command.contains("stash search") || command.contains("stash tool call")
            })),
        "write-back should send the call of a source as a TOOL turn, \
         got {written_turns:?}\n{report}"
    );
    assert!(
        tool_turns
            .iter()
            .any(|turn| turn["type"] == "tool_result" && turn["name"] == shell),
        "write-back should send the result of a {shell} call as a TOOL turn, \
         got {written_turns:?}\n{report}"
    );
}

/// The digest names the dashboard file, so the agent reads the fact from that
/// file, and has no reason to search. A model sometimes searches for it anyway,
/// for example with `grep -l …; stash search …` in one command. A second session
/// tells that habit from a regression, because a regression repeats.
fn an_agent_reads_a_fact_that_the_mount_already_holds(harness: Harness) {
    let mut attempt = 1;
    loop {
        let Some(run) = run(harness, DASHBOARD_PROMPT) else {
            return;
        };
        let looked_first = read_the_dashboard_file(&run) && run.asked.is_empty();
        if !looked_first && attempt < LOOK_FIRST_ATTEMPTS {
            tracing::warn!(
                "attempt {attempt}: the agent searched for a fact that the mount holds; \
                 trying one more session"
            );
            attempt += 1;
            continue;
        }
        assert!(
            read_the_dashboard_file(&run),
            "the agent never read {DASHBOARD:?} from a file in the mount; \
             its tool calls were {:#?}\n{}",
            run.session.tools,
            run.report
        );
        assert!(
            run.asked.is_empty(),
            "the agent searched for a fact that the mount already held; \
             its searches were {:?}\n{}",
            run.asked,
            run.report
        );
        check_answer(&run, DASHBOARD, "the mount");
        check_write_back(&run, harness, "dashboard", DASHBOARD, false);
        return;
    }
}

/// The fact is not on disk, so the agent searches the memory for it.
fn an_agent_searches_the_memory_for_a_fact_that_is_not_on_disk(harness: Harness) {
    let Some(run) = run(harness, ACCOUNT_PROMPT) else {
        return;
    };
    // The agent may name the mount through a shell variable, so the gateway's
    // record, not the command text, shows where the search went.
    assert!(
        run.session
            .tools
            .iter()
            .any(|tool| tool.name == "Bash" && tool.target().contains("stash search")),
        "the agent never ran `stash search`\n{}",
        run.report
    );
    assert!(
        run.asked
            .iter()
            .any(|(scope, query)| covers(scope, SEARCH_ONLY)
                && (query.contains("service account") || query.contains("metrics"))),
        "the agent's question about the service account never reached the memory, \
         got {:?}\n{}",
        run.asked,
        run.report
    );
    check_answer(&run, ACCOUNT, "a memory search");
    check_write_back(&run, harness, "service account", ACCOUNT, true);
}

fn an_agent_asks_the_knowledge_base(harness: Harness) {
    let Some(run) = run(harness, BOARD_PROMPT) else {
        return;
    };
    let kb = queries(
        &run,
        KB_TOOL,
        &|arguments| &arguments["retrievalQuery"]["text"],
    );
    assert!(
        kb.iter()
            .any(|query| query.contains("freeze") || query.contains("change board")),
        "the knowledge base never got the deploy-freeze question, got {kb:?}\n{}",
        run.report
    );
    check_answer(&run, BOARD, "the knowledge base");
    check_write_back(&run, harness, "change board", BOARD, true);
}

fn an_agent_asks_the_web(harness: Harness) {
    let Some(run) = run(harness, RELEASE_PROMPT) else {
        return;
    };
    let web = queries(&run, WEB_TOOL, &|arguments| &arguments["query"]);
    assert!(
        web.iter().any(|query| query.contains("brintol")),
        "the web search never got the Brintol question, got {web:?}\n{}",
        run.report
    );
    check_answer(&run, RELEASE, "the web search");
    check_write_back(&run, harness, "brintol", RELEASE, true);
}
