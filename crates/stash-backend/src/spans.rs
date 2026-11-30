#![expect(
    clippy::unwrap_used,
    reason = "test double compiled outside cfg(test), which clippy.toml's test exemption misses"
)]
//! A record of the spans that closed, for the tests of the crates that emit
//! spans. The crates that emit never depend on the telemetry crate, so the
//! tests read the spans themselves.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use tracing::field::{Field, Visit};
use tracing::span;
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

type Values = BTreeMap<String, String>;

/// A span that closed: its name, its fields, and the spans above it, nearest
/// first.
#[derive(Clone, Debug)]
pub struct ClosedSpan {
    pub name: String,
    pub fields: Values,
    pub above: Vec<(String, Values)>,
    /// From the creation of the span to its close, on the real clock.
    pub elapsed: std::time::Duration,
}

impl ClosedSpan {
    /// The field `key` of the span.
    pub fn field(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(String::as_str)
    }

    /// The field `key` of the span, or of the nearest span above it that has it.
    pub fn inherited(&self, key: &str) -> Option<&str> {
        self.field(key).or_else(|| {
            self.above
                .iter()
                .find_map(|(_, fields)| fields.get(key).map(String::as_str))
        })
    }
}

/// The spans that closed since the last [`take`](Self::take).
#[derive(Clone, Default)]
pub struct SpanLog(Arc<Mutex<Vec<ClosedSpan>>>);

impl SpanLog {
    pub fn take(&self) -> Vec<ClosedSpan> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The spans called `name`. The others stay.
    pub fn take_named(&self, name: &str) -> Vec<ClosedSpan> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (named, rest) = std::mem::take(&mut *all)
            .into_iter()
            .partition(|span| span.name == name);
        *all = rest;
        named
    }
}

/// Records the spans of this thread until the guard goes. Use it in a test on a
/// current-thread runtime, where each task runs on the thread of the test.
pub fn capture() -> (SpanLog, DefaultGuard) {
    keep_every_callsite_live();
    let log = SpanLog::default();
    let subscriber = tracing_subscriber::registry().with(Recorder(log.clone()));
    (log, tracing::subscriber::set_default(subscriber))
}

/// Tests run on many threads, each with its own default subscriber. While only
/// one subscriber exists, `tracing` asks the subscriber of the thread that first
/// reaches a call site, and a thread with none makes the site "never" for every
/// thread. A subscriber that is always there makes it ask all of them.
fn keep_every_callsite_live() {
    static GLOBAL: std::sync::Once = std::sync::Once::new();
    GLOBAL.call_once(|| {
        // An error means that a global subscriber is there already, which does
        // the same.
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    });
}

struct Began(std::time::Instant);

struct Recorder(SpanLog);

#[derive(Default)]
struct Visitor(Values);

impl Visit for Visitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        // The first value stays, as in the metrics layer.
        self.0
            .entry(field.name().to_owned())
            .or_insert_with(|| value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0
            .entry(field.name().to_owned())
            .or_insert_with(|| format!("{value:?}"));
    }
}

impl<S> tracing_subscriber::Layer<S> for Recorder
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attributes: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let mut values = Visitor::default();
        attributes.record(&mut values);
        let span = ctx.span(id).unwrap();
        span.extensions_mut().insert(values);
        span.extensions_mut()
            .insert(Began(std::time::Instant::now()));
    }

    fn on_record(&self, id: &span::Id, record: &span::Record<'_>, ctx: Context<'_, S>) {
        let span = ctx.span(id).unwrap();
        record.record(span.extensions_mut().get_mut::<Visitor>().unwrap());
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        let span = ctx.span(&id).unwrap();
        let fields = span.extensions().get::<Visitor>().unwrap().0.clone();
        let above = span
            .scope()
            .skip(1)
            .map(|parent| {
                let fields = parent.extensions().get::<Visitor>().unwrap().0.clone();
                (parent.name().to_owned(), fields)
            })
            .collect();
        let elapsed = span
            .extensions()
            .get::<Began>()
            .map_or_else(Default::default, |began| began.0.elapsed());
        let closed = ClosedSpan {
            name: span.name().to_owned(),
            fields,
            above,
            elapsed,
        };
        self.0
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(closed);
    }
}
