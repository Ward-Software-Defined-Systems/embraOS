//! REST API endpoint for embra-apid.
//!
//! The port is bound on every interface in plain HTTP, so that a boot can be
//! checked from the host of a QEMU VM through its forward: it answers
//! `/health`, to any caller, and nothing else. The version and the brain's
//! status are read over the gateway's gRPC (`GetVersion`,
//! `GetSystemStatus`), which answers the web console and the console alone.

use axum::{routing::get, Json, Router};
use embra_common::open_port::Keeps;
use serde_json::{json, Value};
use std::time::Duration;

/// What the port keeps of its callers. A look at the health is one short
/// connection, and the descriptors are the gateway's as well: the web
/// console opens one to it for each console, stop and status call.
pub const KEEPS: Keeps = Keeps { in_all: 32, of_one: 16, patience: Duration::from_secs(10) };

/// The one route.
pub fn build_router() -> Router {
    Router::new().route("/health", get(health))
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use tower::ServiceExt;

    /// A GET of `path` through the router: the status and the body.
    async fn get(path: &str) -> (StatusCode, Vec<u8>) {
        let req = axum::http::Request::builder().uri(path).body(Body::empty()).unwrap();
        let resp = build_router().oneshot(req).await.unwrap();
        let status = resp.status();
        (status, axum::body::to_bytes(resp.into_body(), 1 << 16).await.unwrap().to_vec())
    }

    /// The port answers its health to any caller, and nothing else: the
    /// version and the brain's status, which named the provider's endpoint
    /// to any process of the machine, are read over the gateway's gRPC.
    #[tokio::test]
    async fn the_gateways_rest_port_answers_its_health_and_nothing_else() {
        let (code, body) = get("/health").await;
        assert_eq!(code, StatusCode::OK);
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["status"], "healthy");
        for path in ["/version", "/status", "/", "/health/more"] {
            assert_eq!(get(path).await.0, StatusCode::NOT_FOUND, "{path}");
        }
    }
}
