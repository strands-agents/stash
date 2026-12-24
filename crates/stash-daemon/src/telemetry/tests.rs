//! The contract between the crates that emit spans and the metrics file of a
//! mount, with real sources (MCP over HTTP, against a stub) and the real
//! metrics layer.

use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use serde_json::json;
use stash_backend::stub::{StubEndpoint, StubResponse};
use stash_telemetry::Recorders;
use stash_telemetry::testing::{Snapshot, decimal, parse_line, read_lines, scratch, value};
use tokio_util::sync::CancellationToken;

use crate::control::server;
use crate::home::StashHome;
use crate::mount::{self, MountHandle, Phase};
use crate::registry::RegistryActor;
use crate::state::DaemonState;

const TOKEN: &str = "STASH_TEST_TELEMETRY_TOKEN";
const QUERY: &str = "latest rust release";

#[tokio::test]
async fn each_operation_is_counted_with_its_backend_requests_and_its_content_in_the_file_of_its_mount()
 {
    let ran = run_two_sources().await;
    let (snapshot, text, file) = (&ran.snapshot, &ran.text, &ran.file);
    check_operations(snapshot);
    check_backend(snapshot, ran.web_requests);
    check_content(snapshot, &ran);
    assert_eq!(ran.recorders.unrouted(), 0, "every span found its mount");
    for private in [
        QUERY,
        "found 3",
        "rust-lang",
        ran.mount_point.to_str().unwrap(),
    ] {
        assert!(!text.contains(private), "the file holds {private:?}");
    }
    assert_eq!(
        std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::remove_dir_all(&ran.root).unwrap();
}

/// What a run of a mount with two sources left behind.
struct Ran {
    root: std::path::PathBuf,
    mount_point: std::path::PathBuf,
    file: std::path::PathBuf,
    text: String,
    snapshot: Snapshot,
    recorders: Recorders,
    web_requests: u64,
    found: Vec<crate::control::SearchResult>,
    called: crate::control::CallResult,
}

/// The web search and the MCP server of the mount: each lists one tool, and
/// then answers one call.
async fn two_sources() -> (StubEndpoint, StubEndpoint) {
    let web = StubEndpoint::mcp(vec![
        StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1,
            "result": { "tools": [ { "name": "web-search-tool___WebSearch" } ] }
        })),
        StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 2,
            "result": { "content": [ { "type": "text", "text": json!({ "results": [
                { "text": "Rust 1.98.0 shipped.", "url": "https://rust-lang.org/r", "title": "Releases" }
            ] }).to_string() } ] }
        })),
    ])
    .await;
    let issues = StubEndpoint::mcp(vec![
        StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1,
            "result": { "tools": [ { "name": "search_issues" } ] }
        })),
        StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 2,
            "result": { "content": [ { "type": "text", "text": "found 3" } ] }
        })),
    ])
    .await;
    (web, issues)
}

/// Serve a mount with a web search and an MCP server, search and call a tool,
/// stop the daemon, and read the metrics file.
async fn run_two_sources() -> Ran {
    // SAFETY: only this test of the crate reads this variable.
    unsafe { std::env::set_var(TOKEN, "ey-test") };
    let (web, issues) = two_sources().await;
    let root = scratch("contract");
    let mount_point = root.join("mnt");
    let configuration = format!(
        "version = 1\nmount_point = {:?}\n\n\
         [sources.web]\nkind = \"gateway.web-search\"\n\
         gateway_url = \"{}/mcp\"\nregion = \"us-east-1\"\ntarget = \"web-search-tool\"\n\
         auth = {{ bearer = {{ env = \"{TOKEN}\" }} }}\n\n\
         [sources.issues]\nkind = \"mcp\"\nurl = \"{}/mcp\"\n\
         auth = {{ bearer = {{ env = \"{TOKEN}\" }} }}\n",
        mount_point.display().to_string(),
        web.base_url(),
        issues.base_url(),
    );
    let home = StashHome::new(root.join("home")).unwrap();
    let recorders = Recorders::default();
    let _watch = stash_telemetry::testing::subscribe(&recorders);
    let stop = CancellationToken::new();
    let (registry, actor) = RegistryActor::new(
        home.clone(),
        DaemonState::load(&home).unwrap(),
        mount::start_sources,
        recorders.clone(),
        crate::usage_analytics::Environment::default(),
        stop.clone(),
    );
    let daemon = tokio::spawn(actor.run());
    registry.create("team".into(), configuration).await.unwrap();
    let ready = async {
        while !matches!(
            registry.mounts().get("team").map(MountHandle::phase),
            Some(Phase::Ready { .. })
        ) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), ready)
        .await
        .expect("the mount serves");
    let before = web.requests().len();

    let found = server::search(
        &registry,
        "team",
        QUERY.into(),
        vec!["/gateway/web-search/web".into()],
        NonZeroUsize::MIN,
        None,
    )
    .await
    .unwrap();
    let web_requests = (web.requests().len() - before) as u64;
    let called = server::tool_call(
        &registry,
        "team".into(),
        "issues".into(),
        "search_issues".into(),
        json!({ "q": "bug" }),
    )
    .await
    .unwrap();
    stop.cancel();
    daemon.await.unwrap();

    let file = home.mount_metrics_file("team");
    let lines = read_lines(&file);
    Ran {
        root,
        mount_point,
        text: std::fs::read_to_string(&file).unwrap(),
        snapshot: parse_line(lines.last().unwrap()),
        file,
        recorders,
        web_requests,
        found,
        called,
    }
}

