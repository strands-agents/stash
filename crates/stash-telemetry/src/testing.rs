#![expect(
    clippy::expect_used,
    reason = "test double compiled outside cfg(test), which clippy.toml's test exemption misses"
)]
//! What the tests of the crates that record use: a recorder whose snapshots stay
//! in memory, and readers of a snapshot.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use opentelemetry_proto::tonic::common::v1::{KeyValue, any_value};
use opentelemetry_proto::tonic::metrics::v1::{metric, number_data_point};
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;

use crate::recorder::Recorder;

/// The kind of data of a metric, for a test that reads a point itself.
pub use opentelemetry_proto::tonic::metrics::v1::metric::Data;

/// One snapshot, as the SDK maps it to OTLP.
pub use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest as Snapshot;

/// The snapshots that a recorder took, kept in memory.
#[derive(Clone, Default)]
pub struct MemorySink {
    taken: Arc<Mutex<Vec<Snapshot>>>,
}

impl MemorySink {
    /// The snapshots since the previous call.
    pub fn take(&self) -> Vec<Snapshot> {
        std::mem::take(&mut *self.taken.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[derive(Debug)]
pub(crate) struct MemoryExporter(Arc<Mutex<Vec<Snapshot>>>);

impl PushMetricExporter for MemoryExporter {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Snapshot::from(metrics));
        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> Result<(), OTelSdkError> {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Delta
    }
}

impl Recorder {
    /// A recorder that is on and keeps its snapshots in the returned sink. The
    /// reader still waits 60 s, so a test calls [`Recorder::flush`] to get one.
    pub fn in_memory() -> (Recorder, MemorySink) {
        Recorder::in_memory_of("test", "test")
    }

    /// Like [`Recorder::in_memory`], for a recorder of `version` and `mount`.
    pub fn in_memory_of(version: &str, mount: &str) -> (Recorder, MemorySink) {
        let sink = MemorySink::default();
        let recorder =
            Recorder::with_exporter(version, mount, MemoryExporter(Arc::clone(&sink.taken)));
        (recorder, sink)
    }

    /// The one snapshot of what was recorded so far, or `None` when nothing
    /// changed since the previous one.
    pub fn snapshot(&self, sink: &MemorySink) -> Option<Snapshot> {
        self.flush();
        let mut taken = sink.take();
        assert!(taken.len() <= 1, "one flush makes at most one snapshot");
        taken.pop()
    }
}

/// The attributes of a point, by key. A bool is its text.
fn attribute_map(list: &[KeyValue]) -> BTreeMap<String, String> {
    list.iter()
        .map(|pair| {
            let text = match pair.value.as_ref().and_then(|value| value.value.as_ref()) {
                Some(any_value::Value::StringValue(text)) => text.clone(),
                Some(any_value::Value::BoolValue(flag)) => flag.to_string(),
                _ => String::new(),
            };
            (pair.key.clone(), text)
        })
        .collect()
}

fn metrics_named<'a>(
    snapshot: &'a Snapshot,
    name: &'a str,
) -> impl Iterator<Item = &'a opentelemetry_proto::tonic::metrics::v1::Metric> {
    snapshot
        .resource_metrics
        .iter()
        .flat_map(|resource| &resource.scope_metrics)
        .flat_map(|scope| &scope.metrics)
        .filter(move |metric| metric.name == name)
}

/// The points of the metric `name`: the attributes of each point, and its value
/// (a count, for a histogram). A sum of fractions is read with [`decimal`].
pub fn points(snapshot: &Snapshot, name: &str) -> Vec<(BTreeMap<String, String>, u64)> {
    let mut points = Vec::new();
    for metric in metrics_named(snapshot, name) {
        match &metric.data {
            Some(metric::Data::Sum(sum)) => {
                for point in &sum.data_points {
                    if let Some(number_data_point::Value::AsInt(count)) = point.value {
                        points.push((
                            attribute_map(&point.attributes),
                            u64::try_from(count).unwrap_or_default(),
                        ));
                    }
                }
            }
            Some(metric::Data::Histogram(histogram)) => {
                for point in &histogram.data_points {
                    points.push((attribute_map(&point.attributes), point.count));
                }
            }
            _ => {}
        }
    }
    points
}

