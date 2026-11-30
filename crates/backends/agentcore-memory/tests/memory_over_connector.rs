//! `AgentCoreMemory` over a Gateway's `agentcore-memory` connector target, end to
//! end through a real socket.
//!
//! The point of the `MemoryOps` seam, proved a second time: everything asserted
//! here about *grouping, naming, and rendering* is produced by the same code the
//! direct SigV4 path runs. What is unique to this transport is the request
//! — a method, a path routed by target name, and a JSON body — so that is what the
//! request assertions are about.
// Only ever built as a test, so clippy.toml's test exemptions apply to its helpers too.
#![cfg(test)]

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use stash_backend::stub::{StubEndpoint, StubResponse};
use stash_backend::testing::fetched_at;
use stash_backend::{
    AnySource, Auth, BackendDirPath, Capability, Content, FilterOp, Intervals, ListRequest,
    Mounted, NamespaceScope, RestClient, Role, SearchRequest, SessionId, TrajectoryBatch, Turn,
    from_epoch_secs,
};
use stash_backend_agentcore_memory::{
    AgentCoreMemory, HttpMemoryOps, MemoryConfig, created_at_filter,
};

const TARGET: &str = "stashmem";
const MEMORY: &str = "mem-abcdefghij";

async fn gateway(responses: Vec<StubResponse>) -> StubEndpoint {
    StubEndpoint::serving(responses).await
}

/// A Memory fronted by a connector target on `endpoint`, written to as `writer`.
fn mounted(endpoint: &StubEndpoint, writer: Option<&str>) -> Mounted<AgentCoreMemory> {
    mounted_with(endpoint, writer, "")
}

/// [`mounted`], with `keys` in the table of the memory.
fn mounted_with(
    endpoint: &StubEndpoint,
    writer: Option<&str>,
    keys: &str,
) -> Mounted<AgentCoreMemory> {
    let url = format!("{}/{TARGET}", endpoint.base_url());
    let client = Arc::new(
        RestClient::new(&url, Auth::Anonymous, Duration::from_secs(5))
            .expect("a loopback endpoint is allowed"),
    );
    let ops = Arc::new(HttpMemoryOps::new(client, MEMORY));
    let mut table =
        format!("arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/{MEMORY}\"\n");
    if let Some(actor) = writer {
        table.push_str(&format!("write.trajectory.actor = {actor:?}\n"));
    }
    table.push_str(keys);
    let config: MemoryConfig = toml::from_str(&table).expect("a memory table");
    let writes = <AgentCoreMemory as stash_backend::Source>::CAPABILITIES.write_backs(&config);
    Mounted::new(
        AgentCoreMemory::new(ops, config),
        Intervals::default(),
        &writes,
    )
    .with_clock(|| fetched_at().0)
}

/// One record as the Memory API returns it.
fn summary(id: &str, namespace: &str, text: &str) -> Value {
    json!({
        "memoryRecordId": id,
        "content": {"text": text},
        "namespaces": [namespace],
        "createdAt": 1_700_000_000,
    })
}

/// The path a request should carry for `suffix` on this target.
fn path(suffix: &str) -> String {
    format!("/{TARGET}/memories/{MEMORY}{suffix}")
}

// --- The shared semantics, over this transport ---

#[tokio::test]
async fn a_connector_record_becomes_the_same_entry_the_other_paths_produce() {
    let stub = gateway(vec![StubResponse::json(json!({
        "memoryRecordSummaries": [summary("record-1", "/actor/alice", "a remembered fact")],
    }))])
    .await;

    let page = mounted(&stub, None)
        .list(&ListRequest::new())
        .await
        .expect("the gateway answers");

    assert_eq!(page.items.len(), 1);
    let entry = &page.items[0];
    assert_eq!(&*entry.id, "record-1");
    assert_eq!(
        entry.path.to_string(),
        "actor/alice/2023-11-14__a-remembered-fact.md"
    );
    assert_eq!(
        entry.content.as_ref().map(text).as_deref(),
        Some("a remembered fact\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\n````\n")
    );
    assert_eq!(entry.created_at, Some(from_epoch_secs(1_700_000_000.0)));
}

