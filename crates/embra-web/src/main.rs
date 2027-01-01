//! embra-web — embraOS self-hosted web console.
//!
//! Serves an enterprise web shell (Leptos/WASM) that wraps the *real*
//! `embra-console` ratatui TUI in an xterm.js pane, bridged over a
//! PTY→WebSocket connection. The brain is single-conversation by
//! construction, so there is exactly one shared PTY + one `embra-console`
//! child per process; multiple browsers attach to it with single-writer +
//! read-only-observer + takeover arbitration (see `arbiter`).
//!
//! See the approved plan for the full architecture.

mod access;
mod activity_bridge;
mod activity_feed;
mod api_tools;
mod arbiter;
mod assets;
mod backups;
mod ca;
mod chat_bridge;
mod files;
mod gateway;
mod gpu_meter;
mod media;
mod models;
mod config;
mod console_url;
mod login;
mod metrics;
mod pty_bridge;
mod server;
mod sessions;
mod stop;
mod swarm_bridge;
mod swarm_control;
mod swarm_feed;
mod theme;
mod font;
#[cfg(test)]
mod theme_contract;
#[cfg(test)]
mod font_contract;
#[cfg(test)]
mod swarm_contract;
#[cfg(test)]
mod view_contract;
mod state;
mod status;
mod tls;
mod tool_bridge;
mod tool_feed;
mod ws;
mod ws_activity;
mod ws_chat;
mod ws_feed;
mod ws_swarm;
mod ws_tools;

use std::sync::{Arc, Mutex};

use activity_feed::ActivityFeed;
use arbiter::Arbiter;
use config::WebConfig;
use pty_bridge::PtyBridge;
use state::AppState;
use tool_feed::ToolFeed;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "embra_web=info".into()),
        )
        // The log is a file: no colour codes in its lines.
        .with_ansi(false)
        // Never the subscriber's own eprintln! complaint: a panic when the log
        // file refuses a write.
        .log_internal_errors(false)
        .init();

    let cfg = WebConfig::from_args();
    // The two doors, before anything else: a socket embrad handed over is
    // closed to this process's children from here on (`server::Door::of`).
    let console_door = server::Door::of(cfg.console_door, cfg.port);
    let swarm_door = server::Door::of(cfg.swarm_door, cfg.swarm_port);
    tracing::info!(
        port = cfg.port,
        swarm_port = cfg.swarm_port,
        apid = %cfg.apid_addr,
        trust = %cfg.trust_addr,
        console = %cfg.console_bin,
        "embra-web starting"
    );

    // Serving cert from trustd (retries through its warm-up window). It
    // names this machine, so it is asked for again when the machine's name
    // or addresses change, after the clock was set and before it ends.
    let trust = tls::TrustLink::at(cfg.trust_addr);
    let (server_config, leaf, asked) = tls::acquire(&trust).await?;
    tracing::info!("obtained serving cert from embra-trustd");
    tokio::spawn(tls::keep_current(trust.clone(), leaf, asked));
    // The gateway and the swarm service's loopback, as the web console
    // itself: the client certificate the trust service mints for the web
    // console's token.
    let web_tls = gateway::web_tls(&embra_common::tls::Trust { address: cfg.trust_addr, ..embra_common::tls::Trust::os() })
        .await
        .map_err(|e| anyhow::anyhow!("the web console has no certificate of its own for the services: {e}"))?;
    let gateway = gateway::Gateway::with(cfg.apid_addr, web_tls.clone());

    // The access token (`access.rs`): embrad's, or one of our own on the
    // host. In the OS it is never logged; the boot banner shows it.
    let from_env = cfg.token.is_some();
    let token: std::sync::Arc<str> = match cfg.token.clone() {
        Some(t) => t.into(),
        None => access::generate_token()?.into(),
    };
    if from_env {
        tracing::info!("{}", access::startup_line(true, cfg.port, cfg.swarm_port, &token));
    } else {
        println!("{}", access::startup_line(false, cfg.port, cfg.swarm_port, &token));
    }

    // One shared PTY + one embra-console child for the process lifetime;
    // arbiter governs which connected browser may type.
    let bridge = PtyBridge::spawn(cfg.console_bin.clone(), cfg.apid_addr.to_string());
    let state = AppState {
        bridge,
        arbiter: Arbiter::new(),
        cpu_snap: Arc::new(Mutex::new(None)),
        gateway: gateway.clone(),
        // One subscription to the brain's activity feed per process,
        // fanned out to every `/ws/activity` socket.
        activity: ActivityFeed::spawn(gateway.clone()),
        // One subscription to the brain's tool-call feed per process, kept
        // as a backlog and fanned out to every `/ws/tools` socket.
        tools: ToolFeed::spawn(gateway),
        // The GPUs' readings for the status strip, every five seconds.
        gpus: gpu_meter::GpuMeter::spawn(),
        token,
        backups_root: Arc::from(std::path::Path::new(backups::BACKUPS_ROOT)),
        theme_file: Arc::from(std::path::Path::new(embra_tools_core::theme::STATE_FILE)),
        font_file: Arc::from(std::path::Path::new(embra_tools_core::font::STATE_FILE)),
        updater: Arc::from(std::path::Path::new(backups::UPDATER)),
        backup_upload: Arc::new(tokio::sync::Mutex::new(())),
        models_root: Arc::from(std::path::Path::new(models::MODELS_ROOT)),
        model_terms: Arc::from(std::path::Path::new(models::MODEL_TERMS)),
        model_upload: Arc::new(tokio::sync::Mutex::new(())),
        trust,
        // The console login (`login.rs`): its record on STATE and the lock
        // stamp on `/run`, read at each request; its keeper looks once a
        // second.
        login: login::Gate::new(embra_boot::console_login::DIR, embra_boot::console_login::LOCK_PATH),
        doors: state::Doors::new(cfg.port, cfg.swarm_port),
        swarm_status: Arc::from(std::path::Path::new(embra_boot::swarm::STATUS_PATH)),
        ledger_status: Arc::from(std::path::Path::new(embra_boot::swarm::LEDGER_STATUS_PATH)),
        mdns_status: Arc::from(std::path::Path::new(embra_boot::mdns::STATUS_PATH)),
        // One subscription to the swarm service's watch stream per
        // process, folded and fanned out to every `/ws/swarm` socket. It
        // dials nothing while embrad's record says the swarm is off.
        swarm: swarm_feed::SwarmFeed::spawn(swarm_feed::SwarmdAt { addr: cfg.swarmd_addr, tls: web_tls }, Arc::from(std::path::Path::new(embra_boot::swarm::STATUS_PATH))),
        swarm_control: Arc::new(tokio::sync::Mutex::new(())),
        qnm_addr: cfg.qnm_addr,
        qnm_ca: Arc::from(std::path::Path::new(embra_common::tls::CA_PATH)),
    };
    tokio::spawn(login::keep(state.login.clone()));

    server::serve(console_door, swarm_door, state, server_config).await
}
