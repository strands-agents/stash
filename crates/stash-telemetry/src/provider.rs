//! The one place that builds the providers of the SDK, the metric reader, and
//! the span processor. Each setting that the SDK would read from an `OTEL_*`
//! variable is given here, so the environment has no effect.

use opentelemetry::KeyValue;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{Instrument, PeriodicReader, SdkMeterProvider, Stream};
use opentelemetry_sdk::trace::{
    BatchConfigBuilder, BatchSpanProcessor, OTEL_BSP_MAX_EXPORT_BATCH_SIZE_DEFAULT,
    OTEL_BSP_MAX_QUEUE_SIZE_DEFAULT, OTEL_BSP_SCHEDULE_DELAY_DEFAULT, Sampler, SdkTracerProvider,
    SpanExporter, SpanLimits, SpanProcessor,
};

use crate::names::{MAX_SERIES, SNAPSHOT_INTERVAL, fields, metric_names};

/// The resource of the telemetry of `mount`: the three attributes that the
/// snapshot documents. It is built with `builder_empty`, because
/// `Resource::builder` reads `OTEL_RESOURCE_ATTRIBUTES` and `OTEL_SERVICE_NAME`.
pub(crate) fn resource(version: &str, mount: &str) -> Resource {
    Resource::builder_empty()
        .with_attributes([
            KeyValue::new(metric_names::SERVICE_NAME, "strands-stash"),
            KeyValue::new(metric_names::SERVICE_VERSION, version.to_owned()),
            KeyValue::new(fields::MOUNT, mount.to_owned()),
        ])
        .build()
}

/// A provider with one reader that hands each snapshot to `exporter`.
pub(crate) fn build<E: PushMetricExporter>(
    version: &str,
    mount: &str,
    exporter: E,
) -> SdkMeterProvider {
    SdkMeterProvider::builder()
        .with_resource(resource(version, mount))
        .with_reader(reader(exporter))
        .with_view(series_limit)
        .build()
}

// `PeriodicReader::builder` reads `OTEL_METRIC_EXPORT_INTERVAL`, and a zero
// `with_interval` keeps that value. The interval here is a non-zero constant,
// so the variable has no effect. `clippy.toml` bans the method elsewhere.
#[expect(
    clippy::disallowed_methods,
    reason = "the one reader of the crate: its interval is explicit and not zero"
)]
fn reader<E: PushMetricExporter>(exporter: E) -> PeriodicReader<E> {
    PeriodicReader::builder(exporter)
        .with_interval(SNAPSHOT_INTERVAL)
        .build()
}

/// The span processor of one mount. A full queue drops the span, and no Stash
/// metric counts it.
// `BatchConfigBuilder::default` reads the `OTEL_BSP_*` variables. The SDK
// defaults are set again here, so the variables have no effect.
#[expect(
    clippy::disallowed_methods,
    reason = "the one span processor of the crate: each setting it reads from the environment is explicit"
)]
pub(crate) fn span_processor<E: SpanExporter + 'static>(
    version: &str,
    mount: &str,
    exporter: E,
) -> BatchSpanProcessor {
    let config = BatchConfigBuilder::default()
        .with_max_queue_size(OTEL_BSP_MAX_QUEUE_SIZE_DEFAULT)
        .with_max_export_batch_size(OTEL_BSP_MAX_EXPORT_BATCH_SIZE_DEFAULT)
        .with_scheduled_delay(OTEL_BSP_SCHEDULE_DELAY_DEFAULT)
        .build();
    let mut processor = BatchSpanProcessor::builder(exporter)
        .with_batch_config(config)
        .build();
    processor.set_resource(&resource(version, mount));
    processor
}

/// The one tracer provider of the process. Its default sampler, limits, and
/// resource read `OTEL_*` variables, so each is given.
#[expect(
    clippy::disallowed_methods,
    reason = "the one tracer provider of the crate: its sampler, limits, and resource are explicit"
)]
pub(crate) fn tracer_provider(router: impl SpanProcessor + 'static) -> SdkTracerProvider {
    SdkTracerProvider::builder()
        .with_sampler(Sampler::AlwaysOn)
        .with_span_limits(SpanLimits::default())
        .with_resource(Resource::builder_empty().build())
        .with_span_processor(router)
        .build()
}

fn series_limit(_instrument: &Instrument) -> Option<Stream> {
    // The build fails only for a limit of zero.
    Stream::builder()
        .with_cardinality_limit(MAX_SERIES)
        .build()
        .ok()
}

#[cfg(test)]
mod tests;
