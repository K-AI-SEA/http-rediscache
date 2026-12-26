//! Calls to the upstream.
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::Result;
use axum::{
    body::Bytes,
    http::{
        HeaderValue, StatusCode,
        header::{CACHE_CONTROL, CONTENT_TYPE},
    },
};
use reqwest::{Client, redirect};
use tracing::{Instrument, Span, field::Empty, info_span};

use crate::{cache_control::CacheControl, request::CacheRequest, telemetry, telemetry::Metrics};

/// Connections are not used for longer than this, so that a host name whose address changed is looked up again.
const CLIENT_LIFETIME: Duration = Duration::from_secs(120);
const MAX_REDIRECTS: usize = 50;

pub struct Upstream {
    timeout: Duration,
    client: Mutex<(Client, Instant)>,
}

pub struct Answer {
    pub status: StatusCode,
    pub content_type: HeaderValue,
    pub cache_control: CacheControl,
    pub body: Bytes,
}

impl Upstream {
    pub fn new(timeout: Duration) -> Result<Self> {
        Ok(Self { timeout, client: Mutex::new((client(timeout)?, Instant::now())) })
    }

    pub async fn call(&self, request: &CacheRequest, metrics: &Metrics) -> Result<Answer> {
        let (method, url) = (&request.method, &request.url);
        let span = info_span!(
            "upstream",
            otel.name = %method,
            otel.kind = "client",
            otel.status_code = Empty,
            http.request.method = %method,
            http.response.status_code = Empty,
            server.address = url.host_str(),
            server.port = url.port_or_known_default(),
            url.full = &url[..url::Position::AfterPath], // the query may hold secrets
        );
        let start = Instant::now();
        let result = self.send(request, &span).instrument(span.clone()).await;
        let status = result.as_ref().ok().map(|a| a.status);
        metrics.called(method, url, status, start);
        if let Some(status) = status {
            span.record("http.response.status_code", status.as_u16());
        }
        if status.is_none_or(|s| s.is_client_error() || s.is_server_error()) {
            span.record("otel.status_code", "ERROR");
        }
        result
    }

    async fn send(&self, request: &CacheRequest, span: &Span) -> Result<Answer> {
        let mut headers = request.headers.clone();
        telemetry::pass_trace(span, &mut headers);
        let mut call = self.client()?.request(request.method.clone(), request.url.clone()).headers(headers);
        if request.method != reqwest::Method::GET {
            call = call.body(request.body.clone());
        }
        // For the answer to start. After that the client's read timeout ends one that stalls, but not one that is long.
        let answer = tokio::time::timeout(self.timeout, call.send()).await??;
        let header = |name| answer.headers().get(name).filter(|v: &&HeaderValue| v.to_str().is_ok_and(|v| !v.is_empty()));
        Ok(Answer {
            status: answer.status(),
            content_type: header(CONTENT_TYPE).cloned().unwrap_or(HeaderValue::from_static("application/octet-stream")),
            cache_control: CacheControl::of(answer.headers().get_all(CACHE_CONTROL)),
            body: answer.bytes().await?,
        })
    }

    fn client(&self) -> Result<Client> {
        let mut current = self.client.lock().unwrap_or_else(|e| e.into_inner());
        if current.1.elapsed() > CLIENT_LIFETIME {
            *current = (client(self.timeout)?, Instant::now()); // calls in flight finish on the old one
        }
        Ok(current.0.clone())
    }
}

fn client(timeout: Duration) -> Result<Client> {
    // Like the .NET client: too many redirects, or one from https to http, hand the caller the redirect itself.
    let redirects = redirect::Policy::custom(|attempt| {
        let downgrade = attempt.url().scheme() == "http" && attempt.previous().last().is_some_and(|u| u.scheme() == "https");
        if downgrade || attempt.previous().len() > MAX_REDIRECTS { attempt.stop() } else { attempt.follow() }
    });
    Ok(Client::builder().redirect(redirects).referer(false).read_timeout(timeout).build()?)
}
