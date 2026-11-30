use std::fs;
use std::path::Path;

use stash_tests::mount::{Mount, SOURCE, Source, md_files};
use stash_tests::search;
use stash_tests::sync::{
    assistant, await_drained, fire_stop_hook, state_dump, user, write_transcript,
};
use stash_tests::{
    events, fixture, init_logging, marker, memory_id, provision, skip_unless_ci, test_gateway_url,
    test_memory_arn,
};

const QUERY: &str = "which locker holds the spare lamp of the north pier lighthouse";

fn behind_a_gateway() -> Option<(String, String)> {
    init_logging();

    let Some(arn) = test_memory_arn() else {
        skip_unless_ci("STASH_TEST_MEMORY_ARN");
        return None;
    };
    let Some(url) = test_gateway_url() else {
        skip_unless_ci("STASH_TEST_GATEWAY_URL");
        return None;
    };
    Some((arn, url))
}

fn source(arn: &str, url: &str) -> Source {
    Source::new(SOURCE, arn).through(url, provision::MEMORY.name)
}

fn await_hydration(mount: &mut Mount, namespace: &str) {
    let dir = mount.namespace_dir(namespace);
    let expected = fixture::texts_in(namespace).len();
    mount.await_ready(&dir, |dir| md_files(dir).len() >= expected);
}

#[test]
fn a_gateway_fronted_memory_mounts_hydrates_and_reads() {
    let Some((arn, url)) = behind_a_gateway() else {
        return;
    };

    let mut mount = Mount::builder()
        .source(source(&arn, &url).hydrating(fixture::FACTS))
        .start();
    await_hydration(&mut mount, fixture::FACTS);

    let dir = mount.namespace_dir(fixture::FACTS);
    let mut got: Vec<String> = md_files(&dir)
        .iter()
        .map(|path| {
            let text =
                fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            fixture::body(&text).to_string()
        })
        .collect();
    got.sort();

    let mut want: Vec<String> = fixture::texts_in(fixture::FACTS)
        .iter()
        .map(|text| text.to_string())
        .collect();
    want.sort();

    assert_eq!(
        got,
        want,
        "records read through the gateway do not match the fixture\n{}\n--- mount log ---\n{}",
        mount.tree(),
        mount.log()
    );
}

#[test]
fn a_search_through_a_gateway_retrieves_from_the_backend() {
    let Some((arn, url)) = behind_a_gateway() else {
        return;
    };

    let mut mount = Mount::builder()
        .source(
            source(&arn, &url)
                .hydrating(fixture::FACTS)
                .hydrating_at_most(fixture::SEARCH_TEST, 0),
        )
        .start();
    await_hydration(&mut mount, fixture::FACTS);

    // The standing profile searches of hydration can load this record too, so
    // its absence before the search cannot be set up. A search goes to the
    // backend, and this source has no route to the backend other than the
    // gateway.
    let report = search::json(&mount, &search::path("actor/ci_reader/searchtest/*"), QUERY);
    search::assert_previews_match_files(&report, |text| stash_backend::preview(text.as_bytes()));
    let hits = search::hit_paths(&report);
    assert!(
        !hits.is_empty(),
        "a search through the gateway returned no hits\n{report:#}\n{}\n--- mount log ---\n{}",
        mount.tree(),
        mount.log()
    );

    let found = search::bodies(&report);
    assert!(
        found
            .iter()
            .any(|body| body.contains(fixture::SPARE_LAMP_LOCKER)),
        "no hit read back with {:?}, got {found:?}\n{}\n--- mount log ---\n{}",
        fixture::SPARE_LAMP_LOCKER,
        mount.tree(),
        mount.log()
    );
}

