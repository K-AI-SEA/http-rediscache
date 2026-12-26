//! `/cache` and `/health`.
use std::{sync::Arc, time::Instant};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{
        HeaderValue, Method, StatusCode,
        header::{AGE, ALLOW, CACHE_CONTROL, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use tracing::{Instrument, debug, error, field::Empty, info_span, warn};

use crate::{
    config::Config,
    request::CacheRequest,
    store::{Freshness, Store, now},
    telemetry::{self, Metrics},
    upstream::{Answer, Upstream},
};

/// The largest request body, as in the .NET versions.
const MAX_BODY: usize = 30_000_000;

pub struct App {
    pub config: Config,
    pub store: Store,
    pub upstream: Upstream,
    pub metrics: Metrics,
}

pub fn router(app: App) -> Router {
    // Not axum routes: callers of the .NET versions may use another case or a trailing slash.
    Router::new().fallback(route).with_state(Arc::new(app))
}

async fn route(State(app): State<Arc<App>>, request: Request) -> Response {
    let path = request.uri().path();
    let path = path.strip_suffix('/').unwrap_or(path);
    if path.eq_ignore_ascii_case("/health") {
        return health(&app).await;
    }
    if !path.eq_ignore_ascii_case("/cache") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let method = request.method().clone();
    if ![Method::GET, Method::POST, Method::PUT].contains(&method) {
        return (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, "GET, POST, PUT")]).into_response();
    }

    let start = Instant::now();
    let span = info_span!(
        "request",
        otel.name = %format_args!("{method} /cache"),
        otel.kind = "server",
        otel.status_code = Empty,
        http.request.method = %method,
        http.response.status_code = Empty,
        http.route = "/cache",
    );
    telemetry::join_trace(&span, request.headers());
    let response = cache(&app, request).instrument(span.clone()).await;
    span.record("http.response.status_code", response.status().as_u16());
    if response.status().is_server_error() {
        span.record("otel.status_code", "ERROR");
    }
    app.metrics.served(&method, response.status(), start);
    response
}

async fn health(app: &App) -> Response {
    let (status, body) = match app.store.ping().await {
        Ok(()) => (StatusCode::OK, r#"{"status":"healthy"}"#),
        Err(error) => {
            warn!("Redis is unreachable: {error:#}");
            (StatusCode::SERVICE_UNAVAILABLE, r#"{"status":"unhealthy"}"#)
        }
    };
    (status, [(CONTENT_TYPE, "application/json"), (CACHE_CONTROL, "no-store, no-cache")], body).into_response()
}

async fn cache(app: &Arc<App>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let Ok(body) = to_bytes(body, MAX_BODY).await else { return StatusCode::PAYLOAD_TOO_LARGE.into_response() };
    let request = CacheRequest::parse(&parts.method, parts.uri.query().unwrap_or_default(), &parts.headers, body, &app.config.key_prefix);
    let request = match request {
        Ok(request) => request,
        Err(message) => return (StatusCode::BAD_REQUEST, message).into_response(),
    };

    if request.cacheable && !request.skip_read {
        let entry = match app.store.get(&request.key).await {
            Ok(entry) => entry,
            Err(error) => {
                error!("Failed to read the cache: {error:#}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        if let Some(entry) = entry {
            let (freshness, age) = entry.meta.freshness(now(), app.config.stale_while_revalidate);
            let state = match freshness {
                Freshness::Fresh => Some("HIT"),
                Freshness::Stale => Some("STALE"),
                Freshness::Expired => None,
            };
            if let Some(state) = state {
                // Only GET is safe to repeat unasked.
                if freshness == Freshness::Stale && request.method == Method::GET {
                    tokio::spawn(refresh(app.clone(), request).in_current_span());
                }
                let content_type = HeaderValue::from_str(&entry.meta.content_type);
                let content_type = content_type.unwrap_or(HeaderValue::from_static("application/octet-stream"));
                return respond(StatusCode::OK, content_type, state, age, entry.body);
            }
        }
    }

    match app.upstream.call(&request, &app.metrics).await {
        Ok(answer) => {
            save(app, &request, &answer).await;
            respond(answer.status, answer.content_type, "MISS", 0, answer.body)
        }
        Err(error) => {
            warn!("Upstream call failed {} {}: {error:#}", request.method, &request.url[..url::Position::AfterPath]);
            (StatusCode::BAD_GATEWAY, "upstream unavailable").into_response()
        }
    }
}

async fn refresh(app: Arc<App>, request: CacheRequest) {
    match app.upstream.call(&request, &app.metrics).await {
        Ok(answer) => save(&app, &request, &answer).await,
        Err(error) => debug!("Background refresh failed {}: {error:#}", &request.url[..url::Position::AfterPath]),
    }
}

/// Caches an answer if it may be. The caller gets it whether or not Redis takes it.
async fn save(app: &App, request: &CacheRequest, answer: &Answer) {
    if !request.cacheable || !answer.status.is_success() {
        return;
    }
    let Some(ttl) = answer.cache_control.ttl(request.ttl, app.config.default_ttl.as_secs()) else { return };
    let content_type = answer.content_type.to_str().unwrap_or_default();
    if let Err(error) = app.store.set(&request.key, &answer.body, content_type, ttl).await {
        warn!("Failed to write cache entry {}: {error:#}", request.key);
    }
}

fn respond(status: StatusCode, content_type: HeaderValue, state: &'static str, age: u64, body: Bytes) -> Response {
    let mut response = (status, Body::from(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, content_type);
    headers.insert("x-cache", HeaderValue::from_static(state));
    headers.insert(AGE, age.into());
    response
}