#[tokio::test]
async fn a_namespace_that_is_not_a_folder_fails_the_listing_rather_than_moving_the_record() {
    let stub = gateway(vec![StubResponse::json(json!({
        "memoryRecordSummaries": [summary("record-1", "/actor/..", "escapes")],
    }))])
    .await;
    let err = mounted(&stub, None)
        .list(&ListRequest::new())
        .await
        .expect_err("a namespace with `..` is no folder");
    assert_eq!(err.kind, stash_backend::BackendErrorKind::Malformed);
    assert!(
        err.code
            .as_deref()
            .unwrap()
            .starts_with("namespace \"/actor/..\" is not a folder"),
        "the transport names the namespace: {err}"
    );
}

#[tokio::test]
async fn metadata_renders_as_the_same_yaml_block_over_this_transport_too() {
    // The assertion that makes the seam worth having: the metadata block is made by
    // the templates, which this transport never touches. A file must not change
    // identity because a source moved between transports.
    let stub = gateway(vec![StubResponse::json(json!({
        "memoryRecordSummaries": [{
            "memoryRecordId": "record-1",
            "content": {"text": "Remember this."},
            "namespaces": ["/team"],
            "metadata": {
                "updated": {"dateTimeValue": 1_700_000_000},
                "score": {"numberValue": 2.5},
                "labels": {"stringListValue": ["architecture", "memory"]},
            },
        }],
    }))])
    .await;

    let page = mounted(&stub, None)
        .list(&ListRequest::new())
        .await
        .unwrap();
    let rendered = text(page.items[0].content.as_ref().unwrap());

    assert_eq!(
        rendered,
        "Remember this.\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\nlabels:\n- architecture\n- memory\nscore: 2.5\nupdated: \"2023-11-14T22:13:20Z\"\n````\n",
        "byte-identical to what the direct path renders from the same record"
    );
}

// --- Requests: the part that is this transport's own ---

#[tokio::test]
async fn every_request_is_routed_by_the_target_name_first() {
    // The mistake this pins. A path starting at `/memories` is answered
    // `No Target found for Target name: memories`, because the Gateway reads the
    // first segment as the target rather than as part of the API path. The
    // target is the last segment of the endpoint's URL, so that path must stay
    // a prefix.
    let stub = gateway(vec![StubResponse::json(
        json!({"memoryRecordSummaries": []}),
    )])
    .await;

    mounted(&stub, None)
        .list(&ListRequest::new())
        .await
        .unwrap();

    let request = &stub.requests()[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, path("/memoryRecords"));
    assert!(
        request.path.starts_with(&format!("/{TARGET}/")),
        "{}",
        request.path
    );
}