#[tokio::test]
async fn a_stopped_session_reaches_the_backend_through_a_gateway() {
    let Some((arn, url)) = behind_a_gateway() else {
        return;
    };
    let marker = marker();
    let actor = format!("gateway_sync_{marker}");
    let session = "gateway";

    let mut mount = Mount::builder()
        .source(source(&arn, &url).hydrating(fixture::ACTOR).writable())
        .actor(&actor)
        .start();
    let source_dir = mount.source_dir();
    mount.await_ready(&source_dir, |dir| dir.is_dir());

    let transcript = mount.project().join("gateway.jsonl");
    write_transcript(
        &transcript,
        &[
            user("u1", &format!("remember {marker}")),
            assistant("u2", &format!("noted {marker}")),
        ],
    );

    let hook = fire_stop_hook(&mount, session, &transcript);
    assert_eq!(hook.code, 0, "stash hook failed:\n{}", hook.text);

    await_drained(&mount, session);

    // Read back with the direct SDK: the gateway is the write path under test, not
    // the read path.
    let seen = events::await_event_containing(memory_id(&arn), &actor, &marker)
        .await
        .expect("list the synced events");

    assert!(
        seen.iter().any(|text| text.contains(&marker)),
        "no event written through the gateway contains {marker:?}\n--- events seen ---\n{}\n\
         --- sync state ---\n{}\n--- mount log ---\n{}",
        seen.join("\n"),
        state_dump(&mount),
        mount.log(),
    );
}

const WEB: &str = "web";

/// A query whose results are stable: many pages answer it, and each one cites a
/// URL.
const WEB_QUERY: &str = "Rust programming language official website";

/// The `_sources` page of a gateway source. Its existence says the source is up.
fn descriptor_path(mount: &Mount, name: &str) -> std::path::PathBuf {
    mount.mount_point().join(format!("_sources/{name}.md"))
}

/// The `gateway.<connector>` source `name` on the gateway at `url`.
fn gateway_source(name: &'static str, connector: &str, url: &str, target: &str) -> Source {
    // A gateway source speaks MCP, which the gateway serves at `/mcp`. A memory
    // source uses the REST routes at the root of the same URL.
    let mcp = format!("{}/mcp", url.trim_end_matches('/'));
    Source::gateway(name, connector, &mcp, target)
}

/// A mount of `source`, once the descriptor of the source `name` exists.
fn mount_gateway_source(name: &'static str, source: Source) -> Mount {
    let mut mount = Mount::builder().source(source).start();
    let descriptor = descriptor_path(&mount, name);
    mount.await_ready(&descriptor, |file| file.is_file());
    mount
}

/// Mount one `gateway/<connector>` source named `name` on `target`.
fn gateway_source_through(name: &'static str, connector: &str, url: &str, target: &str) -> Mount {
    mount_gateway_source(name, gateway_source(name, connector, url, target))
}

fn web_search_through(url: &str, target: &str) -> Mount {
    gateway_source_through(WEB, "web-search", url, target)
}

fn web_path() -> String {
    format!("/gateway/web-search/{WEB}/")
}

#[test]
fn a_web_search_through_a_gateway_writes_cited_results() {
    let Some((_, url)) = behind_a_gateway() else {
        return;
    };
    let mount = web_search_through(&url, provision::WEB_SEARCH.name);

    let report = search::json(&mount, &web_path(), WEB_QUERY);
    let tool = provision::WEB_SEARCH.exposed_tool().unwrap_or_default();
    let tool = tool.rsplit("___").next().unwrap_or_default();
    let tool_file = mount
        .gateway_dir("web-search", WEB)
        .join("_tools")
        .join(format!("{tool}.json"));
    assert!(
        !tool_file.exists(),
        "the search tool is reached only through a search, but it has a tool file {}\n{}",
        tool_file.display(),
        mount.tree()
    );
    let hits = search::hit_paths(&report);
    assert!(
        !hits.is_empty(),
        "a web search through the gateway returned no hits\n{report:#}\n--- mount log ---\n{}",
        mount.log()
    );
    let web_dir = mount.gateway_dir("web-search", WEB);
    // Each file starts with its source URL. Then it holds the page as
    // markdown, or, when the fetch failed, the first line of its preview and
    // the passages, which the preview quotes. The template ends a file of
    // passages with a newline and a page with none
    // (`a_search_writes_each_cited_page_as_markdown`,
    // `a_page_that_cannot_be_fetched_leaves_its_passage_in_the_file`).
    let mut pages = 0;
    for hit in report["results"][0]["hits"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let path = hit["path"].as_str().unwrap_or_default();
        assert!(
            Path::new(path).starts_with(&web_dir),
            "hit {path} is not under {}",
            web_dir.display()
        );
        let body = fs::read_to_string(path).unwrap_or_default();
        assert!(
            body.starts_with("Source: https://") || body.starts_with("Source: http://"),
            "hit {path} does not start with its URL:\n{body}"
        );
        let preview = hit["preview"].as_str().unwrap_or_default();
        let heading = preview.lines().next().unwrap_or_default();
        let content = body.split_once("\n\n").map_or("", |(_, content)| content);
        let is_passages = body.ends_with('\n') && content.starts_with(&format!("{heading}\n\n"));
        if is_passages {
            assert!(
                search::quotes(&body, preview),
                "the preview of {path} has text that is not in its file: {preview:?}"
            );
        } else {
            pages += 1;
        }
    }
    for hit in report["results"][0]["hits"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let preview = hit["preview"].as_str().unwrap_or_default();
        assert!(!preview.is_empty(), "hit {} has no preview", hit["path"]);
    }
    // One page can fail or be late, but `fetch_pages` is on, so a search with
    // hits fetches at least one of their pages.
    assert!(
        pages > 0,
        "no hit file is the page that it cites\n{report:#}\n--- mount log ---\n{}",
        mount.log()
    );
}

