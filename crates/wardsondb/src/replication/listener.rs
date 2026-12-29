//! The replication port: where a database serves its journals to its
//! peers.
//!
//! TLS 1.3, and a caller shows a certificate a peer is known by
//! ([`super::peers::known_by`]) or the handshake ends. A caller is served
//! one thing, the journal of a collection a peer it is known as was told
//! to be served:
//!
//! `GET /v1/{collection}/changes?after=<place>&limit=<n>&wait=<seconds>`
//!
//! which answers a [`Page`] as JSON: the changes after that place, as far
//! as they are on this database's disk, and what the collection is at
//! here. With `wait`, an answer that would hold no change is held back
//! until the journal moves or the collection's state changes, for that
//! many seconds at most. Any other collection, and any other path, is
//! `404`: a caller is not told what else there is. Nothing is written
//! through this port.

use std::convert::Infallible;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use parking_lot::Mutex;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

use crate::error::AppError;
use crate::server::AppState;

use super::change::{JOURNAL_ID_LEN, JournalId};
use super::hex_bytes;
use super::journal::{PAGE_CHANGES, Page};
use super::peers::{Identity, Shown, known_by, provider};

/// The longest an answer without a change is held back.
pub const WAIT_MAX_SECS: u64 = 30;
/// How long a caller has for its handshake, and for a request's head.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const HEAD_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an answer that is written may make no progress: a caller that
/// asks and does not read keeps its page and its place no longer.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// The most connections the port holds at once.
const CONNECTIONS_MAX: usize = 256;
/// The most certificates a caller shows beside its own. What it shows is
/// looked at under every peer's anchor before it proved that it holds a key.
const INTERMEDIATES_MAX: usize = 4;
/// How long a connection is taken for the peers it was known as before
/// its certificate is looked at again: one that ran out meanwhile is
/// served no longer than this.
const KNOWN_FOR: Duration = Duration::from_secs(60);

/// The verifier of the port's callers: a certificate some peer is known
/// by.
struct Callers {
    state: Arc<AppState>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl std::fmt::Debug for Callers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Callers")
    }
}

