use std::io::Read as _;

use opentelemetry::trace::{SpanId, SpanKind, Status};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use prost::Message as _;
use tracing::field::Empty;
use tracing::info_span;
use tracing_subscriber::prelude::*;

use super::*;
use crate::recorder::Recorder;

/// Installs a subscriber that holds only the traces layer of `recorders`.
pub(crate) fn subscribe(recorders: &Recorders) -> tracing::subscriber::DefaultGuard {
    tracing::subscriber::set_default(tracing_subscriber::registry().with(traces_layer(recorders)))
}

/// A recorder of `mount` that the layer can find, whose spans go to the
/// exporter that it returns.
fn serving(recorders: &Recorders, mount: &str) -> (Recorder, InMemorySpanExporter) {
    let spans = InMemorySpanExporter::default();
    let (recorder, _metrics) = Recorder::in_memory_of("test", mount);
    let recorder = recorder.with_spans("test", mount, spans.clone());
    recorders.insert(mount, recorder.clone());
    (recorder, spans)
}

fn finished(recorder: &Recorder, spans: &InMemorySpanExporter) -> Vec<SpanData> {
    recorder.flush();
    spans.get_finished_spans().unwrap()
}

fn named<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    spans
        .iter()
        .find(|span| span.name == name)
        .unwrap_or_else(|| panic!("no {name} span in {spans:?}"))
}

fn keys(span: &SpanData) -> Vec<&str> {
    let mut keys: Vec<_> = span.attributes.iter().map(|kv| kv.key.as_str()).collect();
    keys.sort_unstable();
    keys
}

/// One search of mount `mount`: an operation, a call to a source, and one
/// request that ends with `outcome`.
pub(crate) fn one_search(mount: &str, outcome: &str) {
    let mount = info_span!("mount", stash.mount = mount);
    let _mount = mount.enter();
    let operation = info_span!(
        "operation",
        stash.operation = "search",
        stash.outcome = Empty
    );
    {
        let _operation = operation.enter();
        let call = info_span!(
            "call",
            stash.source.kind = "agentcore-memory",
            stash.source.name = "team-memory"
        );
        let _call = call.enter();
        let request = info_span!(
            "request",
            stash.source.operation = "RetrieveMemoryRecords",
            stash.outcome = Empty
        );
        request.record("stash.outcome", outcome);
    }
    operation.record("stash.outcome", "ok");
}

