use std::time::Duration;

use super::*;
use opentelemetry_proto::tonic::common::v1::{KeyValue, any_value};
use opentelemetry_proto::tonic::metrics::v1::{Metric, metric};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;

use crate::names::MAX_SERIES;
use crate::testing::{MemorySink, Snapshot, decimal, points, value};

fn source() -> Source {
    Source::new("agentcore-memory", "team")
}

fn recorder() -> (Recorder, MemorySink) {
    Recorder::in_memory()
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn one_of_each(recorder: &Recorder) {
    recorder.operation(Operation::Search, ResponseClass::Success, ms(40));
    recorder.backend(
        &source(),
        "RetrieveMemoryRecords",
        ResponseClass::Success,
        ms(30),
    );
    recorder.retrieved_bytes(Operation::Search, &source(), 4800);
    recorder.surfaced_bytes(Operation::Search, &source(), 2000);
    recorder.deferred(Operation::Search, &source(), 4800, 2000);
    recorder.agent_read_bytes(&source(), 900);
}

fn text(pair: &KeyValue) -> String {
    match pair.value.as_ref().and_then(|value| value.value.as_ref()) {
        Some(any_value::Value::StringValue(text)) => text.clone(),
        other => panic!("not a string: {other:?}"),
    }
}

fn metric_named<'a>(request: &'a Snapshot, name: &str) -> &'a Metric {
    request.resource_metrics[0].scope_metrics[0]
        .metrics
        .iter()
        .find(|metric| metric.name == name)
        .expect("the metric is in the snapshot")
}

fn snapshot(recorder: &Recorder, sink: &MemorySink) -> Snapshot {
    recorder.snapshot(sink).expect("a snapshot")
}

#[test]
fn the_resource_holds_the_service_the_version_and_the_mount_and_nothing_else() {
    let (recorder, sink) = Recorder::in_memory_of("9.9.9", "team");
    one_of_each(&recorder);

    let request = snapshot(&recorder, &sink);

    let resource = request.resource_metrics[0].resource.as_ref().unwrap();
    let mut pairs: Vec<(String, String)> = resource
        .attributes
        .iter()
        .map(|pair| (pair.key.clone(), text(pair)))
        .collect();
    pairs.sort();
    let expected = [
        ("service.name", "strands-stash"),
        ("service.version", "9.9.9"),
        ("stash.mount", "team"),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()));
    assert_eq!(pairs, expected);
    let scope = request.resource_metrics[0].scope_metrics[0]
        .scope
        .as_ref()
        .unwrap();
    assert_eq!(scope.name, "stash");
}

#[test]
fn the_eight_metrics_are_there_with_delta_temporality() {
    let (recorder, sink) = recorder();
    one_of_each(&recorder);

    let request = snapshot(&recorder, &sink);

    let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
    let mut names: Vec<&str> = metrics.iter().map(|metric| metric.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "stash.backend.duration",
            "stash.backend.requests",
            "stash.content.agent_read",
            "stash.content.estimated_tokens_deferred",
            "stash.content.retrieved",
            "stash.content.surfaced",
            "stash.operation.duration",
            "stash.operation.requests",
        ]
    );
    for metric in metrics {
        let temporality = match &metric.data {
            Some(metric::Data::Sum(sum)) => sum.aggregation_temporality,
            Some(metric::Data::Histogram(histogram)) => histogram.aggregation_temporality,
            other => panic!("{other:?}"),
        };
        assert_eq!(temporality, 1, "{} is delta", metric.name);
    }
}

#[test]
fn a_duration_on_a_bound_is_in_the_bucket_of_that_bound() {
    let (recorder, sink) = recorder();
    let class = ResponseClass::Success;
    recorder.operation(Operation::Search, class, ms(5));
    recorder.operation(Operation::ToolCall, class, Duration::from_secs(60));
    recorder.operation(
        Operation::ToolCall,
        ResponseClass::ClientError,
        Duration::from_secs(61),
    );

    let request = snapshot(&recorder, &sink);

    let Some(metric::Data::Histogram(histogram)) =
        &metric_named(&request, "stash.operation.duration").data
    else {
        panic!("a histogram");
    };
    let buckets = |operation: &str, class: &str| {
        let point = histogram
            .data_points
            .iter()
            .find(|point| {
                let has = |key: &str, wanted: &str| {
                    point
                        .attributes
                        .iter()
                        .any(|pair| pair.key == key && text(pair) == wanted)
                };
                has("stash.operation", operation) && has("stash.response.class", class)
            })
            .unwrap();
        point.bucket_counts.iter().position(|count| *count == 1)
    };
    assert_eq!(histogram.data_points[0].explicit_bounds, DURATION_BOUNDS);
    assert_eq!(
        buckets("search", "2xx"),
        Some(0),
        "5 ms is in the first bucket"
    );
    assert_eq!(
        buckets("tool_call", "2xx"),
        Some(15),
        "60 s is in the last bounded one"
    );
    assert_eq!(
        buckets("tool_call", "4xx"),
        Some(16),
        "61 s is above the last bound"
    );
}

