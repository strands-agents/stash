//! What the daemon gives to the telemetry crate: the recorder of each mount,
//! the `operation` spans of the control requests, and the content counters.
//! The other crates only emit spans; this module is the one place in the daemon
//! that knows the metric types.

use std::future::Future;

use std::time::Duration;

use stash_backend::BackendErrorKind;
use stash_config::{ExportAuth, MountConfig, TelemetryExport};
use stash_telemetry::{Credential, Destination, Export, Operation, Recorder, Recorders, Source};
use tracing::Instrument;

use crate::home::StashHome;

/// Where the snapshots of mount `name` go: its file, and the collector of
/// `[telemetry.export]` when the config names one and sends it the metrics.
/// The credential of the collector is read at each post, so a value in a file
/// can change while the daemon runs; a post with no credential fails, and
/// `metrics.jsonl` still gets the snapshot.
pub(crate) fn destinations(home: &StashHome, name: &str, config: &MountConfig) -> Vec<Destination> {
    let mut destinations = vec![Destination::File(home.mount_metrics_file(name))];
    if let Some(export) = config
        .telemetry_export
        .as_ref()
        .filter(|export| export.metrics)
    {
        destinations.push(Destination::Otlp(collector(export)));
    }
    destinations
}

/// The collector of the spans of the mount, when the config sends traces.
pub(crate) fn traces(config: &MountConfig) -> Option<Export> {
    config
        .telemetry_export
        .as_ref()
        .filter(|export| export.traces)
        .map(collector)
}

fn collector(export: &TelemetryExport) -> Export {
    let header = match &export.auth {
        ExportAuth::Anonymous {} => None,
        ExportAuth::Bearer(secret) => {
            let secret = secret.clone();
            let bearer =
                Credential::new(move || secret.read().map(|value| format!("Bearer {value}")));
            Some(("authorization".to_owned(), bearer))
        }
        ExportAuth::Header(header) => {
            let secret = header.value.clone();
            Some((header.name.clone(), Credential::new(move || secret.read())))
        }
    };
    Export {
        endpoint: export.endpoint.clone(),
        header,
        timeout: Duration::from_secs(export.timeout_seconds),
    }
}

/// How a mount gets its recorder: the map that the metrics and the traces
/// layers read, where each snapshot goes, and where the spans go.
#[derive(Clone, Default)]
pub(crate) struct MountTelemetry {
    recorders: Recorders,
    destinations: Vec<Destination>,
    traces: Option<Export>,
}

impl MountTelemetry {
    pub(crate) fn new(recorders: Recorders, destinations: Vec<Destination>) -> Self {
        MountTelemetry {
            recorders,
            destinations,
            traces: None,
        }
    }

    pub(crate) fn with_traces(mut self, traces: Option<Export>) -> Self {
        self.traces = traces;
        self
    }

    /// Start the recorder of `mount` and make it known to the metrics layer.
    /// The start may build a client, so it leaves the workers of the runtime.
    /// File output is opened lazily on the first snapshot.
    pub(crate) async fn start(&self, mount: &str) -> Recorder {
        let (name, destinations) = (mount.to_owned(), self.destinations.clone());
        let traces = self.traces.clone();
        let recorder = tokio::task::spawn_blocking(move || {
            Recorder::start(
                env!("CARGO_PKG_VERSION"),
                &name,
                &destinations,
                traces.as_ref(),
            )
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!("the metrics of mount {mount:?} are off: {error}");
            Recorder::default()
        });
        self.recorders.insert(mount, recorder.clone());
        recorder
    }

    /// Take the recorder of `mount` away from the metrics layer, and stop it from
    /// recording: work that the stop drops, and a search that ends after this,
    /// add no point. The actor calls it before it
    /// drops work, and again when it ends.
    pub(crate) fn retire(&self, mount: &str, recorder: &Recorder) {
        self.recorders.remove(mount, recorder);
        recorder.retire();
    }

    /// Write the last snapshot of `recorder`, which waits for a limit.
    pub(crate) async fn stop(&self, mount: &str, recorder: Recorder) {
        self.retire(mount, &recorder);
        // Daemon totals, not of this mount. A request with no source label is
        // normal at the start of a source, so only the lost spans are told.
        let r = &self.recorders;
        let (unrouted, dropped) = (r.unrouted(), r.dropped());
        if unrouted + dropped > 0 {
            tracing::info!(
                "mount {mount:?} stops; daemon totals so far: {unrouted} spans with no mount \
                 (their points are lost), {dropped} spans dropped before they ended"
            );
        }
        if let Err(error) = tokio::task::spawn_blocking(move || recorder.stop()).await {
            tracing::warn!("the metrics of mount {mount:?} did not stop: {error}");
        }
    }
}

/// A failure of an operation: the kind, which names how the operation ends, and
/// the words for the caller.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Classified {
    pub(crate) kind: BackendErrorKind,
    pub(crate) message: String,
}

/// An error that no source made is a request that was wrong.
impl From<String> for Classified {
    fn from(message: String) -> Self {
        Classified {
            kind: BackendErrorKind::Validation,
            message,
        }
    }
}

/// Run `work` as `operation`, in an `operation` span. `Ok` is a 2xx, and an `Err`
/// ends the span with its kind. The first outcome of a span stays, so `tools::call`
/// can end the span of a tool that failed before this.
pub(crate) async fn operated<T>(
    operation: Operation,
    work: impl Future<Output = Result<T, Classified>>,
) -> Result<T, String> {
    let span = stash_backend::operation_span(operation.as_str());
    let result = work.instrument(span.clone()).await;
    stash_backend::finish(
        &span,
        result
            .as_ref()
            .err()
            .map_or("ok", |error| error.kind.label()),
    );
    result.map_err(|error| error.message)
}

/// What one operation took from a source and what the answer showed of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Content {
    /// The index of the source in the mount.
    pub(crate) source: usize,
    pub(crate) retrieved_bytes: u64,
    pub(crate) surfaced_bytes: u64,
}

/// Record the content of a search or a tool call.
pub(crate) fn record(
    recorder: &Recorder,
    labels: &[Source],
    operation: Operation,
    content: &[Content],
) {
    for content in content {
        if let Some(source) = labels.get(content.source) {
            recorder.content(
                operation,
                source,
                content.retrieved_bytes,
                content.surfaced_bytes,
            );
        }
    }
}

#[cfg(test)]
mod tests;