#[test]
fn the_spans_of_one_operation_are_one_trace_and_the_mount_span_is_not_exported() {
    let recorders = Recorders::default();
    let (recorder, spans) = serving(&recorders, "team");
    let _guard = subscribe(&recorders);

    one_search("team", "ok");

    let spans = finished(&recorder, &spans);
    let mut names: Vec<_> = spans.iter().map(|span| span.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(names, ["call", "operation", "request"]);
    let (operation, call, request) = (
        named(&spans, "operation"),
        named(&spans, "call"),
        named(&spans, "request"),
    );
    let trace = operation.span_context.trace_id();
    assert!(
        spans
            .iter()
            .all(|span| span.span_context.trace_id() == trace)
    );
    assert_eq!(
        operation.parent_span_id,
        SpanId::INVALID,
        "the root of its trace"
    );
    assert_eq!(call.parent_span_id, operation.span_context.span_id());
    assert_eq!(request.parent_span_id, call.span_context.span_id());
    assert_eq!(request.span_kind, SpanKind::Client);
    assert_eq!(operation.span_kind, SpanKind::Internal);
    for span in &spans {
        assert_eq!(
            text(&span.attributes, fields::MOUNT).as_deref(),
            Some("team")
        );
        assert_eq!(span.status, Status::Unset);
    }
    assert_eq!(
        keys(request),
        ["stash.mount", "stash.outcome", "stash.source.operation"]
    );
    assert_eq!(
        keys(call),
        ["stash.mount", "stash.source.kind", "stash.source.name"]
    );
}

#[test]
fn a_span_keeps_only_the_exported_fields_and_no_event_and_its_first_outcome_names_the_error() {
    let recorders = Recorders::default();
    let (recorder, spans) = serving(&recorders, "team");
    let _guard = subscribe(&recorders);

    {
        let mount = info_span!("mount", stash.mount = "team");
        let _mount = mount.enter();
        let operation = info_span!(
            "operation",
            stash.operation = "search",
            stash.query = "the text of the agent",
            stash.outcome = Empty
        );
        let _operation = operation.enter();
        tracing::info!("read /home/me/secret.md");
        operation.record("stash.outcome", "throttled");
        operation.record("stash.outcome", "other");
    }

    let spans = finished(&recorder, &spans);
    let [operation] = spans.as_slice() else {
        panic!("one span: {spans:?}")
    };
    assert_eq!(
        keys(operation),
        ["stash.mount", "stash.operation", "stash.outcome"]
    );
    assert_eq!(
        text(&operation.attributes, fields::OUTCOME).as_deref(),
        Some("throttled")
    );
    assert_eq!(operation.status, Status::error("throttled"));
    assert_eq!(operation.events.len(), 0);
}

#[test]
fn each_mount_gets_only_its_own_spans_and_a_span_of_no_mount_or_a_retired_one_goes_nowhere() {
    let recorders = Recorders::default();
    let (team, team_spans) = serving(&recorders, "team");
    let (solo, solo_spans) = serving(&recorders, "solo");
    let _guard = subscribe(&recorders);

    one_search("team", "ok");
    one_search("solo", "timeout");
    one_search("solo", "ok");
    team.retire();
    one_search("team", "ok");
    // A span with no `mount` span above it goes nowhere.
    drop(info_span!(
        "operation",
        stash.operation = "search",
        stash.outcome = "ok"
    ));

    let team_spans = finished(&team, &team_spans);
    let solo_spans = finished(&solo, &solo_spans);
    assert_eq!(team_spans.len(), 3);
    assert_eq!(solo_spans.len(), 6);
    assert!(
        solo_spans
            .iter()
            .all(|span| text(&span.attributes, fields::MOUNT).as_deref() == Some("solo"))
    );
}

#[test]
fn work_outside_an_operation_is_a_trace_of_its_own_a_dropped_request_is_an_error_and_an_unsent_one_is_not()
 {
    let recorders = Recorders::default();
    let (recorder, spans) = serving(&recorders, "team");
    let _guard = subscribe(&recorders);

    {
        let mount = info_span!("mount", stash.mount = "team");
        let _mount = mount.enter();
        let call = info_span!("call", stash.source.kind = "agentcore-memory");
        let _call = call.enter();
        drop(info_span!(
            "request",
            stash.source.operation = "ListMemoryRecords",
            stash.outcome = Empty
        ));
        drop(info_span!(
            "request",
            stash.source.operation = "CreateEvent",
            stash.outcome = "unsent"
        ));
    }

    let spans = finished(&recorder, &spans);
    let status = |api: &str| {
        let request = spans
            .iter()
            .find(|span| text(&span.attributes, fields::SOURCE_OPERATION).as_deref() == Some(api))
            .unwrap();
        request.status.clone()
    };
    assert_eq!(named(&spans, "call").parent_span_id, SpanId::INVALID);
    assert_eq!(status("ListMemoryRecords"), Status::error("dropped"));
    assert_eq!(status("CreateEvent"), Status::Unset);
}

#[test]
fn the_layer_makes_spans_only_while_a_recorder_in_the_map_exports_them() {
    use opentelemetry::trace::TraceContextExt as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    let recorders = Recorders::default();
    let (metrics_only, _metrics) = Recorder::in_memory_of("test", "solo");
    recorders.insert("solo", metrics_only);
    let _guard = subscribe(&recorders);
    let made = || {
        let mount = info_span!("mount", stash.mount = "solo");
        let _mount = mount.enter();
        let operation = info_span!("operation", stash.operation = "search");
        operation.context().span().span_context().is_valid()
    };
    assert!(!made(), "no recorder exports spans");

    let (team, _spans) = serving(&recorders, "team");
    assert!(made());

    recorders.remove("team", &team);
    assert!(!made());
}

/// The request that the stub saw, as the OTLP message that it holds.
pub(crate) fn decoded(body: &[u8]) -> ExportTraceServiceRequest {
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(body)
        .read_to_end(&mut plain)
        .unwrap();
    ExportTraceServiceRequest::decode(plain.as_slice()).unwrap()
}
