//! `embra-qnmd` — Neuro-Geometric World-State Co-Processor Daemon (`127.0.0.1:50004`).

use anyhow::Result;
use embra_qnmd::config::Config;
use embra_qnmd::start_on_listener;
use tokio::net::TcpListener;
use tracing::info;

fn log_filter() -> tracing_subscriber::EnvFilter {
    std::env::var("RUST_LOG")
        .ok()
        .and_then(|spec| tracing_subscriber::EnvFilter::try_new(spec).ok())
        .unwrap_or_else(|| tracing_subscriber::EnvFilter::new("info"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .with_ansi(false)
        .log_internal_errors(false)
        .init();

    let config = Config::from_args();
    info!(
        grpc = %config.grpc,
        trust_addr = %config.trust_addr,
        store_dir = %config.store_dir.display(),
        roll_back = config.roll_back,
        "embra-qnmd starting"
    );

    let listener = TcpListener::bind(config.grpc).await?;
    let daemon = start_on_listener(config, listener).await?;

    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    terminate.recv().await;
    info!("embra-qnmd received SIGTERM; flushing replay.ring and stopping");
    let ended = daemon.shutdown().await;
    // What was to be written is written, or given up within its time. A score or a frame that
    // is still computed is answered to nobody now, and the process does not wait for it: the
    // runtime's own end would, without a bound.
    match ended {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            tracing::error!("embra-qnmd did not end in order: {e:#}");
            std::process::exit(1)
        }
    }
}
