//! REST API endpoints for embra-apid.
//!
//! The port is bound on every interface in plain HTTP, so that a boot can be
//! checked from the host of a QEMU VM through its forward. Another machine
//! is answered `/health` alone; `/version` and `/status` (the brain's
//! `GetSystemStatus`, whose `llm-provider.detail` row names the provider's
//! endpoint) answer a caller on this machine, which is the web console, and
//! refuse any other with 403. What `/status` says is on the web console,
//! behind its token and its login.

use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::{ConnectInfo, Request};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{extract::State, http::StatusCode, routing::get, Json, Router};
use embra_common::proto::brain::GetSystemStatusRequest;
use serde_json::{json, Value};

use crate::proxy::BackendConnections;

/// How long `/status` waits for the brain (connect + RPC) before answering
/// 503 — the web console polls this every 5 s, so it must never hang.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

/// What another machine is told for `/version` and `/status`.
pub const ELSEWHERE: &str = "embra-apid answers another machine its health alone; the version and the status are on the web console.";

/// The routes; `main` serves them with each connection's peer
/// (`into_make_service_with_connect_info::<SocketAddr>`).
pub fn build_router(backends: BackendConnections) -> Router {
    let this_machine = Router::new()
        .route("/version", get(version))
        .route("/status", get(status))
        .route_layer(middleware::from_fn(this_machine_only));
    Router::new()
        .route("/health", get(health))
        .merge(this_machine)
        .with_state(backends)
}

/// The layer over `/version` and `/status`: a caller on this machine
/// (`embra_common::on_this_machine`, the peer the listener accepted) passes,
/// any other is refused with 403.
async fn this_machine_only(ConnectInfo(peer): ConnectInfo<SocketAddr>, req: Request, next: Next) -> Response {
    if embra_common::on_this_machine(peer.ip()) {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, Json(json!({ "ok": false, "error": ELSEWHERE }))).into_response()
    }
}

async fn health() -> Json<Value> {
    Json(json!({
        "ok": true,
        "data": {
            "status": "healthy",
            "service": "embra-apid"
        }
    }))
}

/// `GET /version` — apid's version and the running kernel's release
/// (`kernel`, as `GetVersion` carries it in `kernel_version`).
async fn version() -> Json<Value> {
    Json(json!({
        "ok": true,
        "data": {
            "embraos_version": env!("CARGO_PKG_VERSION"),
            "kernel": crate::grpc::kernel_release(),
            "service": "embra-apid"
        }
    }))
}

/// `GET /status` — the brain's `GetSystemStatus` as JSON: version, uptime,
/// WardSONDB health and the `services` map (which carries the active LLM
/// provider's endpoint probe as `llm-provider` / `llm-provider.detail`).
/// 503 `{ok:false}` when the brain is unreachable or slow.
async fn status(State(backends): State<BackendConnections>) -> (StatusCode, Json<Value>) {
    match tokio::time::timeout(STATUS_TIMEOUT, fetch_brain_status(&backends)).await {
        Ok(Ok(data)) => (StatusCode::OK, Json(json!({ "ok": true, "data": data }))),
        Ok(Err(e)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": e })),
        ),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "embra-brain status timed out" })),
        ),
    }
}

async fn fetch_brain_status(backends: &BackendConnections) -> Result<Value, String> {
    let mut brain = backends.brain_client().await.map_err(|s| s.to_string())?;
    let resp = brain
        .get_system_status(GetSystemStatusRequest {})
        .await
        .map_err(|s| s.to_string())?
        .into_inner();
    Ok(json!({
        "version": resp.version,
        "uptime_seconds": resp.uptime_seconds,
        "wardsondb_status": resp.wardsondb_status,
        "services": resp.services,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    /// A GET of `path` through the router from `peer`, under an outer
    /// deadline: the status and the JSON answered.
    async fn get_from(peer: &str, path: &str) -> (StatusCode, Value) {
        // Nothing listens on port 1: a call to the brain fails fast.
        let backends = BackendConnections::new("http://127.0.0.1:1".to_string(), "http://127.0.0.1:1".to_string());
        let mut req = axum::http::Request::builder().uri(path).body(Body::empty()).unwrap();
        let peer: SocketAddr = peer.parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let resp = tokio::time::timeout(Duration::from_secs(30), build_router(backends).oneshot(req))
            .await
            .expect("the route answers within the deadline")
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// `GET /version` names the running kernel beside apid's version, as
    /// `GetVersion` does: asked from this machine.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_version_route_names_the_running_kernel() {
        let (code, v) = get_from("127.0.0.1:40000", "/version").await;
        assert_eq!(code, StatusCode::OK);
        let uname = std::process::Command::new("uname").arg("-r").output().expect("uname runs on every Linux host");
        let expected = String::from_utf8_lossy(&uname.stdout).trim().to_string();
        assert!(!expected.is_empty(), "uname -r printed nothing");
        assert_eq!(v["data"]["kernel"], expected.as_str());
        assert_eq!(v["data"]["embraos_version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn status_answers_503_when_the_brain_is_unreachable() {
        // Asked from this machine: the handler reports the brain's absence
        // instead of hanging or panicking.
        let (code, body) = get_from("127.0.0.1:40000", "/status").await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["ok"], false);
        assert!(body["error"].as_str().is_some_and(|e| !e.is_empty()));
    }

    /// The port is bound on every interface: another machine is answered
    /// its health, and refused the version and the status (whose rows name
    /// the provider's endpoint). This machine, by any of its loopback
    /// addresses, is answered all three.
    #[tokio::test]
    async fn another_machine_is_answered_its_health_and_refused_the_version_and_the_status() {
        for elsewhere in ["192.0.2.10:50123", "10.0.2.2:50123", "[2001:db8::7]:50123", "[::ffff:192.0.2.10]:50123"] {
            let (code, body) = get_from(elsewhere, "/health").await;
            assert_eq!(code, StatusCode::OK, "{elsewhere}");
            assert_eq!(body["data"]["status"], "healthy");
            for path in ["/version", "/status"] {
                let (code, body) = get_from(elsewhere, path).await;
                assert_eq!(code, StatusCode::FORBIDDEN, "{elsewhere} {path}");
                assert_eq!(body, json!({ "ok": false, "error": ELSEWHERE }));
            }
        }
        for here in ["127.0.0.1:40000", "[::1]:40000", "[::ffff:127.0.0.1]:40000"] {
            assert_eq!(get_from(here, "/health").await.0, StatusCode::OK, "{here}");
            assert_eq!(get_from(here, "/version").await.0, StatusCode::OK, "{here}");
            // The brain is away in the test: the status's own 503, not the refusal.
            let (code, body) = get_from(here, "/status").await;
            assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{here}");
            assert_ne!(body["error"], ELSEWHERE);
        }
    }
}
