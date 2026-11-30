use std::time::Duration;

/// The bounds of the duration histogram, in seconds. They are the bounds that
/// OpenTelemetry recommends for HTTP clients, with two more at the top: a
/// hydration or a write-back send can take longer than 10 s.
pub(crate) const DURATION_BOUNDS: [f64; 16] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0, 30.0, 60.0,
];

/// How many series each metric holds in one interval. The SDK folds a series
/// past the limit into one series with the attribute `otel.metric.overflow`, so
/// memory cannot grow without bound.
pub(crate) const MAX_SERIES: usize = 256;

/// The time between two snapshots. It is always passed to the reader, because
/// the SDK reads `OTEL_METRIC_EXPORT_INTERVAL` when no interval is given.
pub(crate) const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(60);

/// The most time that a stop waits for the last snapshot to reach the sinks.
pub const STOP_LIMIT: Duration = Duration::from_secs(3);

/// The bytes that stand for one token in the estimate of tokens. It is a rule of
/// thumb for English text; the real count depends on the text and the model, so
/// every figure that uses it is an estimate.
pub(crate) const BYTES_PER_TOKEN: f64 = 4.0;

pub mod metric_names {
    pub const OPERATION_REQUESTS: &str = "stash.operation.requests";
    pub const OPERATION_DURATION: &str = "stash.operation.duration";
    pub const BACKEND_REQUESTS: &str = "stash.backend.requests";
    pub const BACKEND_DURATION: &str = "stash.backend.duration";
    pub const CONTENT_RETRIEVED: &str = "stash.content.retrieved";
    pub const CONTENT_SURFACED: &str = "stash.content.surfaced";
    pub const CONTENT_AGENT_READ: &str = "stash.content.agent_read";
    pub const CONTENT_ESTIMATED_TOKENS_DEFERRED: &str = "stash.content.estimated_tokens_deferred";
    pub const RESPONSE_CLASS: &str = "stash.response.class";
    pub const SERVICE_NAME: &str = "service.name";
    pub const SERVICE_VERSION: &str = "service.version";
}

/// The names that the crates which emit `tracing` data and this crate agree
/// on. An emitter cannot depend on this crate, so it writes them as literals;
/// `every_label_and_literal_of_the_backend_crate_is_read_by_the_layer` (layer tests)
/// makes a drift fail.
pub mod span_names {
    /// A mount. It holds [`fields::MOUNT`](super::fields::MOUNT) and is the
    /// ancestor of every span of that mount.
    pub const MOUNT: &str = "mount";
    /// One call to a capability of a source (`search`, `ingest`, …). It carries
    /// the labels of the source for the requests below it.
    pub const CALL: &str = "call";
    /// One request that left for a service. It becomes a backend point. It or
    /// an [`API`] span above it holds [`fields::SOURCE_OPERATION`](super::fields::SOURCE_OPERATION).
    pub const REQUEST: &str = "request";
    /// The API that the requests below it call, for a client that several APIs
    /// share.
    pub const API: &str = "api";
    /// One operation of a mount. It becomes an operation point.
    pub const OPERATION: &str = "operation";
}

/// The fields of those spans. A field that a point keeps is also the key of its
/// attribute, and `MOUNT` is also a key of the resource.
pub mod fields {
    pub const MOUNT: &str = "stash.mount";
    pub const SOURCE_KIND: &str = "stash.source.kind";
    pub const SOURCE_NAME: &str = "stash.source.name";
    /// The name of the API that a request calls: `ListMemoryRecords`, a JSON-RPC
    /// method such as `tools/list`, or the name of a tool.
    pub const SOURCE_OPERATION: &str = "stash.source.operation";
    pub const OPERATION: &str = "stash.operation";
    /// Set when a span ends: `ok`, or the label of a `BackendErrorKind`. A span
    /// that closes without it was dropped before it finished.
    pub const OUTCOME: &str = "stash.outcome";
    /// The outcome of a `request` span whose request never left. It records no point.
    pub const OUTCOME_UNSENT: &str = "unsent";

    /// The fields that an exported span keeps. A new field leaves the process
    /// only when it is added here.
    pub const EXPORTED: [&str; 6] = [
        MOUNT,
        SOURCE_KIND,
        SOURCE_NAME,
        SOURCE_OPERATION,
        OPERATION,
        OUTCOME,
    ];
}
