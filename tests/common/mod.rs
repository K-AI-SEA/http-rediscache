//! A running cache, a stub upstream and a real Redis (`TEST_REDIS`, by default localhost:6379), shared by the tests.
#![allow(dead_code)] // each test binary uses its own part
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use http_rediscache::{
    Service,
    config::{Config, Settings},
};
use reqwest::Client;

#[derive(Clone)]
pub struct Seen {
    pub method: Method,
    pub target: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

type Requests = Arc<Mutex<Vec<Seen>>>;

/// Answers `v1`, `v2`, ... by call, so a cached answer can be told from a fresh one. Some paths shape the answer.
async fn upstream(State(requests): State<Requests>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let target = uri.path_and_query().unwrap().to_string();
    let call = {
        let mut requests = requests.lock().unwrap();
        requests.push(Seen { method, target, headers: headers.clone(), body });
        requests.len()
    };
    let answer = format!("v{call}");
    match uri.path() {
        "/503" => (StatusCode::SERVICE_UNAVAILABLE, answer).into_response(),
        "/max-age-5" => ([("cache-control", "max-age=5")], answer).into_response(),
        "/cookie" => ([("set-cookie", "session=secret")], answer).into_response(),
        "/slow" => {
            tokio::time::sleep(Duration::from_secs(3)).await;
            answer.into_response()
        }
        "/gzip" if headers["accept-encoding"].to_str().unwrap().contains("gzip") => {
            // printf 'hello compressed world' | gzip -n
            let body: &[u8] = &GZIPPED;
            ([("content-encoding", "gzip")], body).into_response()
        }
        _ => answer.into_response(),
    }
}

const GZIPPED: [u8; 42] = [
    31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 203, 72, 205, 201, 201, 87, 72, 206, 207, 45, 40, 74, 45, 46, 78, 77, 81, 40, 207, 47, 202, 73, 1,
    0, 161, 45, 148, 83, 22, 0, 0, 0,
];

pub fn redis_address() -> String {
    std::env::var("TEST_REDIS").unwrap_or_else(|_| "localhost:6379".into())
}

pub struct Test {
    pub service: Service,
    pub url: String,
    pub upstream: String,
    pub prefix: String,
    pub http: Client,
    requests: Requests,
}

/// What a caller gets: `X-Cache`, or the status when there is none, and the body.
pub type Reply = (String, String);

pub fn reply(state: &str, body: &str) -> Reply {
    (state.to_owned(), body.to_owned())
}

impl Test {
    pub async fn start(extra: &[(&str, &str)]) -> Self {
        let requests = Requests::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(upstream).with_state(requests.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (prefix, redis) = (format!("t-{}:", uuid::Uuid::new_v4()), redis_address());
        let mut settings = Settings::default();
        let common = [("ASPNETCORE_HTTP_PORTS", "0"), ("ConnectionStrings__Redis", &redis), ("Cache__KeyPrefix", &prefix)];
        common.iter().chain(extra).for_each(|(k, v)| settings.set(k, v));
        let service = http_rediscache::start(Config::parse(&settings).unwrap()).await.expect("needs a Redis at TEST_REDIS");
        let url = format!("http://localhost:{}", service.address.port());
        Self { service, url, upstream: address, prefix, http: Client::new(), requests }
    }

    pub fn cache_url(&self, path: &str, query: &str) -> String {
        format!("{}/cache?url={}{path}{query}", self.url, self.upstream)
    }

    pub async fn send(&self, request: reqwest::RequestBuilder) -> Reply {
        let response = request.send().await.unwrap();
        let state = response.headers().get("x-cache").map_or(response.status().as_str(), |v| v.to_str().unwrap()).to_owned();
        (state, response.text().await.unwrap())
    }

    pub async fn get(&self, path: &str, query: &str) -> Reply {
        self.send(self.http.get(self.cache_url(path, query))).await
    }

    pub async fn post(&self, path: &str, query: &str, json: &str) -> Reply {
        let request = self.http.post(self.cache_url(path, query)).header("content-type", "application/json");
        self.send(request.body(json.to_owned())).await
    }

    pub fn requests(&self) -> Vec<Seen> {
        self.requests.lock().unwrap().clone()
    }
}

pub async fn until<T>(what: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