fn check_operations(snapshot: &Snapshot) {
    let operation = |name: &str, class: &str| {
        value(
            snapshot,
            "stash.operation.requests",
            &[("stash.operation", name), ("stash.response.class", class)],
        )
    };
    assert_eq!(operation("search", "2xx"), Some(1));
    assert_eq!(operation("tool_call", "2xx"), Some(1));
}

fn check_backend(snapshot: &Snapshot, web_requests: u64) {
    let backend = |kind: &str, name: &str, verb: &str| {
        value(
            snapshot,
            "stash.backend.requests",
            &[
                ("stash.source.kind", kind),
                ("stash.source.name", name),
                ("stash.source.operation", verb),
                ("stash.response.class", "2xx"),
            ],
        )
    };
    assert_eq!(
        backend("gateway.web-search", "web", "WebSearch"),
        Some(web_requests),
        "one count for each request that left; the name is the tool"
    );
    assert_eq!(backend("mcp", "issues", "search_issues"), Some(1));
    assert_eq!(
        backend("mcp", "issues", "initialize"),
        None,
        "the handshake of the start is outside any call"
    );
}

fn check_content(snapshot: &Snapshot, ran: &Ran) {
    let content = |metric: &str, name: &str, kind: &str| {
        value(
            snapshot,
            metric,
            &[("stash.operation", name), ("stash.source.kind", kind)],
        )
    };
    let hit = &ran.found[0].hits[0];
    let retrieved = content("stash.content.retrieved", "search", "gateway.web-search").unwrap();
    let surfaced = content("stash.content.surfaced", "search", "gateway.web-search").unwrap();
    assert!(retrieved > 0);
    assert_eq!(surfaced, hit.preview.len() as u64);
    assert_eq!(
        decimal(
            snapshot,
            "stash.content.estimated_tokens_deferred",
            &[
                ("stash.operation", "search"),
                ("stash.source.kind", "gateway.web-search"),
            ]
        )
        .unwrap_or(0.0),
        retrieved.saturating_sub(surfaced) as f64 / 4.0
    );
    assert_eq!(
        content("stash.content.retrieved", "tool_call", "mcp"),
        Some(7),
        "the bytes of content/1.txt; call_metadata.json is not counted"
    );
    assert_eq!(
        content("stash.content.surfaced", "tool_call", "mcp"),
        Some(ran.called.shown.len() as u64),
        "what `tool call` prints"
    );
}

mod where_the_snapshots_go {
    use super::*;
    use crate::telemetry::{destinations, traces};
    use crate::test_config::{config, memory};
    use stash_telemetry::Destination;

    fn with_export(keys: &str) -> stash_config::MountConfig {
        config(
            "",
            &[
                memory("memory", ""),
                format!("[telemetry.export]\n{keys}\n"),
            ],
        )
    }

    fn home() -> StashHome {
        StashHome::new(scratch("destinations").join("home")).unwrap()
    }

    #[test]
    fn a_mount_with_no_export_writes_its_file_only() {
        let destinations = destinations(&home(), "team", &config("", &[memory("memory", "")]));

        assert!(matches!(destinations.as_slice(), [Destination::File(path)]
            if path.ends_with("mounts/team/metrics/metrics.jsonl")));
    }

