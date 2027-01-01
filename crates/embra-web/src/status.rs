//! `GET /api/status` — service-health dashboard feed.
//!
//! Re-runs the *same* probes the supervisor defines (raw TCP, and the
//! database's health over TLS under its own name; no reqwest),
//! independently. **Zero changes to PID-1 embrad**:
//! the supervisor's health logic is in-process and unexposed, so we just
//! observe the well-known localhost endpoints it manages. Frontend polls
//! this every 5 s.
//!
//! One row is not a localhost probe: `provider` — the active LLM
//! provider's endpoint health as the brain last measured it (5-minute
//! probe + after provider changes), read through the gateway's gRPC
//! (`GetSystemStatus`, the brain's own, asked as the web console itself).
//! It is omitted, not shown red, when nothing is configured yet or apid
//! cannot reach the brain — a missing pill means "unknown", a red one
//! means "down". The version comes the same way (`GetVersion`).

use std::collections::HashMap;
use std::time::Duration;

use axum::Json;
use prost::Message as _;
use axum::extract::State;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::metrics;
use crate::state::AppState;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Raw TCP connect check (what the supervisor's `Grpc` health does).
async fn tcp_ok(addr: &str) -> bool {
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// The database's health over TLS, as the supervisor asks it: its own name
/// under `localhost` verified under the copy of the machine's CA (`ca`),
/// `/_health` answered 200. No key: the health answers without one.
async fn database_up(ca: &std::path::Path, address: std::net::SocketAddr) -> bool {
    use embra_common::tls;
    let Ok(config) = tls::Authority::from_file(ca).and_then(|authority| tls::client_config(&authority, None, tls::ALPN_HTTP11)) else {
        return false;
    };
    matches!(tokio::time::timeout(PROBE_TIMEOUT, tls::http_get(config, address, tls::DATABASE_SERVICE, "/_health", &[])).await, Ok(Ok((200, _))))
}

/// `embra-qnmd`'s health over verified loopback TLS (`embra-qnmd.localhost`
/// against `ca`, nameless caller permitted by `RpcScope::Health`): returns
/// its `HealthResponse` so the status pill can distinguish active/validated,
/// unsealed Learning-Mode standby, degraded checkpoint rollback, and down.
async fn qnm_probe(
    ca: &std::path::Path,
    address: std::net::SocketAddr,
) -> Option<embra_common::proto::qnm::v1::HealthResponse> {
    use embra_common::proto::qnm::v1::HealthRequest;
    use embra_common::proto::qnm::v1::qnm_service_client::QnmServiceClient;
    use embra_common::tls;
    let config = tls::Authority::from_file(ca)
        .and_then(|authority| tls::client_config(&authority, None, tls::ALPN_H2))
        .ok()?;
    let fut = async {
        let channel = tls::channel_now(config, address, tls::QNM_SERVICE)
            .await
            .ok()?;
        let mut client = QnmServiceClient::new(channel).max_decoding_message_size(64 * 1024);
        client
            .get_health_and_invariants(HealthRequest {})
            .await
            .ok()
            .map(tonic::Response::into_inner)
    };
    tokio::time::timeout(PROBE_TIMEOUT, fut).await.ok().flatten()
}

/// `embra-qnmd`'s status pill (`phase2-qnm` experimental):
/// - `up` while ready and not in degraded fallback (tooltip shows generation,
///   `validated`/`unadmitted`, epoch, active graph nodes, replay ring, and `ψ` residual),
/// - `off` while in unsealed first-boot standby (grey, never a false alarm in Learning Mode),
/// - `fault` while running degraded `H₀` fallback after checkpoint corruption/rollback,
/// - `down` when `:50004` does not answer over verified TLS.
fn qnm_pill(
    port: u16,
    health: Option<&embra_common::proto::qnm::v1::HealthResponse>,
) -> Value {
    let svc_name = embra_common::tls::QNM_SERVICE;
    match health {
        Some(h) if h.ready && !h.degraded_baseline_only => {
            let mode = if h.model_admitted || h.active_model_generation >= 1 {
                "validated"
            } else {
                "unadmitted"
            };
            let detail = format!(
                "gRPC :{port} · gen {} ({mode}) · epoch {} · {} nodes · {} ring · ψ_res {:.3e}",
                h.active_model_generation,
                h.epoch_id,
                h.active_graph_nodes,
                h.replay_ring_entries,
                h.psi_residual
            );
            svc_state(svc_name, "up", &detail)
        }
        Some(h) if h.ready => {
            let detail = format!(
                "gRPC :{port} · degraded H₀ fallback (checkpoint rolled back) · {} nodes · {} ring",
                h.active_graph_nodes, h.replay_ring_entries
            );
            svc_state(svc_name, "fault", &detail)
        }
        Some(_) => svc_state(
            svc_name,
            "off",
            &format!("gRPC :{port} · standby (soul not yet sealed)"),
        ),
        None => svc_state(svc_name, "down", &format!("gRPC :{port}")),
    }
}

/// How much of an answer is read. The one that is asked for here is a line.
const ANSWER_MAX: u64 = 8 * 1024;

/// Raw HTTP/1.0 GET. Returns the response's text, its first [`ANSWER_MAX`]
/// bytes at most, if the status line carried 200.
async fn http_get(addr: &str, path: &str) -> Option<String> {
    let fut = async {
        let mut stream = TcpStream::connect(addr).await.ok()?;
        let req = format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n");
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = Vec::with_capacity(4096);
        // HTTP/1.0 + Connection: close → server closes after the body.
        stream.take(ANSWER_MAX).read_to_end(&mut buf).await.ok()?;
        Some(String::from_utf8_lossy(&buf).into_owned())
    };
    match tokio::time::timeout(PROBE_TIMEOUT, fut).await {
        Ok(Some(resp)) if is_http_200(&resp) => Some(resp),
        _ => None,
    }
}

/// Whether a response's status line says 200: the second field of its
/// first line, never a `200` somewhere in the body (#29; embrad's probe
/// reads the line the same way).
fn is_http_200(response: &str) -> bool {
    let line = response.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    matches!(parts.next(), Some(version) if version.starts_with("HTTP/")) && parts.next() == Some("200")
}

fn svc(name: &str, up: bool, detail: &str) -> Value {
    svc_state(name, if up { "up" } else { "down" }, detail)
}

/// A pill with a named state: `up`, `down`, `off` for a service the
/// operator switched off on purpose (grey, never red), or `fault` for one
/// that answers and cannot do its work.
fn svc_state(name: &str, state: &str, detail: &str) -> Value {
    json!({ "name": name, "state": state, "detail": detail })
}

/// The active LLM provider as apid's `/status` reports it: a `provider`
/// pill when the brain has probed one (`up`/`down`), `None` for
/// unknown/unconfigured or a non-200 answer.
fn provider_pill(services: &HashMap<String, String>) -> Option<Value> {
    let state = services.get("llm-provider")?.as_str();
    if state != "up" && state != "down" {
        return None;
    }
    let detail = services
        .get("llm-provider.detail")
        .map(String::as_str)
        .unwrap_or("LLM provider");
    Some(svc("provider", state == "up", detail))
}

/// How full the open session's context window is, as the brain's status
/// reports it (`context.tokens`, `context.window`, `context.detail`): the
/// strip's `CTX` meter. `None` while the brain names no reading; `window`
/// is null where the model's server reports none, and the page then shows
/// the tokens alone.
fn context_meter(services: &HashMap<String, String>) -> Option<Value> {
    let tokens: u64 = services.get("context.tokens")?.parse().ok()?;
    let window: Option<u64> = services.get("context.window").and_then(|window| window.parse().ok()).filter(|window| *window > 0);
    let detail = services.get("context.detail").cloned().unwrap_or_default();
    Some(json!({ "tokens": tokens, "window": window, "detail": detail }))
}

/// The provider gateway as the brain's status reports it from the
/// configuration: a `local-ai-gateway` pill, `up` while every provider
/// request goes through it and `off` while it is stored and off; `None`
/// when none is stored.
fn gateway_pill(services: &HashMap<String, String>) -> Option<Value> {
    let state = match services.get("local-ai-gateway")?.as_str() {
        "on" => "up",
        "off" => "off",
        _ => return None,
    };
    let detail = services
        .get("local-ai-gateway.detail")
        .map(String::as_str)
        .unwrap_or("WSDS Local AI Gateway");
    Some(svc_state("local-ai-gateway", state, detail))
}

/// The swarm service's pill (embraOS-Epoch-Swarm, experimental), from
/// embrad's record of it: `up` while it answers, `off` while its operator
/// has it switched off or the kernel line does, `down` while it is
/// started and does not answer yet, or cannot be kept; and `fault` while it
/// answers and cannot store what it is handed, by its own word
/// (`store_fault`). `None` on a machine without embrad's record. It is no
/// probe: the service is not kept while the swarm is off, and a refused
/// connection would read as a failure.
fn swarm_pill(status: Option<&embra_boot::swarm::Status>, store_fault: Option<&str>) -> Option<Value> {
    use embra_boot::swarm::ServiceState;
    let status = status?;
    if status.state == ServiceState::Running
        && let Some(why) = store_fault
    {
        let detail = format!("the swarm service (experimental). {}", embra_tools_core::swarm_page::store_fault_word(why));
        return Some(svc_state(embra_boot::swarm::SERVICE_NAME, "fault", &detail));
    }
    let state = match status.state {
        ServiceState::Running => "up",
        ServiceState::Off | ServiceState::Disabled => "off",
        ServiceState::Starting | ServiceState::Halted | ServiceState::Unavailable => "down",
    };
    let what = match status.state {
        ServiceState::Running => format!("gRPC :{} on loopback, links :{}, bus :{}/udp", embra_boot::swarm::LOOPBACK_PORT, embra_boot::swarm::LINK_PORT, embra_boot::swarm::BUS_PORT),
        ServiceState::Off => "switched off (/swarm on)".to_string(),
        ServiceState::Disabled => "off for this boot (embra.swarm=0)".to_string(),
        ServiceState::Starting => "starting".to_string(),
        ServiceState::Halted => "halted".to_string(),
        ServiceState::Unavailable => "unavailable".to_string(),
    };
    let detail = match status.reason.as_deref() {
        Some(reason) if !reason.is_empty() => format!("the swarm service (experimental): {what}: {reason}"),
        _ => format!("the swarm service (experimental): {what}"),
    };
    Some(svc_state(embra_boot::swarm::SERVICE_NAME, state, &detail))
}

/// The swarm's ledger database's pill (embraOS-Epoch-Swarm, experimental),
/// from embrad's record of it: `up` while it answers, `down` while it
/// starts, is given up or cannot be kept. None while the swarm is off or
/// the kernel line holds it off (the ledger's database runs only while the
/// swarm is on, and the swarm service's pill says why it is not), and on a
/// machine without the record. Like the swarm service's, it is no probe.
fn ledger_pill(status: Option<&embra_boot::swarm::Status>) -> Option<Value> {
    use embra_boot::swarm::ServiceState;
    let status = status?;
    let (state, what) = match status.state {
        ServiceState::Off | ServiceState::Disabled => return None,
        ServiceState::Running => (
            "up",
            format!("HTTPS :{} on loopback, replication :{}", embra_boot::swarm::LEDGER_PORT, embra_boot::swarm::LEDGER_REPLICATION_PORT),
        ),
        ServiceState::Starting => ("down", "starting".to_string()),
        ServiceState::Halted => ("down", "halted".to_string()),
        ServiceState::Unavailable => ("down", "unavailable".to_string()),
    };
    let detail = match status.reason.as_deref() {
        Some(reason) if !reason.is_empty() => format!("the swarm's ledger database (experimental): {what}: {reason}"),
        _ => format!("the swarm's ledger database (experimental): {what}"),
    };
    Some(svc_state(embra_boot::swarm::LEDGER_SERVICE_NAME, state, &detail))
}

/// mDNS's pill (experimental), from embrad's record of the responder:
/// `up` while it answers to the machine's name, `off` while `embra.swarm=0`
/// holds it off, `down` while it starts or asks whether the name is
/// another machine's, on a conflict, and when it cannot run. None while
/// mDNS is switched off, as on any machine that never switched it on, and
/// on a machine without the record.
fn mdns_pill(status: Option<&embra_boot::mdns::Status>) -> Option<Value> {
    use embra_boot::mdns::State;
    let status = status?;
    let name = status.name.as_deref().unwrap_or("its name under .local");
    let (state, what) = match status.state {
        State::Off => return None,
        State::Disabled => ("off", "off for this boot (embra.swarm=0)".to_string()),
        State::Starting => ("down", "starting".to_string()),
        State::Probing => ("down", format!("asking whether another machine answers to {name}")),
        State::Running => ("up", format!("answering to {name}, :{}/udp", embra_boot::mdns::PORT)),
        State::Conflict => ("down", format!("stopped: another machine answers to {name}; /network hostname <name> names this one")),
        State::Unavailable => ("down", "unavailable".to_string()),
    };
    let detail = match status.reason.as_deref() {
        Some(reason) if !reason.is_empty() => format!("mDNS (experimental): {what}: {reason}"),
        _ => format!("mDNS (experimental): {what}"),
    };
    Some(svc_state("mdns", state, &detail))
}

/// The gateway's word on the version and on the brain's status, over its
/// gRPC, asked as the web console itself (`GetVersion`, `GetSystemStatus`):
/// each `None` when it did not come within the probe's bound.
async fn from_the_gateway(gateway: &crate::gateway::Gateway) -> (Option<String>, Option<HashMap<String, String>>) {
    use embra_common::proto::apid::embra_api_client::EmbraApiClient;
    use embra_common::proto::apid::{GetSystemStatusRequest, GetVersionRequest};
    let Ok(channel) = gateway.channel(Some(PROBE_TIMEOUT)) else {
        return (None, None);
    };
    let asked = async {
        let mut client = EmbraApiClient::new(channel);
        let version = client.get_version(GetVersionRequest {}).await.ok().map(|reply| reply.into_inner().embraos_version).filter(|version| !version.is_empty());
        let services = client
            .get_system_status(GetSystemStatusRequest {})
            .await
            .ok()
            .and_then(|reply| embra_common::proto::brain::GetSystemStatusResponse::decode(reply.into_inner().payload.as_slice()).ok())
            .map(|status| status.services);
        (version, services)
    };
    tokio::time::timeout(PROBE_TIMEOUT * 2, asked).await.unwrap_or((None, None))
}

pub async fn api_status(State(state): State<AppState>) -> Json<Value> {
    // Every probe at once, each bounded by PROBE_TIMEOUT: with apid down,
    // the whole call takes one timeout, not two in a row (#40).
    let (wardson, trustd, apid_grpc, apid_http, brain, qnm_health, (version, brain_services)) = tokio::join!(
        database_up(std::path::Path::new(embra_common::tls::CA_PATH), embra_common::tls::DATABASE_ADDRESS),
        tcp_ok("127.0.0.1:50001"),
        tcp_ok("127.0.0.1:50000"),
        http_get("127.0.0.1:8443", "/health"),
        tcp_ok("127.0.0.1:50002"),
        qnm_probe(&state.qnm_ca, state.qnm_addr),
        from_the_gateway(&state.gateway),
    );

    let apid_up = apid_grpc && apid_http.is_some();
    let mut services = vec![
        svc("wardsondb", wardson, "HTTPS /_health :8090"),
        svc("embra-trustd", trustd, "gRPC :50001"),
        svc("embra-apid", apid_up, "gRPC :50000 + REST :8443"),
        svc("embra-brain", brain, "gRPC :50002"),
        qnm_pill(state.qnm_addr.port(), qnm_health.as_ref()),
        svc("embra-web", true, "HTTPS :3345 (self)"),
    ];
    if let Some(provider) = brain_services.as_ref().and_then(provider_pill) {
        services.push(provider);
    }
    if let Some(gateway) = brain_services.as_ref().and_then(gateway_pill) {
        services.push(gateway);
    }
    if let Some(swarm) = swarm_pill(embra_boot::swarm::read_status(&state.swarm_status).ok().flatten().as_ref(), state.swarm.store_fault().as_deref()) {
        services.push(swarm);
    }
    if let Some(ledger) = ledger_pill(embra_boot::swarm::read_status(&state.ledger_status).ok().flatten().as_ref()) {
        services.push(ledger);
    }
    if let Some(mdns) = mdns_pill(embra_boot::mdns::read_status(&state.mdns_status).ok().flatten().as_ref()) {
        services.push(mdns);
    }

    let version = version.map(Value::from).unwrap_or(Value::Null);

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let system = collect_system_metrics(&state);
    let look = embra_tools_core::font::read(&state.font_file);

    let pages = pages(&state);
    Json(json!({
        "services": services,
        "version": version,
        "ts": ts,
        "system": system,
        // The open session's context: the strip's `CTX` meter. Null until
        // the model has read a request of the session.
        "context": brain_services.as_ref().and_then(context_meter),
        // The machine's theme: an open page follows it at its next poll.
        "theme": embra_tools_core::theme::read(&state.theme_file).name,
        // The machine's font and size, followed the same way.
        "font": look.font.name,
        "font_size": look.size,
        "console_page": pages["console_page"],
        "swarm_page": pages["swarm_page"],
        "swarm": pages["swarm"],
    }))
}

/// What one page needs of the other and of the swarm (embraOS-Epoch-Swarm,
/// experimental): the two doors, each page linking to the other by its
/// port, with whether the swarm page's is open; and where the swarm stands
/// on this instance, for the console's page, which has no swarm feed of
/// its own (the display console of a member goes to the swarm page by it).
/// `swarm` is null while the swarm service does not answer.
fn pages(state: &AppState) -> Value {
    json!({
        "console_page": { "port": state.doors.console, "open": true },
        "swarm_page": { "port": state.doors.swarm, "open": state.doors.swarm_open() },
        "swarm": state.swarm.standing(),
    })
}

/// Snapshot CPU / memory / load / disk. Returns `Value::Null` when nothing
/// useful is available (non-Linux dev build, /proc read failure, etc.)
/// so the frontend can hide the meters cleanly.
fn collect_system_metrics(state: &AppState) -> Value {
    let curr_cpu = metrics::read_cpu_snapshot();
    let mem = metrics::read_mem_info();
    let load = metrics::read_loadavg();
    let data = metrics::read_disk_info("/embra/data");
    let state_fs = metrics::read_disk_info("/embra/state");

    // CPU% needs two samples. Swap curr into shared state; if a prev
    // existed, compute the delta-based percent. First poll → `null`.
    let cpu_pct = match curr_cpu {
        Some(curr) => {
            let prev = state.cpu_snap.lock().ok().and_then(|mut g| g.replace(curr));
            prev.and_then(|p| metrics::compute_cpu_pct(&p, &curr))
        }
        None => None,
    };

    // Per-partition percents so DATA and STATE render as their own pills.
    let data_pct = data.and_then(|d| d.used_pct());
    let state_pct = state_fs.and_then(|s| s.used_pct());

    if cpu_pct.is_none()
        && mem.is_none()
        && load.is_none()
        && data_pct.is_none()
        && state_pct.is_none()
    {
        return Value::Null;
    }

    // `available_parallelism` works cross-platform without /proc — it lets
    // the frontend color-code the LOAD pill relative to the core count.
    let cpu_count = std::thread::available_parallelism().map(|n| n.get()).ok();

    json!({
        "cpu_pct": cpu_pct,
        "cpu_count": cpu_count,
        "mem_total_bytes": mem.map(|m| m.total_bytes),
        "mem_used_bytes": mem.map(|m| m.used_bytes()),
        "mem_pct": mem.and_then(|m| m.used_pct()),
        "load1": load.map(|l| l.load1),
        "load5": load.map(|l| l.load5),
        "load15": load.map(|l| l.load15),
        "data_pct": data_pct,
        "data_total_bytes": data.map(|d| d.total_bytes),
        "data_used_bytes": data.map(|d| d.used_bytes()),
        "state_pct": state_pct,
        "state_total_bytes": state_fs.map(|s| s.total_bytes),
        "state_used_bytes": state_fs.map(|s| s.used_bytes()),
        // One a GPU the meter reads (`gpu_meter.rs`); none on a machine
        // without one, a virtual machine's among them.
        "gpus": state.gpus.readings(),
    })
}

#[cfg(test)]
mod database_probe_tests {
    use super::database_up;
    use embra_common::tls::test_support::{StandInDatabase, TestCa};

    /// The status strip asks the database over TLS under its own name, as
    /// the supervisor does: up when it answers its health, down under
    /// another name, under another CA, or without the CA's copy.
    #[tokio::test]
    async fn the_database_is_asked_over_tls_under_its_own_name() {
        let dir = std::env::temp_dir().join(format!("embra-web-database-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ca = TestCa::new();
        std::fs::write(dir.join("ca.crt"), &ca.pem).unwrap();
        std::fs::write(dir.join("other.crt"), TestCa::new().pem).unwrap();
        let database = StandInDatabase::start(&ca, "wardsondb.localhost", |_, _| (200, "{}".into())).await;
        assert!(database_up(&dir.join("ca.crt"), database.address).await);
        assert_eq!(database.seen(), [("/_health".to_string(), None)]);
        let elsewhere = StandInDatabase::start(&ca, "localhost", |_, _| (200, "{}".into())).await;
        assert!(!database_up(&dir.join("ca.crt"), elsewhere.address).await, "another name");
        assert!(!database_up(&dir.join("other.crt"), database.address).await, "another CA");
        assert!(!database_up(&dir.join("absent.crt"), database.address).await, "no CA's copy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `embra-qnmd`'s pill probes `GetHealthAndInvariants` over verified TLS
    /// under `embra-qnmd.localhost`, reporting `up` (with generation, admission
    /// mode, epoch, nodes, and ring count), `off` (Learning-Mode standby),
    /// `fault` (degraded `H₀` checkpoint rollback), and `down` (unreachable or
    /// wrong CA/CN).
    #[tokio::test]
    async fn qnm_pill_probes_over_verified_tls_and_maps_up_off_fault_and_down() {
        use super::{qnm_pill, qnm_probe};
        use embra_common::proto::qnm::v1::qnm_service_server::{QnmService, QnmServiceServer};
        use embra_common::proto::qnm::v1::*;
        use embra_common::tls::{self, Callers};
        use embra_common::tls::test_support::Usage;
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        use tonic::{Request, Response, Status};

        #[derive(Clone)]
        struct StandInQnm(Arc<Mutex<HealthResponse>>);

        #[tonic::async_trait]
        impl QnmService for StandInQnm {
            async fn push_world_deltas(&self, _: Request<PushWorldDeltasRequest>) -> Result<Response<EpochStateSummary>, Status> { Err(Status::unimplemented("")) }
            async fn evaluate_pre_flight(&self, _: Request<PreFlightRequest>) -> Result<Response<PreFlightResponse>, Status> { Err(Status::unimplemented("")) }
            async fn query_cognitive_frame(&self, _: Request<CognitiveFrameRequest>) -> Result<Response<CognitiveFrameResponse>, Status> { Err(Status::unimplemented("")) }
            async fn record_outcome(&self, _: Request<OutcomeRecord>) -> Result<Response<RecordAck>, Status> { Err(Status::unimplemented("")) }
            async fn get_health_and_invariants(&self, _: Request<HealthRequest>) -> Result<Response<HealthResponse>, Status> {
                Ok(Response::new(*self.0.lock().unwrap()))
            }
            async fn trigger_consolidation(&self, _: Request<ConsolidationRequest>) -> Result<Response<ConsolidationResponse>, Status> { Err(Status::unimplemented("")) }
            async fn health_check(&self, _: Request<embra_common::proto::common::HealthCheckRequest>) -> Result<Response<embra_common::proto::common::HealthCheckResponse>, Status> { Err(Status::unimplemented("")) }
        }

        let dir = std::env::temp_dir().join(format!("embra-web-qnm-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ca = TestCa::new();
        let ca_path = dir.join("ca.crt");
        let other_ca_path = dir.join("other.crt");
        std::fs::write(&ca_path, &ca.pem).unwrap();
        std::fs::write(&other_ca_path, TestCa::new().pem).unwrap();

        let shared = Arc::new(Mutex::new(HealthResponse {
            ready: true,
            degraded_baseline_only: false,
            active_model_generation: 2,
            psi_initial: 1.0,
            psi_current: 1.0,
            psi_residual: 0.0,
            active_graph_nodes: 492,
            replay_ring_entries: 16,
            epoch_id: 9,
            model_admitted: true,
            authored_inertia: false,
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let incoming = tls::serving(
            listener,
            &ca.authority(),
            &ca.service(tls::QNM_SERVICE, Usage::Server),
            Callers::OneOfOrNone(vec!["embra-brain".into()]),
        )
        .unwrap();
        let srv = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(QnmServiceServer::new(StandInQnm(shared.clone())))
                .serve_with_incoming(incoming),
        );

        // 1. Validated active generation -> `up`
        let h_up = qnm_probe(&ca_path, addr).await.expect("verified TLS probe");
        let pill_up = qnm_pill(port, Some(&h_up));
        assert_eq!(pill_up["name"], "embra-qnmd");
        assert_eq!(pill_up["state"], "up");
        assert!(pill_up["detail"].as_str().unwrap().contains("gen 2 (validated) · epoch 9 · 492 nodes · 16 ring"));

        // 2. Unsealed Learning Mode standby (`ready = false`) -> `off` (grey, never red)
        *shared.lock().unwrap() = HealthResponse { ready: false, degraded_baseline_only: true, ..Default::default() };
        let h_standby = qnm_probe(&ca_path, addr).await.unwrap();
        assert_eq!(qnm_pill(port, Some(&h_standby)), json!({
            "name": "embra-qnmd",
            "state": "off",
            "detail": format!("gRPC :{port} · standby (soul not yet sealed)"),
        }));

        // 3. Degraded `H₀` rollback (`ready = true, degraded_baseline_only = true`) -> `fault`
        *shared.lock().unwrap() = HealthResponse {
            ready: true,
            degraded_baseline_only: true,
            active_graph_nodes: 480,
            replay_ring_entries: 4,
            ..Default::default()
        };
        let h_deg = qnm_probe(&ca_path, addr).await.unwrap();
        let pill_fault = qnm_pill(port, Some(&h_deg));
        assert_eq!(pill_fault["state"], "fault");
        assert!(pill_fault["detail"].as_str().unwrap().contains("degraded H₀ fallback"));

        // 4. Wrong CA or unreachable port -> `None` -> `down`
        assert!(qnm_probe(&other_ca_path, addr).await.is_none());
        assert_eq!(qnm_pill(port, None), json!({
            "name": "embra-qnmd",
            "state": "down",
            "detail": format!("gRPC :{port}"),
        }));

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Whoever holds the health port while the gateway is away may write on
    /// and on: the first part is read, and no more.
    #[tokio::test]
    async fn an_answer_that_does_not_end_is_read_no_further_than_its_first_part() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (mut caller, _) = listener.accept().await.unwrap();
            let _ = caller.write_all(b"HTTP/1.0 200 OK\r\n\r\n").await;
            for _ in 0..64 {
                let _ = caller.write_all(&[b'x'; 4096]).await;
            }
            // It does not close: a reader that waits for the end waits on.
            std::future::pending::<()>().await;
        });
        let answer = http_get(&address, "/health").await.expect("its first part");
        assert_eq!(answer.len() as u64, ANSWER_MAX);
        server.abort();
    }

    #[test]
    fn only_the_status_line_says_whether_a_probe_passed() {
        assert!(is_http_200("HTTP/1.0 200 OK\r\n\r\n"));
        assert!(is_http_200("HTTP/1.1 200\r\n\r\n"));
        assert!(!is_http_200("HTTP/1.0 503 Service Unavailable\r\n\r\n{\"ok\":false,\"count\":200}"));
        assert!(!is_http_200("HTTP/1.0 404 Not Found\r\n\r\n200 OK"));
        assert!(!is_http_200("HTTP/1.0 2000 Odd\r\n\r\n"));
        assert!(!is_http_200("200 OK"), "a line without the protocol is not a status line");
        assert!(!is_http_200(""));
    }

    /// The swarm service's pill follows embrad's record: up while it
    /// answers, grey while it is off on purpose (the operator's switch,
    /// the kernel line), red while it is started and does not answer or
    /// could not be kept, with embrad's reason; and no pill at all on a
    /// machine without the record.
    /// The status names both doors and says where the swarm stands here:
    /// nothing while the swarm service does not answer, and the phase,
    /// this instance's role and the epoch once it does. The console's
    /// page reads all three: its link to the swarm page, and the display
    /// console's way there on a member.
    #[tokio::test]
    async fn the_status_names_both_doors_and_where_the_swarm_stands() {
        let (state, _input) = crate::state::AppState::stub();
        assert_eq!(
            pages(&state),
            json!({"console_page": {"port": 3345, "open": true}, "swarm_page": {"port": 3346, "open": false}, "swarm": null})
        );
        state.doors.set_swarm_open(true);
        let snapshot = embra_tools_core::swarm::Snapshot {
            phase: embra_tools_core::swarm::Phase::Suspended,
            this: embra_tools_core::swarm::This { role: embra_tools_core::swarm::Role::Member, ..Default::default() },
            epoch: Some(embra_tools_core::swarm::Epoch { id: "3f9a1c2e77b0".into(), ..Default::default() }),
            ..Default::default()
        };
        state.swarm.publish(embra_tools_core::swarm::SwarmMsg::Snapshot(Box::new(snapshot.clone())));
        let said = pages(&state);
        assert_eq!(said["swarm_page"], json!({"port": 3346, "open": true}));
        assert_eq!(said["swarm"], json!({"phase": "suspended", "role": "member", "epoch": "3f9a1c2e77b0", "paused_here": false}));
        // What the page reads it with is the type that wrote it.
        let read: embra_tools_core::swarm_page::Standing = serde_json::from_value(said["swarm"].clone()).unwrap();
        assert_eq!(embra_tools_core::swarm_page::console_display_goes(Some(&read), None), embra_tools_core::swarm_page::Go::ToSwarm);
        // Its operator holds its swarm turns: its own row says so, and its console is its operator's.
        let held = embra_tools_core::swarm::Snapshot {
            seq: snapshot.seq + 1,
            this: embra_tools_core::swarm::This { n: 2, ..snapshot.this.clone() },
            members: vec![embra_tools_core::swarm::Member { n: 2, paused: true, ..Default::default() }],
            ..snapshot
        };
        state.swarm.publish(embra_tools_core::swarm::SwarmMsg::Snapshot(Box::new(held)));
        let said = pages(&state);
        assert_eq!(said["swarm"]["paused_here"], json!(true));
        let read: embra_tools_core::swarm_page::Standing = serde_json::from_value(said["swarm"].clone()).unwrap();
        assert!(!embra_tools_core::swarm_page::console_is_the_swarms(&read));
        assert_eq!(embra_tools_core::swarm_page::console_display_goes(Some(&read), None), embra_tools_core::swarm_page::Go::Stay);
        state.swarm.publish(embra_tools_core::swarm::SwarmMsg::Offline { service: "off".into(), reason: String::new() });
        assert_eq!(pages(&state)["swarm"], Value::Null);
    }

    #[test]
    fn the_swarm_services_pill_is_embrads_word_and_off_is_not_down() {
        use embra_boot::swarm::{ServiceState, Status};
        let pill = |status: Status| swarm_pill(Some(&status), None).unwrap();
        assert_eq!(swarm_pill(None, None), None);
        assert_eq!(
            pill(Status::of(ServiceState::Running)),
            json!({"name": "embra-swarmd", "state": "up", "detail": "the swarm service (experimental): gRPC :50003 on loopback, links :3347, bus :3346/udp"})
        );
        assert_eq!(pill(Status::of(ServiceState::Off)), json!({"name": "embra-swarmd", "state": "off", "detail": "the swarm service (experimental): switched off (/swarm on)"}));
        assert_eq!(pill(Status::of(ServiceState::Disabled))["state"], "off");
        assert_eq!(pill(Status::of(ServiceState::Starting))["state"], "down");
        assert_eq!(
            pill(Status::because(ServiceState::Halted, "it ended three times before it answered")),
            json!({"name": "embra-swarmd", "state": "down", "detail": "the swarm service (experimental): halted: it ended three times before it answered"})
        );
        assert_eq!(pill(Status::because(ServiceState::Unavailable, "no program"))["state"], "down");
    }

    /// A swarm service that answers and cannot store what it is handed is
    /// on no pill as up: the status route takes its own word from the feed
    /// and gives it with the pill, and only while the service answers.
    #[tokio::test]
    async fn a_swarm_service_that_stores_nothing_says_so_on_its_pill() {
        use embra_boot::swarm::{ServiceState, Status};
        use embra_tools_core::swarm::{Snapshot, SwarmMsg, This, shown};
        let (st, _input) = AppState::stub();
        let pill = async || {
            let Json(status) = api_status(State(st.clone())).await;
            status["services"].as_array().unwrap().iter().find(|pill| pill["name"] == "embra-swarmd").cloned().unwrap()
        };
        embra_boot::swarm::write_status(&st.swarm_status, &Status::of(ServiceState::Running)).unwrap();
        let says = |seq: u64, why: &str| SwarmMsg::Snapshot(Box::new(Snapshot { seq, this: This { store_fault: shown(why, 400), ..Default::default() }, ..Default::default() }));
        st.swarm.publish(says(1, ""));
        assert_eq!(pill().await["state"], "up");
        st.swarm.publish(says(2, "the disk is full"));
        assert_eq!(
            pill().await,
            json!({"name": "embra-swarmd", "state": "fault", "detail": "the swarm service (experimental). The swarm service cannot store what it is handed now: the disk is full. What this instance writes goes to the other members once it is on the disk, and waits here until then."})
        );
        embra_boot::swarm::write_status(&st.swarm_status, &Status::of(ServiceState::Starting)).unwrap();
        assert_eq!(pill().await["state"], "down", "one that does not answer is down");
        embra_boot::swarm::write_status(&st.swarm_status, &Status::of(ServiceState::Running)).unwrap();
        st.swarm.publish(says(3, ""));
        assert_eq!(pill().await["state"], "up");
    }

    /// The ledger database's pill is embrad's word for it: absent while the
    /// swarm is off or held off (the service's pill says so), up while the
    /// database answers, down while it starts and when it is given up or
    /// cannot run. The status route carries it after the service's pill,
    /// from the record on disk.
    #[tokio::test]
    async fn the_ledger_databases_pill_is_absent_while_the_swarm_is_off_and_down_while_it_does_not_answer() {
        use embra_boot::swarm::{ServiceState, Status};
        assert_eq!(ledger_pill(None), None);
        assert_eq!(ledger_pill(Some(&Status::of(ServiceState::Off))), None);
        assert_eq!(ledger_pill(Some(&Status::because(ServiceState::Disabled, "the swarm is switched off on the kernel line (embra.swarm=0)"))), None);
        assert_eq!(
            ledger_pill(Some(&Status::of(ServiceState::Running))),
            Some(json!({"name": "wardsondb-ledger", "state": "up", "detail": "the swarm's ledger database (experimental): HTTPS :8092 on loopback, replication :3348"}))
        );
        assert_eq!(
            ledger_pill(Some(&Status::because(ServiceState::Halted, "it ended three times before it answered"))),
            Some(json!({"name": "wardsondb-ledger", "state": "down", "detail": "the swarm's ledger database (experimental): halted: it ended three times before it answered"}))
        );
        for state in [ServiceState::Starting, ServiceState::Unavailable] {
            assert_eq!(ledger_pill(Some(&Status::of(state))).unwrap()["state"], "down", "{state:?}");
        }

        let (st, _input) = AppState::stub();
        let pills = |status: &Value| status["services"].as_array().unwrap().iter().map(|pill| pill["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let Json(status) = api_status(State(st.clone())).await;
        assert!(!pills(&status).contains(&"wardsondb-ledger".to_string()), "no record: {status}");
        embra_boot::swarm::write_status(&st.swarm_status, &Status::of(ServiceState::Running)).unwrap();
        embra_boot::swarm::write_status(&st.ledger_status, &Status::of(ServiceState::Running)).unwrap();
        let Json(status) = api_status(State(st.clone())).await;
        let names = pills(&status);
        let at = names.iter().position(|name| name == "embra-swarmd").expect("the service's pill");
        assert_eq!(names.get(at + 1).map(String::as_str), Some("wardsondb-ledger"), "{names:?}");
    }

    /// mDNS's pill is embrad's word for the responder: absent while mDNS is
    /// switched off, up while it answers to the name, down on a conflict,
    /// while it starts or asks and when it cannot run, off while the kernel
    /// line holds it off.
    #[test]
    fn the_responders_pill_is_absent_while_off_and_down_on_a_conflict() {
        use embra_boot::mdns::{State, Status};
        let named = |state: State| Status { state, name: Some("orrery.local".to_string()), reason: None };
        assert_eq!(mdns_pill(None), None);
        assert_eq!(mdns_pill(Some(&Status::of(State::Off))), None);
        assert_eq!(mdns_pill(Some(&named(State::Running))), Some(json!({"name": "mdns", "state": "up", "detail": "mDNS (experimental): answering to orrery.local, :5353/udp"})));
        assert_eq!(
            mdns_pill(Some(&named(State::Conflict))),
            Some(json!({"name": "mdns", "state": "down", "detail": "mDNS (experimental): stopped: another machine answers to orrery.local; /network hostname <name> names this one"}))
        );
        for state in [State::Starting, State::Probing, State::Unavailable] {
            assert_eq!(mdns_pill(Some(&named(state))).unwrap()["state"], "down", "{state:?}");
        }
        assert_eq!(mdns_pill(Some(&Status::of(State::Disabled))).unwrap()["state"], "off");
        let unavailable = Status { state: State::Unavailable, name: None, reason: Some("this image has no swarm service".to_string()) };
        assert_eq!(mdns_pill(Some(&unavailable)).unwrap()["detail"], "mDNS (experimental): unavailable: this image has no swarm service");
    }

    fn services(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
    }

    /// The strip's `CTX` meter is the brain's three rows: the tokens of the
    /// open session's last request, the window where one is reported, and
    /// the sentence for its tooltip. No rows, or no count, is no meter.
    #[test]
    fn the_context_meter_is_the_brains_rows_and_absent_without_a_reading() {
        let full = services(&[
            ("llm-provider", "up"),
            ("context.tokens", "209716"),
            ("context.window", "262144"),
            ("context.detail", "The last request of session 'main' was 209716 of the 262144 tokens qwen3.8-27b reads at once (80%)."),
        ]);
        assert_eq!(
            context_meter(&full),
            Some(json!({"tokens": 209716u64, "window": 262144u64, "detail": "The last request of session 'main' was 209716 of the 262144 tokens qwen3.8-27b reads at once (80%)."}))
        );
        // No window reported: the tokens alone.
        let bare = services(&[("context.tokens", "41000"), ("context.window", ""), ("context.detail", "The last request of session 'main' was 41000 tokens. How many m reads at once is not reported.")]);
        let meter = context_meter(&bare).expect("a meter");
        assert_eq!((meter["tokens"].as_u64(), meter["window"].is_null()), (Some(41000), true));
        assert_eq!(context_meter(&services(&[("context.tokens", "41000"), ("context.window", "0")])).unwrap()["window"], Value::Null);
        // No reading, or one that is no number: no meter.
        assert_eq!(context_meter(&services(&[("llm-provider", "up")])), None);
        assert_eq!(context_meter(&services(&[("context.tokens", "many"), ("context.window", "262144")])), None);
    }

    #[test]
    fn the_gateway_pill_is_up_while_on_off_while_stored_and_absent_otherwise() {
        let on = services(&[("local-ai-gateway", "on"), ("local-ai-gateway.detail", "every provider request goes through http://gateway.example.com:4000")]);
        let pill = gateway_pill(&on).expect("pill");
        assert_eq!(pill["name"], "local-ai-gateway");
        assert_eq!(pill["state"], "up");
        assert!(pill["detail"].as_str().unwrap().contains("gateway.example.com"));

        let off = services(&[("local-ai-gateway", "off"), ("local-ai-gateway.detail", "off; http://gateway.example.com:4000 kept")]);
        assert_eq!(gateway_pill(&off).unwrap()["state"], "off");

        // No gateway stored, or an unknown state → no pill.
        assert!(gateway_pill(&services(&[("llm-provider", "up")])).is_none());
        assert!(gateway_pill(&services(&[("local-ai-gateway", "maybe")])).is_none());
    }

    #[test]
    fn provider_pill_follows_the_brain_probe_state() {
        let up = services(&[("llm-provider", "up"), ("llm-provider.detail", "lm_studio · qwen/qwen3.8-27b · http://mac:1234 · model present · 12 ms · checked 3 s ago")]);
        let pill = provider_pill(&up).expect("pill");
        assert_eq!(pill["name"], "provider");
        assert_eq!(pill["state"], "up");
        assert!(pill["detail"].as_str().unwrap().contains("qwen3.8"));

        let down = services(&[("llm-provider", "down"), ("llm-provider.detail", "anthropic · claude-opus-5 · api.anthropic.com · unreachable · checked 9 s ago · timeout")]);
        assert_eq!(provider_pill(&down).unwrap()["state"], "down");

        // Unknown (nothing configured), or no entry → no pill.
        assert!(provider_pill(&services(&[("llm-provider", "unknown"), ("llm-provider.detail", "no LLM provider configured yet")])).is_none());
        assert!(provider_pill(&services(&[])).is_none());
    }

    /// The version and the brain's status come over the gateway's gRPC, as
    /// the web console itself: a gateway that takes the web console answers
    /// both, one that takes it not gives neither, and nothing is asked
    /// without a certificate.
    #[tokio::test]
    async fn the_version_and_the_brains_status_come_over_the_gateways_grpc() {
        use embra_common::tls::test_support::{TestCa, Usage};
        use embra_common::tls::{self, Callers};
        let ca = TestCa::new();
        let web = tls::client_config(&ca.authority(), Some(&ca.service("embra-web", Usage::Client)), tls::ALPN_H2).unwrap();
        let takes_web = stand_in::Gateway::default().serve(&ca, Callers::Only(vec!["embra-web".into()])).await;
        let (version, services) = from_the_gateway(&crate::gateway::Gateway::with(takes_web, web.clone())).await;
        assert_eq!(version.as_deref(), Some("0.0.0-stand-in"));
        assert_eq!(services.and_then(|services| services.get("llm-provider").cloned()).as_deref(), Some("up"));
        let takes_console = stand_in::Gateway::default().serve(&ca, Callers::Only(vec!["embra-console".into()])).await;
        assert_eq!(from_the_gateway(&crate::gateway::Gateway::with(takes_console, web)).await, (None, None));
        assert_eq!(from_the_gateway(&crate::gateway::Gateway::unreachable(takes_web)).await, (None, None));
    }

    pub(crate) mod stand_in {
        //! The gateway as far as the status strip and the chat's socket ask
        //! it.
        use embra_common::tls::test_support::{TestCa, Usage};
        use embra_common::tls::{self, Callers};
        use embra_common::proto::apid::embra_api_server::EmbraApi;
        use embra_common::proto::apid::*;
        use embra_common::proto::common;
        use prost::Message as _;
        use std::net::SocketAddr;
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_stream::Stream;
        use tonic::{Request, Response, Status, Streaming};

        /// In a conversation it says one long thing after the other, for as
        /// long as they are taken.
        #[derive(Default)]
        pub(crate) struct Gateway {
            /// How many it has said.
            pub said: Arc<AtomicUsize>,
            /// How many it says before it falls silent; none: without an end.
            pub most: Option<usize>,
        }

        impl Gateway {
            /// Serves these callers, with the gateway's certificate of this
            /// CA: where it is.
            pub async fn serve(self, ca: &TestCa, callers: Callers) -> SocketAddr {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let connections = tls::serving(listener, &ca.authority(), &ca.service("embra-apid", Usage::Server), callers).unwrap();
                tokio::spawn(tonic::transport::Server::builder().add_service(embra_api_server::EmbraApiServer::new(self)).serve_with_incoming(connections));
                address
            }

            /// Serves the web console: the way to it.
            pub async fn start(self) -> crate::gateway::Gateway {
                let ca = TestCa::new();
                let address = self.serve(&ca, Callers::Only(vec!["embra-web".into()])).await;
                let web = tls::client_config(&ca.authority(), Some(&ca.service("embra-web", Usage::Client)), tls::ALPN_H2).unwrap();
                crate::gateway::Gateway::with(address, web)
            }
        }

        fn not_here() -> Status {
            Status::unimplemented("stand-in gateway")
        }

        #[tonic::async_trait]
        impl EmbraApi for Gateway {
            type ConverseStream = Pin<Box<dyn Stream<Item = Result<ConversationResponse, Status>> + Send>>;
            async fn converse(&self, _: Request<Streaming<ConversationRequest>>) -> Result<Response<Self::ConverseStream>, Status> {
                use embra_common::proto::brain::{self, conversation_response::ResponseType};
                let said = self.said.clone();
                let token = brain::ConversationResponse { response_type: Some(ResponseType::Token(brain::StreamToken { text: "x".repeat(1 << 16) })) }.encode_to_vec();
                let says = std::iter::repeat_with(move || {
                    said.fetch_add(1, Ordering::Relaxed);
                    Ok(ConversationResponse { payload: token.clone() })
                });
                let says = tokio_stream::iter(says.take(self.most.unwrap_or(usize::MAX)));
                Ok(Response::new(Box::pin(tokio_stream::StreamExt::chain(says, tokio_stream::pending()))))
            }
            async fn list_sessions(&self, _: Request<ListSessionsRequest>) -> Result<Response<ListSessionsResponse>, Status> {
                Err(not_here())
            }
            async fn create_session(&self, _: Request<CreateSessionRequest>) -> Result<Response<CreateSessionResponse>, Status> {
                Err(not_here())
            }
            async fn switch_session(&self, _: Request<SwitchSessionRequest>) -> Result<Response<SwitchSessionResponse>, Status> {
                Err(not_here())
            }
            async fn close_session(&self, _: Request<CloseSessionRequest>) -> Result<Response<CloseSessionResponse>, Status> {
                Err(not_here())
            }
            async fn get_expression(&self, _: Request<GetExpressionRequest>) -> Result<Response<ExpressionState>, Status> {
                Err(not_here())
            }
            type WatchActivityStream = Pin<Box<dyn Stream<Item = Result<ActivityFrame, Status>> + Send>>;
            async fn watch_activity(&self, _: Request<WatchActivityRequest>) -> Result<Response<Self::WatchActivityStream>, Status> {
                Err(not_here())
            }
            type WatchToolCallsStream = Pin<Box<dyn Stream<Item = Result<ToolCallRecord, Status>> + Send>>;
            async fn watch_tool_calls(&self, _: Request<WatchToolCallsRequest>) -> Result<Response<Self::WatchToolCallsStream>, Status> {
                Err(not_here())
            }
            async fn list_tool_calls(&self, _: Request<ListToolCallsRequest>) -> Result<Response<ListToolCallsResponse>, Status> {
                Err(not_here())
            }
            async fn stop_turn(&self, _: Request<StopTurnRequest>) -> Result<Response<StopTurnResponse>, Status> {
                Err(not_here())
            }
            async fn swarm_command(&self, _: Request<SwarmCommandRequest>) -> Result<Response<SwarmCommandResponse>, Status> {
                Err(not_here())
            }
            async fn put_media(&self, _: Request<PutMediaRequest>) -> Result<Response<PutMediaResponse>, Status> {
                Err(not_here())
            }
            async fn get_media(&self, _: Request<GetMediaRequest>) -> Result<Response<GetMediaResponse>, Status> {
                Err(not_here())
            }
            async fn get_file(&self, _: Request<GetFileRequest>) -> Result<Response<GetFileResponse>, Status> {
                Err(not_here())
            }
            async fn verify_soul(&self, _: Request<VerifySoulRequest>) -> Result<Response<VerifySoulResponse>, Status> {
                Err(not_here())
            }
            async fn get_soul_status(&self, _: Request<GetSoulStatusRequest>) -> Result<Response<GetSoulStatusResponse>, Status> {
                Err(not_here())
            }
            async fn get_version(&self, _: Request<GetVersionRequest>) -> Result<Response<GetVersionResponse>, Status> {
                Ok(Response::new(GetVersionResponse { embraos_version: "0.0.0-stand-in".into(), ..Default::default() }))
            }
            async fn get_system_status(&self, _: Request<GetSystemStatusRequest>) -> Result<Response<GetSystemStatusResponse>, Status> {
                let status = embra_common::proto::brain::GetSystemStatusResponse { services: [("llm-provider".to_string(), "up".to_string())].into(), ..Default::default() };
                Ok(Response::new(GetSystemStatusResponse { payload: status.encode_to_vec() }))
            }
            async fn health_check(&self, _: Request<common::HealthCheckRequest>) -> Result<Response<common::HealthCheckResponse>, Status> {
                Err(not_here())
            }
        }
    }
}
