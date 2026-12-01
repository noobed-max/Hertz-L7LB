pub mod metrics;
pub mod propagation;

use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};
use tracing::info;

use crate::config::TelemetryConfig;

/// Initialize the telemetry pipeline.
///
/// Sets up:
/// 1. `tracing` with env-filter + stdout formatter (always on)
/// 2. OpenTelemetry OTLP span exporter (if otel_enabled)
/// 3. Prometheus metrics endpoint (if prometheus_enabled)
pub fn init_telemetry(config: &TelemetryConfig) {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));

    if config.otel_enabled {
        if let Some(endpoint) = &config.otel_endpoint {
            match init_otel_pipeline(endpoint, config.sample_rate) {
                Ok(tracer) => {
                    let otel_layer = tracing_opentelemetry::layer()
                        .with_tracer(tracer);

                    tracing_subscriber::registry()
                        .with(env_filter)
                        .with(tracing_subscriber::fmt::layer()
                            .with_target(true)
                            .with_thread_ids(true)
                            .with_level(true))
                        .with(otel_layer)
                        .init();

                    info!(
                        endpoint,
                        sample_rate = config.sample_rate,
                        "OpenTelemetry OTLP tracing initialized"
                    );
                    return;
                }
                Err(e) => {
                    eprintln!("Failed to init OTel pipeline: {}. Falling back to stdout.", e);
                }
            }
        }
    }

    // Fallback: stdout only
    tracing_subscriber::registry()
        .with(env_filter)
        .with(tracing_subscriber::fmt::layer()
            .with_target(true)
            .with_thread_ids(true)
            .with_level(true))
        .init();

    info!("Telemetry initialized (stdout only)");
}

/// Initialize the OpenTelemetry OTLP tracing pipeline.
fn init_otel_pipeline(
    endpoint: &str,
    sample_rate: f64,
) -> Result<opentelemetry_sdk::trace::Tracer, Box<dyn std::error::Error + Send + Sync>> {
    use opentelemetry::trace::TracerProvider;
    use opentelemetry_sdk::trace::{self, Sampler};
    use opentelemetry_otlp::WithExportConfig;

    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint)
        .build()?;

    // Respect the caller's sampling decision when a `traceparent` arrives; sample root traces
    // at `sample_rate`.
    let root_sampler = if sample_rate >= 1.0 {
        Sampler::AlwaysOn
    } else if sample_rate <= 0.0 {
        Sampler::AlwaysOff
    } else {
        Sampler::TraceIdRatioBased(sample_rate)
    };
    let sampler = Sampler::ParentBased(Box::new(root_sampler));

    let provider = trace::TracerProvider::builder()
        .with_batch_exporter(exporter, opentelemetry_sdk::runtime::Tokio)
        .with_sampler(sampler)
        .with_resource(opentelemetry_sdk::Resource::new(vec![
            opentelemetry::KeyValue::new("service.name", "hertz-l7lb"),
            opentelemetry::KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
        ]))
        .build();

    let tracer = provider.tracer("hertz-l7lb");

    // W3C trace context: extract `traceparent`/`tracestate` from clients, inject into backends.
    opentelemetry::global::set_text_map_propagator(
        opentelemetry_sdk::propagation::TraceContextPropagator::new(),
    );

    // Set the global provider so shutdown can flush spans
    opentelemetry::global::set_tracer_provider(provider);

    Ok(tracer)
}

/// Graceful shutdown of telemetry exporters.
/// Flushes any pending spans/metrics before process exit.
pub fn shutdown_telemetry() {
    opentelemetry::global::shutdown_tracer_provider();
    info!("Telemetry pipeline shut down");
}