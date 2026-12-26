//! An HTTP response cache backed by Redis, with stale-while-revalidate. See the README.
mod api;
mod cache_control;
pub mod config;
mod request;
mod store;
pub mod telemetry;
mod upstream;

use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result};
use axum::serve::ListenerExt;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{api::App, config::Config, store::Store, telemetry::Metrics, upstream::Upstream};

/// How long shutdown waits for requests in flight.
const DRAIN: Duration = Duration::from_secs(25);

/// A running service. `stop` it, then await `done`.
pub struct Service {
    pub address: SocketAddr,
    pub stop: CancellationToken,
    pub done: JoinHandle<()>,
}

pub async fn start(config: Config) -> Result<Service> {
    let store = Store::connect(&config.redis).await?;
    let upstream = Upstream::new(config.upstream_timeout)?;
    let listener = match TcpListener::bind(("::", config.port)).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind(("0.0.0.0", config.port)).await.with_context(|| format!("port {}", config.port))?, // no IPv6
    };
    let address = listener.local_addr()?;
    let app = api::router(App { config, store, upstream, metrics: Metrics::default() });
    info!("Listening on {address}");

    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let done = tokio::spawn(async move {
        let listener = listener.tap_io(|connection| {
            let _ = connection.set_nodelay(true);
        });
        let server = axum::serve(listener, app).with_graceful_shutdown(stopped.clone().cancelled_owned()).into_future();
        let server = tokio::spawn(server);
        stopped.cancelled().await;
        let _ = tokio::time::timeout(DRAIN, server).await;
    });
    Ok(Service { address, stop, done })
}