    #[test]
    fn the_secret_is_read_from_the_environment_and_goes_in_the_header() {
        // SAFETY: only this test reads this variable.
        unsafe { std::env::set_var("STASH_TEST_EXPORT_TOKEN", "tok-1") };
        let config = with_export(
            "endpoint = \"https://c.example\"\ntimeout_seconds = 7\n\
             auth = { bearer = { env = \"STASH_TEST_EXPORT_TOKEN\" } }",
        );

        let destinations = destinations(&home(), "team", &config);

        let [Destination::File(_), Destination::Otlp(export)] = destinations.as_slice() else {
            panic!("a file and a collector: {destinations:?}");
        };
        assert_eq!(export.endpoint, "https://c.example");
        assert_eq!(export.timeout, Duration::from_secs(7));
        let (name, credential) = export.header.as_ref().unwrap();
        assert_eq!(name, "authorization");
        assert_eq!(credential.read().unwrap(), "Bearer tok-1");
        assert!(!format!("{destinations:?}").contains("tok-1"));
    }

    #[test]
    fn a_variable_that_is_not_set_keeps_the_collector_and_each_read_of_its_credential_fails() {
        let config = with_export(
            "endpoint = \"https://c.example\"\n\
             auth = { header = { name = \"x-api-key\", env = \"STASH_TEST_EXPORT_UNSET\" } }",
        );

        let destinations = destinations(&home(), "team", &config);

        let [Destination::File(_), Destination::Otlp(export)] = destinations.as_slice() else {
            panic!("a file and a collector: {destinations:?}");
        };
        let (_, credential) = export.header.as_ref().unwrap();
        assert!(credential.read().is_err());
    }

    #[test]
    fn a_credential_in_a_file_is_read_again_at_each_read() {
        let file = std::env::temp_dir().join(format!("stash-otlp-{}", std::process::id()));
        std::fs::write(&file, "first\n").unwrap();
        let config = with_export(&format!(
            "endpoint = \"https://c.example\"\nauth = {{ bearer = {{ file = \"{}\" }} }}",
            file.display()
        ));

        let destinations = destinations(&home(), "team", &config);

        let [_, Destination::Otlp(export)] = destinations.as_slice() else {
            panic!("a file and a collector: {destinations:?}");
        };
        let (_, credential) = export.header.as_ref().unwrap();
        assert_eq!(credential.read().unwrap(), "Bearer first");
        std::fs::write(&file, "second").unwrap();
        assert_eq!(credential.read().unwrap(), "Bearer second");
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn a_secret_that_ends_in_a_newline_is_trimmed_and_the_header_keeps_its_name() {
        // SAFETY: only this test reads this variable.
        unsafe { std::env::set_var("STASH_TEST_EXPORT_KEY", "key-1\n") };
        let config = with_export(
            "endpoint = \"https://c.example\"\n\
             auth = { header = { name = \"x-api-key\", env = \"STASH_TEST_EXPORT_KEY\" } }",
        );

        let destinations = destinations(&home(), "team", &config);

        let [_, Destination::Otlp(export)] = destinations.as_slice() else {
            panic!("a file and a collector: {destinations:?}");
        };
        let (name, credential) = export.header.as_ref().unwrap();
        assert_eq!(name, "x-api-key", "the name and the value are not swapped");
        assert_eq!(credential.read().unwrap(), "key-1");
    }

    #[test]
    fn a_telemetry_export_sends_the_metrics_and_the_traces_to_one_collector_with_one_credential() {
        // SAFETY: only this test reads this variable.
        unsafe { std::env::set_var("STASH_TEST_TELEMETRY_TOKEN", "tok-2") };
        let config = with_export(
            "endpoint = \"https://c.example\"\n\
             auth = { bearer = { env = \"STASH_TEST_TELEMETRY_TOKEN\" } }",
        );

        let destinations = destinations(&home(), "team", &config);
        let traces = traces(&config).unwrap();

        let [_, Destination::Otlp(metrics)] = destinations.as_slice() else {
            panic!("a file and a collector: {destinations:?}");
        };
        assert_eq!(metrics.endpoint, traces.endpoint);
        let (name, credential) = traces.header.as_ref().unwrap();
        assert_eq!(name, "authorization");
        assert_eq!(credential.read().unwrap(), "Bearer tok-2");
    }

    #[test]
    fn each_signal_goes_to_the_collector_only_when_the_signals_name_it() {
        let traces_only = with_export("endpoint = \"https://c.example\"\nsignals = [\"traces\"]");
        let metrics_only = with_export("endpoint = \"https://c.example\"\nsignals = [\"metrics\"]");

        assert!(matches!(
            destinations(&home(), "team", &traces_only).as_slice(),
            [Destination::File(_)]
        ));
        assert!(traces(&traces_only).is_some());
        assert_eq!(destinations(&home(), "team", &metrics_only).len(), 2);
        assert!(traces(&metrics_only).is_none());
    }

    #[test]
    fn a_collector_with_no_auth_gets_no_header() {
        let config = with_export("endpoint = \"https://c.example\"");

        let destinations = destinations(&home(), "team", &config);

        let [_, Destination::Otlp(export)] = destinations.as_slice() else {
            panic!("a file and a collector: {destinations:?}");
        };
        assert!(export.header.is_none());
    }
}

mod contract {
    use stash_backend::BackendErrorKind;
    use stash_telemetry::testing::{Snapshot, subscribe, value};
    use stash_telemetry::{Operation, Recorder, Recorders, fields, span_names};
    use tracing::info_span;