#[tokio::test]
async fn a_memory_over_http_sends_its_configured_headers() {
    let stub = gateway(vec![StubResponse::json(
        json!({"memoryRecordSummaries": []}),
    )])
    .await;
    let dir = std::env::temp_dir().join(format!("stash-memory-header-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("id-token");
    std::fs::write(&file, "id-1").unwrap();
    let config: MemoryConfig = toml::from_str(&format!(
        "arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/{MEMORY}\"\n\
         endpoint = \"{}/{TARGET}\"\nauth = {{ none = {{}} }}\n\
         headers = {{ X-ID-Token = {{ file = {:?} }} }}\n",
        stub.base_url(),
        file.display()
    ))
    .unwrap();
    let source = <AgentCoreMemory as stash_backend::Source>::init(
        config,
        &stash_backend::SharedClients::default(),
    )
    .await
    .unwrap();

    Mounted::new(source, Intervals::default(), &[])
        .list(&ListRequest::new())
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(stub.requests()[0].header("x-id-token"), Some("id-1"));
}

#[tokio::test]
async fn no_handshake_precedes_the_first_call() {
    // A connector target publishes no tools, so there is no session to establish.
    // The first request is the operation itself — one round trip, not three.
    let stub = gateway(vec![StubResponse::json(
        json!({"memoryRecordSummaries": []}),
    )])
    .await;

    mounted(&stub, None)
        .list(&ListRequest::new())
        .await
        .unwrap();
    assert_eq!(stub.requests().len(), 1);
}

#[tokio::test]
async fn a_listing_carries_its_namespace_filter_in_the_body() {
    let stub = gateway(vec![StubResponse::json(
        json!({"memoryRecordSummaries": []}),
    )])
    .await;

    mounted(&stub, None)
        .list(
            &ListRequest::in_scope(NamespaceScope::Exact(
                BackendDirPath::parse("actor/alice").unwrap(),
            ))
            .with_limit(NonZeroUsize::new(25).unwrap()),
        )
        .await
        .unwrap();

    let body = stub.requests()[0].json();
    assert_eq!(
        body["namespace"],
        json!("/actor/alice"),
        "an exact scope uses the exact-namespace filter"
    );
    assert!(
        body.get("namespacePath").is_none(),
        "and not the recursive one: {body}"
    );
    assert_eq!(body["maxResults"], json!(25));
    assert!(
        body.get("memoryId").is_none(),
        "the resource is in the path, not the body: {body}"
    );
}

#[tokio::test]
async fn a_recursive_scope_uses_the_recursive_filter() {
    let stub = gateway(vec![StubResponse::json(
        json!({"memoryRecordSummaries": []}),
    )])
    .await;

    mounted(&stub, None)
        .list(&ListRequest::in_scope(NamespaceScope::Subtree(
            BackendDirPath::parse("actor/alice").unwrap(),
        )))
        .await
        .unwrap();

    let body = stub.requests()[0].json();
    assert_eq!(body["namespacePath"], json!("/actor/alice"));
    assert!(body.get("namespace").is_none(), "{body}");
}

#[tokio::test]
async fn the_whole_memory_is_listed_from_its_namespace_root() {
    // Not "no filter": a read naming neither field is rejected with
    // "At least one of 'namespace' or 'namespacePath' must be provided".
    let stub = gateway(vec![StubResponse::json(
        json!({"memoryRecordSummaries": []}),
    )])
    .await;
    mounted(&stub, None)
        .list(&ListRequest::new())
        .await
        .unwrap();

    assert_eq!(stub.requests()[0].json()["namespacePath"], json!("/"));
}

#[tokio::test]
async fn a_page_cursor_round_trips() {
    let stub = gateway(vec![
        StubResponse::json(json!({
            "memoryRecordSummaries": [summary("record-1", "/team", "one")],
            "nextToken": "page-2",
        })),
        StubResponse::json(json!({
            "memoryRecordSummaries": [summary("record-2", "/team", "two")],
        })),
    ])
    .await;
    let memory = mounted(&stub, None);

    let first = memory.list(&ListRequest::new()).await.unwrap();
    let cursor = first.next.clone().expect("the gateway paged");

    let second = memory
        .list(&ListRequest::new().resume_at(cursor))
        .await
        .unwrap();
    assert_eq!(&*second.items[0].id, "record-2");
    assert_eq!(second.next, None);

    assert_eq!(
        stub.requests()[1].json()["nextToken"],
        json!("page-2"),
        "the cursor is the service's own token, passed back verbatim"
    );
}

#[tokio::test]
async fn fetching_a_record_gets_it_by_id_at_the_singular_path() {
    // `memoryRecord`, not `memoryRecords` — the one path the service spells
    // singular. The plural answers 404.
    let stub = gateway(vec![StubResponse::json(json!({
        "memoryRecord": summary("record-1", "/team", "the whole body"),
    }))])
    .await;

    let content = mounted(&stub, None)
        .get(&"record-1".into())
        .await
        .expect("the gateway answers");

    assert_eq!(
        text(&content),
        "the whole body\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\n````\n"
    );
    let request = &stub.requests()[0];
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, path("/memoryRecord/record-1"));
    assert_eq!(request.body, "", "a get carries no body");
}

#[tokio::test]
async fn searching_posts_the_query_and_reads_back_scores() {
    let stub = gateway(vec![StubResponse::json(json!({
        "memoryRecordSummaries": [{
            "memoryRecordId": "record-1",
            "content": {"text": "relevant"},
            "namespaces": ["/team"],
            "score": 0.75,
        }],
        "searchType": "SEMANTIC",
    }))])
    .await;

    let request = SearchRequest::new(
        "what did we decide",
        NamespaceScope::All,
        NonZeroUsize::new(3).unwrap(),
    );
    let hits = mounted(&stub, None)
        .search(&request)
        .await
        .expect("the gateway answers");

    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].score, Some(0.75));

    let request = &stub.requests()[0];
    assert_eq!(request.path, path("/retrieve"));
    let body = request.json();
    assert_eq!(
        body["searchCriteria"]["searchQuery"],
        json!("what did we decide")
    );
    assert_eq!(body["searchCriteria"]["topK"], json!(3));
}

