//! The pullers: for each peer and each collection this database was told
//! to read of it, one task that reads the peer's journal from the
//! replication port and applies it here.
//!
//! A puller asks for what comes after the place it read to and waits at
//! the peer for more ([`super::listener`]). What it reads is applied
//! under the peer's name, with the place the page was read after: an
//! apply that finds another checkpoint than that one writes nothing, and
//! the page is read again. A journal that is another one than the
//! checkpoint is of, or shorter than what was read of it, is read from
//! its start: every change that is held here already is `same`.
//!
//! A peer that does not answer is tried again, each time after a longer
//! pause, at each of its addresses in their order.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{Request, StatusCode};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::net::TcpStream;
use tokio::task::{AbortHandle, JoinSet};
use tokio_rustls::TlsConnector;

use crate::error::AppError;
use crate::server::AppState;

use super::STREAMS_MAX;
use super::apply::Read;
use super::change::JournalId;
use super::hex;
use super::journal::{PAGE_CHANGES, Page};
use super::listener::encoded;
use super::peers::{Identity, Peer, Shown, known_by, provider};
use super::seal::{SEALED_AT_MAX, STATEMENT_MAX, label_fault};

/// How long an answer without a change is waited for at the peer.
const WAIT_SECS: u64 = 20;
/// How long a connection and a handshake may take, and how much longer
/// than its wait an answer may.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ANSWER_SLACK: Duration = Duration::from_secs(15);
/// The pause before a peer is tried again: the first, and the longest.
const PAUSE_FIRST: Duration = Duration::from_millis(250);
const PAUSE_MAX: Duration = Duration::from_secs(30);
/// How often a collection that is not read now is looked at again.
const LOOK_AGAIN: Duration = Duration::from_secs(2);
/// How long a connection's task is waited for once a request was lost
/// with the connection: it has ended by then, or ends now.
const ENDED_WITHIN: Duration = Duration::from_secs(2);
/// The largest answer that is read: a page's changes and one document
/// more than a page's bytes.
const ANSWER_MAX: usize = 64 * 1024 * 1024;

/// The verifier of a peer's replication port: the certificate that peer
/// is known by.
struct KnownPort {
    anchor: CertificateDer<'static>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl std::fmt::Debug for KnownPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KnownPort")
    }
}

impl ServerCertVerifier for KnownPort {
    /// The name that was dialled is not looked at: a peer is its anchor.
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        known_by(
            &self.anchor,
            end_entity,
            intermediates,
            Shown::ByAPort,
            now,
            self.algorithms.all,
        )
        .map(|()| ServerCertVerified::assertion())
        .map_err(rustls::Error::General)
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "the replication port is TLS 1.3".to_string(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn connector(identity: &Identity, peer: &Peer) -> Result<TlsConnector, String> {
    let provider = provider();
    let algorithms = provider.signature_verification_algorithms;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("the puller's TLS: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(KnownPort {
            anchor: peer.anchor.clone(),
            algorithms,
        }))
        .with_client_auth_cert(identity.chain.clone(), identity.key.clone_key())
        .map_err(|e| format!("the puller's certificate and key: {e}"))?;
    // Every connection is a whole handshake: the port's certificate is
    // looked at each time.
    config.resumption = rustls::client::Resumption::disabled();
    Ok(TlsConnector::from(Arc::new(config)))
}

/// A connection to a peer's port: where its requests go, and the task
/// that drives it.
struct Sender {
    requests: SendRequest<Empty<Bytes>>,
    /// The connection's own task. It ends with the connection, and with
    /// the connection's error where no request took it: a request that is
    /// on the connection when it fails is told the error, one that waits
    /// for the connection is told it as its cause, and one that comes
    /// after is told only that the connection is gone.
    ended: Option<tokio::task::JoinHandle<Option<String>>>,
}

