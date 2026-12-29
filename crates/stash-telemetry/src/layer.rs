use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Instant;

use tracing::field::{Field, Visit};
use tracing::{Subscriber, span};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::{LookupSpan, SpanRef};

use crate::names::{fields, span_names};
use crate::recorder::Recorder;
use crate::types::{Operation, ResponseClass, Source};

#[derive(Default)]
struct Shared {
    by_mount: RwLock<HashMap<String, Recorder>>,
    unrouted: AtomicU64,
    unlabelled: AtomicU64,
    dropped: AtomicU64,
    warned: AtomicBool,
    /// The recorders in the map that export spans.
    exporting_spans: AtomicUsize,
}

/// The recorders of the mounts that serve, and the counts of the spans that the
/// layer could not use. A clone shares them. The mount actor adds its recorder
/// when it serves and takes it away when it stops.
#[derive(Clone, Default)]
pub struct Recorders {
    shared: Arc<Shared>,
}

impl Recorders {
    pub fn insert(&self, mount: &str, recorder: Recorder) {
        let mut held = self
            .by_mount()
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if recorder.exports_spans() {
            self.shared.exporting_spans.fetch_add(1, Ordering::Relaxed);
        }
        let replaced = held.insert(mount.to_owned(), recorder);
        debug_assert!(replaced.is_none(), "mount {mount:?} has a recorder already");
    }

