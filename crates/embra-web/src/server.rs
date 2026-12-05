//! HTTPS router + a custom TLS `Listener` so `axum::serve` (which handles
//! WebSocket upgrades) runs straight over `tokio-rustls` — no hyper-util.
//!
//! The router: the four sockets, the `/api/*` doors and the embedded
//! frontend under `/embraOS` (`assets.rs`), every route behind the token
//! gate (`access.rs`), and the sockets and the doors behind the console
//! login as well while a passphrase is set (`login.rs`).

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::extract::connect_info::Connected;
use axum::routing::{get, post, put};
use rustls::ServerConfig;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::access;
use crate::api_tools::api_tools_list;
use crate::assets::static_handler;
use crate::ca::api_ca_cert;
use crate::config::WebConfig;
use crate::console_url::api_console_url;
use crate::media::{MEDIA_BODY_LIMIT, api_media_get, api_media_put};
use crate::files::api_file_get;
use crate::sessions::api_sessions_list;
use crate::stop::api_stop;
use crate::state::AppState;
use crate::status::api_status;
use crate::ws::ws_terminal;
use crate::ws_activity::ws_activity;
use crate::ws_chat::ws_chat;
use crate::ws_tools::ws_tools;

/// How long a client has to finish its TLS handshake. A client that
/// connects and says nothing holds its own task for this long and nothing
/// else (#22).
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The pause after a failed `accept(2)` (out of descriptors, a connection
/// reset in the backlog), so the error is logged per attempt and not in a
/// hot loop.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(100);
/// Finished handshakes waiting for `axum::serve` to take them.
const READY_QUEUE: usize = 64;

type Accepted = (TlsStream<TcpStream>, SocketAddr);

/// A TLS-terminating listener. `axum::serve::Listener::accept` has no
/// Result, so transient TCP/handshake errors are logged and skipped.
///
/// Each handshake runs in a task of its own under `TLS_HANDSHAKE_TIMEOUT`
/// and hands the finished stream back through the ready queue: a client
/// that connects and never speaks TLS (a port scan, a stalled network path)
/// holds one task, not the accept loop, and the console keeps answering
/// everyone else (#22).
struct RustlsListener {
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    ready_tx: mpsc::Sender<Accepted>,
    ready_rx: mpsc::Receiver<Accepted>,
}

impl RustlsListener {
    fn new(tcp: TcpListener, acceptor: TlsAcceptor) -> Self {
        let (ready_tx, ready_rx) = mpsc::channel(READY_QUEUE);
        Self { tcp, acceptor, ready_tx, ready_rx }
    }

    /// Start one accepted connection's handshake in its own task.
    fn handshake(&self, stream: TcpStream, addr: SocketAddr) {
        let acceptor = self.acceptor.clone();
        let ready = self.ready_tx.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                // A closed queue means the listener is gone; nothing to serve.
                Ok(Ok(tls)) => drop(ready.send((tls, addr)).await),
                Ok(Err(e)) => tracing::debug!(%addr, error = %e, "tls handshake failed"),
                Err(_) => tracing::debug!(%addr, "tls handshake timed out"),
            }
        });
    }
}

impl axum::serve::Listener for RustlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            tokio::select! {
                ready = self.ready_rx.recv() => {
                    // `self` holds a sender, so the queue never closes.
                    if let Some(accepted) = ready {
                        return accepted;
                    }
                }
                accepted = self.tcp.accept() => match accepted {
                    Ok((stream, addr)) => self.handshake(stream, addr),
                    Err(e) => {
                        tracing::warn!(error = %e, "tcp accept failed");
                        tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                    }
                },
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.tcp.local_addr()
    }
}

/// The address a connection came from, for the one route that asks where
/// its caller sits (`console_url.rs`: the machine's own display, or
/// elsewhere). It is the TCP peer the listener accepted, never a header.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Peer(pub SocketAddr);

impl Connected<axum::serve::IncomingStream<'_, RustlsListener>> for Peer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, RustlsListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

/// The router over plain TCP, for the tests that open a socket through it.
#[cfg(test)]
impl Connected<axum::serve::IncomingStream<'_, TcpListener>> for Peer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, TcpListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