fn has(attributes: &BTreeMap<String, String>, wanted: &[(&str, &str)]) -> bool {
    wanted
        .iter()
        .all(|(key, value)| attributes.get(*key).map(String::as_str) == Some(*value))
}

/// The value of the one point of `name` whose attributes include `wanted`.
pub fn value(snapshot: &Snapshot, name: &str, wanted: &[(&str, &str)]) -> Option<u64> {
    points(snapshot, name)
        .into_iter()
        .find(|(attributes, _)| has(attributes, wanted))
        .map(|(_, value)| value)
}

/// The value of the one point of the sum of fractions `name` whose attributes
/// include `wanted`.
pub fn decimal(snapshot: &Snapshot, name: &str, wanted: &[(&str, &str)]) -> Option<f64> {
    metrics_named(snapshot, name)
        .filter_map(|metric| match &metric.data {
            Some(metric::Data::Sum(sum)) => Some(&sum.data_points),
            _ => None,
        })
        .flatten()
        .find(|point| has(&attribute_map(&point.attributes), wanted))
        .and_then(|point| match point.value {
            Some(number_data_point::Value::AsDouble(value)) => Some(value),
            _ => None,
        })
}

/// A snapshot from the JSON line of the metrics file.
pub fn parse_line(line: &str) -> Snapshot {
    serde_json::from_str(line).expect("a line is OTLP JSON")
}

/// A snapshot from the protobuf message that the collector gets.
pub fn decode_protobuf(bytes: &[u8]) -> Result<Snapshot, prost::DecodeError> {
    prost::Message::decode(bytes)
}

/// A new, empty folder under the temp dir for the test `label`.
///
/// Each call gets a folder of its own, because the test harness runs the tests
/// as threads of one process. Two calls that shared a path would race: the
/// remove of one takes away the folder that the other just made
/// (`each_call_gets_a_folder_of_its_own`).
pub fn scratch(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let nth = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "stash-telemetry-{label}-{}-{nth}",
        std::process::id()
    ));
    // An earlier run with the same process ID can leave a folder behind, and a
    // test that reads its own files must not see them.
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a scratch folder in the temp dir");
    root
}

/// The lines of the file at `path`. A file that is not there has none.
pub fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Installs a subscriber that holds the metrics layer of `recorders`, for the
/// current thread until the guard goes. Use it in a test on a current-thread
/// runtime, where each task runs on the thread of the test.
pub fn subscribe(recorders: &crate::Recorders) -> tracing::subscriber::DefaultGuard {
    use tracing_subscriber::layer::SubscriberExt;
    keep_lines();
    tracing::subscriber::set_default(
        tracing_subscriber::registry()
            .with(crate::metrics_layer(recorders))
            .with(Lines),
    )
}

/// Starts to keep each event at `info` and above as `LEVEL message`, for
/// [`lines_with`]. The global subscriber gets the lines of each thread that has
/// no subscriber of its own, such as the reader thread of a recorder, unless
/// another global subscriber came first.
pub fn keep_lines() {
    use tracing_subscriber::layer::SubscriberExt;
    // While one subscriber exists, `tracing` asks only the thread that first
    // reaches a call site, so a thread with none can hide the site from the
    // others. A global subscriber makes it ask every subscriber.
    static GLOBAL: std::sync::Once = std::sync::Once::new();
    GLOBAL.call_once(|| {
        // An error means that a global subscriber is there already, which does
        // the same.
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Lines));
    });
}

/// The kept lines so far that hold `text`. The test binary has one list, so a
/// test looks for a text that only it logs.
pub fn lines_with(text: &str) -> Vec<String> {
    LINES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|line| line.contains(text))
        .cloned()
        .collect()
}

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Lines;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Lines {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() > tracing::Level::INFO {
            return;
        }
        let mut message = Message::default();
        event.record(&mut message);
        let line = format!("{} {}", event.metadata().level(), message.0);
        LINES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }
}

#[derive(Default)]
struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

#[cfg(test)]
mod tests;