#[tokio::test]
async fn appending_posts_an_event_with_its_client_token() {
    // `clientToken` is not optional: without it the service answers
    // `400 Client token is required`, so a batch that omitted it would never land.
    let stub = gateway(vec![StubResponse::json(json!({
        "event": {"eventId": "0000001788274287000#38cb631f"},
    }))])
    .await;

    let batch = TrajectoryBatch::new(
        SessionId::try_from("session-1").unwrap(),
        vec![
            Turn::new(Role::User, "hello", from_epoch_secs(1_700_000_000.0), "t1"),
            Turn::new(
                Role::Assistant,
                "hi",
                from_epoch_secs(1_700_000_001.0),
                "t2",
            ),
        ],
    );
    let id = mounted(&stub, Some("alice"))
        .ingest(stash_backend::WriteItem::Trajectory(&batch))
        .await
        .expect("the gateway accepts the event");

    assert_eq!(&*id, "0000001788274287000#38cb631f");

    let request = &stub.requests()[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, path("/events"));

    let body = request.json();
    assert_eq!(body["actorId"], json!("alice"));
    assert_eq!(body["sessionId"], json!("session-1"));
    assert_eq!(
        body["clientToken"],
        json!(batch.token_for(&[MEMORY, "alice"])),
        "the token of this memory and actor, so a retried flush is not a duplicate event"
    );
    assert_eq!(
        body["eventTimestamp"],
        json!(1_700_000_001.0),
        "the batch is stamped with its newest turn"
    );
    assert_eq!(
        body["payload"],
        json!([
            {"conversational": {"content": {"text": "hello"}, "role": "USER"}},
            {"conversational": {"content": {"text": "hi"}, "role": "ASSISTANT"}},
        ])
    );
}

// --- Optional interfaces and failure ---

#[tokio::test]
async fn a_connector_target_offers_every_operation_and_only_the_writer_ingests() {
    // The target serves the whole Memory API.
    let stub = gateway(vec![]).await;
    let writer = mounted(&stub, Some("alice"));
    for capability in [
        Capability::List,
        Capability::Get,
        Capability::Search,
        Capability::Ingest,
    ] {
        assert!(writer.can(capability), "{capability}");
    }
    assert!(!mounted(&stub, None).can(Capability::Ingest));
    assert!(
        stub.requests().is_empty(),
        "checking capabilities costs no request"
    );
}

#[tokio::test]
async fn a_datetime_filter_crosses_the_rest_wire_as_a_number() {
    // The service refuses a `dateTimeValue` under a comparison operator, so a
    // `createdAt` window must go as an epoch number, as on the SDK path.
    let stub = gateway(vec![StubResponse::json(
        json!({"memoryRecordSummaries": []}),
    )])
    .await;
    let window = vec![created_at_filter(FilterOp::GreaterThan, 1_700_000_000)];
    mounted(&stub, None)
        .list(&ListRequest::new().with_filters(window))
        .await
        .unwrap();

    let body = stub.requests()[0].json();
    assert_eq!(
        body["metadataFilters"][0]["right"]["metadataValue"],
        json!({"numberValue": 1_700_000_000}),
        "{body}"
    );
}

