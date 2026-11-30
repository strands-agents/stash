//! The spans of the metrics, as traces. `tracing-opentelemetry` makes the SDK
//! spans, and `opentelemetry-otlp` posts them. This module adds what the SDKs
//! cannot know: the mount of each span ([`MountContext`], [`Router`]), and
//! which fields leave the process ([`fields::EXPORTED`]).

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

use opentelemetry::trace::{SpanKind, Status, TracerProvider as _};
use opentelemetry::{Context, ContextGuard, KeyValue};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{Compression, Protocol, RetryPolicy, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{Span, SpanData, SpanProcessor};
use tracing::subscriber::Interest;
use tracing::{Subscriber, span};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{dynamic_filter_fn, filter_fn};
use tracing_subscriber::layer::Context as LayerContext;
use tracing_subscriber::registry::LookupSpan;

use crate::exporter::Failing;
use crate::layer::{Fields, Recorders, is_ours};
use crate::names::{fields, span_names};
use crate::post::{Export, Poster};
use crate::provider;

/// A span goes to the span processor of its mount's recorder, if it has one.
pub fn traces_layer<S>(recorders: &Recorders) -> impl Layer<S> + Send + Sync
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    let tracer = provider::tracer_provider(Router {
        recorders: recorders.clone(),
    })
    .tracer("stash");
    let exporting = recorders.clone();
    // Only the spans of the workspace reach the layer, and no event: an event
    // holds the text of a log line, which can name a path or a query.
    let spans = tracing_opentelemetry::layer()
        .with_tracer(tracer)
        .with_location(false)
        .with_threads(false)
        .with_level(false)
        .with_target(false)
        .with_tracked_inactivity(false)
        .with_filter(
            // No span is made while no mount exports spans. The callsite part is
            // cached, and the count is read for each span.
            dynamic_filter_fn(move |metadata, _| {
                exported_span(metadata) && exporting.exports_spans()
            })
            .with_callsite_filter(|metadata| {
                if exported_span(metadata) {
                    Interest::sometimes()
                } else {
                    Interest::never()
                }
            }),
        );
    let mounts = MountContext {
        recorders: recorders.clone(),
    }
    .with_filter(filter_fn(|metadata| {
        is_ours(metadata) && metadata.name() == span_names::MOUNT
    }));
    mounts.and_then(spans)
}

fn exported_span(metadata: &tracing::Metadata<'_>) -> bool {
    is_ours(metadata) && metadata.name() != span_names::MOUNT
}

/// The mount whose work a span is, as a value of the OpenTelemetry context.
#[derive(Clone, Debug)]
struct MountName(Arc<str>);

thread_local! {
    // A `ContextGuard` is not `Send`, so it cannot live in the span extensions.
    static ENTERED: RefCell<Vec<(span::Id, ContextGuard)>> = const { RefCell::new(Vec::new()) };
}

/// Puts the name of the mount in the context while its `mount` span is entered.
/// The `mount` span lives as long as the mount, so it is not exported. Each span
/// below it starts from this context, or from its parent's, so it gets the name.
struct MountContext {
    recorders: Recorders,
}

impl<S> Layer<S> for MountContext
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attributes: &span::Attributes<'_>,
        id: &span::Id,
        ctx: LayerContext<'_, S>,
    ) {
        let Some(span) = ctx.span(id) else { return };
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        if let Some(mount) = fields.mount {
            span.extensions_mut().insert(MountName(mount.into()));
        }
    }

    fn on_enter(&self, id: &span::Id, ctx: LayerContext<'_, S>) {
        if !self.recorders.exports_spans() {
            return;
        }
        let Some(span) = ctx.span(id) else { return };
        let Some(name) = span.extensions().get::<MountName>().cloned() else {
            return;
        };
        let guard = Context::current_with_value(name).attach();
        ENTERED.with(|entered| entered.borrow_mut().push((id.clone(), guard)));
    }

    fn on_exit(&self, id: &span::Id, _ctx: LayerContext<'_, S>) {
        ENTERED.with(|entered| {
            let mut entered = entered.borrow_mut();
            if let Some(at) = entered.iter().rposition(|(held, _)| held == id) {
                entered.remove(at);
            }
        });
    }
}

