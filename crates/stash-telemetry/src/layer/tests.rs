use tracing::{Span, info_span};
use tracing_subscriber::prelude::*;

use super::*;
use crate::names::metric_names;
use crate::testing::{MemorySink, Snapshot, points, value};

/// Runs `body` with a subscriber that holds only the metrics layer.
fn with_layer<T>(recorders: &Recorders, body: impl FnOnce() -> T) -> T {
    let _guard = crate::testing::subscribe(recorders);
    body()
}

fn serving(recorders: &Recorders, mount: &str) -> (Recorder, MemorySink) {
    let (recorder, sink) = Recorder::in_memory_of("test", mount);
    recorders.insert(mount, recorder.clone());
    (recorder, sink)
}

fn mount_span(mount: &str) -> Span {
    info_span!("mount", stash.mount = mount)
}

fn call_span(parent: &Span, name: &str) -> Span {
    info_span!(
        parent: parent,
        "call",
        stash.source.kind = "agentcore-memory",
        stash.source.name = name,
    )
}

/// A request to the API `RetrieveMemoryRecords`.
fn request_span(parent: &Span) -> Span {
    request_to(parent, "RetrieveMemoryRecords")
}

fn request_to(parent: &Span, api: &str) -> Span {
    info_span!(
        parent: parent,
        "request",
        stash.source.operation = api,
        stash.outcome = tracing::field::Empty
    )
}

fn finish(span: &Span, outcome: &str) {
    span.record("stash.outcome", outcome);
}

fn backend_value(snapshot: &Snapshot, wanted: &[(&str, &str)]) -> Option<u64> {
    value(snapshot, "stash.backend.requests", wanted)
}

#[test]
fn a_closed_request_becomes_a_backend_point_of_the_source_of_its_call() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let call = call_span(&mount, "notes");
        let request = request_span(&call);
        finish(&request, "ok");
    });

    let snapshot = recorder.snapshot(&sink).unwrap();
    assert_eq!(
        backend_value(
            &snapshot,
            &[
                ("stash.source.kind", "agentcore-memory"),
                ("stash.source.name", "notes"),
                ("stash.source.operation", "RetrieveMemoryRecords"),
                ("stash.response.class", "2xx"),
            ]
        ),
        Some(1)
    );
    assert_eq!(value(&snapshot, "stash.backend.duration", &[]), Some(1));
}

#[test]
fn an_outcome_gives_the_class_of_the_table() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");
    let table = [
        ("ok", "2xx"),
        ("not_found", "4xx"),
        ("access_denied", "4xx"),
        ("validation", "4xx"),
        ("unsupported", "4xx"),
        ("throttled", "4xx"),
        ("rejected", "4xx"),
        ("resource_too_large", "4xx"),
        ("unavailable", "5xx"),
        ("timeout", "5xx"),
        ("malformed", "5xx"),
        ("other", "5xx"),
        ("a label nobody knows", "5xx"),
    ];

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let call = call_span(&mount, "notes");
        for (outcome, _) in table {
            finish(&request_span(&call), outcome);
        }
    });

    let snapshot = recorder.snapshot(&sink).unwrap();
    for class in ["2xx", "4xx", "5xx"] {
        let expected = table.iter().filter(|(_, c)| *c == class).count() as u64;
        assert_eq!(
            backend_value(&snapshot, &[("stash.response.class", class)]),
            Some(expected),
            "{class}"
        );
    }
}

#[test]
fn a_closed_operation_becomes_an_operation_point() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let operation = info_span!(
            parent: &mount,
            "operation",
            stash.operation = "tool_call",
            stash.outcome = tracing::field::Empty,
        );
        finish(&operation, "validation");
    });

    let snapshot = recorder.snapshot(&sink).unwrap();
    assert_eq!(
        value(
            &snapshot,
            "stash.operation.requests",
            &[
                ("stash.operation", "tool_call"),
                ("stash.response.class", "4xx")
            ]
        ),
        Some(1)
    );
}

