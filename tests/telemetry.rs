//! What the service traces and measures, seen by in-memory exporters. One test, as telemetry is global to the process.
mod common;

use common::*;
use opentelemetry::{
    global,
    trace::{SpanKind, TracerProvider},
};
use opentelemetry_sdk::{
    metrics::{InMemoryMetricExporter, SdkMeterProvider},
    propagation::TraceContextPropagator,
    trace::{InMemorySpanExporter, SdkTracerProvider},
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

#[tokio::test]
async fn a_request_its_redis_commands_and_the_upstream_call_join_the_callers_trace() {
    let (exported, metrics) = (InMemorySpanExporter::default(), InMemoryMetricExporter::default());
    let traces = SdkTracerProvider::builder().with_simple_exporter(exported.clone()).build();
    let meters = SdkMeterProvider::builder().with_periodic_exporter(metrics.clone()).build();
    global::set_text_map_propagator(TraceContextPropagator::new());
    global::set_meter_provider(meters.clone());
    tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(traces.tracer("test"))).init();

    let t = Test::start(&[]).await;
    let request = t.http.get(t.cache_url("/traced", "&token=secret")).header("traceparent", format!("00-{TRACE}-b7ad6b7169203331-01"));
    assert_eq!(t.send(request).await, reply("MISS", "v1"));

    let spans = until("the spans", async || {
        let spans = exported.get_finished_spans().unwrap().into_iter().filter(|s| s.span_context.trace_id().to_string() == TRACE);
        Some(spans.collect::<Vec<_>>()).filter(|s| s.len() == 4)
    });
    let spans = spans.await;
    let server = spans.iter().find(|s| s.span_kind == SpanKind::Server).unwrap();
    assert_eq!((&*server.name, &*server.parent_span_id.to_string()), ("GET /cache", "b7ad6b7169203331"));
    let clients: Vec<_> = spans.iter().filter(|s| s.span_kind == SpanKind::Client).collect();
    assert_eq!(clients.iter().map(|s| &*s.name).collect::<Vec<_>>(), ["MGET", "GET", "SET"]);
    assert!(clients.iter().all(|s| s.parent_span_id == server.span_context.span_id()));
    assert_eq!(t.requests()[0].headers["traceparent"], *format!("00-{TRACE}-{}-01", clients[1].span_context.span_id()));
    assert!(!format!("{spans:?}").contains("secret"), "a query may hold secrets");

    meters.force_flush().unwrap();
    let finished = metrics.get_finished_metrics().unwrap();
    let mut names: Vec<_> = finished.iter().flat_map(|r| r.scope_metrics()).flat_map(|s| s.metrics()).map(|m| m.name()).collect();
    names.sort();
    names.dedup();
    assert_eq!(names, ["http.client.request.duration", "http.server.request.duration"]);
}