/// The one processor of the tracer provider: it sends each span to the
/// processor of its mount, so each mount keeps its own collector.
struct Router {
    recorders: Recorders,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Router")
    }
}

impl SpanProcessor for Router {
    fn on_start(&self, span: &mut Span, cx: &Context) {
        use opentelemetry::trace::Span as _;
        if let Some(MountName(mount)) = cx.get::<MountName>() {
            span.set_attribute(KeyValue::new(fields::MOUNT, mount.clone()));
        }
    }

    fn on_end(&self, span: SpanData) {
        let Some(mount) = text(&span.attributes, fields::MOUNT) else {
            return;
        };
        if let Some(recorder) = self.recorders.get(&mount) {
            recorder.span(exported(span));
        }
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: std::time::Duration) -> OTelSdkResult {
        Ok(())
    }
}

fn text(attributes: &[KeyValue], key: &str) -> Option<String> {
    attributes
        .iter()
        .find(|attribute| attribute.key.as_str() == key)
        .map(|attribute| attribute.value.as_str().into_owned())
}

/// `span` with the fields of [`fields::EXPORTED`] only. Each keeps its first
/// value, as the metrics do. An outcome other than `ok` or `unsent` is an
/// error; no outcome means the work was dropped.
fn exported(mut span: SpanData) -> SpanData {
    let mut seen = HashSet::new();
    span.attributes.retain(|attribute| {
        let key = attribute.key.as_str();
        fields::EXPORTED.contains(&key) && seen.insert(key.to_owned())
    });
    if span.name == span_names::REQUEST {
        span.span_kind = SpanKind::Client;
    }
    let outcome = text(&span.attributes, fields::OUTCOME);
    span.status = match outcome.as_deref() {
        // A request that never left is no error of the service, as the metrics count it.
        Some("ok" | fields::OUTCOME_UNSENT) => Status::Unset,
        Some(label) => Status::error(label.to_owned()),
        None if matches!(&*span.name, span_names::REQUEST | span_names::OPERATION) => {
            Status::error("dropped")
        }
        None => Status::Unset,
    };
    span
}

/// The span exporter of `export`. Each setting that an `OTEL_EXPORTER_OTLP_*`
/// variable could change is given, and [`Post`] drops the headers that they add.
pub(crate) fn span_exporter(export: &Export) -> Result<opentelemetry_otlp::SpanExporter, String> {
    let poster = Poster::to(export, "traces")?;
    let endpoint = poster.url().to_string();
    opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_http_client(Post {
            poster,
            failing: Failing::default(),
        })
        .with_endpoint(endpoint)
        .with_protocol(Protocol::HttpBinary)
        .with_compression(Compression::Gzip)
        .with_timeout(export.timeout)
        .with_retry_policy(RetryPolicy::disabled())
        .build()
        .map_err(|error| format!("the span exporter could not start: {error}"))
}

/// The HTTP client of the span exporter. Only the body and the content coding
/// of the request go out, through the [`Poster`], so a header that an `OTEL_*`
/// variable adds is never sent. It runs on the thread of the SDK processor,
/// outside an async runtime, where the poster may block.
#[derive(Debug)]
struct Post {
    poster: Poster,
    failing: Failing,
}

#[async_trait::async_trait]
impl HttpClient for Post {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let encoding = request
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .cloned();
        let sent = self
            .poster
            .post_encoded(request.into_body().to_vec(), encoding);
        let name = format!("the trace export to {}", self.poster.host());
        self.failing.note(name, &sent);
        sent?;
        Ok(Response::builder().status(200).body(Bytes::new())?)
    }
}

#[cfg(test)]
pub(crate) mod tests;