#[test]
fn each_mount_records_into_its_own_recorder() {
    let recorders = Recorders::default();
    let (team, team_sink) = serving(&recorders, "team");
    let (mine, mine_sink) = serving(&recorders, "mine");

    with_layer(&recorders, || {
        for (mount, count) in [("team", 2), ("mine", 1)] {
            let mount = mount_span(mount);
            let call = call_span(&mount, "notes");
            for _ in 0..count {
                finish(&request_span(&call), "ok");
            }
        }
    });

    let total = |recorder: &Recorder, sink: &MemorySink| {
        let snapshot = recorder.snapshot(sink).unwrap();
        points(&snapshot, "stash.backend.requests")
            .iter()
            .map(|(_, count)| count)
            .sum::<u64>()
    };
    assert_eq!(total(&team, &team_sink), 2);
    assert_eq!(total(&mine, &mine_sink), 1);
}

#[tokio::test]
async fn a_task_spawned_without_the_mount_span_is_counted_as_unrouted() {
    use tracing::Instrument;
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");
    let subscriber = tracing_subscriber::registry().with(metrics_layer(&recorders));
    let _guard = tracing::subscriber::set_default(subscriber);

    async {
        let call = call_span(&Span::current(), "notes");
        let lost = tokio::spawn(async move {
            finish(&request_span(&Span::current()), "ok");
        });
        lost.await.unwrap();
        let kept = tokio::spawn(
            async move {
                let request = request_span(&call);
                finish(&request, "ok");
            }
            .in_current_span(),
        );
        kept.await.unwrap();
    }
    .instrument(mount_span("team"))
    .await;

    assert_eq!(recorders.unrouted(), 1, "the spawn without the span");
    let snapshot = recorder.snapshot(&sink).unwrap();
    assert_eq!(
        backend_value(&snapshot, &[("stash.response.class", "2xx")]),
        Some(1),
        "the spawn with the span still records"
    );
}

#[test]
fn a_request_dropped_before_it_ended_is_a_5xx_and_is_counted_apart() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let call = call_span(&mount, "notes");
        drop(request_span(&call));
    });

    assert_eq!(recorders.dropped(), 1);
    let snapshot = recorder.snapshot(&sink).unwrap();
    assert_eq!(
        backend_value(&snapshot, &[("stash.response.class", "5xx")]),
        Some(1)
    );
}

#[test]
fn an_operation_dropped_before_it_ended_is_a_5xx() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        drop(info_span!(
            parent: &mount,
            "operation",
            stash.operation = "search",
            stash.outcome = tracing::field::Empty
        ));
    });

    let snapshot = recorder.snapshot(&sink).unwrap();
    assert_eq!(
        value(
            &snapshot,
            "stash.operation.requests",
            &[
                ("stash.operation", "search"),
                ("stash.response.class", "5xx")
            ]
        ),
        Some(1)
    );
}

#[test]
fn a_request_with_no_call_above_it_is_counted_as_unlabelled() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        finish(&request_span(&mount), "ok");
    });

    assert_eq!(recorders.unlabelled(), 1);
    assert_eq!(recorders.unrouted(), 0);
    assert!(recorder.snapshot(&sink).is_none());
}

#[test]
fn a_request_that_a_stop_dropped_records_nothing_and_counts_nothing() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");
    recorders.remove("team", &recorder);

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let call = call_span(&mount, "notes");
        finish(&request_span(&call), "ok");
        drop(request_span(&call));
    });

    assert_eq!(recorders.unrouted() + recorders.dropped(), 0);
    assert!(recorder.snapshot(&sink).is_none());
}

#[test]
fn a_span_of_another_name_is_ignored() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        drop(info_span!(parent: &mount, "invoke", rpc.service = "x"));
    });

    assert_eq!(recorders.unrouted() + recorders.dropped(), 0);
    assert!(recorder.snapshot(&sink).is_none());
}

#[test]
fn a_span_of_a_library_with_one_of_our_names_is_ignored() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let request = info_span!(target: "hyper_util::client", parent: &mount, "request");
        finish(&request, "ok");
    });

    assert_eq!(
        recorders.unrouted() + recorders.dropped() + recorders.unlabelled(),
        0
    );
    assert!(recorder.snapshot(&sink).is_none());
}