#[test]
fn a_gateway_source_on_a_missing_target_does_not_search_another_target() {
    let Some((_, url)) = behind_a_gateway() else {
        return;
    };
    // The gateway has a web-search tool, but on another target. The source must
    // not drive that tool, because its config names a target that is not there.
    let mount = Mount::builder()
        .source(gateway_source(WEB, "web-search", &url, "nosuchtarget"))
        .start();

    // The source has no search tool of its own, so it does not start. It is the
    // only source, so the mount fails, and its status says why. It does not
    // fall back to the WebSearch tool of the other target.
    mount.await_state("failed");
    let status = mount.status().text;
    assert!(
        status.contains("the target nosuchtarget has no tool named WebSearch"),
        "a source on a missing target failed for another reason:\n{status}\n--- mount log ---\n{}",
        mount.log()
    );
    let out = mount.cli_bare(&[
        "search",
        mount.name(),
        WEB_QUERY,
        "--path",
        &web_path(),
        "--json",
    ]);
    assert_ne!(
        out.code,
        0,
        "a source on a missing target searched through another target:\n{}\n--- mount log ---\n{}",
        out.text,
        mount.log()
    );
    assert!(
        md_files(&mount.gateway_dir("web-search", WEB)).is_empty(),
        "a source on a missing target wrote results\n{}",
        mount.tree()
    );
}

#[test]
fn an_mcp_source_on_a_gateway_shows_the_tools_of_every_target_by_their_full_names() {
    let Some((_, url)) = behind_a_gateway() else {
        return;
    };
    let mcp = format!("{}/mcp", url.trim_end_matches('/'));
    let mut mount = Mount::builder()
        .source(Source::mcp("all", &mcp).signed())
        .start();
    let descriptor = descriptor_path(&mount, "all");
    mount.await_ready(&descriptor, |file| file.is_file());

    // A plain MCP source strips no target prefix, so the web-search target's
    // tool keeps its gateway name, `<target>___<tool>`.
    let tool = provision::WEB_SEARCH.exposed_tool().unwrap_or_default();
    let tool_file = mount
        .mount_point()
        .join("mcp/all/_tools")
        .join(format!("{tool}.json"));
    assert!(
        tool_file.is_file(),
        "no tool file {}\n{}\n{}\n--- mount log ---\n{}",
        tool_file.display(),
        mount.tree(),
        fs::read_to_string(&descriptor).unwrap_or_default(),
        mount.log()
    );
}

const KB: &str = "kb";

/// A question that one passage of the test knowledge base answers: the
/// "A hook never exits 2" section of Stash `docs/design/decisions.md`.
const KB_QUERY: &str = "Why must a Stash hook never exit with code 2?";