    /// The class that the contract gives each kind. The match has no catch-all, so
    /// a new kind does not compile until the table says its class.
    fn class(kind: BackendErrorKind) -> &'static str {
        match kind {
            BackendErrorKind::NotFound
            | BackendErrorKind::AccessDenied
            | BackendErrorKind::Validation
            | BackendErrorKind::Unsupported
            | BackendErrorKind::Rejected
            | BackendErrorKind::ResourceTooLarge
            | BackendErrorKind::Throttled => "4xx",
            BackendErrorKind::Unavailable
            | BackendErrorKind::Timeout
            | BackendErrorKind::Malformed
            | BackendErrorKind::Other => "5xx",
        }
    }

    const KINDS: [BackendErrorKind; 11] = [
        BackendErrorKind::NotFound,
        BackendErrorKind::AccessDenied,
        BackendErrorKind::Validation,
        BackendErrorKind::Unsupported,
        BackendErrorKind::Throttled,
        BackendErrorKind::Rejected,
        BackendErrorKind::ResourceTooLarge,
        BackendErrorKind::Unavailable,
        BackendErrorKind::Timeout,
        BackendErrorKind::Malformed,
        BackendErrorKind::Other,
    ];

    fn through_the_layer(body: impl FnOnce()) -> Snapshot {
        let recorders = Recorders::default();
        let (recorder, sink) = Recorder::in_memory_of("test", "team");
        recorders.insert("team", recorder.clone());
        let guard = subscribe(&recorders);
        body();
        drop(guard);
        recorder.snapshot(&sink).expect("a point")
    }

