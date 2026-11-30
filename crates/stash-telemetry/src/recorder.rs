use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, MeterProvider};
use opentelemetry_sdk::error::OTelSdkError;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::trace::{BatchSpanProcessor, SpanData, SpanExporter, SpanProcessor};

use crate::exporter::{Destination, Exporter};
use crate::names::{BYTES_PER_TOKEN, DURATION_BOUNDS, STOP_LIMIT, fields, metric_names};
use crate::post::Export;
use crate::provider;
use crate::types::{Operation, ResponseClass, Source};

struct Inner {
    provider: SdkMeterProvider,
    spans: Option<Arc<BatchSpanProcessor>>,
    stopped: AtomicBool,
    retired: AtomicBool,
    operation_requests: Counter<u64>,
    operation_duration: Histogram<f64>,
    backend_requests: Counter<u64>,
    backend_duration: Histogram<f64>,
    retrieved_bytes: Counter<u64>,
    surfaced_bytes: Counter<u64>,
    agent_read_bytes: Counter<u64>,
    deferred: Counter<f64>,
}

/// The instruments of one mount. A clone shares them.
///
/// The default recorder is off: it records nothing, so a source built without
/// one (a test, another caller) pays nothing.
///
/// A recorder that is on has one reader thread. At each interval the thread
/// takes what changed, and writes it to the file as one OTLP JSON line, and
/// sends it to the collector when the config names one.
#[derive(Clone, Default)]
pub struct Recorder {
    inner: Option<Arc<Inner>>,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("on", &self.inner.is_some())
            .finish()
    }
}

impl Recorder {
    fn live(&self) -> Option<&Arc<Inner>> {
        self.inner
            .as_ref()
            .filter(|inner| !inner.retired.load(Ordering::SeqCst))
    }

    /// Stop recording: each later call to record a point does nothing, in every
    /// clone. What was recorded before is still in the last snapshot. A mount
    /// retires its recorder before a stop drops work, and a call that is still on
    /// its way (a search that ends) must not add bytes with no matching request.
    pub fn retire(&self) {
        if let Some(inner) = &self.inner {
            inner.retired.store(true, Ordering::SeqCst);
        }
    }

    /// Whether `other` is a clone of this recorder, and not another one. Two off
    /// recorders are the same.
    pub(crate) fn same_as(&self, other: &Recorder) -> bool {
        match (&self.inner, &other.inner) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    /// A recorder that counts. `version` and `mount` go in the resource of each
    /// snapshot. Each snapshot goes to every one of `destinations`. If none can
    /// start, the recorder is off, and the log says why.
    /// With `traces`, it also posts the spans of the mount there, also when no
    /// destination of the metrics can start.
    pub fn start(
        version: &str,
        mount: &str,
        destinations: &[Destination],
        traces: Option<&Export>,
    ) -> Self {
        let spans = traces.and_then(|traces| {
            crate::traces::span_exporter(traces)
                .inspect_err(|why| {
                    tracing::warn!("the traces of mount {mount:?} are not exported: {why}");
                })
                .ok()
        });
        let Some(exporter) =
            Exporter::open(destinations).or(spans.as_ref().map(|_| Exporter::none()))
        else {
            return Recorder::default();
        };
        let recorder = Recorder::with_exporter(version, mount, exporter);
        match spans {
            Some(spans) => recorder.with_spans(version, mount, spans),
            None => recorder,
        }
    }

    /// Only a recorder that no clone shares yet can take it.
    pub(crate) fn with_spans<E: SpanExporter + 'static>(
        mut self,
        version: &str,
        mount: &str,
        exporter: E,
    ) -> Self {
        if let Some(inner) = self.inner.as_mut().and_then(Arc::get_mut) {
            inner.spans = Some(Arc::new(provider::span_processor(version, mount, exporter)));
        }
        self
    }