#[tokio::test]
async fn a_policy_denial_is_access_denied_rather_than_unsupported() {
    // The distinction this transport forces. A Cedar policy may permit reads and
    // refuse writes for one caller while allowing both for another, so a 403 is a
    // property of the request, not of the mount. Reporting it as `Unsupported`
    // would tell the caller the operation does not exist.
    let stub = gateway(vec![StubResponse::status(
        403,
        r#"{"message":"not authorized to perform: bedrock-agentcore:CreateEvent"}"#,
    )])
    .await;

    let err = mounted(&stub, Some("alice"))
        .ingest(stash_backend::WriteItem::Trajectory(&TrajectoryBatch::new(
            SessionId::try_from("session-1").unwrap(),
            vec![Turn::new(Role::User, "hello", SystemTime::now(), "t1")],
        )))
        .await
        .expect_err("the policy refused it");

    assert_eq!(err.kind, stash_backend::BackendErrorKind::AccessDenied);
    assert!(err.is_terminal(), "retrying a denial is a request storm");
}

#[tokio::test]
async fn a_missing_target_prefix_is_reported_with_the_gateways_own_words() {
    // What a config that omitted `route.target` would produce, if one could get
    // past the parser. Kept as a test so the symptom stays recognizable.
    let stub = gateway(vec![StubResponse::status(
        404,
        r#"{"success":false,"error":"No Target found for Target name: memories"}"#,
    )])
    .await;

    let err = mounted(&stub, None)
        .list(&ListRequest::new())
        .await
        .unwrap_err();
    assert!(
        err.code.as_deref().unwrap().contains("No Target found"),
        "{err}"
    );
}

fn empty_answer() -> StubResponse {
    StubResponse::json(json!({ "memoryRecordSummaries": [] }))
}

/// The API name of each request that closed, in order.
fn apis(spans: &stash_backend::spans::SpanLog) -> Vec<String> {
    spans
        .take_named("request")
        .iter()
        .map(|span| {
            span.inherited("stash.source.operation")
                .unwrap_or("none")
                .to_owned()
        })
        .collect()
}

const THREE_NAMESPACES: &str = "namespaces = [\"/a/*\", \"/b/*\", \"/c/*\"]\n";

#[tokio::test]
async fn a_search_over_three_namespaces_is_three_retrieve_requests() {
    let (spans, _guard) = stash_backend::spans::capture();
    let stub = gateway(vec![empty_answer(), empty_answer(), empty_answer()]).await;
    let request = SearchRequest::new("q", NamespaceScope::All, NonZeroUsize::new(3).unwrap());

    mounted_with(&stub, None, THREE_NAMESPACES)
        .search(&request)
        .await
        .expect("the gateway answers");

    assert_eq!(apis(&spans), ["RetrieveMemoryRecords"; 3]);
    assert_eq!(
        spans.take_named("call").len(),
        1,
        "one call, three requests"
    );
    assert_eq!(stub.requests().len(), 3);
}

#[tokio::test]
async fn a_retry_after_one_failure_sends_all_the_namespaces_again() {
    let (spans, _guard) = stash_backend::spans::capture();
    let stub = gateway(vec![
        empty_answer(),
        StubResponse::status(503, "{}"),
        empty_answer(),
        empty_answer(),
        empty_answer(),
    ])
    .await;
    let request = SearchRequest::new("q", NamespaceScope::All, NonZeroUsize::new(3).unwrap());

    mounted_with(&stub, None, THREE_NAMESPACES)
        .search(&request)
        .await
        .expect("the retry works");

    let apis = apis(&spans);
    assert_eq!(
        apis.len(),
        5,
        "2 before the failure ends the attempt, then 3: {apis:?}"
    );
    assert!(apis.iter().all(|api| api == "RetrieveMemoryRecords"));
}

fn text(content: &Content) -> String {
    String::from_utf8(content.bytes.to_vec()).unwrap()
}