    #[test]
    fn every_kind_of_error_gets_the_class_of_the_contract_through_the_real_layer() {
        for kind in KINDS {
            let snapshot = through_the_layer(|| {
                let mount = info_span!("mount", stash.mount = "team");
                let _in = mount.enter();
                let operation = stash_backend::operation_span("search");
                stash_backend::finish(&operation, kind.label());
            });

            assert_eq!(
                value(
                    &snapshot,
                    "stash.operation.requests",
                    &[("stash.response.class", class(kind))]
                ),
                Some(1),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn the_names_that_the_emitters_make_are_the_names_that_the_layer_reads() {
        let (spans, _guard) = stash_backend::spans::capture();

        let operation = stash_backend::operation_span("tool_call");
        let api = stash_backend::api("ListMemoryRecords", async {});
        drop((operation, api));
        let observed = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(stash_backend::observed_request("A", async {
                Ok::<_, stash_backend::BackendError>(())
            }));
        observed.unwrap();

        let closed = spans.take();
        let names: Vec<_> = closed.iter().map(|span| span.name.as_str()).collect();
        for expected in [span_names::OPERATION, span_names::API, span_names::REQUEST] {
            assert!(names.contains(&expected), "{expected}: {names:?}");
        }
        let operation = closed
            .iter()
            .find(|span| span.name == span_names::OPERATION)
            .unwrap();
        assert!(operation.fields.contains_key(fields::OPERATION));
        assert_eq!(operation.field(fields::OPERATION), Some("tool_call"));
        let request = closed
            .iter()
            .find(|span| span.name == span_names::REQUEST)
            .unwrap();
        assert_eq!(request.field(fields::SOURCE_OPERATION), Some("A"));
    }

    #[test]
    fn every_operation_that_the_contract_names_is_read_from_an_operation_span() {
        for operation in [Operation::Search, Operation::ToolCall] {
            let snapshot = through_the_layer(|| {
                let mount = info_span!("mount", stash.mount = "team");
                let _in = mount.enter();
                let span = stash_backend::operation_span(operation.as_str());
                stash_backend::finish(&span, "ok");
            });

            assert_eq!(
                value(
                    &snapshot,
                    "stash.operation.requests",
                    &[("stash.operation", operation.as_str())]
                ),
                Some(1),
                "{operation:?}"
            );
        }
    }
}

mod tokens {
    use stash_telemetry::testing::decimal;
    use stash_telemetry::{Operation, Recorder, Source};

    use crate::telemetry::{Content, record};

    /// The estimate is made for each path of a search, on the same unit as
    /// `retrieved` and `surfaced`: a path that showed more than it retrieved
    /// defers nothing, and does not cancel the tokens of another path.
    #[test]
    fn the_estimate_of_deferred_tokens_is_made_for_each_path_and_not_for_the_call() {
        let (recorder, sink) = Recorder::in_memory_of("test", "team");
        let labels = [Source::new("agentcore-memory", "memory")];
        let path = |retrieved_bytes, surfaced_bytes| Content {
            source: 0,
            retrieved_bytes,
            surfaced_bytes,
        };

        record(
            &recorder,
            &labels,
            Operation::Search,
            &[path(0, 100), path(400, 100)],
        );

        let snapshot = recorder.snapshot(&sink).unwrap();
        assert_eq!(
            decimal(
                &snapshot,
                "stash.content.estimated_tokens_deferred",
                &[("stash.operation", "search")]
            ),
            Some(75.0),
            "(400 - 100) / 4 for path B and none for path A; one estimate for the call would give 50"
        );
    }
}

mod diagnostics {
    use stash_telemetry::Recorders;
    use stash_telemetry::testing::{lines_with, subscribe};
    use tracing::info_span;

    use crate::telemetry::MountTelemetry;

    fn lines_of(mount: &str) -> Vec<String> {
        lines_with(&format!("mount {mount:?} stops"))
    }

    async fn stopped_after(mount: &'static str, lose: Lose) -> Vec<String> {
        let recorders = Recorders::default();
        let telemetry = MountTelemetry::new(recorders.clone(), Vec::new());
        let recorder = telemetry.start(mount).await;
        // The line of the stop goes to this subscriber. Another test may install
        // the global subscriber first, and that one keeps no lines.
        let _watch = subscribe(&recorders);
        match lose {
            Lose::Nothing => {}
            // A request with no source label above it makes no point.
            Lose::Unlabelled => {
                let span = info_span!("mount", stash.mount = mount);
                drop(info_span!(parent: &span, "request", stash.outcome = "ok"));
            }
            // A request with no mount above it makes no point either.
            Lose::Unrouted => drop(info_span!("request", stash.outcome = "ok")),
        }
        telemetry.stop(mount, recorder).await;
        lines_of(mount)
    }

    #[derive(Clone, Copy)]
    enum Lose {
        Nothing,
        Unlabelled,
        Unrouted,
    }

    #[tokio::test]
    async fn a_stop_logs_one_line_with_the_totals_when_a_span_had_no_mount() {
        let lines = stopped_after("lost", Lose::Unrouted).await;

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("1 spans with no mount"), "{lines:?}");
        assert!(lines[0].contains("daemon totals"), "{lines:?}");
    }

    #[tokio::test]
    async fn a_stop_logs_nothing_when_no_span_was_lost_and_a_request_had_only_no_label() {
        assert!(stopped_after("clean", Lose::Nothing).await.is_empty());
        assert!(
            stopped_after("unlabelled", Lose::Unlabelled)
                .await
                .is_empty()
        );
    }
}

mod retirement {
    use stash_telemetry::testing::{parse_line, read_lines, scratch};
    use stash_telemetry::{Destination, Operation, Recorders, Source};

    use crate::telemetry::{Content, MountTelemetry, record};

    #[tokio::test]
    async fn a_search_that_ends_after_the_retirement_adds_nothing_to_the_last_snapshot() {
        let file = scratch("retired").join("metrics.jsonl");
        let telemetry =
            MountTelemetry::new(Recorders::default(), vec![Destination::File(file.clone())]);
        let recorder = telemetry.start("team").await;
        let labels = [Source::new("agentcore-memory", "memory")];
        let content = |bytes| Content {
            source: 0,
            retrieved_bytes: bytes,
            surfaced_bytes: 0,
        };
        record(&recorder, &labels, Operation::Search, &[content(7)]);

        telemetry.retire("team", &recorder);
        // The search ends while the mount stops.
        record(&recorder, &labels, Operation::Search, &[content(1000)]);
        telemetry.stop("team", recorder).await;

        let lines = read_lines(&file);
        let snapshot = parse_line(lines.last().unwrap());
        assert_eq!(
            stash_telemetry::testing::value(
                &snapshot,
                "stash.content.retrieved",
                &[("stash.operation", "search")]
            ),
            Some(7)
        );
    }
}
