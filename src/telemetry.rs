//! Logs, traces and metrics. Traces and metrics go to the OTLP collector that the standard `OTEL_*` variables name, from
//! threads of their own. Without an endpoint nothing is exported.
use std::time::Instant;

use anyhow::{Result, bail};
use axum::http::{HeaderMap, Method, StatusCode};
use opentelemetry::{KeyValue, global, metrics::Histogram, trace::TracerProvider};
use opentelemetry_http::{HeaderExtractor, HeaderInjector};
use opentelemetry_otlp::{MetricExporter, SpanExporter};
use opentelemetry_sdk::{
    Resource,
    metrics::SdkMeterProvider,
    propagation::TraceContextPropagator,
    resource::{EnvResourceDetector, TelemetryResourceDetector},
    trace::SdkTracerProvider,
};
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{EnvFilter, Layer, filter::LevelFilter, layer::SubscriberExt, util::SubscriberInitExt};
use url::Url;

const NAME: &str = "http-rediscache";
/// Seconds, as the HTTP semantic conventions advise.
const BUCKETS: [f64; 14] = [0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0];

pub struct Telemetry {
    traces: Option<SdkTracerProvider>,
    metrics: Option<SdkMeterProvider>,
}

impl Telemetry {
    /// Call it once, before the service starts.
    pub fn start() -> Result<Self> {
        let mut resource = Resource::builder_empty()
            // Replicas need an id each, or their metrics overwrite one another. Whatever OTEL_* sets comes first.
            .with_attribute(KeyValue::new("service.instance.id", uuid::Uuid::new_v4().to_string()))
            .with_service_name(NAME)
            .with_detectors(&[Box::new(TelemetryResourceDetector), Box::new(EnvResourceDetector::new())]);
        if let Some(name) = variable("OTEL_SERVICE_NAME") {
            resource = resource.with_service_name(name);
        }
        let resource = resource.build();
        let mut telemetry = Self { traces: None, metrics: None };
        if exported("TRACES") {
            global::set_text_map_propagator(TraceContextPropagator::new());
            let exporter = match over_http("TRACES")? {
                true => SpanExporter::builder().with_http().build()?,
                false => SpanExporter::builder().with_tonic().build()?,
            };
            telemetry.traces = Some(SdkTracerProvider::builder().with_resource(resource.clone()).with_batch_exporter(exporter).build());
        }
        if exported("METRICS") {
            let exporter = match over_http("METRICS")? {
                true => MetricExporter::builder().with_http().build()?,
                false => MetricExporter::builder().with_tonic().build()?,
            };
            let metrics = SdkMeterProvider::builder().with_resource(resource).with_periodic_exporter(exporter).build();
            global::set_meter_provider(metrics.clone());
            telemetry.metrics = Some(metrics);
        }
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        let logs = tracing_subscriber::fmt::layer().with_ansi(false).with_filter(filter);
        let spans = telemetry.traces.as_ref().map(|t| {
            let layer = tracing_opentelemetry::layer().with_tracer(t.tracer(NAME));
            layer.with_location(false).with_threads(false).with_target(false).with_tracked_inactivity(false).with_filter(LevelFilter::INFO)
        });
        tracing_subscriber::registry().with(logs).with(spans).init();
        Ok(telemetry)
    }

    /// Sends what is left. Both at once, as each may wait 5 s for an absent collector.
    pub fn stop(self) {
        std::thread::scope(|s| {
            s.spawn(|| self.traces.map(|t| t.shutdown()));
            s.spawn(|| self.metrics.map(|m| m.shutdown()));
        });
    }
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Whether a signal has an endpoint and is not switched off. The SDK reads the other variables itself.
fn exported(signal: &str) -> bool {
    let on = variable(&format!("OTEL_{signal}_EXPORTER")).is_none_or(|v| v != "none");
    on && (variable("OTEL_EXPORTER_OTLP_ENDPOINT").is_some() || variable(&format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT")).is_some())
}

fn over_http(signal: &str) -> Result<bool> {
    let protocol = variable(&format!("OTEL_EXPORTER_OTLP_{signal}_PROTOCOL")).or_else(|| variable("OTEL_EXPORTER_OTLP_PROTOCOL"));
    match protocol.as_deref() {
        None | Some("grpc") => Ok(false),
        Some("http/protobuf") => Ok(true),
        Some(other) => bail!("OTEL_EXPORTER_OTLP_PROTOCOL must be grpc or http/protobuf, not '{other}'"),
    }
}

/// Puts a new span in the trace that `headers` name. A span that has been entered has started, and can no longer move.
pub fn join_trace(span: &Span, headers: &HeaderMap) {
    let caller = global::get_text_map_propagator(|p| p.extract(&HeaderExtractor(headers)));
    let _ = span.set_parent(caller);
}

/// Makes `headers` name the span. Without tracing they stay as they are, so the caller's trace still passes through.
pub fn pass_trace(span: &Span, headers: &mut HeaderMap) {
    global::get_text_map_propagator(|p| p.inject_context(&span.context(), &mut HeaderInjector(headers)));
}

/// The two durations of the HTTP semantic conventions. Without a meter provider this does nothing.
pub struct Metrics {
    server: Histogram<f64>,
    client: Histogram<f64>,
}

impl Default for Metrics {
    fn default() -> Self {
        let meter = global::meter(NAME);
        let seconds = |name| meter.f64_histogram(name).with_unit("s").with_boundaries(BUCKETS.to_vec()).build();
        Self { server: seconds("http.server.request.duration"), client: seconds("http.client.request.duration") }
    }
}

impl Metrics {
    pub fn served(&self, method: &Method, status: StatusCode, start: Instant) {
        let route = KeyValue::new("http.route", "/cache");
        self.server
            .record(start.elapsed().as_secs_f64(), &[method_of(method), status_of(status), route, KeyValue::new("url.scheme", "http")]);
    }

    /// `status` is `None` when the upstream did not answer.
    pub fn called(&self, method: &Method, url: &Url, status: Option<StatusCode>, start: Instant) {
        let outcome = status.map_or(KeyValue::new("error.type", "unavailable"), status_of);
        let host = KeyValue::new("server.address", url.host_str().unwrap_or_default().to_owned());
        let port = KeyValue::new("server.port", i64::from(url.port_or_known_default().unwrap_or_default()));
        self.client.record(start.elapsed().as_secs_f64(), &[method_of(method), outcome, host, port]);
    }
}

fn method_of(method: &Method) -> KeyValue {
    KeyValue::new("http.request.method", method.to_string())
}

fn status_of(status: StatusCode) -> KeyValue {
    KeyValue::new("http.response.status_code", i64::from(status.as_u16()))
}
