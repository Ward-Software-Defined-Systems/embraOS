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
//! probe + after provider changes), read through apid's REST `/status`
//! (which proxies the brain's `GetSystemStatus`). It is omitted, not
//! shown red, when nothing is configured yet or apid cannot reach the
//! brain — a missing pill means "unknown", a red one means "down".

use std::time::Duration;

use axum::Json;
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

/// Raw HTTP/1.0 GET. Returns the full response text if the status line
/// carried 200.
async fn http_get(addr: &str, path: &str) -> Option<String> {
    let fut = async {
        let mut stream = TcpStream::connect(addr).await.ok()?;
        let req = format!("GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n");
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = Vec::with_capacity(4096);
        // HTTP/1.0 + Connection: close → server closes after the body.
        stream.read_to_end(&mut buf).await.ok()?;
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

/// A pill with a named state: `up`, `down`, or `off` for a service the
/// operator switched off on purpose (grey, never red).
fn svc_state(name: &str, state: &str, detail: &str) -> Value {
    json!({ "name": name, "state": state, "detail": detail })
}

/// The active LLM provider as apid's `/status` reports it: a `provider`
/// pill when the brain has probed one (`up`/`down`), `None` for
/// unknown/unconfigured or a non-200 answer.
fn parse_provider_pill(resp: &str) -> Option<Value> {
    let body = resp.split("\r\n\r\n").nth(1)?;
    let v: Value = serde_json::from_str(body.trim()).ok()?;
    let services = v.get("data")?.get("services")?;
    let state = services.get("llm-provider")?.as_str()?;
    if state != "up" && state != "down" {
        return None;
    }
    let detail = services
        .get("llm-provider.detail")
        .and_then(Value::as_str)
        .unwrap_or("LLM provider");
    Some(svc("provider", state == "up", detail))
}

/// The provider gateway as the brain's `/status` reports it from the
/// configuration: a `local-ai-gateway` pill, `up` while every provider
/// request goes through it and `off` while it is stored and off; `None`
/// when none is stored or the answer is not a 200.
fn parse_gateway_pill(resp: &str) -> Option<Value> {
    let body = resp.split("\r\n\r\n").nth(1)?;
    let v: Value = serde_json::from_str(body.trim()).ok()?;
    let services = v.get("data")?.get("services")?;
    let state = match services.get("local-ai-gateway")?.as_str()? {
        "on" => "up",
        "off" => "off",
        _ => return None,
    };
    let detail = services
        .get("local-ai-gateway.detail")
        .and_then(Value::as_str)
        .unwrap_or("WSDS Local AI Gateway");
    Some(svc_state("local-ai-gateway", state, detail))
}

/// The swarm service's pill (embraOS-Epoch-Swarm, experimental), from
/// embrad's record of it: `up` while it answers, `off` while its operator
/// has it switched off or the kernel line does, `down` while it is
/// started and does not answer yet, or cannot be kept. `None` on a machine
/// without embrad's record. It is no probe: the service is not kept while
/// the swarm is off, and a refused connection would read as a failure.
fn swarm_pill(status: Option<&embra_boot::swarm::Status>) -> Option<Value> {
    use embra_boot::swarm::ServiceState;
    let status = status?;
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

/// Pull `data.embraos_version` out of apid's `/version` HTTP response.
fn parse_version(resp: &str) -> Option<String> {
    let body = resp.split("\r\n\r\n").nth(1)?;
    let v: Value = serde_json::from_str(body.trim()).ok()?;
    v.get("data")?
        .get("embraos_version")?
        .as_str()
        .map(str::to_owned)
}

pub async fn api_status(State(state): State<AppState>) -> Json<Value> {
    // Every probe at once, each bounded by PROBE_TIMEOUT: with apid down,
    // the whole call takes one timeout, not two in a row (#40).
    let (wardson, trustd, apid_grpc, apid_http, brain, version_resp, brain_status_resp) = tokio::join!(
        database_up(std::path::Path::new(embra_common::tls::CA_PATH), embra_common::tls::DATABASE_ADDRESS),
        tcp_ok("127.0.0.1:50001"),
        tcp_ok("127.0.0.1:50000"),
        http_get("127.0.0.1:8443", "/health"),
        tcp_ok("127.0.0.1:50002"),
        http_get("127.0.0.1:8443", "/version"),
        http_get("127.0.0.1:8443", "/status"),
    );

    let apid_up = apid_grpc && apid_http.is_some();
    let mut services = vec![
        svc("wardsondb", wardson, "HTTPS /_health :8090"),
        svc("embra-trustd", trustd, "gRPC :50001"),
        svc("embra-apid", apid_up, "gRPC :50000 + REST :8443"),
        svc("embra-brain", brain, "gRPC :50002"),
        svc("embra-web", true, "HTTPS :3345 (self)"),
    ];
    if let Some(provider) = brain_status_resp.as_deref().and_then(parse_provider_pill) {
        services.push(provider);
    }
    if let Some(gateway) = brain_status_resp.as_deref().and_then(parse_gateway_pill) {
        services.push(gateway);
    }
    if let Some(swarm) = swarm_pill(embra_boot::swarm::read_status(&state.swarm_status).ok().flatten().as_ref()) {
        services.push(swarm);
    }
    if let Some(mdns) = mdns_pill(embra_boot::mdns::read_status(&state.mdns_status).ok().flatten().as_ref()) {
        services.push(mdns);
    }

    let version = version_resp
        .as_deref()
        .and_then(parse_version)
        .map(Value::from)
        .unwrap_or(Value::Null);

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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_200(body: &str) -> String {
        format!("HTTP/1.0 200 OK\r\ncontent-type: application/json\r\n\r\n{body}")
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
        state.swarm.publish(embra_tools_core::swarm::SwarmMsg::Snapshot(Box::new(snapshot)));
        let said = pages(&state);
        assert_eq!(said["swarm_page"], json!({"port": 3346, "open": true}));
        assert_eq!(said["swarm"], json!({"phase": "suspended", "role": "member", "epoch": "3f9a1c2e77b0"}));
        // What the page reads it with is the type that wrote it.
        let read: embra_tools_core::swarm_page::Standing = serde_json::from_value(said["swarm"].clone()).unwrap();
        assert_eq!(embra_tools_core::swarm_page::console_display_goes(Some(&read), None), embra_tools_core::swarm_page::Go::ToSwarm);
        state.swarm.publish(embra_tools_core::swarm::SwarmMsg::Offline { service: "off".into(), reason: String::new() });
        assert_eq!(pages(&state)["swarm"], Value::Null);
    }

    #[test]
    fn the_swarm_services_pill_is_embrads_word_and_off_is_not_down() {
        use embra_boot::swarm::{ServiceState, Status};
        let pill = |status: Status| swarm_pill(Some(&status)).unwrap();
        assert_eq!(swarm_pill(None), None);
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

    #[test]
    fn parse_version_reads_the_apid_payload() {
        let resp = http_200(r#"{"ok":true,"data":{"embraos_version":"0.14.0-phase1","service":"embra-apid"}}"#);
        assert_eq!(parse_version(&resp).as_deref(), Some("0.14.0-phase1"));
        assert_eq!(parse_version("HTTP/1.0 200 OK\r\n\r\nnot json"), None);
    }

    #[test]
    fn the_gateway_pill_is_up_while_on_off_while_stored_and_absent_otherwise() {
        let on = http_200(
            r#"{"ok":true,"data":{"services":{"local-ai-gateway":"on","local-ai-gateway.detail":"every provider request goes through http://gateway.example.com:4000"}}}"#,
        );
        let pill = parse_gateway_pill(&on).expect("pill");
        assert_eq!(pill["name"], "local-ai-gateway");
        assert_eq!(pill["state"], "up");
        assert!(pill["detail"].as_str().unwrap().contains("gateway.example.com"));

        let off = http_200(
            r#"{"ok":true,"data":{"services":{"local-ai-gateway":"off","local-ai-gateway.detail":"off; http://gateway.example.com:4000 kept"}}}"#,
        );
        assert_eq!(parse_gateway_pill(&off).unwrap()["state"], "off");

        // No gateway stored, an unknown state, or a 503 body → no pill.
        assert!(parse_gateway_pill(&http_200(r#"{"ok":true,"data":{"services":{"llm-provider":"up"}}}"#)).is_none());
        assert!(parse_gateway_pill(&http_200(r#"{"ok":true,"data":{"services":{"local-ai-gateway":"maybe"}}}"#)).is_none());
        let unavailable = "HTTP/1.0 503 Service Unavailable\r\ncontent-type: application/json\r\n\r\n\
                           {\"ok\":false,\"error\":\"brain unreachable\"}";
        assert!(parse_gateway_pill(unavailable).is_none());
    }

    #[test]
    fn provider_pill_follows_the_brain_probe_state() {
        let up = http_200(
            r#"{"ok":true,"data":{"version":"x","services":{"llm-provider":"up","llm-provider.detail":"lm_studio · qwen/qwen3.8-27b · http://mac:1234 · model present · 12 ms · checked 3 s ago"}}}"#,
        );
        let pill = parse_provider_pill(&up).expect("pill");
        assert_eq!(pill["name"], "provider");
        assert_eq!(pill["state"], "up");
        assert!(pill["detail"].as_str().unwrap().contains("qwen3.8"));

        let down = http_200(r#"{"ok":true,"data":{"services":{"llm-provider":"down","llm-provider.detail":"anthropic · claude-opus-5 · api.anthropic.com · unreachable · checked 9 s ago · timeout"}}}"#);
        assert_eq!(parse_provider_pill(&down).unwrap()["state"], "down");

        // Unknown (nothing configured), no entry, or a 503 body → no pill.
        let unknown = http_200(r#"{"ok":true,"data":{"services":{"llm-provider":"unknown","llm-provider.detail":"no LLM provider configured yet"}}}"#);
        assert!(parse_provider_pill(&unknown).is_none());
        assert!(parse_provider_pill(&http_200(r#"{"ok":true,"data":{"services":{}}}"#)).is_none());
        // With real line breaks: in a raw string `\r\n` is four characters,
        // the split finds no body and the answer is `None` whatever follows.
        let unavailable = "HTTP/1.0 503 Service Unavailable\r\ncontent-type: application/json\r\n\r\n\
                           {\"ok\":false,\"error\":\"brain unreachable\"}";
        assert!(unavailable.contains("\r\n\r\n{"));
        assert!(parse_provider_pill(unavailable).is_none());
    }
}