    /// Take `recorder` away from `mount`, when it is the one that the map holds.
    /// The map may hold the recorder of a newer mount of the same name by now,
    /// and a late call of an old owner must not take that one away. A span of the
    /// mount that closes later records nothing and is not counted, so a stop
    /// that drops the work in flight adds no error. The caller takes it away
    /// before it drops that work.
    pub fn remove(&self, mount: &str, recorder: &Recorder) {
        let mut held = self
            .by_mount()
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if held.get(mount).is_some_and(|held| held.same_as(recorder)) {
            held.remove(mount);
            if recorder.exports_spans() {
                self.shared.exporting_spans.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }

    /// Whether a recorder in the map exports spans. While none does, the traces
    /// layer makes no span.
    pub(crate) fn exports_spans(&self) -> bool {
        self.shared.exporting_spans.load(Ordering::Relaxed) > 0
    }

    pub(crate) fn get(&self, mount: &str) -> Option<Recorder> {
        self.by_mount()
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(mount)
            .cloned()
    }

    /// Whether the map holds a recorder for `mount`.
    #[cfg(any(test, feature = "testing"))]
    pub fn holds(&self, mount: &str) -> bool {
        self.by_mount()
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(mount)
    }

    /// The spans that had no `mount` span above them. Their points are lost: a
    /// task was spawned without `in_current_span`. It must stay 0.
    pub fn unrouted(&self) -> u64 {
        self.shared.unrouted.load(Ordering::Relaxed)
    }

    /// The `request` spans that had no `call` span above them, so that no source
    /// label could name them. A request of a source that starts is one.
    pub fn unlabelled(&self) -> u64 {
        self.shared.unlabelled.load(Ordering::Relaxed)
    }

    /// The spans that closed with no outcome: the future was dropped before it
    /// finished (a time limit, a caller that gave up). Each records a 5xx point.
    /// A span that a stop dropped, and a span with no point to record, is not
    /// counted: see [`remove`](Self::remove).
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    fn by_mount(&self) -> &RwLock<HashMap<String, Recorder>> {
        &self.shared.by_mount
    }
}

/// What a span said about itself in its attributes and in `record`.
#[derive(Default)]
pub(crate) struct Fields {
    pub(crate) mount: Option<String>,
    kind: Option<String>,
    name: Option<String>,
    api: Option<String>,
    operation: Option<String>,
    outcome: Option<String>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        let slot = match field.name() {
            fields::MOUNT => &mut self.mount,
            fields::SOURCE_KIND => &mut self.kind,
            fields::SOURCE_NAME => &mut self.name,
            fields::SOURCE_OPERATION => &mut self.api,
            fields::OPERATION => &mut self.operation,
            fields::OUTCOME => &mut self.outcome,
            _ => return,
        };
        // The first value stays: the code that knows the kind of a failure
        // records it before the caller that only knows `Err` records its own.
        // So only the first `finish` of a span counts.
        if slot.is_none() {
            *slot = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}

/// The fields of a span, and when it began.
struct Open {
    began: Instant,
    fields: Fields,
}

/// Turns each closed `request` and `operation` span into points of the recorder
/// of its mount. The mount comes from the `mount` span above the span; the
/// kind and the name of a request come from the `call` span above it, and its API
/// name from the span itself or from an `api` span above it.
struct MetricsLayer {
    recorders: Recorders,
}

/// A span of the workspace with one of our names. A library may name a span
/// `request` too, so the target counts.
pub(crate) fn is_ours(metadata: &tracing::Metadata<'_>) -> bool {
    metadata.is_span()
        && metadata.target().starts_with("stash_")
        && matches!(
            metadata.name(),
            span_names::MOUNT
                | span_names::CALL
                | span_names::API
                | span_names::REQUEST
                | span_names::OPERATION
        )
}

/// The metrics layer for `recorders`, filtered so that it sees only the spans
/// of this crate and not the many spans of the SDKs. A log filter on another
/// layer does not hide a span from it.
pub fn metrics_layer<S>(recorders: &Recorders) -> impl Layer<S> + Send + Sync
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    MetricsLayer {
        recorders: recorders.clone(),
    }
    .with_filter(filter_fn(is_ours as fn(&tracing::Metadata<'_>) -> bool))
}

impl MetricsLayer {
    fn close<S>(&self, span: &SpanRef<'_, S>, open: &Open)
    where
        S: for<'a> LookupSpan<'a>,
    {
        let shared = &self.recorders.shared;
        let Some(mount) = inherited(span, |fields| fields.mount.clone()) else {
            shared.unrouted.fetch_add(1, Ordering::Relaxed);
            if !shared.warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "a `{}` span has no mount above it, so its points are lost: \
                     a task was spawned without `in_current_span`",
                    span.name()
                );
            }
            return;
        };
        // The recorder is gone when the mount stops or is deleted. A span that
        // the stop dropped records nothing and is not counted.
        let recorders = self.recorders.by_mount().read();
        let recorders = recorders.unwrap_or_else(PoisonError::into_inner);
        let Some(recorder) = recorders.get(&mount) else {
            return;
        };
        if open.fields.outcome.as_deref() == Some(fields::OUTCOME_UNSENT) {
            return;
        }
        // A span with no outcome was dropped before it ended: a time limit, or
        // a caller that gave up. The service did not answer in time, so it is a
        // server error, as a timeout is. The count keeps these visible.
        let class = match open.fields.outcome.as_deref() {
            Some(outcome) => class_of(outcome),
            None => ResponseClass::ServerError,
        };
        let dropped = open.fields.outcome.is_none();
        let elapsed = open.began.elapsed();
        match span.name() {
            span_names::OPERATION => {
                if let Some(operation) = open.fields.operation.as_deref().and_then(Operation::parse)
                {
                    recorder.operation(operation, class, elapsed);
                    shared
                        .dropped
                        .fetch_add(u64::from(dropped), Ordering::Relaxed);
                }
            }
            _ => {
                let kind = inherited(span, |fields| fields.kind.clone());
                let name = inherited(span, |fields| fields.name.clone());
                let api = open
                    .fields
                    .api
                    .clone()
                    .or_else(|| inherited(span, |fields| fields.api.clone()));
                match (kind, name, api) {
                    (Some(kind), Some(name), Some(api)) => {
                        recorder.backend(&Source::new(&kind, &name), &api, class, elapsed);
                        shared
                            .dropped
                            .fetch_add(u64::from(dropped), Ordering::Relaxed);
                    }
                    _ => {
                        shared.unlabelled.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }
}

/// The first value that `pick` finds on `span` or above it.
fn inherited<S>(span: &SpanRef<'_, S>, pick: impl Fn(&Fields) -> Option<String>) -> Option<String>
where
    S: for<'a> LookupSpan<'a>,
{
    span.scope().find_map(|ancestor| {
        let extensions = ancestor.extensions();
        extensions.get::<Open>().and_then(|open| pick(&open.fields))
    })
}

/// `ok` is a 2xx. The labels of `BackendErrorKind` that a service or the
/// caller causes are 4xx; the others, with a timeout and a label that nobody
/// knows, are 5xx.
fn class_of(outcome: &str) -> ResponseClass {
    match outcome {
        "ok" => ResponseClass::Success,
        "not_found" | "access_denied" | "validation" | "unsupported" | "throttled" | "rejected"
        | "resource_too_large" => ResponseClass::ClientError,
        _ => ResponseClass::ServerError,
    }
}

impl<S> Layer<S> for MetricsLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attributes: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        span.extensions_mut().insert(Open {
            began: Instant::now(),
            fields,
        });
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        if let Some(open) = span.extensions_mut().get_mut::<Open>() {
            values.record(&mut open.fields);
        }
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        if !matches!(span.name(), span_names::REQUEST | span_names::OPERATION) {
            return;
        }
        let open = span.extensions_mut().remove::<Open>();
        if let Some(open) = open {
            self.close(&span, &open);
        }
    }
}

#[cfg(test)]
mod tests;