#[test]
fn the_first_outcome_of_a_span_stays() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let operation = info_span!(
            parent: &mount,
            "operation",
            stash.operation = "search",
            stash.outcome = tracing::field::Empty
        );
        finish(&operation, "unavailable");
        finish(&operation, "ok");
    });

    let snapshot = recorder.snapshot(&sink).unwrap();
    assert_eq!(
        value(
            &snapshot,
            "stash.operation.requests",
            &[("stash.response.class", "5xx")]
        ),
        Some(1)
    );
}

#[test]
fn the_api_of_a_request_is_its_own_or_that_of_the_api_span_above_it() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let call = call_span(&mount, "notes");
        let handshake = info_span!(parent: &call, "api", stash.source.operation = "initialize");
        let own = info_span!(
            parent: &handshake,
            "request",
            stash.source.operation = "tools/list",
            stash.outcome = tracing::field::Empty
        );
        finish(&own, "ok");
        let shared =
            info_span!(parent: &handshake, "request", stash.outcome = tracing::field::Empty);
        finish(&shared, "ok");
    });

    let snapshot = recorder.snapshot(&sink).unwrap();
    for api in ["tools/list", "initialize"] {
        assert_eq!(
            backend_value(&snapshot, &[("stash.source.operation", api)]),
            Some(1),
            "{api}"
        );
    }
}

#[test]
fn a_request_with_no_api_is_counted_as_unlabelled_and_not_as_the_verb_of_its_call() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let call = call_span(&mount, "notes");
        let request = info_span!(parent: &call, "request", stash.outcome = tracing::field::Empty);
        finish(&request, "ok");
    });

    assert_eq!(recorders.unlabelled(), 1);
    assert!(recorder.snapshot(&sink).is_none());
}

/// Once a metric holds 256 series in an interval, a new series goes into one
/// more series, with the attribute `otel.metric.overflow`, whichever source it
/// belongs to. The total stays right. So a server with many tool names costs
/// its own detail and can also hide a series of another source in that interval.
#[test]
fn three_hundred_tool_names_fill_the_series_and_the_next_source_folds_into_the_overflow() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let busy = call_span(&mount, "busy");
        for tool in 0..300 {
            finish(&request_to(&busy, &format!("tool-{tool}")), "ok");
        }
        let quiet = call_span(&mount, "quiet");
        finish(&request_to(&quiet, "ListMemoryRecords"), "ok");
    });

    let snapshot = recorder.snapshot(&sink).unwrap();
    let points = points(&snapshot, "stash.backend.requests");
    assert_eq!(points.len(), 257, "256 series and the overflow series");
    assert_eq!(points.iter().map(|(_, count)| count).sum::<u64>(), 301);
    let folded: u64 = points
        .iter()
        .filter(|(attributes, _)| attributes.contains_key("otel.metric.overflow"))
        .map(|(_, count)| count)
        .sum();
    assert_eq!(folded, 45, "300 + 1 requests, 256 series kept");
    assert!(
        points.iter().all(|(attributes, _)| attributes
            .get("stash.source.name")
            .map(String::as_str)
            != Some("quiet")),
        "the series of the other source is one of those that fold"
    );
}

#[test]
fn a_dropped_span_that_records_no_point_is_not_counted_as_dropped() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        drop(request_span(&mount));
        drop(info_span!(
            parent: &mount,
            "operation",
            stash.operation = "not-an-operation",
            stash.outcome = tracing::field::Empty
        ));
    });

    assert_eq!(recorders.unlabelled(), 1);
    assert_eq!(recorders.dropped(), 0);
    assert!(recorder.snapshot(&sink).is_none());
}

#[test]
fn a_request_that_never_left_records_no_point_and_is_not_counted() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let call = call_span(&mount, "notes");
        finish(&request_span(&call), "unsent");
    });

    assert_eq!(
        recorders.unrouted() + recorders.unlabelled() + recorders.dropped(),
        0
    );
    assert!(recorder.snapshot(&sink).is_none());
}

#[test]
fn a_late_remove_of_an_old_recorder_does_not_take_away_the_recorder_of_the_new_mount() {
    let recorders = Recorders::default();
    let (old, _) = serving(&recorders, "team");
    recorders.remove("team", &old);
    let (new, new_sink) = serving(&recorders, "team");

    // The actor of the old mount ends late.
    recorders.remove("team", &old);

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let call = call_span(&mount, "notes");
        finish(&request_span(&call), "ok");
    });
    assert!(
        new.snapshot(&new_sink).is_some(),
        "the new mount still records"
    );
}

