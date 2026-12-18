//! HTTPS router + a custom TLS `Listener` so `axum::serve` (which handles
//! WebSocket upgrades) runs straight over `tokio-rustls` — no hyper-util.
//!
//! The router: the four sockets, the `/api/*` doors and the embedded
//! frontend under `/embraOS` (`assets.rs`), every route behind the token
//! gate (`access.rs`), and the sockets and the doors behind the console
//! login as well while a passphrase is set (`login.rs`).
//!
//! Two doors, one process (`serve`): the console's, and the swarm page's on
//! a port of its own (embraOS-Epoch-Swarm, experimental). Each door has its
//! router, and a route answers on a door by being listed in that door's
//! router: no handler asks which door it was reached through. Both show the
//! one certificate, and both ask the token and the login in the same order.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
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
use crate::assets::{static_handler, swarm_static_handler};
use crate::ca::api_ca_cert;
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
    /// Whether a connection that arrived at this local address is taken
    /// ([`door_takes_now`]; a test's own).
    takes: fn(SocketAddr) -> bool,
}

impl RustlsListener {
    fn new(tcp: TcpListener, acceptor: TlsAcceptor, takes: fn(SocketAddr) -> bool) -> Self {
        let (ready_tx, ready_rx) = mpsc::channel(READY_QUEUE);
        Self { tcp, acceptor, ready_tx, ready_rx, takes }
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
                    Ok((stream, addr)) => {
                        if stream.local_addr().is_ok_and(|local| (self.takes)(local)) {
                            self.handshake(stream, canonical(addr));
                        } else {
                            tracing::debug!(%addr, "a caller on an IPv6 address the doors do not answer on is closed");
                        }
                    }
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

/// The address a connection came from, for the routes that ask where its
/// caller sits (`console_url.rs`: the machine's own display, or elsewhere;
/// the login's waits, a caller's own). It is the TCP peer the listener
/// accepted, never a header, and an IPv4 caller is its IPv4 address
/// whichever door's socket it reached: the listener hands it on
/// [`canonical`].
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

/// An address as a caller is counted: the doors' sockets take both
/// families, and an IPv4 caller arrives there as `::ffff:a.b.c.d`, which is
/// the IPv4 address.
pub(crate) fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// Whether a door takes a connection that arrived at the local address
/// `local`: any IPv4 address; over IPv6 the loopback (the display console
/// opens `localhost`), and a link-local address while the operator has
/// mDNS on (`mdns`), whose name a browser on the cable resolves to it.
/// Another IPv6 address of the machine is one a network that hands such
/// addresses out reaches from beyond the link: closed at once.
fn door_takes(local: SocketAddr, mdns: impl FnOnce() -> bool) -> bool {
    match local.ip().to_canonical() {
        IpAddr::V4(_) => true,
        IpAddr::V6(v6) if v6.is_loopback() => true,
        IpAddr::V6(v6) if v6.is_unicast_link_local() => mdns(),
        IpAddr::V6(_) => false,
    }
}

/// [`door_takes`] with the operator's switch as it is now: read from the
/// network's settings, for a connection to a link-local address alone.
fn door_takes_now(local: SocketAddr) -> bool {
    door_takes(local, || embra_boot::net_settings::read(std::path::Path::new(embra_boot::net_settings::SETTINGS_PATH)).0.mdns)
}

/// One of the two doors: a listening socket embrad opened and handed over,
/// which it holds itself for as long as the machine is up, or a port this
/// process binds (a development host, a test).
pub(crate) enum Door {
    Handed(std::net::TcpListener),
    At(SocketAddr),
}

impl Door {
    /// The door of `port`: the descriptor embrad handed over, when it is a
    /// socket that listens on that port, and the port to bind otherwise. A
    /// descriptor that is something else is left as it is and said.
    ///
    /// Asked first of all in `main`: the descriptor came through this
    /// process's exec, and from here on it goes through no other, so the
    /// console's program on the PTY and every other child holds no door.
    pub(crate) fn of(handed: Option<i32>, port: u16) -> Door {
        use std::os::fd::{FromRawFd, IntoRawFd};
        let at = Door::At(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)));
        let Some(fd) = handed else { return at };
        let mut listens: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `listens` and `len` are this frame's, of the sizes given;
        // the kernel refuses a number that is no open socket.
        let a_socket = fd >= 0 && unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ACCEPTCONN, (&raw mut listens).cast(), &raw mut len) } == 0;
        if a_socket && listens != 0 {
            // SAFETY: an open socket that listens, which embrad passed to
            // this process for this one use (`embra_boot::web`); where it
            // is not the door's it is given back unclosed below.
            let listener = unsafe { std::net::TcpListener::from_raw_fd(fd) };
            // SAFETY: a flag of this process's own descriptor.
            let closed_to_children = || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0;
            if listener.local_addr().is_ok_and(|addr| addr.port() == port) && closed_to_children() {
                return Door::Handed(listener);
            }
            let _ = listener.into_raw_fd();
        }
        tracing::warn!(fd, port, "the descriptor handed over for this door is no socket that listens on its port: the port is bound here");
        at
    }

    /// Where the door is.
    fn addr(&self) -> SocketAddr {
        match self {
            Door::Handed(listener) => listener.local_addr().unwrap_or_else(|_| SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))),
            Door::At(addr) => *addr,
        }
    }

    /// A listener on the door: another handle of the socket that was
    /// handed over, or the port bound.
    async fn open(&self) -> io::Result<TcpListener> {
        match self {
            Door::Handed(listener) => {
                let again = listener.try_clone()?;
                again.set_nonblocking(true)?;
                TcpListener::from_std(again)
            }
            Door::At(addr) => bind_at(*addr).await,
        }
    }
}