impl Sender {
    /// The requests of a connection over `io`, and its task.
    async fn over<I>(io: I) -> Result<Self, String>
    where
        I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    {
        let (requests, connection) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| with_causes(&e))?;
        // It ends with the sender.
        let ended = tokio::spawn(async move { connection.await.err().map(|e| with_causes(&e)) });
        Ok(Self {
            requests,
            ended: Some(ended),
        })
    }

    /// Why a request got no answer. One that came after its connection
    /// had ended is told only that the connection is gone ("channel
    /// closed", "operation was canceled: connection closed"): why it
    /// ended is its task's to say, a peer's alert among them, and the
    /// task has ended by then or ends now. A peer that does not take the
    /// certificate a puller shows says so once the puller's side of the
    /// handshake is done, so its alert meets a request on the connection
    /// only when the request was quick.
    async fn why(&mut self, error: hyper::Error) -> String {
        if (error.is_closed() || error.is_canceled())
            && let Some(ended) = self.ended.take()
            && let Ok(Ok(Some(why))) = tokio::time::timeout(ENDED_WITHIN, ended).await
        {
            return why;
        }
        with_causes(&error)
    }
}

/// An error with what caused it: a connection's error names its cause
/// only there.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(one) = cause {
        let more = one.to_string();
        if !text.contains(&more) {
            text.push_str(": ");
            text.push_str(&more);
        }
        cause = one.source();
    }
    text
}

async fn dial(connector: &TlsConnector, socket: std::net::SocketAddr) -> Result<Sender, String> {
    let within = |what: &'static str| move |_| format!("no {what} in time");
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(socket))
        .await
        .map_err(within("connection"))?
        .map_err(|e| with_causes(&e))?;
    let _ = tcp.set_nodelay(true);
    // An address and no name: nothing of it is sent, and nothing of the
    // certificate's names is read.
    let name = ServerName::IpAddress(socket.ip().into());
    let tls = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, tcp))
        .await
        .map_err(within("handshake"))?
        .map_err(|e| with_causes(&e))?;
    Sender::over(TokioIo::new(tls)).await
}

/// A connection to the peer's replication port, at the first of its
/// addresses that takes one.
async fn reach(connector: &TlsConnector, peer: &Peer) -> Result<(Sender, String), String> {
    let mut last = "the peer has no address".to_string();
    for address in &peer.config.addresses {
        let sockets =
            match tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host(address.as_str()))
                .await
            {
                Ok(Ok(sockets)) => sockets.collect::<Vec<_>>(),
                Ok(Err(e)) => {
                    last = format!("{address}: {e}");
                    continue;
                }
                Err(_) => {
                    last = format!("{address}: its name was not answered in time");
                    continue;
                }
            };
        for socket in sockets {
            match dial(connector, socket).await {
                Ok(sender) => return Ok((sender, address.clone())),
                Err(why) => last = format!("{address}: {why}"),
            }
        }
    }
    Err(last)
}

/// One page of the peer's journal of `collection` after `after`.
async fn ask(
    sender: &mut Sender,
    collection: &str,
    after: u64,
    journal_id: JournalId,
) -> Result<Page, String> {
    let mut path = format!(
        "/v1/{}/changes?after={after}&limit={PAGE_CHANGES}&wait={WAIT_SECS}",
        encoded(collection)
    );
    // The journal that was read to that place: the peer does not hold
    // back the answer that says it is another one.
    if journal_id != JournalId::NONE {
        path.push_str("&journal_id=");
        path.push_str(&hex(&journal_id.0));
    }
    let request = Request::get(path)
        .header(axum::http::header::HOST, "replication")
        .body(Empty::<Bytes>::new())
        .map_err(|e| e.to_string())?;
    // Asked whether it takes a request, then sent it: a request lost at
    // either step says why through its connection.
    let within = Duration::from_secs(WAIT_SECS) + ANSWER_SLACK;
    let sent = match sender.requests.ready().await {
        Ok(()) => tokio::time::timeout(within, sender.requests.send_request(request))
            .await
            .map_err(|_| "no answer in time".to_string())?,
        Err(lost) => Err(lost),
    };
    let response = match sent {
        Ok(response) => response,
        Err(lost) => return Err(sender.why(lost).await),
    };
    let status = response.status();
    let body = tokio::time::timeout(
        ANSWER_SLACK,
        Limited::new(response.into_body(), ANSWER_MAX).collect(),
    )
    .await
    .map_err(|_| "the answer did not end in time".to_string())?
    .map_err(|e| format!("the answer was not read: {e}"))?
    .to_bytes();
    if status == StatusCode::NOT_FOUND {
        return Err("the peer does not serve this database the collection".to_string());
    }
    if status != StatusCode::OK {
        return Err(format!("the peer answered {status}"));
    }
    // A large answer takes a while to read, and this thread has others to
    // serve.
    tokio::task::spawn_blocking(move || page_of(&body))
        .await
        .map_err(|e| format!("the peer's answer was not read: {e}"))?
}

