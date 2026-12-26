use std::{
    io::{Read, Write},
    net::TcpStream,
    process::ExitCode,
    time::Duration,
};

use anyhow::Result;
use http_rediscache::{
    config::{self, Config, Settings},
    telemetry::Telemetry,
};
use tokio::signal::unix::{SignalKind, signal};

/// The work is waiting for the network, so more threads would only cost memory.
const MAX_THREADS: usize = 4;

fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--healthcheck") {
        return if healthy().unwrap_or(false) { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("[http-rediscache] Startup failed: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let config = Config::parse(&Settings::load()?)?;
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(MAX_THREADS);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(threads).enable_all().build()?;
    let telemetry = {
        let _context = runtime.enter(); // the gRPC exporter panics without a runtime
        Telemetry::start()?
    };
    let result = runtime.block_on(serve(config));
    telemetry.stop();
    result
}

async fn serve(config: Config) -> Result<()> {
    let (mut term, mut int) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    let service = tokio::select! {
        service = http_rediscache::start(config) => service?,
        _ = term.recv() => return Ok(()),
        _ = int.recv() => return Ok(()),
    };
    tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
    tracing::info!("Stopping: finishing requests in flight");
    service.stop.cancel();
    Ok(service.done.await?)
}

/// The container's HEALTHCHECK: the image has no shell or curl.
fn healthy() -> Result<bool> {
    let port = config::port(std::env::var("ASPNETCORE_HTTP_PORTS").ok().as_deref())?;
    let mut stream = TcpStream::connect(("localhost", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    Ok(reply.starts_with("HTTP/1.1 200"))
}