impl ClientCertVerifier for Callers {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let known = intermediates.len() <= INTERMEDIATES_MAX
            && self.state.storage.replication.peers().iter().any(|peer| {
                known_by(
                    &peer.anchor,
                    end_entity,
                    intermediates,
                    Shown::ByAReader,
                    now,
                    self.algorithms.all,
                )
                .is_ok()
            });
        if known {
            Ok(ClientCertVerified::assertion())
        } else {
            // The caller is told that it was refused, and not why.
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "the replication port is TLS 1.3".to_string(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// A caller: the certificates it showed, and the peers it is known as.
struct Caller {
    shown: Vec<CertificateDer<'static>>,
    algorithms: WebPkiSupportedAlgorithms,
    /// The peers' count of changes this was worked out at, when, and the
    /// names.
    known_as: Mutex<Option<(u64, std::time::Instant, Vec<String>)>>,
}

impl Caller {
    /// Whether some peer this caller is known as is served `collection`.
    fn is_served(&self, state: &AppState, collection: &str) -> bool {
        let replication = &state.storage.replication;
        let at = *replication.peers_changed.borrow();
        let mut known_as = self.known_as.lock();
        // The peers are looked through again when one was put or removed:
        // a connection outlives the peer it was taken for otherwise.
        let names = match &*known_as {
            Some((worked_out_at, when, names))
                if *worked_out_at == at && when.elapsed() < KNOWN_FOR =>
            {
                names.clone()
            }
            _ => {
                let names = match self.shown.split_first() {
                    Some((end_entity, intermediates)) => replication
                        .peers()
                        .iter()
                        .filter(|peer| {
                            known_by(
                                &peer.anchor,
                                end_entity,
                                intermediates,
                                Shown::ByAReader,
                                UnixTime::now(),
                                self.algorithms.all,
                            )
                            .is_ok()
                        })
                        .map(|peer| peer.name.clone())
                        .collect(),
                    None => Vec::new(),
                };
                *known_as = Some((at, std::time::Instant::now(), names.clone()));
                names
            }
        };
        drop(known_as);
        names.iter().any(|name| {
            replication.peer(name).is_some_and(|peer| {
                peer.config
                    .collections
                    .get(collection)
                    .is_some_and(|share| share.serve)
            })
        })
    }
}

/// What a reader asks of a journal.
#[derive(Clone, Copy, Debug)]
pub struct Asked {
    /// The place the reader has read to.
    pub after: u64,
    /// The most changes it takes in one page.
    pub limit: usize,
    /// How long an answer without a change may be held back.
    pub wait: Duration,
    /// The id of the journal it read to that place, when it knows one.
    pub journal_id: Option<JournalId>,
}

/// One page of `collection`'s journal after the place the reader asks
/// from. When the page would hold no change and the reader waits, the
/// page as it is once the journal moved or the collection's state
/// changed, or the wait passed. A reader that is not of this journal is
/// not held back: one that names another journal's id, or a place past
/// this journal's end, has to read from the start, and is told at once.
pub async fn page_or_wait(
    state: &Arc<AppState>,
    collection: &str,
    asked: Asked,
) -> Result<Page, AppError> {
    async fn read(state: &Arc<AppState>, collection: &str, asked: Asked) -> Result<Page, AppError> {
        let (state, collection) = (state.clone(), collection.to_string());
        tokio::task::spawn_blocking(move || {
            state
                .storage
                .changes_after(&collection, asked.after, asked.limit)
        })
        .await
        .map_err(|e| AppError::Internal(format!("Task join error: {e}")))?
    }
    // Subscribed before the page is read: a move between the read and the
    // wait is one the wait sees.
    let mut moved = state
        .storage
        .replication
        .get(collection)
        .map(|replicated| replicated.moved.subscribe());
    if let Some(moved) = &mut moved {
        moved.borrow_and_update();
    }
    let page = read(state, collection, asked).await?;
    let Some(mut moved) = moved else {
        return Ok(page);
    };
    let of_another_journal = asked.after > page.head
        || asked
            .journal_id
            .is_some_and(|known| known != page.journal_id);
    if !page.changes.is_empty() || asked.wait.is_zero() || of_another_journal {
        return Ok(page);
    }
    // An error is the collection's end: the read after it says so.
    let _ = tokio::time::timeout(asked.wait, moved.changed()).await;
    read(state, collection, asked).await
}

/// A path segment as it was before it was percent-encoded.
fn decoded(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let high = digit(*bytes.get(at + 1)?)?;
            let low = digit(*bytes.get(at + 2)?)?;
            out.push(high << 4 | low);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A path segment, percent-encoded but for letters, digits, `-`, `.`, `_`
/// and `~`.
pub(crate) fn encoded(segment: &str) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(DIGITS[(byte >> 4) as usize] as char);
            out.push(DIGITS[(byte & 15) as usize] as char);
        }
    }
    out
}

/// A number of a query, when the query names it once and it reads.
fn number(query: &str, name: &str) -> Result<Option<u64>, ()> {
    let mut found = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == name {
            if found.is_some() {
                return Err(());
            }
            found = Some(value.parse::<u64>().map_err(|_| ())?);
        }
    }
    Ok(found)
}

/// The journal's id a query names, when it names one once and it reads.
fn journal_named(query: &str) -> Result<Option<JournalId>, ()> {
    let mut found = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "journal_id" {
            if found.is_some() {
                return Err(());
            }
            let id: [u8; JOURNAL_ID_LEN] = hex_bytes(value)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or(())?;
            found = Some(JournalId(id));
        }
    }
    Ok(found)
}

type Answer = Response<Full<Bytes>>;