/// The page an answer holds. What a peer says of itself is kept here for as
/// long as the peer is, and shown with this database's own state: it is
/// held to what a database that freezes and seals is held to itself.
fn page_of(body: &[u8]) -> Result<Page, String> {
    let page: Page = serde_json::from_slice(body)
        .map_err(|e| format!("the peer's answer does not read: {e}"))?;
    if let Some(why) = page.frozen.as_deref().and_then(label_fault) {
        return Err(format!("the peer's label for its freeze is none: {why}"));
    }
    // A database has its own streams beside the ones it admits.
    let sealed = page.sealed.as_ref().map_or(0, |seal| seal.heads.len());
    if page.streams.len().max(sealed) > 2 * STREAMS_MAX {
        return Err(format!(
            "the peer tells of more than {} streams",
            2 * STREAMS_MAX
        ));
    }
    if let Some(seal) = &page.sealed {
        if seal.sealed_at.len() > SEALED_AT_MAX {
            return Err("the time the peer sealed at is none".to_string());
        }
        let statement = serde_json::to_vec(&seal.statement).map_err(|e| e.to_string())?;
        if statement.len() > STATEMENT_MAX {
            return Err(format!(
                "the statement of the peer's seal is over {STATEMENT_MAX} bytes"
            ));
        }
    }
    Ok(page)
}

/// Where the reading of a peer's journal stands here.
enum Standing {
    /// The collection is not replicated here, or it is sealed: nothing is
    /// read.
    NotRead,
    /// The place the journal is read to, and that journal's id.
    At(u64, JournalId),
}

async fn blocking<R: Send + 'static>(
    work: impl FnOnce() -> Result<R, AppError> + Send + 'static,
) -> Result<R, AppError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| AppError::Internal(format!("Task join error: {e}")))?
}

async fn standing(
    state: &Arc<AppState>,
    collection: &str,
    source: &str,
) -> Result<Standing, String> {
    let (state, collection, source) = (state.clone(), collection.to_string(), source.to_string());
    blocking(move || {
        let replicated = match state.storage.replicated(&collection) {
            Ok(replicated) => replicated,
            Err(
                AppError::NotReplicated(_)
                | AppError::CollectionNotFound(_)
                | AppError::ReplicationOff,
            ) => return Ok(Standing::NotRead),
            Err(e) => return Err(e),
        };
        if replicated.state.lock().sealed.is_some() {
            return Ok(Standing::NotRead);
        }
        let (checkpoint, journal_id) = replicated.pull_at(&state.storage, &source)?;
        Ok(Standing::At(checkpoint, journal_id))
    })
    .await
    .map_err(|e| e.to_string())
}