#[test]
fn the_first_span_with_no_mount_is_warned_once_and_the_others_only_counted() {
    crate::testing::keep_lines();
    let recorders = Recorders::default();

    with_layer(&recorders, || {
        for _ in 0..3 {
            let lost = info_span!("operation", stash.operation = "search");
            finish(&lost, "ok");
        }
    });

    assert_eq!(recorders.unrouted(), 3);
    assert_eq!(
        crate::testing::lines_with("`operation` span has no mount above it").len(),
        1,
        "one warning for the three spans of this Recorders"
    );
}

/// The class that the contract gives each kind of error. The match has no
/// catch-all, so a new kind does not compile until it has a class.
fn contract_class(kind: stash_backend::BackendErrorKind) -> &'static str {
    use stash_backend::BackendErrorKind as Kind;
    match kind {
        Kind::NotFound
        | Kind::AccessDenied
        | Kind::Validation
        | Kind::Unsupported
        | Kind::Rejected
        | Kind::ResourceTooLarge
        | Kind::Throttled => "4xx",
        Kind::Unavailable | Kind::Timeout | Kind::Malformed | Kind::Other => "5xx",
    }
}

/// Joins what the backend crate writes to what the layer reads: the names of the
/// spans and of the fields, the label of every kind of error, and the marker of a
/// request that never left. The two crates cannot see each other in the build, so
/// this test is where a drift fails.
#[test]
fn every_label_and_literal_of_the_backend_crate_is_read_by_the_layer() {
    use stash_backend::{BackendError, BackendErrorKind as Kind};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();

    for kind in Kind::ALL {
        let recorders = Recorders::default();
        let (recorder, sink) = serving(&recorders, "team");

        with_layer(&recorders, || {
            let mount = mount_span("team");
            let call = call_span(&mount, "notes");
            {
                let _in = call.enter();
                let _ = runtime.block_on(stash_backend::observed_request(
                    "ListMemoryRecords",
                    async { Err::<(), _>(BackendError::new(kind)) },
                ));
            }
            let _in = mount.enter();
            let operation = stash_backend::operation_span("search");
            let failed: stash_backend::Result<()> = Err(BackendError::new(kind));
            stash_backend::finish(&operation, stash_backend::outcome_of(&failed));
        });

        let snapshot = recorder.snapshot(&sink).unwrap();
        let class = contract_class(kind);
        assert_eq!(
            value(
                &snapshot,
                metric_names::BACKEND_REQUESTS,
                &[
                    (metric_names::RESPONSE_CLASS, class),
                    (fields::SOURCE_OPERATION, "ListMemoryRecords"),
                    (fields::SOURCE_KIND, "agentcore-memory"),
                ]
            ),
            Some(1),
            "request, {kind:?}"
        );
        assert_eq!(
            value(
                &snapshot,
                metric_names::OPERATION_REQUESTS,
                &[
                    (fields::OPERATION, "search"),
                    (metric_names::RESPONSE_CLASS, class)
                ]
            ),
            Some(1),
            "operation, {kind:?}"
        );
        assert_eq!(
            recorders.unlabelled() + recorders.unrouted() + recorders.dropped(),
            0
        );
    }
}

#[test]
fn a_request_that_the_backend_ends_as_unsent_records_no_point() {
    let recorders = Recorders::default();
    let (recorder, sink) = serving(&recorders, "team");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();

    with_layer(&recorders, || {
        let mount = mount_span("team");
        let call = call_span(&mount, "notes");
        let _in = call.enter();
        let _ = runtime.block_on(stash_backend::observed_request_with(
            "ListMemoryRecords",
            async { Err::<(), ()>(()) },
            |()| stash_backend::UNSENT,
        ));
    });

    assert_eq!(stash_backend::UNSENT, fields::OUTCOME_UNSENT);
    assert!(recorder.snapshot(&sink).is_none());
    assert_eq!(recorders.unlabelled() + recorders.dropped(), 0);
}