#[test]
fn the_classes_of_an_operation_are_counted_apart() {
    let (recorder, sink) = recorder();
    for class in [
        ResponseClass::Success,
        ResponseClass::ClientError,
        ResponseClass::ClientError,
        ResponseClass::ServerError,
    ] {
        recorder.operation(Operation::ToolCall, class, ms(1));
    }

    let request = snapshot(&recorder, &sink);

    let count = |class: &str| {
        value(
            &request,
            "stash.operation.requests",
            &[
                ("stash.operation", "tool_call"),
                ("stash.response.class", class),
            ],
        )
    };
    assert_eq!(
        (count("2xx"), count("4xx"), count("5xx")),
        (Some(1), Some(2), Some(1))
    );
}

#[test]
fn the_256th_series_is_named_and_the_rest_fold_into_one_overflow_series() {
    let (recorder, sink) = recorder();
    for index in 0..300 {
        let source = Source::new("kind", &format!("source-{index:03}"));
        recorder.backend(&source, "list", ResponseClass::Success, ms(1));
    }

    let request = snapshot(&recorder, &sink);

    let found = points(&request, "stash.backend.requests");
    assert_eq!(found.len(), MAX_SERIES + 1);
    let (overflow_attributes, overflow_value) = found
        .iter()
        .find(|(attributes, _)| attributes.contains_key("otel.metric.overflow"))
        .unwrap();
    assert_eq!(overflow_value, &44, "the calls past the limit");
    assert_eq!(
        overflow_attributes.iter().collect::<Vec<_>>(),
        [(&"otel.metric.overflow".to_owned(), &"true".to_owned())],
        "the overflow point has the one attribute"
    );
    assert_eq!(found.iter().map(|(_, count)| count).sum::<u64>(), 300);
}

#[test]
fn content_of_zero_bytes_records_nothing() {
    let (recorder, sink) = recorder();
    recorder.retrieved_bytes(Operation::Search, &source(), 0);
    recorder.surfaced_bytes(Operation::Search, &source(), 0);
    recorder.agent_read_bytes(&source(), 0);

    assert!(recorder.snapshot(&sink).is_none());
}

#[test]
fn content_is_counted_by_operation_and_source() {
    let (recorder, sink) = recorder();
    recorder.retrieved_bytes(Operation::Search, &source(), 10);
    recorder.retrieved_bytes(Operation::Search, &source(), 5);
    recorder.retrieved_bytes(Operation::ToolCall, &source(), 7);
    recorder.surfaced_bytes(Operation::Search, &source(), 3);

    let request = snapshot(&recorder, &sink);

    let by = |metric: &str, operation: &str| {
        value(
            &request,
            metric,
            &[
                ("stash.operation", operation),
                ("stash.source.name", "team"),
            ],
        )
    };
    assert_eq!(by("stash.content.retrieved", "search"), Some(15));
    assert_eq!(by("stash.content.retrieved", "tool_call"), Some(7));
    assert_eq!(by("stash.content.surfaced", "search"), Some(3));
    assert_eq!(by("stash.content.surfaced", "tool_call"), None);
}

#[test]
fn the_estimate_of_tokens_is_the_bytes_that_were_kept_back_divided_by_four() {
    let (recorder, sink) = recorder();
    recorder.deferred(Operation::Search, &source(), 10, 3);
    recorder.deferred(Operation::Search, &source(), 5, 1);
    recorder.deferred(Operation::ToolCall, &source(), 2, 1);

    let request = snapshot(&recorder, &sink);

    let by = |operation: &str| {
        decimal(
            &request,
            "stash.content.estimated_tokens_deferred",
            &[
                ("stash.operation", operation),
                ("stash.source.name", "team"),
            ],
        )
    };
    assert_eq!(by("search"), Some(2.75), "(7 + 4) / 4, with no rounding");
    assert_eq!(by("tool_call"), Some(0.25));
    let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
    assert_eq!(metric.unit, "{token}");
}

#[test]
fn one_content_call_records_the_bytes_taken_the_bytes_shown_and_the_estimate() {
    let (recorder, sink) = recorder();

    recorder.content(Operation::ToolCall, &source(), 2006, 150);

    let request = snapshot(&recorder, &sink);
    let wanted = [
        ("stash.operation", "tool_call"),
        ("stash.source.name", "team"),
    ];
    assert_eq!(
        value(&request, "stash.content.retrieved", &wanted),
        Some(2006)
    );
    assert_eq!(
        value(&request, "stash.content.surfaced", &wanted),
        Some(150)
    );
    assert_eq!(
        decimal(&request, "stash.content.estimated_tokens_deferred", &wanted),
        Some(464.0),
        "(2006 - 150) / 4"
    );
}

#[test]
fn nothing_is_estimated_when_the_answer_shows_all_that_the_source_returned() {
    let (recorder, sink) = recorder();
    recorder.deferred(Operation::Search, &source(), 10, 10);
    recorder.deferred(Operation::Search, &source(), 4, 9);
    recorder.deferred(Operation::Search, &source(), 0, 0);

    assert!(
        recorder.snapshot(&sink).is_none(),
        "a surfaced figure past the retrieved one is not a negative estimate"
    );
}