    pub(crate) fn exports_spans(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.spans.is_some())
    }

    pub(crate) fn span(&self, span: SpanData) {
        if let Some(spans) = self.live().and_then(|inner| inner.spans.as_ref()) {
            spans.on_end(span);
        }
    }

    pub(crate) fn with_exporter<E: PushMetricExporter>(
        version: &str,
        mount: &str,
        exporter: E,
    ) -> Self {
        let provider = provider::build(version, mount, exporter);
        let meter = provider.meter("stash");
        let counter = |name: &'static str, unit: &'static str| {
            meter.u64_counter(name).with_unit(unit).build()
        };
        let histogram = |name: &'static str| {
            meter
                .f64_histogram(name)
                .with_unit("s")
                .with_boundaries(DURATION_BOUNDS.to_vec())
                .build()
        };
        let inner = Inner {
            operation_requests: counter(metric_names::OPERATION_REQUESTS, "{request}"),
            operation_duration: histogram(metric_names::OPERATION_DURATION),
            backend_requests: counter(metric_names::BACKEND_REQUESTS, "{request}"),
            backend_duration: histogram(metric_names::BACKEND_DURATION),
            retrieved_bytes: counter(metric_names::CONTENT_RETRIEVED, "By"),
            surfaced_bytes: counter(metric_names::CONTENT_SURFACED, "By"),
            agent_read_bytes: counter(metric_names::CONTENT_AGENT_READ, "By"),
            deferred: meter
                .f64_counter(metric_names::CONTENT_ESTIMATED_TOKENS_DEFERRED)
                .with_unit("{token}")
                .build(),
            provider,
            spans: None,
            stopped: AtomicBool::new(false),
            retired: AtomicBool::new(false),
        };
        Recorder {
            inner: Some(Arc::new(inner)),
        }
    }

    /// One operation, from the request to the answer, and how long it took.
    pub(crate) fn operation(&self, operation: Operation, class: ResponseClass, elapsed: Duration) {
        if let Some(inner) = self.live() {
            // The keys are in sorted order: the SDK looks a series up as given,
            // and sorts a copy only when that misses.
            let attributes = [
                KeyValue::new(fields::OPERATION, operation.as_str()),
                KeyValue::new(metric_names::RESPONSE_CLASS, class.as_str()),
            ];
            inner.operation_requests.add(1, &attributes);
            inner
                .operation_duration
                .record(elapsed.as_secs_f64(), &attributes);
        }
    }

    /// One attempt of a backend call, by the API that it used.
    pub(crate) fn backend(
        &self,
        source: &Source,
        api: &str,
        class: ResponseClass,
        elapsed: Duration,
    ) {
        if let Some(inner) = self.live() {
            let attributes = [
                KeyValue::new(metric_names::RESPONSE_CLASS, class.as_str()),
                KeyValue::new(fields::SOURCE_KIND, source.kind.clone()),
                KeyValue::new(fields::SOURCE_NAME, source.name.clone()),
                KeyValue::new(fields::SOURCE_OPERATION, api.to_owned()),
            ];
            inner.backend_requests.add(1, &attributes);
            inner
                .backend_duration
                .record(elapsed.as_secs_f64(), &attributes);
        }
    }

    /// The content of one search or tool call: the bytes that a source returned,
    /// the bytes of them that the answer shows, and the estimate of the tokens
    /// that the difference stands for. One call records all three, so a call
    /// site cannot drop one. [`retrieved_bytes`](Self::retrieved_bytes) alone is
    /// for an operation with no answer to compare with, such as a hydration.
    pub fn content(
        &self,
        operation: Operation,
        source: &Source,
        retrieved_bytes: u64,
        surfaced_bytes: u64,
    ) {
        self.retrieved_bytes(operation, source, retrieved_bytes);
        self.surfaced_bytes(operation, source, surfaced_bytes);
        self.deferred(operation, source, retrieved_bytes, surfaced_bytes);
    }

    /// Bytes of content that a source returned to an operation.
    pub fn retrieved_bytes(&self, operation: Operation, source: &Source, bytes: u64) {
        self.add_bytes(|inner| &inner.retrieved_bytes, operation, source, bytes);
    }

    /// Bytes of that content that reached the agent.
    pub(crate) fn surfaced_bytes(&self, operation: Operation, source: &Source, bytes: u64) {
        self.add_bytes(|inner| &inner.surfaced_bytes, operation, source, bytes);
    }

    /// Bytes of a file of `source` that the agent read in the mount.
    pub fn agent_read_bytes(&self, source: &Source, bytes: u64) {
        if bytes == 0 {
            return;
        }
        if let Some(inner) = self.live() {
            let attributes = [
                KeyValue::new(fields::SOURCE_KIND, source.kind.clone()),
                KeyValue::new(fields::SOURCE_NAME, source.name.clone()),
            ];
            inner.agent_read_bytes.add(bytes, &attributes);
        }
    }

    /// The estimate of tokens that an operation kept out of its answer: the bytes
    /// that a source returned and the answer did not show, divided by
    /// [`BYTES_PER_TOKEN`]. The count is a fraction, in steps of a quarter token,
    /// and it is exact: a sum of quarters has no rounding.
    ///
    /// Call it for an operation that has both figures, a search or a tool call.
    /// A hydration has no answer to compare with, so it would count everything.
    /// It is an estimate, and an upper bound: the agent can still read the cached
    /// file that the answer only previews.
    pub(crate) fn deferred(
        &self,
        operation: Operation,
        source: &Source,
        retrieved_bytes: u64,
        surfaced_bytes: u64,
    ) {
        let kept_back = retrieved_bytes.saturating_sub(surfaced_bytes);
        // A zero would export a point of value 0 for a call that deferred nothing.
        if kept_back == 0 {
            return;
        }
        if let Some(inner) = self.live() {
            let attributes = content_attributes(operation, source);
            // A `u64` past 2^53 loses its low bits; no count of bytes gets there.
            inner
                .deferred
                .add(kept_back as f64 / BYTES_PER_TOKEN, &attributes);
        }
    }

    fn add_bytes(
        &self,
        counter: impl FnOnce(&Inner) -> &Counter<u64>,
        operation: Operation,
        source: &Source,
        bytes: u64,
    ) {
        // A zero would export a point of value 0 for a call that moved nothing.
        if bytes == 0 {
            return;
        }
        if let Some(inner) = self.live() {
            let attributes = content_attributes(operation, source);
            counter(inner).add(bytes, &attributes);
        }
    }

    /// End the reader after one last snapshot, so a short-lived mount still
    /// leaves what it counted. It waits at most [`STOP_LIMIT`], and returns
    /// whether the last snapshot was written in that time.
    ///
    /// A call that records after the stop is dropped. The last snapshot is
    /// lost when the file or the collector does not finish in time, for example
    /// a disk that does not answer; the write keeps running on its own thread,
    /// and it does not hold up the end of the process. This call blocks the thread that calls
    /// it, so an async caller runs it in `spawn_blocking`.
    pub fn stop(&self) -> bool {
        let Some(inner) = &self.inner else {
            return true;
        };
        // The SDK waits up to 5 s on its own and has no way to shorten that.
        // A helper thread lets this call keep its own limit.
        inner.stopped.store(true, Ordering::Relaxed);
        let provider = inner.provider.clone();
        let spans = inner.spans.clone();
        let (done, finished) = mpsc::channel();
        let (flushed, spans_finished) = mpsc::channel();
        let helper = std::thread::Builder::new()
            .name("stash-telemetry-stop".to_owned())
            .spawn(move || {
                // The receiver is gone when the limit passed, and no one waits.
                let _ = done.send(provider.shutdown());
                // After the metrics, so a slow collector of traces does not
                // cost the last snapshot.
                if let Some(spans) = spans {
                    let _ = flushed.send(spans.shutdown());
                }
            });
        let deadline = Instant::now() + STOP_LIMIT;
        if let Err(error) = helper {
            tracing::warn!("the metrics are not stopped: {error}");
            return false;
        }
        let written = match finished.recv_timeout(STOP_LIMIT) {
            Ok(Ok(()) | Err(OTelSdkError::AlreadyShutdown)) => true,
            Ok(Err(error)) => {
                tracing::warn!("the last metrics snapshot is lost: {error}");
                false
            }
            Err(_) => {
                tracing::warn!("the last metrics snapshot is lost: the stop passed {STOP_LIMIT:?}");
                false
            }
        };
        // The spans that wait get what is left of the limit.
        if inner.spans.is_some()
            && spans_finished
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_err()
        {
            tracing::warn!("the last spans are lost: the stop passed {STOP_LIMIT:?}");
        }
        written
    }

    /// Take a snapshot now, and wait until it is written. It has no time
    /// limit, so it is for tests with a sink that answers.
    #[cfg(any(test, feature = "testing"))]
    pub fn flush(&self) {
        if let Some(inner) = &self.inner {
            if let Err(error) = inner.provider.force_flush() {
                tracing::warn!("the metrics are not flushed: {error}");
            }
            if let Some(spans) = &inner.spans
                && let Err(error) = spans.force_flush()
            {
                tracing::warn!("the spans are not flushed: {error}");
            }
        }
    }
}

impl Drop for Inner {
    /// The SDK flushes when the last handle goes, with no time limit, and a
    /// recorder can be dropped on a worker of an async runtime. So the provider
    /// goes to its own thread, unless `stop` already ended it.
    fn drop(&mut self) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let provider = self.provider.clone();
        let spans = self.spans.take();
        let _ = std::thread::Builder::new()
            .name("stash-telemetry-drop".to_owned())
            .spawn(move || {
                let _ = provider.shutdown();
                if let Some(spans) = spans {
                    let _ = spans.shutdown();
                }
            });
    }
}

fn content_attributes(operation: Operation, source: &Source) -> [KeyValue; 3] {
    [
        KeyValue::new(fields::OPERATION, operation.as_str()),
        KeyValue::new(fields::SOURCE_KIND, source.kind.clone()),
        KeyValue::new(fields::SOURCE_NAME, source.name.clone()),
    ]
}

#[cfg(test)]
mod tests;
