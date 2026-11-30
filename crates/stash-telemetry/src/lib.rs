//! Client-side telemetry of one mount: metrics, and the spans of its work. A
//! [`Recorder`] holds the instruments, and one reader thread takes a snapshot
//! every 60 seconds. A snapshot is one OTLP request. It goes to a file as one JSON line,
//! and to a collector as protobuf when the config names one. Both come from the
//! one value that `opentelemetry-proto` makes from the snapshot of the SDK.
//!
//! `metrics_layer` is a `tracing_subscriber` layer. It turns each closed
//! `request` and `operation` span into points of the recorder of the mount that
//! the span belongs to (the `mount` span above it). The crates that do the work
//! only emit spans, and `names` lists the span and field names they share with
//! this crate. The content counters have no span: the daemon records them
//! with [`Recorder::content`].
//!
//! `traces_layer` exports the same spans as traces, through the span processor
//! that the recorder of a mount holds when its config sends traces.
//!
//! The data never holds a query, a path, a record, or any text of the agent.
//!
//! The environment variables of OpenTelemetry (`OTEL_METRIC_EXPORT_INTERVAL`,
//! `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`) have no effect. `provider`
//! is the one place that builds the reader and the resource, and
//! `clippy.toml` bans the SDK methods that read them.

mod exporter;
mod file;
mod layer;
mod names;
mod post;
mod provider;
mod recorder;
mod traces;
mod types;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use exporter::Destination;
pub use layer::{Recorders, metrics_layer};
pub use names::{STOP_LIMIT, fields, metric_names, span_names};
pub use post::{Credential, Export};
pub use recorder::Recorder;
pub use traces::traces_layer;
pub use types::{Operation, ResponseClass, Source};