fn plain(status: StatusCode, text: &'static str) -> Answer {
    let mut response = Response::new(Full::new(Bytes::from_static(text.as_bytes())));
    *response.status_mut() = status;
    response
}

async fn answer(state: Arc<AppState>, caller: Arc<Caller>, request: Request<Incoming>) -> Answer {
    // One answer for everything a caller is not served: it is not told
    // whether a collection is there.
    let not_found = || plain(StatusCode::NOT_FOUND, "not served");
    if request.method() != Method::GET {
        return not_found();
    }
    let mut segments = request.uri().path().split('/');
    let (Some(""), Some("v1"), Some(collection), Some("changes"), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return not_found();
    };
    let Some(collection) = decoded(collection) else {
        return not_found();
    };
    let query = request.uri().query().unwrap_or("");
    let (Ok(after), Ok(limit), Ok(wait), Ok(journal_id)) = (
        number(query, "after"),
        number(query, "limit"),
        number(query, "wait"),
        journal_named(query),
    ) else {
        return plain(StatusCode::BAD_REQUEST, "the query does not read");
    };
    if !state.storage.replication.is_on() || !caller.is_served(&state, &collection) {
        return not_found();
    }
    let asked = Asked {
        after: after.unwrap_or(0),
        limit: limit.map_or(PAGE_CHANGES, |limit| {
            limit.min(PAGE_CHANGES as u64) as usize
        }),
        wait: Duration::from_secs(wait.unwrap_or(0).min(WAIT_MAX_SECS)),
        journal_id,
    };
    // A caller that waits is looked at again when the peers change: one
    // that was removed meanwhile, or is given the collection no more, is
    // answered at once, and not with a page.
    let mut peers_changed = state.storage.replication.peers_changed.subscribe();
    let read = page_or_wait(&state, &collection, asked);
    tokio::pin!(read);
    let page = loop {
        tokio::select! {
            page = &mut read => break page,
            changed = peers_changed.changed() => {
                if changed.is_err() || !caller.is_served(&state, &collection) {
                    return not_found();
                }
            }
        }
    };
    if !caller.is_served(&state, &collection) {
        return not_found();
    }
    match page {
        Ok(page) => match serde_json::to_vec(&page) {
            Ok(body) => {
                let mut response = Response::new(Full::new(Bytes::from(body)));
                response.headers_mut().insert(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("application/json"),
                );
                response
            }
            Err(_) => plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the page was not written",
            ),
        },
        Err(
            AppError::NotReplicated(_) | AppError::CollectionNotFound(_) | AppError::ReplicationOff,
        ) => not_found(),
        Err(e) => {
            tracing::warn!(collection, error = %e, "The replication port could not read a journal");
            plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the journal was not read",
            )
        }
    }
}

/// One connection of the port, until it ends or is given up: `answer` says
/// what is answered to a request on it.
async fn served<IO, A>(io: IO, answer: impl Fn(Request<Incoming>) -> A)
where
    IO: AsyncRead + AsyncWrite + Unpin,
    A: Future<Output = Answer>,
{
    let service = hyper::service::service_fn(|request| {
        let answer = answer(request);
        async move { Ok::<_, Infallible>(answer.await) }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEAD_TIMEOUT)
        .serve_connection(TokioIo::new(Written::over(io, WRITE_TIMEOUT)), service)
        .await;
}

/// A connection whose writes are given up once its other end took nothing
/// for `within`.
struct Written<S> {
    io: S,
    within: Duration,
    /// When the write that waits now is given up.
    late: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> Written<S> {
    fn over(io: S, within: Duration) -> Self {
        Written {
            io,
            within,
            late: None,
        }
    }

    /// What a write came to: one that waits is an error once it is late,
    /// and one that got on starts the time anew.
    fn timed<R>(
        &mut self,
        cx: &mut Context<'_>,
        wrote: Poll<io::Result<R>>,
    ) -> Poll<io::Result<R>> {
        if wrote.is_ready() {
            self.late = None;
            return wrote;
        }
        let within = self.within;
        let late = self
            .late
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(within)));
        match late.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::ErrorKind::TimedOut.into())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Written<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Written<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let wrote = Pin::new(&mut self.io).poll_write(cx, buf);
        self.timed(cx, wrote)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let wrote = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.timed(cx, wrote)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let flushed = Pin::new(&mut self.io).poll_flush(cx);
        self.timed(cx, flushed)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let shut = Pin::new(&mut self.io).poll_shutdown(cx);
        self.timed(cx, shut)
    }
}