/// Read the peer's journal of `collection` for as long as it answers: the
/// error is why the reading ended.
async fn read_on(
    state: &Arc<AppState>,
    connector: &TlsConnector,
    peer: &Arc<Peer>,
    collection: &str,
    pause: &mut Duration,
) -> Result<Infallible, String> {
    loop {
        // Nothing is dialled for a collection that is not read here: one
        // that is not replicated here, or is sealed.
        while let Standing::NotRead = standing(state, collection, &peer.name).await? {
            tokio::time::sleep(LOOK_AGAIN).await;
        }
        let (mut sender, address) = reach(connector, peer).await?;
        // For as long as it is read here; the connection is let go after.
        while let Standing::At(after, journal_id) = standing(state, collection, &peer.name).await? {
            let page = ask(&mut sender, collection, after, journal_id).await?;
            *pause = PAUSE_FIRST;
            // Another journal than the one that was read, or one that ends
            // before the place it was read to: the database behind the
            // port was brought back from a copy, or is another one.
            let another = (journal_id != JournalId::NONE && page.journal_id != journal_id)
                || page.head < after;
            peer.note(collection, |link| {
                link.reached_at = Some(chrono::Utc::now().to_rfc3339());
                link.address = Some(address.clone());
                link.error = None;
                link.origin = Some(page.origin);
                link.journal_id = Some(page.journal_id);
                link.head = page.head;
                link.streams = page.streams.clone();
                link.frozen = page.frozen.clone();
                link.sealed = page.sealed.clone();
                if another {
                    link.restarts += 1;
                }
            });
            let (state_of, name, collection_name) =
                (state.clone(), peer.name.clone(), collection.to_string());
            if another {
                blocking(move || state_of.storage.reset_pull(&collection_name, &name))
                    .await
                    .map_err(|e| e.to_string())?;
                continue;
            }
            let (journal_id, head, own) = (page.journal_id, page.head, Some(page.origin));
            let changes = page.changes;
            let applied = blocking(move || {
                state_of.storage.apply_read(
                    &collection_name,
                    Read {
                        source: &name,
                        after,
                        journal_id,
                        head,
                        own,
                    },
                    changes,
                )
            })
            .await;
            match applied {
                Ok(applied) => {
                    if let Some(stopped) = applied.stopped {
                        return Err(format!("the reading stopped: {}", stopped.why));
                    }
                }
                // The checkpoint is another one, or the collection was
                // sealed meanwhile: the next look says where the reading
                // stands.
                Err(AppError::CheckpointMoved(_) | AppError::CollectionSealed(_)) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

/// A pause of about `pause`: three quarters of it and up to half of it
/// more, so that two replicas that lost each other do not dial in step.
fn about(pause: Duration) -> Duration {
    let mut random = [0u8; 2];
    let _ = aws_lc_rs::rand::fill(&mut random);
    let part = u32::from(u16::from_be_bytes(random)) as f64 / f64::from(u16::MAX);
    pause.mul_f64(0.75 + part / 2.0)
}

async fn pull(state: Arc<AppState>, identity: Arc<Identity>, peer: Arc<Peer>, collection: String) {
    let connector = match connector(&identity, &peer) {
        Ok(connector) => connector,
        Err(why) => {
            peer.note_error(&collection, why);
            return;
        }
    };
    let mut pause = PAUSE_FIRST;
    loop {
        let why = match read_on(&state, &connector, &peer, &collection, &mut pause).await {
            Ok(never) => match never {},
            Err(why) => why,
        };
        tracing::debug!(peer = %peer.name, collection, why, "A peer's journal is not read now");
        peer.note_error(&collection, why);
        tokio::time::sleep(about(pause)).await;
        pause = (pause * 2).min(PAUSE_MAX);
    }
}

/// Keep one puller for each peer and collection that is read: the task
/// runs until it is aborted, and its pullers end with it.
pub fn spawn(state: Arc<AppState>, identity: Arc<Identity>) -> tokio::task::JoinHandle<()> {
    *state.storage.replication.shown_by_pullers.write() = Some(identity.fingerprint.clone());
    tokio::spawn(async move {
        let mut changed = state.storage.replication.peers_changed.subscribe();
        let mut pullers = JoinSet::new();
        // Each puller with the generation of the peer it reads.
        let mut running: HashMap<(String, String), (u64, AbortHandle)> = HashMap::new();
        loop {
            changed.borrow_and_update();
            let mut wanted: HashMap<(String, String), Arc<Peer>> = HashMap::new();
            for peer in state.storage.replication.peers() {
                for (collection, share) in &peer.config.collections {
                    if share.pull {
                        wanted.insert((peer.name.clone(), collection.clone()), peer.clone());
                    }
                }
            }
            running.retain(|key, (generation, puller)| {
                let kept = wanted
                    .get(key)
                    .is_some_and(|peer| peer.generation == *generation);
                if !kept {
                    puller.abort();
                }
                kept
            });
            for (key, peer) in wanted {
                if let std::collections::hash_map::Entry::Vacant(place) = running.entry(key) {
                    let collection = place.key().1.clone();
                    let puller = pullers.spawn(pull(
                        state.clone(),
                        identity.clone(),
                        peer.clone(),
                        collection,
                    ));
                    place.insert((peer.generation, puller));
                }
            }
            tokio::select! {
                moved = changed.changed() => {
                    if moved.is_err() {
                        return;
                    }
                }
                // A puller that ended is taken out of the set.
                Some(_) = pullers.join_next() => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    use super::*;

    /// A connection its peer ends: every write is taken, and a read ends
    /// with the words given, as a TLS alert reads, or with the end of the
    /// stream where none are given.
    struct Ended(Option<&'static str>);

    impl AsyncRead for Ended {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(match self.0 {
                Some(alert) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, alert)),
                None => Ok(()),
            })
        }
    }

    impl AsyncWrite for Ended {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// What a peer says of itself is kept with this database's own state
    /// and shown with it: a label or a statement no database of this
    /// version makes is no page of one.
    #[test]
    fn what_a_page_says_of_its_peer_is_held_to_what_a_database_says_of_itself() {
        use super::super::change::{Hash, Origin};
        use super::super::seal::LABEL_MAX;
        let page_of_all = |label: &str,
                           statement: usize,
                           streams: usize,
                           heads: usize,
                           at: usize| {
            let origin = |n: usize| {
                let mut origin = [0u8; 32];
                origin[..8].copy_from_slice(&n.to_be_bytes());
                Origin(origin)
            };
            let told: Vec<_> = (0..streams)
                .map(|n| serde_json::json!({"origin": origin(n), "oseq": 1, "hash": Hash([4; 32])}))
                .collect();
            serde_json::to_vec(&serde_json::json!({
                "changes": [],
                "head": 0,
                "journal_id": JournalId([1; 16]),
                "origin": Origin([2; 32]),
                "streams": told,
                "frozen": label,
                "sealed": {
                    "sealed_at": "t".repeat(at),
                    "heads": (0..heads)
                        .map(|n| (origin(n).to_hex(), serde_json::json!({"oseq": 1, "hash": Hash([4; 32])})))
                        .collect::<serde_json::Map<_, _>>(),
                    "statement": "s".repeat(statement),
                    "digest": Hash([3; 32]),
                },
            }))
            .unwrap()
        };
        let page_with = |label: &str, statement: usize, streams: usize| {
            page_of_all(label, statement, streams, 0, 0)
        };
        let page = |label: usize, statement: usize| page_with(&"l".repeat(label), statement, 0);
        assert!(page_of(&page(LABEL_MAX, STATEMENT_MAX - 2)).is_ok());
        let why = page_of(&page(LABEL_MAX + 1, 0)).unwrap_err();
        assert!(why.contains("label"), "{why}");
        let why = page_of(&page(0, STATEMENT_MAX)).unwrap_err();
        assert!(why.contains("statement"), "{why}");
        let why = page_of(&page_with("a\nline", 0, 0)).unwrap_err();
        assert!(why.contains("control character"), "{why}");
        assert!(page_of(&page_with("", 0, 2 * STREAMS_MAX)).is_ok());
        let why = page_of(&page_with("", 0, 2 * STREAMS_MAX + 1)).unwrap_err();
        assert!(why.contains("streams"), "{why}");
        // The seal's own: the streams it names, and the time it was made.
        assert!(page_of(&page_of_all("", 0, 0, 2 * STREAMS_MAX, SEALED_AT_MAX)).is_ok());
        let why = page_of(&page_of_all("", 0, 0, 2 * STREAMS_MAX + 1, 0)).unwrap_err();
        assert!(why.contains("streams"), "{why}");
        let why = page_of(&page_of_all("", 0, 0, 0, SEALED_AT_MAX + 1)).unwrap_err();
        assert!(why.contains("the time"), "{why}");
    }

    /// Why a reading ended is kept and shown with this database's own state,
    /// and a peer's words can stand in it: a page with a field that is none
    /// is refused with that field's name.
    #[test]
    fn a_reason_with_a_peers_words_in_it_is_kept_as_far_as_it_is_read() {
        use super::super::peers::PeerConfig;
        let named =
            serde_json::json!({"changes": [{"lseq": 1, "change": {"origin": "é".repeat(4_000)}}]});
        let why = page_of(&serde_json::to_vec(&named).unwrap()).unwrap_err();
        let peer = Peer {
            name: "p".to_string(),
            config: PeerConfig {
                anchor: String::new(),
                addresses: Vec::new(),
                collections: Default::default(),
            },
            anchor: CertificateDer::from(vec![0u8; 4]),
            generation: 1,
            links: Default::default(),
        };
        for (why, whole) in [
            (why.clone(), why.len() <= 512),
            ("é".repeat(4_000), false),
            ("no answer in time".to_string(), true),
        ] {
            peer.note_error("ledger", why.clone());
            let kept = peer.links.lock()["ledger"].error.clone().unwrap();
            assert!(
                kept.len() <= 512 + '…'.len_utf8() && why.starts_with(kept.trim_end_matches('…')),
                "{kept}"
            );
            assert_eq!(kept == why, whole);
        }
    }

    const ALERT: &str = "received fatal alert: AccessDenied";

    /// A connection over `Ended`, once its task has ended: no request was
    /// on it.
    async fn ended(read: Option<&'static str>) -> Sender {
        let sender = Sender::over(TokioIo::new(Ended(read))).await.unwrap();
        while !sender.ended.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        sender
    }

    /// A peer that does not take a puller's certificate says so once the
    /// puller's side of the handshake is done. A request that comes after
    /// the connection ended with that is told only that the connection is
    /// gone; what the link says is why it ended.
    #[tokio::test]
    async fn a_request_lost_with_its_connection_says_why_the_connection_ended() {
        // Asked whether the connection takes a request, as `ask` does.
        let mut sender = ended(Some(ALERT)).await;
        let lost = sender.requests.ready().await.unwrap_err();
        assert!(lost.is_closed(), "{lost}");
        assert!(!with_causes(&lost).contains(ALERT), "{lost}");
        let why = sender.why(lost).await;
        assert!(why.contains(ALERT), "{why}");

        // What a link is told: a page asked for over such a connection.
        let mut sender = ended(Some(ALERT)).await;
        let why = ask(&mut sender, "c", 0, JournalId::NONE)
            .await
            .err()
            .unwrap();
        assert!(why.contains(ALERT), "{why}");

        // And a request that is sent without asking.
        let mut sender = ended(Some(ALERT)).await;
        let request = Request::get("/").body(Empty::<Bytes>::new()).unwrap();
        let lost = sender.requests.send_request(request).await.unwrap_err();
        assert!(lost.is_closed() || lost.is_canceled(), "{lost}");
        assert!(!with_causes(&lost).contains(ALERT), "{lost}");
        let why = sender.why(lost).await;
        assert!(why.contains(ALERT), "{why}");
    }

    /// A connection its peer closed without a word, before any request:
    /// the link says what the connection ended with, which is that it was
    /// closed, and not what the request was told.
    #[tokio::test]
    async fn a_connection_its_peer_closed_without_a_word_says_that_it_was_closed() {
        let mut sender = ended(None).await;
        let lost = sender.requests.ready().await.unwrap_err();
        let told = with_causes(&lost);
        let why = sender.why(lost).await;
        assert!(why.contains("closed") && !why.contains(ALERT), "{why}");
        assert_ne!(why, told, "the connection's own word, not the request's");
    }
}