/// A door's socket on `addr`: on `::` both families on one port; where the
/// kernel has no IPv6, the same port on `0.0.0.0` ([`on_ipv4_instead`]).
async fn bind_at(addr: SocketAddr) -> io::Result<TcpListener> {
    match TcpListener::bind(addr).await {
        Err(e) => match on_ipv4_instead(addr, &e) {
            Some(instead) => {
                tracing::warn!(%addr, "this kernel has no IPv6: the door is on IPv4 alone");
                TcpListener::bind(instead).await
            }
            None => Err(e),
        },
        bound => bound,
    }
}

/// Where a door is bound when binding `addr` failed so: the same port on
/// `0.0.0.0` for `::` on a kernel without IPv6, and nowhere else.
fn on_ipv4_instead(addr: SocketAddr, failed: &io::Error) -> Option<SocketAddr> {
    (addr.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED) && failed.raw_os_error() == Some(libc::EAFNOSUPPORT)).then(|| SocketAddr::from((Ipv4Addr::UNSPECIFIED, addr.port())))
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

/// The swarm page's door (embraOS-Epoch-Swarm, experimental): the page and
/// what it needs, and nothing of the console's that it does not. The
/// conversation pane brings the chat socket with its stop, its media and
/// its files, and the strip brings the status, the activity feed, the theme
/// and the font. The terminal, the tool feed, the sessions, the backups,
/// the models and the CA certificate stay on the console's door: this page
/// shows what other machines wrote.
///
/// A route is on this door by being listed here, behind the same two
/// layers in the same order as the console's: the token of every request
/// first, then the session for everything but the login's own routes and
/// the page.
pub(crate) fn swarm_router(state: AppState) -> Router {
    let guarded = Router::new()
        .route("/ws/chat", get(ws_chat))
        .route("/ws/activity", get(ws_activity))
        .route("/ws/swarm", get(crate::ws_swarm::ws_swarm))
        .route("/api/status", get(api_status))
        .route("/api/stop", post(api_stop))
        .route(
            "/api/swarm",
            post(crate::swarm_control::api_swarm).layer(DefaultBodyLimit::max(crate::swarm_control::SWARM_BODY_LIMIT)),
        )
        .route("/api/theme", post(crate::theme::api_theme_set))
        .route("/api/font", post(crate::font::api_font_set))
        .route(
            "/api/media",
            put(api_media_put).layer(DefaultBodyLimit::max(MEDIA_BODY_LIMIT)),
        )
        .route("/api/media/{id}", get(api_media_get))
        .route("/api/files/{*path}", get(api_file_get))
        .route("/api/console-url", get(api_console_url))
        .route("/api/lock", post(crate::login::api_lock))
        .route("/api/activity", post(crate::login::api_activity))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), crate::login::require_session));
    Router::new()
        .merge(guarded)
        .route(
            "/api/login",
            get(crate::login::api_login_get)
                .post(crate::login::api_login_post)
                .layer(DefaultBodyLimit::max(crate::login::LOGIN_BODY_LIMIT)),
        )
        .fallback(swarm_static_handler)
        .layer(axum::middleware::from_fn_with_state(state.clone(), access::require_token))
        .with_state(state)
}