/// The document that holds the answer, as the knowledge base cites it. It is
/// the "Harness integration" section of `docs/design/decisions.md` in the test
/// knowledge base (see `provision::optional_knowledge_base_id`).
const KB_SOURCE: &str = "stash-decisions-harness-integration.md";

/// The gateway, when the test knowledge base is also configured.
fn behind_a_gateway_with_a_knowledge_base() -> Option<String> {
    let (_, url) = behind_a_gateway()?;
    if provision::optional_knowledge_base_id().is_none() {
        skip_unless_ci("STASH_TEST_KB_ID");
        return None;
    }
    Some(url)
}

fn kb_search(mount: &Mount) -> serde_json::Value {
    let path = format!("/gateway/bedrock-knowledge-bases/{KB}/");
    search::json(mount, &path, KB_QUERY)
}

#[test]
fn a_knowledge_base_search_through_a_gateway_returns_the_cited_passage() {
    let Some(url) = behind_a_gateway_with_a_knowledge_base() else {
        return;
    };
    let mount = gateway_source_through(
        KB,
        "bedrock-knowledge-bases",
        &url,
        provision::KNOWLEDGE_BASE.name,
    );

    let report = kb_search(&mount);
    let tool = provision::KNOWLEDGE_BASE.exposed_tool().unwrap_or_default();
    let tool = tool.rsplit("___").next().unwrap_or_default();
    let tool_file = mount
        .gateway_dir("bedrock-knowledge-bases", KB)
        .join("_tools")
        .join(format!("{tool}.json"));
    assert!(
        !tool_file.exists(),
        "the search tool is reached only through a search, but it has a tool file {}\n{}",
        tool_file.display(),
        mount.tree()
    );
    let hits = search::hit_paths(&report);
    assert!(
        !hits.is_empty(),
        "a knowledge base search through the gateway returned no hits\n{report:#}\n--- mount log ---\n{}",
        mount.log()
    );
    search::assert_previews_quote_their_files(&report);
    for hit in report["results"][0]["hits"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let preview = hit["preview"].as_str().unwrap_or_default();
        assert!(
            !preview.contains('\n'),
            "a knowledge-base preview is one line: {preview:?}"
        );
    }
    let kb_dir = mount.gateway_dir("bedrock-knowledge-bases", KB);
    for path in &hits {
        assert!(
            Path::new(path).starts_with(&kb_dir),
            "hit {path} is not under {}",
            kb_dir.display()
        );
    }
    // The passage that answers the question, cited to the document it is from.
    let bodies = search::bodies(&report);
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("try_parse") && body.contains(KB_SOURCE)),
        "no hit holds the answer cited to {KB_SOURCE}:\n{}\n--- mount log ---\n{}",
        bodies.join("\n---\n"),
        mount.log()
    );
}

const CONTEXT: &str = "ctx";

/// A question that the claims tables of the test context graph answer:
/// `claims_history` has 12 claims with a `report_date` in that week (see
/// `provision::optional_context_graph_id`).
const CONTEXT_QUERY: &str =
    "How many claims were reported in the week of Monday 2026-10-12 to Sunday 2026-10-18?";

#[test]
fn an_aws_context_search_through_a_gateway_counts_the_claims_in_the_glue_tables() {
    let Some((_, url)) = behind_a_gateway() else {
        return;
    };
    let Some(graph) = provision::optional_context_graph_id() else {
        skip_unless_ci("STASH_TEST_CONTEXT_GRAPH_ID");
        return;
    };
    let source = gateway_source(CONTEXT, "aws-context", &url, provision::AWS_CONTEXT.name)
        .key("context_graph_id", &graph);
    let mount = mount_gateway_source(CONTEXT, source);

    let report = search::json(
        &mount,
        &format!("/gateway/aws-context/{CONTEXT}/"),
        CONTEXT_QUERY,
    );
    let hits = search::hit_paths(&report);
    let context_dir = mount.gateway_dir("aws-context", CONTEXT);
    assert!(
        hits.len() == 1 && Path::new(&hits[0]).starts_with(&context_dir),
        "an aws-context search did not write one file under {}\n{report:#}\n--- mount log ---\n{}",
        context_dir.display(),
        mount.log()
    );
    let file = fs::read_to_string(&hits[0]).unwrap_or_else(|e| panic!("read {}: {e}", hits[0]));
    let answer = file.split("# Retrieved Context").next().unwrap_or_default();
    assert!(
        counts_claims(answer, "12"),
        "the answer does not count the 12 claims of that week:\n{file}\n--- mount log ---\n{}",
        mount.log()
    );
}