/// Serve the replication port on `listener`, showing `identity`: the task
/// runs until it is aborted.
pub fn serve(
    state: Arc<AppState>,
    identity: &Identity,
    listener: TcpListener,
) -> Result<tokio::task::JoinHandle<()>, String> {
    let provider = provider();
    let algorithms = provider.signature_verification_algorithms;
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("the replication port's TLS: {e}"))?
        .with_client_cert_verifier(Arc::new(Callers {
            state: state.clone(),
            algorithms,
        }))
        .with_single_cert(identity.chain.clone(), identity.key.clone_key())
        .map_err(|e| format!("the replication port's certificate and key: {e}"))?;
    // No session is taken up again: a session that is resumed shows no
    // certificate, and a caller is looked at with the peers of now.
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    let acceptor = TlsAcceptor::from(Arc::new(config));
    if let Ok(address) = listener.local_addr() {
        *state.storage.replication.listening.write() = Some(address);
    }
    *state.storage.replication.shown_by_port.write() = Some(identity.fingerprint.clone());
    let room = Arc::new(Semaphore::new(CONNECTIONS_MAX));

    Ok(tokio::spawn(async move {
        loop {
            let tcp = match listener.accept().await {
                Ok((tcp, _)) => tcp,
                Err(e) => {
                    tracing::warn!(error = %e, "The replication port did not accept a connection");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            // A connection past the port's room is closed at once.
            let Ok(place) = room.clone().try_acquire_owned() else {
                continue;
            };
            let (acceptor, state) = (acceptor.clone(), state.clone());
            tokio::spawn(async move {
                let _place = place;
                let _ = tcp.set_nodelay(true);
                let Ok(Ok(tls)) =
                    tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await
                else {
                    return;
                };
                let shown: Vec<CertificateDer<'static>> = tls
                    .get_ref()
                    .1
                    .peer_certificates()
                    .map(|shown| shown.iter().map(|one| one.clone().into_owned()).collect())
                    .unwrap_or_default();
                let caller = Arc::new(Caller {
                    shown,
                    algorithms,
                    known_as: Mutex::new(None),
                });
                served(tls, move |request| {
                    answer(state.clone(), caller.clone(), request)
                })
                .await;
            });
        }
    }))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    /// A caller that asks and does not read its answer keeps the page, and
    /// one of the port's places, for as long as a write may stand and no
    /// longer. One that takes a little at a time is written to the end,
    /// however long that is: each write that gets on has the whole time.
    #[tokio::test(start_paused = true)]
    async fn a_write_that_nobody_takes_is_given_up() {
        let page = vec![7u8; 64 << 10];
        let (mut caller, port) = tokio::io::duplex(1 << 10);
        let mut port = Written::over(port, WRITE_TIMEOUT);
        let begun = tokio::time::Instant::now();
        let given_up = port.write_all(&page).await.unwrap_err();
        assert_eq!(given_up.kind(), io::ErrorKind::TimedOut);
        assert!(begun.elapsed() >= WRITE_TIMEOUT);
        let mut taken = vec![0u8; 1 << 10];
        caller.read_exact(&mut taken).await.unwrap();

        let (mut caller, port) = tokio::io::duplex(1 << 10);
        let mut port = Written::over(port, WRITE_TIMEOUT);
        let reads = tokio::spawn(async move {
            let mut taken = Vec::new();
            loop {
                tokio::time::sleep(WRITE_TIMEOUT * 2 / 3).await;
                let mut some = [0u8; 1 << 10];
                match caller.read(&mut some).await.unwrap() {
                    0 => return taken,
                    count => taken.extend_from_slice(&some[..count]),
                }
            }
        });
        let begun = tokio::time::Instant::now();
        port.write_all(&page).await.unwrap();
        port.shutdown().await.unwrap();
        assert!(begun.elapsed() > WRITE_TIMEOUT * 10);
        drop(port);
        assert_eq!(reads.await.unwrap(), page);
    }

    /// A caller that asks and takes nothing of what is answered is let go,
    /// and its place with it. One that says nothing at all is, too.
    #[tokio::test(start_paused = true)]
    async fn a_caller_that_takes_nothing_of_its_answer_is_let_go() {
        for (says, after) in [
            (
                &b"GET / HTTP/1.1
host: replication

"[..],
                WRITE_TIMEOUT,
            ),
            (b"", HEAD_TIMEOUT),
        ] {
            let (mut caller, port) = tokio::io::duplex(1 << 10);
            caller.write_all(says).await.unwrap();
            let large = |_| async { Response::new(Full::new(Bytes::from(vec![7u8; 1 << 20]))) };
            let begun = tokio::time::Instant::now();
            let ended = tokio::time::timeout(HEAD_TIMEOUT * 10, served(port, large)).await;
            assert!(
                ended.is_ok() && begun.elapsed() >= after,
                "{:?}",
                begun.elapsed()
            );
        }
    }

    /// An answer's head and body are handed to the connection together, as
    /// they are without the bound: they are not copied into one first.
    #[tokio::test]
    async fn a_bounded_write_takes_several_parts_at_once() {
        let (_caller, port) = tokio::io::duplex(1 << 10);
        assert!(port.is_write_vectored());
        let mut port = Written::over(port, WRITE_TIMEOUT);
        assert!(port.is_write_vectored());
        let parts = [io::IoSlice::new(b"head"), io::IoSlice::new(b"body")];
        assert_eq!(port.write_vectored(&parts).await.unwrap(), 8);
    }

    #[test]
    fn a_segment_is_encoded_and_read_back() {
        for name in ["ledger", "a b", "50%", "épée", "q?x#y", "a+b&c=d", "~._-"] {
            let sent = encoded(name);
            assert!(
                sent.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(&b)),
                "{sent}"
            );
            assert_eq!(decoded(&sent).as_deref(), Some(name));
        }
        assert_eq!(encoded("a b/c"), "a%20b%2Fc");
        for broken in ["%", "%4", "%zz", "%ff"] {
            assert_eq!(decoded(broken), None, "{broken}");
        }
    }

    #[test]
    fn a_query_number_is_named_once_and_reads() {
        assert_eq!(number("after=7&limit=3", "after"), Ok(Some(7)));
        assert_eq!(number("after=7&limit=3", "wait"), Ok(None));
        assert_eq!(number("", "after"), Ok(None));
        assert_eq!(number("after=7&after=8", "after"), Err(()));
        assert_eq!(number("after=-1", "after"), Err(()));
        assert_eq!(number("after", "after"), Err(()));
        assert_eq!(number("xafter=7", "after"), Ok(None));
        let id = "000102030405060708090a0b0c0d0e0f";
        let named = journal_named(&format!("after=7&journal_id={id}"));
        assert_eq!(named.map(|id| id.map(|id| id.0[15])), Ok(Some(15)));
        assert_eq!(journal_named("after=7"), Ok(None));
        for broken in [
            "journal_id=",
            "journal_id=00",
            "journal_id=zz",
            &format!("journal_id={id}&journal_id={id}"),
        ] {
            assert_eq!(journal_named(broken), Err(()), "{broken}");
        }
    }
}