/// The routes. While a console passphrase is set, every socket and every
/// `/api/` route but the login's wants a session (`login::require_session`,
/// a route layer, so it runs for these routes alone); the login's two routes
/// and the fallback (the page and its assets) are served on the token alone,
/// since the page is what shows the login. The token's layer is outermost
/// and is asked first, of every request.
pub(crate) fn router(state: AppState) -> Router {
    let guarded = Router::new()
        .route("/ws/terminal", get(ws_terminal))
        .route("/ws/chat", get(ws_chat))
        .route("/ws/activity", get(ws_activity))
        .route("/ws/tools", get(ws_tools))
        .route("/api/status", get(api_status))
        .route("/api/tools", get(api_tools_list))
        .route("/api/sessions", get(api_sessions_list))
        .route("/api/stop", post(api_stop))
        .route("/api/theme", post(crate::theme::api_theme_set))
        .route("/api/font", post(crate::font::api_font_set))
        // Media store door. Registered explicitly — the SPA fallback
        // below answers any unknown path with index.html/200. The body
        // limit overrides axum's 2 MiB default so the brain's own size
        // cap is what an oversize upload hits (with a clear message).
        .route(
            "/api/media",
            put(api_media_put).layer(DefaultBodyLimit::max(MEDIA_BODY_LIMIT)),
        )
        .route("/api/media/{id}", get(api_media_get))
        // A workspace file as a download (`file_offer`, `/download`).
        .route("/api/files/{*path}", get(api_file_get))
        // A backup the OS took, streamed from DATA (`/backup list` names
        // the route; the archive carries STATE's secrets and never enters
        // the workspace), and the way back: the archive streamed to the
        // updater's `import`, whatever its size. The handler takes the body
        // as it arrives, so axum's default limit on a buffered body does not
        // apply; DATA's room does (`backups::upload_refusal`).
        .route(
            "/api/backups/{name}",
            get(crate::backups::api_backup_get).put(crate::backups::api_backup_put),
        )
        .route("/api/backups/{name}/upload-check", get(crate::backups::api_backup_upload_check))
        // A native model's file (experimental), for a machine that cannot
        // reach the catalogue's source: the catalogue with each file's name
        // and size, and the file streamed to the updater's `model-import`,
        // which checks it against the catalogue. Several gigabytes, taken as
        // it arrives like a backup; DATA's room and the catalogue's size are
        // what it meets (`models::upload_refusal`).
        .route("/api/models", get(crate::models::api_models_list))
        .route("/api/models/{id}", put(crate::models::api_model_put))
        .route("/api/models/{id}/upload-check", get(crate::models::api_model_upload_check))
        // The console's URLs with the token, for the display console's
        // menu: answered to this machine's own browser alone.
        .route("/api/console-url", get(api_console_url))
        // The CA certificate, for a browser to import once (`ca.rs`).
        .route("/api/ca.crt", get(api_ca_cert))
        // The page's Lock control: every console locks. It wants a session
        // like the rest: a lock from someone without the passphrase would
        // lock the operator out again and again.
        .route("/api/lock", post(crate::login::api_lock))
        // The page's ping on the operator's keys, pointer and touch: input,
        // so the session's idle time starts again.
        .route("/api/activity", post(crate::login::api_activity))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), crate::login::require_session));
    Router::new()
        .merge(guarded)
        // The login itself, on the token alone: how it stands, and the
        // passphrase.
        .route(
            "/api/login",
            get(crate::login::api_login_get)
                .post(crate::login::api_login_post)
                .layer(DefaultBodyLimit::max(crate::login::LOGIN_BODY_LIMIT)),
        )
        .fallback(static_handler)
        // The gate (`access.rs`) over every route and the fallback: the
        // access token in the query once, the cookie after, 401 otherwise.
        .layer(axum::middleware::from_fn_with_state(state.clone(), access::require_token))
        .with_state(state)
}

pub async fn serve(
    cfg: &WebConfig,
    state: AppState,
    server_config: ServerConfig,
) -> anyhow::Result<()> {
    let app = router(state);

    let addr = format!("0.0.0.0:{}", cfg.port);
    let tcp = TcpListener::bind(&addr).await?;
    let acceptor = TlsAcceptor::from(Arc::new(server_config));
    tracing::info!(%addr, "embra-web HTTPS listening");

    axum::serve(RustlsListener::new(tcp, acceptor), app.into_make_service_with_connect_info::<Peer>()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::serve::Listener;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};
    use tokio_rustls::TlsConnector;

    /// A browser's side: a client that trusts the test CA alone.
    fn connector(ca_pem: &str) -> TlsConnector {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
            roots.add(cert.unwrap()).unwrap();
        }
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        TlsConnector::from(Arc::new(config))
    }

    /// A client that connects and never starts its handshake holds nothing
    /// but its own task, and one that speaks something other than TLS is
    /// dropped by its task: the next client's handshake completes and that
    /// connection is accepted while the first is still silent (#22, #54).
    /// With the handshake inline in the accept loop, the second client
    /// waited behind the first for good.
    #[tokio::test]
    async fn a_stalled_handshake_does_not_hold_up_the_next_connection() {
        use tokio::io::AsyncWriteExt;

        let (leaf, ca, key) = crate::tls::mint_for_tests();
        let server_config = crate::tls::build_server_config(leaf.as_bytes(), key.as_bytes()).unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let mut listener = RustlsListener::new(tcp, TlsAcceptor::from(Arc::new(server_config)));

        // Connected at the TCP level, never a ClientHello.
        let stalled = TcpStream::connect(addr).await.unwrap();
        // Not TLS at all: the handshake fails and the task logs and drops it.
        let mut garbage = TcpStream::connect(addr).await.unwrap();
        garbage.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
        let accepted = tokio::spawn(async move { listener.accept().await });

        let speaking = TcpStream::connect(addr).await.unwrap();
        let speaking_addr = speaking.local_addr().unwrap();
        let server_name = ServerName::try_from("localhost").unwrap();
        let handshake = connector(&ca).connect(server_name, speaking);
        let (client_side, server_side) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), handshake),
            tokio::time::timeout(Duration::from_secs(5), accepted),
        );
        let _client = client_side.expect("the handshake completed while another client stalled").expect("tls client");
        let (_server, peer) = server_side.expect("accepted while another client stalled").expect("accept task");
        assert_eq!(peer, speaking_addr, "the accepted connection is the one that spoke");
        drop(stalled);
    }
}