/// Whether `answer` counts `n` claims: `n` is a word of its own, and a word
/// that starts with "claim" comes in the next two words, with no other number
/// between them. The wording of an answer changes from call to call, so a
/// fixed phrase would not do.
fn counts_claims(answer: &str, n: &str) -> bool {
    let words: Vec<String> = answer
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .to_lowercase()
        })
        .collect();
    words.iter().enumerate().any(|(at, word)| {
        word == n
            && words
                .iter()
                .skip(at + 1)
                .take(2)
                .take_while(|next| !next.chars().any(|c| c.is_ascii_digit()))
                .any(|next| next.starts_with("claim"))
    })
}

#[test]
fn a_count_of_claims_is_found_in_its_wordings_and_not_in_a_date() {
    for counts in [
        "12 claims were reported in that week.",
        "**12** claims were reported.",
        "That is 12 distinct claim numbers.",
        "All 12 claim numbers are distinct.",
    ] {
        assert!(counts_claims(counts, "12"), "{counts:?} counts 12 claims");
    }
    for does_not in [
        "Between October 12 and October 18, 2026, 9 claims were reported.",
        "On Oct 12, 3 claims were reported.",
        "No claims between 2026-10-12 and 2026-10-18.",
        "120 claims were reported.",
        "I can't give a number.",
    ] {
        assert!(
            !counts_claims(does_not, "12"),
            "{does_not:?} does not count 12 claims"
        );
    }
}

/// A tool of a gateway target other than its search, called with `stash tool
/// call`, goes to the gateway with its full name and its input, for each kind
/// of gateway source. The gateway is a `MockGateway`.
#[test]
fn a_tool_of_each_kind_of_gateway_target_other_than_its_search_is_called_through_the_gateway() {
    use stash_tests::mock_gateway::{MockGateway, Tool};
    init_logging();
    let tool = |name: &str, text: &str| Tool {
        name: name.to_string(),
        payload: serde_json::json!({ "answer": text }),
        answers: Vec::new(),
        miss: serde_json::json!({}),
    };
    let gateway = MockGateway::start();
    gateway.serve(vec![
        tool("web___WebSearch", "a search"),
        tool("web___Fetch", "the page of the fetch"),
        tool("kb___Retrieve", "a retrieval"),
        tool("kb___ListSources", "the sources of the knowledge base"),
        tool("ctx___AgenticRetrieve", "an answer"),
        tool("ctx___SearchAgentContext", "the nodes of the graph"),
    ]);
    let url = gateway.mcp_url();
    let mount = Mount::builder()
        .source(Source::gateway("web", "web-search", &url, "web").bearer())
        .source(Source::gateway("kb", "bedrock-knowledge-bases", &url, "kb").bearer())
        .source(
            Source::gateway(CONTEXT, "aws-context", &url, "ctx")
                .key("context_graph_id", "cg-0123")
                .bearer(),
        )
        .start();
    mount.await_state("ready");

    for (source, tool, full, text) in [
        ("web", "Fetch", "web___Fetch", "the page of the fetch"),
        (
            "kb",
            "ListSources",
            "kb___ListSources",
            "the sources of the knowledge base",
        ),
        (
            CONTEXT,
            "SearchAgentContext",
            "ctx___SearchAgentContext",
            "the nodes of the graph",
        ),
    ] {
        let input = serde_json::json!({ "q": format!("for {source}") });
        let (out, _, _) = mount.tool_call(source, tool, &input);
        assert!(out.text.contains(text), "{source}/{tool}: {}", out.text);
        assert_eq!(
            gateway.calls_to(full).last(),
            Some(&input),
            "{source}/{tool} went to {full} with its input"
        );
    }
}