/// How long after a failed bind of the swarm page's port it is tried
/// again, at first and at most: the feeds' own pace.
const DOOR_RETRY_BASE: Duration = crate::activity_feed::BACKOFF_BASE;
const DOOR_RETRY_MAX: Duration = crate::activity_feed::BACKOFF_MAX;

/// Keeps the swarm page's door: serves on the listener it is handed, and
/// binds the port again whenever it has none. A port that is taken is
/// tried again, from `retry` doubling to `DOOR_RETRY_MAX`, for as long as
/// the process runs; the first failure of a run of them is logged. Whether
/// the door is open is said in `doors`.
async fn keep_swarm_door(first: io::Result<TcpListener>, door: Door, acceptor: TlsAcceptor, app: Router, doors: crate::state::Doors, retry: Duration) {
    let addr = door.addr();
    let mut bound = first;
    let mut wait = retry;
    let mut failing = false;
    loop {
        match bound {
            Ok(tcp) => {
                if failing {
                    tracing::info!(%addr, "the swarm page's port is free again");
                }
                (failing, wait) = (false, retry);
                doors.set_swarm_open(true);
                tracing::info!(%addr, "the swarm page's HTTPS listening");
                if let Err(e) = axum::serve(RustlsListener::new(tcp, acceptor.clone(), door_takes_now), app.clone().into_make_service_with_connect_info::<Peer>()).await {
                    tracing::warn!(%addr, error = %e, "the swarm page's door closed; it is opened again");
                }
                doors.set_swarm_open(false);
            }
            Err(e) => {
                if !failing {
                    tracing::warn!(%addr, error = %e, "the swarm page's port could not be bound: the console serves without it, and the port is tried again");
                }
                failing = true;
            }
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(DOOR_RETRY_MAX);
        bound = door.open().await;
    }
}

pub(crate) async fn serve(console_door: Door, swarm_door: Door, state: AppState, server_config: ServerConfig) -> anyhow::Result<()> {
    let acceptor = TlsAcceptor::from(Arc::new(server_config));
    // The swarm page's port is tried first, so that it was tried by the
    // time the console's answers; and it is never why the console does
    // not come up. The console is the one way into the machine.
    let swarm = swarm_door.open().await;
    let console = console_door.open().await?;
    tracing::info!(addr = %console_door.addr(), handed = matches!(console_door, Door::Handed(_)), "embra-web HTTPS listening");
    serve_on(console, swarm, swarm_door, acceptor, state, DOOR_RETRY_BASE).await
}

/// Both doors on what was bound for them: the console's on its listener,
/// for as long as the process runs, and the swarm page's kept beside it.
async fn serve_on(console: TcpListener, swarm: io::Result<TcpListener>, swarm_door: Door, acceptor: TlsAcceptor, state: AppState, retry: Duration) -> anyhow::Result<()> {
    tokio::spawn(keep_swarm_door(swarm, swarm_door, acceptor.clone(), swarm_router(state.clone()), state.doors.clone(), retry));
    axum::serve(RustlsListener::new(console, acceptor, door_takes_now), router(state).into_make_service_with_connect_info::<Peer>()).await?;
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
        let mut listener = RustlsListener::new(tcp, TlsAcceptor::from(Arc::new(server_config)), door_takes_now);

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

    /// A door embrad hands over is the socket itself, which embrad keeps
    /// for as long as the machine is up: it is served without a bind, so
    /// the port is free at no moment of this process's restarts, it is
    /// opened again from the same socket (the swarm page's door), and it
    /// is closed to this process's children. A descriptor that is no
    /// socket listening on the door's port is left as it is, and the port
    /// is bound here.
    #[tokio::test]
    async fn a_door_that_is_handed_over_is_served_as_it_is_and_goes_to_no_child() {
        use std::os::fd::{AsRawFd, IntoRawFd};
        /// Whether a descriptor is closed at an exec.
        fn closed_at_exec(fd: i32) -> bool {
            // SAFETY: a flag of this process's own descriptor is read.
            unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
        }
        // embrad's side: a socket that listens, which it keeps.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap();
        // What comes through the exec: the same socket under a number of
        // this process's own, open to its children.
        // SAFETY: a descriptor of this test's own is duplicated.
        let handed = unsafe { libc::dup(held.as_raw_fd()) };
        assert!(handed >= 0 && !closed_at_exec(handed));

        let door = Door::of(Some(handed), addr.port());
        assert!(matches!(door, Door::Handed(_)), "the socket itself");
        assert_eq!(door.addr(), addr);
        assert!(closed_at_exec(handed), "closed to this process's children from the first look at it");
        // A bind of the port is refused for as long as embrad holds it: what is served is what was handed over.
        assert!(Door::At(addr).open().await.is_err());
        for round in ["the first time", "opened again"] {
            let listener = door.open().await.unwrap_or_else(|e| panic!("{round}: {e}"));
            assert!(closed_at_exec(listener.as_raw_fd()), "{round}");
            let caller = TcpStream::connect(addr).await.unwrap();
            let (_, peer) = tokio::time::timeout(Duration::from_secs(60), listener.accept()).await.expect(round).unwrap();
            assert_eq!(peer, caller.local_addr().unwrap(), "{round}");
        }

        // A socket that listens on another port, a connection, a file, a
        // socket bound to its port that does not listen, and numbers that
        // are no descriptor.
        let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap().into_raw_fd();
        let calling = std::net::TcpStream::connect(addr).unwrap().into_raw_fd();
        let file = std::fs::File::open("/dev/null").unwrap().into_raw_fd();
        let bound = tokio::net::TcpSocket::new_v4().unwrap();
        bound.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let bound_port = bound.local_addr().unwrap().port();
        let bound = bound.into_raw_fd();
        for (fd, port, what) in [(elsewhere, addr.port(), "another port's"), (calling, addr.port(), "a connection"), (file, addr.port(), "a file"), (bound, bound_port, "bound, and not listening")] {
            // As it comes through an exec: open to this process's children.
            // SAFETY: a flag of this test's own descriptor is cleared.
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0, "{what}");
            assert!(matches!(Door::of(Some(fd), port), Door::At(at) if at.port() == port), "{what}");
            assert!(!closed_at_exec(fd), "{what}: left as it was");
            // SAFETY: the descriptor is this test's own, and closed here once.
            assert_eq!(unsafe { libc::close(fd) }, 0, "{what}: left open");
        }
        for none in [-1, i32::MAX] {
            assert!(matches!(Door::of(Some(none), addr.port()), Door::At(_)), "{none}");
        }
        assert!(matches!(Door::of(None, 7), Door::At(at) if at == SocketAddr::from((Ipv6Addr::UNSPECIFIED, 7))), "nothing handed over: both families on the port");
    }

    /// embrad learns that the console serves by a connection it makes,
    /// says nothing on and ends its side of (`HealthCheck::Door` there):
    /// the console's door takes it and closes it at once, where a door
    /// nobody serves leaves it waiting. The port alone says nothing since
    /// embrad itself listens on it.
    #[tokio::test]
    async fn a_caller_that_says_nothing_and_ends_its_side_is_closed_at_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (leaf, _ca, key) = crate::tls::mint_for_tests();
        let server_config = crate::tls::build_server_config(leaf.as_bytes(), key.as_bytes()).unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let mut caller = TcpStream::connect(addr).await.unwrap();
        caller.shutdown().await.unwrap();
        let mut byte = [0u8; 1];
        // Nobody serves the door yet: the connection waits.
        assert!(tokio::time::timeout(Duration::from_millis(200), caller.read(&mut byte)).await.is_err(), "it waits at a door nobody serves");
        let mut listener = RustlsListener::new(tcp, TlsAcceptor::from(Arc::new(server_config)), door_takes_now);
        let serving = tokio::spawn(async move { listener.accept().await });
        let closed = tokio::time::timeout(Duration::from_secs(60), caller.read(&mut byte)).await.expect("the console closes it");
        assert!(matches!(closed, Ok(0) | Err(_)), "closed, with nothing said: {closed:?}");
        serving.abort();
    }

    /// Both doors' sockets take both families on one port: an IPv4 caller
    /// is handed on as its IPv4 address, so the login's waits and the
    /// question of where a caller sits count it as before; the IPv6
    /// loopback (where this host has one) is taken as itself.
    #[tokio::test]
    async fn both_doors_take_ipv4_and_ipv6_and_an_ipv4_caller_is_counted_by_its_ipv4_address() {
        let (leaf, ca, key) = crate::tls::mint_for_tests();
        let server_config = crate::tls::build_server_config(leaf.as_bytes(), key.as_bytes()).unwrap();
        let tcp = bind_at(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))).await.unwrap();
        let at = tcp.local_addr().unwrap();
        assert!(at.is_ipv6(), "{at}");
        let listener = RustlsListener::new(tcp, TlsAcceptor::from(Arc::new(server_config)), door_takes_now);
        let accepting = tokio::spawn(async move {
            let mut listener = listener;
            let first = listener.accept().await.1;
            (first, listener)
        });
        let v4 = TcpStream::connect((Ipv4Addr::LOCALHOST, at.port())).await.unwrap();
        let _tls = tokio::time::timeout(Duration::from_secs(30), connector(&ca).connect(ServerName::try_from("localhost").unwrap(), v4)).await.expect("in time").expect("the handshake");
        let (peer, mut listener) = tokio::time::timeout(Duration::from_secs(30), accepting).await.expect("accepted").unwrap();
        assert_eq!(peer.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST), "an IPv4 caller is its IPv4 address, not ::ffff:127.0.0.1");
        match TcpStream::connect((Ipv6Addr::LOCALHOST, at.port())).await {
            Ok(v6) => {
                let accepting = tokio::spawn(async move { listener.accept().await.1 });
                let _tls = tokio::time::timeout(Duration::from_secs(30), connector(&ca).connect(ServerName::try_from("localhost").unwrap(), v6)).await.expect("in time").expect("the handshake");
                let peer = tokio::time::timeout(Duration::from_secs(30), accepting).await.expect("accepted").unwrap();
                assert_eq!(peer.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
            }
            Err(e) => eprintln!("this host has no IPv6 loopback ({e}): the IPv6 caller is not tried"),
        }
    }

    /// A kernel without IPv6 has the doors on `0.0.0.0`, on the same port;
    /// any other failure, or an address of its own, is the failure.
    #[test]
    fn a_kernel_without_ipv6_has_the_doors_on_ipv4() {
        let no_family = io::Error::from_raw_os_error(libc::EAFNOSUPPORT);
        assert_eq!(on_ipv4_instead("[::]:3345".parse().unwrap(), &no_family), Some("0.0.0.0:3345".parse().unwrap()));
        assert_eq!(on_ipv4_instead("[::1]:3345".parse().unwrap(), &no_family), None);
        assert_eq!(on_ipv4_instead("[::]:3345".parse().unwrap(), &io::Error::from_raw_os_error(libc::EADDRINUSE)), None);
    }

    /// Over IPv6 a door answers on the loopback, and on a link-local address
    /// only while the operator has mDNS on; any other IPv6 address of the
    /// machine is one a network reaches from beyond the link, and a caller
    /// there is closed before a word of TLS. Over IPv4 every address.
    #[tokio::test]
    async fn over_ipv6_a_door_answers_only_while_mdns_is_on_and_on_the_links_own_address_alone() {
        for (local, off, on) in [
            ("192.0.2.5:3345", true, true),
            ("[::ffff:192.0.2.5]:3345", true, true),
            ("[::1]:3345", true, true),
            ("[fe80::200:5eff:fe00:5305%3]:3345", false, true),
            ("[2001:db8::5]:3345", false, false),
            ("[fd00::5]:3345", false, false),
        ] {
            let local: SocketAddr = local.parse().unwrap();
            assert_eq!((door_takes(local, || false), door_takes(local, || true)), (off, on), "{local}");
        }
        // A caller the policy refuses is closed: its handshake comes to nothing.
        let (leaf, ca, key) = crate::tls::mint_for_tests();
        let server_config = crate::tls::build_server_config(leaf.as_bytes(), key.as_bytes()).unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let mut listener = RustlsListener::new(tcp, TlsAcceptor::from(Arc::new(server_config)), |_| false);
        let accepting = tokio::spawn(async move { listener.accept().await });
        let refused = TcpStream::connect(addr).await.unwrap();
        let handshake = tokio::time::timeout(Duration::from_secs(30), connector(&ca).connect(ServerName::try_from("localhost").unwrap(), refused)).await.expect("closed within the deadline");
        assert!(handshake.is_err(), "closed before TLS");
        accepting.abort();
    }

    /// Which route answers on which door. Each door's routes are read from
    /// its router's source and compared with this table, so a route added
    /// to one door is a decision about the other: it is listed here for
    /// both, or for one. What the swarm page's door leaves out is the
    /// console's own: the terminal, the tool feed, the sessions, the
    /// backups, the models and the CA certificate.
    #[test]
    fn each_door_answers_its_own_routes_and_no_other() {
        use std::collections::BTreeSet;
        // (the route, on the console's door, on the swarm page's)
        const TABLE: &[(&str, bool, bool)] = &[
            ("GET /ws/terminal", true, false),
            ("GET /ws/chat", true, true),
            ("GET /ws/activity", true, true),
            ("GET /ws/tools", true, false),
            ("GET /ws/swarm", false, true),
            ("GET /api/status", true, true),
            ("GET /api/tools", true, false),
            ("GET /api/sessions", true, false),
            ("POST /api/stop", true, true),
            ("POST /api/swarm", false, true),
            ("POST /api/theme", true, true),
            ("POST /api/font", true, true),
            ("PUT /api/media", true, true),
            ("GET /api/media/x1", true, true),
            ("GET /api/files/notes.txt", true, true),
            ("GET /api/backups/b1", true, false),
            ("GET /api/backups/b1/upload-check", true, false),
            ("GET /api/models", true, false),
            ("PUT /api/models/x1", true, false),
            ("GET /api/models/x1/upload-check", true, false),
            ("GET /api/console-url", true, true),
            ("GET /api/ca.crt", true, false),
            ("POST /api/lock", true, true),
            ("POST /api/activity", true, true),
            ("GET /api/login", true, true),
        ];
        let listed = |function: &str| -> BTreeSet<String> { crate::login::tests::routes_of(function, 1).into_iter().map(|(method, path)| format!("{method} {path}")).collect() };
        let of_table = |door: fn(&(&str, bool, bool)) -> bool| -> BTreeSet<String> { TABLE.iter().filter(|row| door(row)).map(|row| row.0.to_string()).collect() };
        assert_eq!(listed("router"), of_table(|row| row.1), "the console's door");
        assert_eq!(listed("swarm_router"), of_table(|row| row.2), "the swarm page's door");
        // And through the routers: a route of the console's alone is not found on the swarm page's door.
    }

    /// The console comes up and serves while the swarm page's port is
    /// taken by something else, and says that the swarm page's door is
    /// shut; once the port is free the door opens by itself. Both doors
    /// show the one certificate, and each answers for its own page alone.
    #[tokio::test]
    async fn the_console_serves_while_the_swarm_port_is_taken() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (leaf, ca, key) = crate::tls::mint_for_tests();
        let server_config = crate::tls::build_server_config(leaf.as_bytes(), key.as_bytes()).unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        let (state, _input) = AppState::stub();
        let doors = state.doors.clone();
        let token = state.token.clone();

        let console = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let console_addr = console.local_addr().unwrap();
        // Something else holds the swarm page's port.
        let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let swarm_addr = taken.local_addr().unwrap();
        let second = TcpListener::bind(swarm_addr).await;
        assert!(second.is_err(), "the port is taken");
        let serving = tokio::spawn(serve_on(console, second, Door::At(swarm_addr), acceptor, state, Duration::from_millis(20)));

        /// One GET over TLS: the status line, the body, and the certificate the server showed.
        async fn get(addr: SocketAddr, ca: &str, path: &str) -> (String, String, Vec<u8>) {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let mut tls = connector(ca).connect(ServerName::try_from("localhost").unwrap(), tcp).await.expect("the handshake");
            let shown = tls.get_ref().1.peer_certificates().unwrap()[0].as_ref().to_vec();
            tls.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            let _ = tls.read_to_end(&mut answer).await;
            let answer = String::from_utf8_lossy(&answer).into_owned();
            let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
            (head.lines().next().unwrap_or_default().to_string(), body.to_string(), shown)
        }

        let (status, body, console_cert) = tokio::time::timeout(Duration::from_secs(60), get(console_addr, &ca, &format!("/embraOS?token={token}"))).await.expect("the console answers");
        assert!(status.contains(" 303 ") || status.contains(" 200 "), "{status}: {body}");
        assert!(!doors.swarm_open(), "the swarm page's door is shut, and the console serves");

        // The port is given back: the door opens by itself.
        drop(taken);
        tokio::time::timeout(Duration::from_secs(120), async {
            while !doors.swarm_open() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the swarm page's door opens once its port is free");
        let page = format!("/embraOS_Epoch_Swarm?token={token}");
        let (status, _, swarm_cert) = tokio::time::timeout(Duration::from_secs(60), get(swarm_addr, &ca, &page)).await.expect("the swarm page's door answers");
        assert!(status.contains(" 303 ") || status.contains(" 200 "), "{status}");
        assert_eq!(swarm_cert, console_cert, "both doors show one certificate");

        // Each door answers for its own page alone, and the console's own routes are not on the swarm page's.
        let cookie_get = |addr: SocketAddr, path: &'static str| {
            let (ca, token) = (ca.clone(), token.clone());
            async move {
                let tcp = TcpStream::connect(addr).await.unwrap();
                let mut tls = connector(&ca).connect(ServerName::try_from("localhost").unwrap(), tcp).await.unwrap();
                tls.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nCookie: embra_token={token}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                let mut answer = Vec::new();
                let _ = tls.read_to_end(&mut answer).await;
                let answer = String::from_utf8_lossy(&answer).into_owned();
                let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
                (head.lines().next().unwrap_or_default().to_string(), body.to_string())
            }
        };
        let (status, body) = cookie_get(swarm_addr, "/embraOS").await;
        assert!(status.contains(" 404 ") && body.contains("the console is served on port 3345"), "{status}: {body}");
        let (status, body) = cookie_get(console_addr, "/embraOS_Epoch_Swarm").await;
        assert!(status.contains(" 404 ") && body.contains("the swarm page is served on port 3346"), "{status}: {body}");
        for path in ["/api/sessions", "/api/tools", "/api/models", "/api/ca.crt", "/api/backups/b1"] {
            let (status, body) = cookie_get(swarm_addr, path).await;
            assert!(status.contains(" 404 "), "{path} is the console's own: {status}");
            assert_eq!(body, "not found", "{path}");
        }
        let (status, _) = cookie_get(swarm_addr, "/api/status").await;
        assert!(status.contains(" 200 "), "{status}");
        // And the swarm page's own are not on the console's.
        for path in ["/ws/swarm", "/api/swarm"] {
            let (status, body) = cookie_get(console_addr, path).await;
            assert!(status.contains(" 404 ") && body == "not found", "{path} is the swarm page's own: {status}: {body}");
        }
        let (status, _) = cookie_get(swarm_addr, "/api/swarm").await;
        assert!(status.contains(" 405 "), "the swarm page's request is a POST: {status}");
        serving.abort();
    }
}