#[test]
fn the_estimate_of_a_recorder_that_is_off_is_dropped() {
    let recorder = Recorder::default();

    recorder.deferred(Operation::Search, &source(), 100, 1);
    assert!(recorder.stop());
}

#[test]
fn a_recorder_that_is_off_records_nothing_and_stops_at_once() {
    let off = Recorder::default();

    off.operation(Operation::Search, ResponseClass::Success, ms(1));
    off.backend(&source(), "list", ResponseClass::Success, ms(1));
    off.retrieved_bytes(Operation::Search, &source(), 9);

    assert!(off.stop());
}

#[test]
fn a_stop_writes_the_last_snapshot_before_the_first_interval_ends() {
    let (recorder, sink) = recorder();
    recorder.operation(Operation::Search, ResponseClass::Success, ms(1));

    assert!(recorder.stop());

    assert_eq!(sink.take().len(), 1);
}

#[test]
fn a_call_after_the_stop_is_dropped_and_a_second_stop_is_quiet() {
    let (recorder, sink) = recorder();
    assert!(recorder.stop());

    recorder.operation(Operation::Search, ResponseClass::Success, ms(1));
    recorder.backend(&source(), "list", ResponseClass::Success, ms(1));

    assert!(recorder.stop(), "a second stop is not an error");
    assert!(sink.take().is_empty());
}

/// An exporter that does not return for a time.
#[derive(Debug)]
struct Blocked(Duration);

impl PushMetricExporter for Blocked {
    async fn export(&self, _metrics: &ResourceMetrics) -> OTelSdkResult {
        std::thread::sleep(self.0);
        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Delta
    }
}

#[test]
fn a_stop_ends_at_its_limit_when_an_exporter_does_not_return() {
    // The spans wait behind the metrics, so they must share the one limit.
    let recorder = Recorder::with_exporter("test", "test", Blocked(Duration::from_secs(8)))
        .with_spans(
            "test",
            "test",
            opentelemetry_sdk::trace::InMemorySpanExporter::default(),
        );
    recorder.operation(Operation::Search, ResponseClass::Success, ms(1));
    let began = std::time::Instant::now();

    let finished = recorder.stop();

    assert!(!finished, "the last snapshot is not confirmed");
    let waited = began.elapsed();
    assert!(waited >= STOP_LIMIT, "{waited:?}");
    assert!(waited < STOP_LIMIT + Duration::from_secs(2), "{waited:?}");
}

#[test]
fn a_recorder_that_is_dropped_without_a_stop_does_not_wait_for_the_flush() {
    let recorder = Recorder::with_exporter("test", "test", Blocked(Duration::from_secs(8)));
    recorder.operation(Operation::Search, ResponseClass::Success, ms(1));
    let began = std::time::Instant::now();

    drop(recorder);

    // The SDK flushes the last snapshot when its last handle goes. That must
    // not hold the thread that drops the recorder, for example a worker of the
    // async runtime of the daemon.
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "{:?}",
        began.elapsed()
    );
}

#[test]
fn a_retired_recorder_adds_no_point_in_any_clone_and_keeps_what_it_had() {
    let (recorder, sink) = recorder();
    let clone = recorder.clone();
    recorder.retrieved_bytes(Operation::Search, &source(), 4);

    clone.retire();
    recorder.retrieved_bytes(Operation::Search, &source(), 100);
    recorder.operation(Operation::Search, ResponseClass::Success, ms(1));
    recorder.backend(&source(), "Api", ResponseClass::Success, ms(1));
    recorder.deferred(Operation::Search, &source(), 100, 0);

    let request = snapshot(&recorder, &sink);
    assert_eq!(
        value(&request, "stash.content.retrieved", &[]),
        Some(4),
        "only what came before the retirement"
    );
    for absent in [
        "stash.operation.requests",
        "stash.backend.requests",
        "stash.content.estimated_tokens_deferred",
    ] {
        assert_eq!(value(&request, absent, &[]), None, "{absent}");
    }
}

#[test]
fn each_read_is_counted_by_source_with_no_operation() {
    let (recorder, sink) = recorder();
    let other = Source::new("local", "notes");
    recorder.agent_read_bytes(&source(), 10);
    recorder.agent_read_bytes(&source(), 10);
    recorder.agent_read_bytes(&other, 4);

    let request = snapshot(&recorder, &sink);

    let points = points(&request, "stash.content.agent_read");
    let by = |name: &str| {
        value(
            &request,
            "stash.content.agent_read",
            &[("stash.source.name", name)],
        )
    };
    assert_eq!(by("team"), Some(20), "a second read of a file counts again");
    assert_eq!(by("notes"), Some(4));
    assert!(
        points
            .iter()
            .all(|(attributes, _)| !attributes.contains_key("stash.operation")),
        "{points:?}"
    );
}
