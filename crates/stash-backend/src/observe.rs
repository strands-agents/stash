//! The spans that count work. This crate only emits them with `tracing`; the
//! daemon decides what to do with them (`stash-telemetry`). The names are
//! the contract with that crate, and a test of that crate checks them
//! (`every_label_and_literal_of_the_backend_crate_is_read_by_the_layer`).
//!
//! A `call` span covers one capability call of a source, with its retries. It
//! carries the kind and the name of the source, and no outcome. A `request` span
//! covers one request that leaves for a service, so a retry or a search over several
//! namespaces makes several. Its API name, in `stash.source.operation`, is
//! the name of the API that the request calls: it is on the `request` span
//! itself, or on an `api` span above it, for a client that several APIs share.
//! A `request` ends with the field `stash.outcome`: `ok`, or the
//! label of a [`BackendErrorKind`]. A span that closes without it was dropped
//! before the work ended.

use std::future::Future;

use serde_json::Value;

use tracing::field::Empty;
use tracing::{Instrument, Span, info_span};

use crate::error::{BackendError, BackendErrorKind, Result};
use crate::jsonrpc;

impl BackendErrorKind {
    /// The text of the kind in the field `stash.outcome`.
    pub fn label(self) -> &'static str {
        match self {
            BackendErrorKind::NotFound => "not_found",
            BackendErrorKind::AccessDenied => "access_denied",
            BackendErrorKind::Throttled => "throttled",
            BackendErrorKind::Unavailable => "unavailable",
            BackendErrorKind::Timeout => "timeout",
            BackendErrorKind::Validation => "validation",
            BackendErrorKind::Malformed => "malformed",
            BackendErrorKind::Unsupported => "unsupported",
            BackendErrorKind::Rejected => "rejected",
            BackendErrorKind::ResourceTooLarge => "resource_too_large",
            BackendErrorKind::Other => "other",
        }
    }

    /// The kind whose [`label`](Self::label) is `label`.
    pub fn from_label(label: &str) -> Option<Self> {
        BackendErrorKind::ALL
            .into_iter()
            .find(|kind| kind.label() == label)
    }
}

pub(crate) fn request_span() -> Span {
    info_span!("request", stash.outcome = Empty)
}

/// The longest API name that a label may hold. A longer name is `invoke`.
const MAX_API_NAME_BYTES: usize = 64;

/// How a request ends when its answer is a JSON-RPC response with an `error`:
/// the label of its kind ([`jsonrpc::kind_of`]). A response without `error`, and
/// a tool result with `isError`, were served: `None`.
pub(crate) fn rpc_outcome(envelope: &Value) -> Option<&'static str> {
    let error = envelope.get("error")?;
    let code = error.get("code").and_then(Value::as_i64);
    Some(jsonrpc::kind_of(code.unwrap_or_default(), error.get("data")).label())
}

/// The API name of a call to the tool `tool`, which the source listed or which
/// is a constant of a kind: the tool name when it is short, and `invoke` when it
/// is not. A server controls its tool names, and the label must stay short.
/// `Mounted::invoke` calls only a listed tool, so a server cannot add metric
/// series with no bound.
pub(crate) fn tool_api(tool: &str) -> &str {
    if tool.len() <= MAX_API_NAME_BYTES {
        tool
    } else {
        "invoke"
    }
}

/// Runs `work`, which sends requests to the API `api`, in an `api` span. A client
/// that several APIs share cannot name the API itself, so its caller does.
pub fn api<F: Future>(api: &str, work: F) -> tracing::instrument::Instrumented<F> {
    work.instrument(info_span!("api", stash.source.operation = api))
}

pub(crate) fn call_span(kind: Option<&str>, name: Option<&str>) -> Span {
    info_span!("call", stash.source.kind = kind, stash.source.name = name,)
}

/// An `operation` span: one thing a mount did for the agent or for its
/// sources. `operation` is `search` or `tool_call`.
pub fn operation_span(operation: &str) -> Span {
    info_span!(
        "operation",
        stash.operation = operation,
        stash.outcome = Empty
    )
}

/// Ends `span`: `outcome` is `ok` or the label of a [`BackendErrorKind`].
pub fn finish(span: &Span, outcome: &str) {
    span.record("stash.outcome", outcome);
}

/// The outcome that `result` stands for.
pub fn outcome_of<T>(result: &Result<T>) -> &'static str {
    result.as_ref().map_or_else(BackendError::outcome, |_| "ok")
}

impl BackendError {
    pub(crate) fn outcome(&self) -> &'static str {
        self.kind.label()
    }
}

/// The outcome of a `request` span whose request never left (a failure to sign
/// it, or to build it). The layer records no point for it.
pub const UNSENT: &str = "unsent";

/// Runs `request`, which sends one request to the API `api`, in a `request`
/// span.
pub async fn observed_request<T>(api: &str, request: impl Future<Output = Result<T>>) -> Result<T> {
    observed_request_with(api, request, BackendError::outcome).await
}

/// [`observed_request`] for an error of another type: `outcome` names how the
/// span ends for `error`, a label of [`BackendErrorKind`] or [`UNSENT`] when the
/// request never left.
pub async fn observed_request_with<T, E>(
    api: &str,
    request: impl Future<Output = std::result::Result<T, E>>,
    outcome: impl FnOnce(&E) -> &'static str,
) -> std::result::Result<T, E> {
    let span = info_span!(
        "request",
        stash.source.operation = api,
        stash.outcome = Empty
    );
    let result = request.instrument(span.clone()).await;
    finish(&span, result.as_ref().err().map_or("ok", outcome));
    result
}
