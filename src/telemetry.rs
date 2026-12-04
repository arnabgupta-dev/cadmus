//! Traces sent to an OpenTelemetry collector over OTLP, with the `otel` feature.
//!
//! Set up from the standard variables: `OTEL_EXPORTER_OTLP_ENDPOINT` (or
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`) turns it on, `OTEL_SERVICE_NAME` names the app (by
//! default its program's name), `OTEL_EXPORTER_OTLP_HEADERS` carries an API key, and
//! `OTEL_TRACES_SAMPLER` with `OTEL_TRACES_SAMPLER_ARG` keep a share of traces.

use std::sync::{Arc, OnceLock};

use axum::http::HeaderMap;
use opentelemetry::propagation::{Extractor, TextMapPropagator};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{SpanExporter, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::Layer;
use tracing_subscriber::registry::LookupSpan;

use crate::error::AdminError;

static PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();

fn set(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.trim().is_empty())
}

/// Whether spans are being exported.
pub(crate) fn enabled() -> bool {
    PROVIDER.get().is_some()
}

/// The layer exporting spans, if the variables ask for it.
///
/// # Errors
/// [`AdminError::Config`] if the exporter cannot be built (an endpoint that is not an
/// address, the system's certificates unreadable).
pub(crate) fn layer<S>() -> Result<Option<Box<dyn Layer<S> + Send + Sync>>, AdminError>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    let wanted = set("OTEL_EXPORTER_OTLP_ENDPOINT") || set("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT");
    let disabled = std::env::var("OTEL_SDK_DISABLED").is_ok_and(|v| v.eq_ignore_ascii_case("true"))
        || std::env::var("OTEL_TRACES_EXPORTER").is_ok_and(|v| v.eq_ignore_ascii_case("none"));
    if !wanted || disabled || PROVIDER.get().is_some() {
        return Ok(None);
    }
    // A blocking client makes a runtime of its own, which may not be made (or dropped) on
    // one of the app's: so on a thread of its own. The exporter sends from its own thread.
    let client = std::thread::spawn(http_client)
        .join()
        .map_err(|_| AdminError::Config("cannot start the OpenTelemetry exporter".into()))??;
    let exporter = SpanExporter::builder()
        .with_http()
        .with_http_client(client)
        .build()
        .map_err(|e| AdminError::Config(format!("OpenTelemetry exporter: {e}")))?;
    let mut resource = Resource::builder();
    if !set("OTEL_SERVICE_NAME") {
        let program = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "cadmus".to_owned());
        resource = resource.with_service_name(program);
    }
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource.build())
        .build();
    let tracer = provider.tracer("cadmus");
    let _ = PROVIDER.set(provider);
    Ok(Some(
        tracing_opentelemetry::layer().with_tracer(tracer).boxed(),
    ))
}

/// A client whose TLS uses `ring` and the operating system's certificate store, as for
/// logins through other sites.
fn http_client() -> Result<reqwest::blocking::Client, AdminError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = rustls_platform_verifier::Verifier::new(Arc::clone(&provider))
        .map_err(|e| AdminError::Config(format!("cannot load the system's certificates: {e}")))?;
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| AdminError::Config(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    reqwest::blocking::Client::builder()
        .tls_backend_preconfigured(tls)
        .timeout(std::time::Duration::from_secs(10))
        .user_agent(concat!("cadmus/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| AdminError::Config(format!("OpenTelemetry exporter: {e}")))
}

/// Sends the spans not yet sent, and stops the exporter.
pub(crate) fn shutdown() {
    if let Some(provider) = PROVIDER.get() {
        let _ = provider.shutdown();
    }
}

/// Flushes the spans when dropped, at the end of a command.
pub(crate) struct Flush;

impl Drop for Flush {
    fn drop(&mut self) {
        shutdown();
    }
}

struct Headers<'a>(&'a HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(axum::http::HeaderName::as_str).collect()
    }
}

/// Makes `span` part of the caller's trace, if the request carries a `traceparent` header.
pub(crate) fn follow(span: &tracing::Span, headers: &HeaderMap) {
    let context = TraceContextPropagator::new().extract(&Headers(headers));
    let _ = span.set_parent(context);
}
