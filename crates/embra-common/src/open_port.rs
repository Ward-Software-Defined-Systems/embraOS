//! A port that anyone who reaches the machine may call: the web console's
//! two and the gateway's health port. The services' own ports ask their
//! callers for a certificate ([`crate::tls`]); here nothing is known of a
//! caller before its first request, so what bounds it is a count and a
//! clock.
//!
//! A connection holds a descriptor of its service until it ends, and a
//! caller that says nothing, or takes nothing of what it is sent, ends none
//! by itself. Such a port keeps so many connections and no more, in all and
//! of one caller ([`Places`]), and it ends:
//!
//! - one whose next request does not come in time ([`serve`]);
//! - a WebSocket whose caller has stopped taking what it is sent
//!   ([`Held`]), since what waits with that write is a turn of the brain's,
//!   or the end of a session;
//! - and one whose caller is gone, or has taken nothing for as long as TCP
//!   itself waits for a line that is cut ([`GONE_AFTER`]), which the kernel
//!   does. A download its caller pauses, or whose machine sleeps for a
//!   while, goes on where it was, its last part too, which is on its way
//!   when the connection is over for the service.
//!
//! The body of a request has no clock here: the web console reads one only
//! after it has seen the token. A service keeps the descriptors of its
//! callers well under the 1,024 the kernel gives it, so no caller from
//! elsewhere keeps it from opening one more: a file it reads, a call to the
//! gateway.
//!
//! The machine's own connections are not counted, the display console's and
//! embrad's look at the door among them: no caller from elsewhere keeps
//! them out.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv6Addr};
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

/// What a port keeps of its callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keeps {
    /// Connections at once, the machine's own aside.
    pub in_all: usize,
    /// Of these, one caller's ([`caller_of`]).
    pub of_one: usize,
    /// How long a caller may leave the port waiting: for the whole head of a
    /// request, from the connection's start or from the answer before it,
    /// and on a WebSocket for anything to be taken of what it is sent.
    pub patience: Duration,
}

/// Whose an address's connections are: an IPv4 address's its own, written
/// either way, and an IPv6 address's its network's ([`network_of`]). On the
/// link every machine has the same network, so there an address is one
/// caller: a machine that takes its share leaves the others of the link
/// theirs.
pub fn caller_of(from: IpAddr) -> IpAddr {
    match from.to_canonical() {
        IpAddr::V6(v6) if v6.is_unicast_link_local() => IpAddr::V6(v6),
        from => network_of(from),
    }
}

/// An address as a caller that may not become another by taking a new one:
/// an IPv4 address as itself, and an IPv6 address as its network, the first
/// 64 bits, since a host takes as many addresses within it as it likes. The
/// machines of a link are one that way.
pub fn network_of(from: IpAddr) -> IpAddr {
    match from.to_canonical() {
        IpAddr::V6(v6) if !v6.is_loopback() => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        itself => itself,
    }
}

type Taken = Arc<Mutex<HashMap<IpAddr, usize>>>;

/// The places of a port's connections, or of several ports of one service:
/// a descriptor is the service's, whichever port it came in by.
#[derive(Clone)]
pub struct Places {
    keeps: Keeps,
    /// Whether an address is the machine's own, whose connections are not
    /// counted.
    own: fn(IpAddr) -> bool,
    taken: Taken,
}

impl Places {
    pub fn new(keeps: Keeps) -> Places {
        Places { keeps, own: crate::on_this_machine, taken: Taken::default() }
    }

    /// Places that count the machine's own callers like any other's: every
    /// caller of a test's port is one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn counting_this_machine(keeps: Keeps) -> Places {
        Places { own: |_| false, ..Places::new(keeps) }
    }

    /// A place for a connection from `from`, which goes with what holds it;
    /// none while the port has as many as it keeps, or this caller its
    /// share. A connection of the machine's own always has one.
    pub fn take(&self, from: IpAddr) -> Option<Place> {
        if (self.own)(from) {
            return Some(Place { of: None });
        }
        let caller = caller_of(from);
        let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let its_own = taken.get(&caller).copied().unwrap_or(0);
        if its_own >= self.keeps.of_one || taken.values().sum::<usize>() >= self.keeps.in_all {
            return None;
        }
        taken.insert(caller, its_own + 1);
        Some(Place { of: Some((self.taken.clone(), caller)) })
    }
}

/// A connection's place, given back when it is dropped.
pub struct Place {
    /// The count it is part of; none for a connection of the machine's own.
    of: Option<(Taken, IpAddr)>,
}

impl Drop for Place {
    fn drop(&mut self) {
        let Some((taken, caller)) = &self.of else { return };
        let mut taken = taken.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(its_own) = taken.get_mut(caller) {
            *its_own -= 1;
            if *its_own == 0 {
                taken.remove(caller);
            }
        }
    }
}

/// How long the kernel keeps a connection whose caller answers nothing, or
/// takes nothing: about as long as TCP by itself sends again what nobody
/// acknowledges (fifteen times). It counts from the last that was taken, in
/// steps of a part of the caller's own buffer.
pub const GONE_AFTER: Duration = Duration::from_secs(15 * 60);

/// A silent caller is asked every minute whether it is still there; the
/// connection of one that does not answer ends after [`GONE_AFTER`].
const KEEPALIVE: socket2::TcpKeepalive = socket2::TcpKeepalive::new().with_time(Duration::from_secs(60)).with_interval(Duration::from_secs(60));

/// How far a connection has come. [`serve`] sees that in the answers it
/// gives, and [`Held`], which has the socket, sees bytes alone: on the web
/// console TLS stands between them.
#[derive(Clone)]
pub struct Stage(Arc<AtomicU8>);

/// None of its requests was answered yet.
const BEGUN: u8 = 0;
const ANSWERED: u8 = 1;
/// It is a WebSocket's.
const UPGRADED: u8 = 2;

impl Stage {
    fn is(&self, stage: u8) -> bool {
        self.0.load(Ordering::Relaxed) == stage
    }
}

/// A connection that says how much of what it was given its caller has not
/// taken yet.
pub trait Queued: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    fn queued(&self) -> usize;
}

/// A pipe, a test's connection, does not say.
#[cfg(any(test, feature = "test-support"))]
impl Queued for tokio::io::DuplexStream {
    fn queued(&self) -> usize {
        0
    }
}

impl Queued for TcpStream {
    fn queued(&self) -> usize {
        let mut bytes: libc::c_int = 0;
        // SAFETY: the kernel writes one int, which is this frame's.
        let asked = unsafe { libc::ioctl(self.as_raw_fd(), libc::TIOCOUTQ, &raw mut bytes) };
        if asked == 0 { usize::try_from(bytes).unwrap_or(0) } else { 0 }
    }
}

/// A caller's connection as its service holds it: with its place, and with
/// an end to a WebSocket's write the caller takes nothing of. A browser that
/// stopped reading fills the socket's buffer, and from there on a write
/// waits. An answer that is on its way when the connection is dropped is its
/// caller's still ([`taken`]).
pub struct Held<S: Queued = TcpStream> {
    /// There until this is dropped, as the place is.
    stream: Option<S>,
    place: Option<Place>,
    patience: Duration,
    stage: Stage,
    /// While a WebSocket's write waits: the next look at it, and how much
    /// its caller had yet to take at the last.
    waits: Option<(Pin<Box<tokio::time::Sleep>>, usize)>,
}

impl Held {
    pub fn new(tcp: TcpStream, place: Place, keeps: Keeps) -> Held {
        // Without these a caller that is gone keeps its place; nothing else
        // depends on them.
        let socket = socket2::SockRef::from(&tcp);
        let _ = socket.set_tcp_keepalive(&KEEPALIVE);
        let _ = socket.set_tcp_user_timeout(Some(GONE_AFTER));
        Held::over(tcp, place, keeps)
    }
}

impl<S: Queued> Held<S> {
    /// A connection that has its settings, or needs none: a test's pipe.
    pub fn over(stream: S, place: Place, keeps: Keeps) -> Held<S> {
        Held { stream: Some(stream), place: Some(place), patience: keeps.patience, stage: Stage(Arc::new(AtomicU8::new(BEGUN))), waits: None }
    }

    /// Where [`serve`] says how far this connection has come.
    pub fn stage(&self) -> Stage {
        self.stage.clone()
    }

    fn stream(&mut self) -> Pin<&mut S> {
        Pin::new(self.stream.as_mut().expect("it is there until the drop"))
    }

    /// A write's answer. One that waits on a WebSocket is looked at each
    /// time the caller's patience is over, and ends when nothing was taken
    /// since the last look. What is on its way is what is looked at: the
    /// kernel says that a full socket has room again only once a good part
    /// of it was taken.
    fn written(&mut self, cx: &mut Context<'_>, wrote: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if wrote.is_ready() {
            self.waits = None;
            return wrote;
        }
        if self.stage.is(UPGRADED) {
            let queued = || self.stream.as_ref().map_or(0, Queued::queued);
            let (look, left) = self.waits.get_or_insert_with(|| (Box::pin(tokio::time::sleep(self.patience)), queued()));
            while look.as_mut().poll(cx).is_ready() {
                let now = queued();
                if now >= *left {
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "the caller takes nothing of what it is sent")));
                }
                *left = now;
                look.as_mut().reset(tokio::time::Instant::now() + self.patience);
            }
        }
        Poll::Pending
    }
}

impl<S: Queued> AsyncRead for Held<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        self.stream().poll_read(cx, buf)
    }
}

impl<S: Queued> AsyncWrite for Held<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let wrote = self.stream().poll_write(cx, buf);
        self.written(cx, wrote)
    }

    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let wrote = self.stream().poll_write_vectored(cx, bufs);
        self.written(cx, wrote)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.as_ref().is_some_and(AsyncWrite::is_write_vectored)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream().poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream().poll_shutdown(cx)
    }
}

impl<S: Queued> Drop for Held<S> {
    fn drop(&mut self) {
        let (Some(stream), Some(place)) = (self.stream.take(), self.place.take()) else { return };
        if self.stage.is(ANSWERED)
            && stream.queued() > 0
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(taken(place, stream));
        }
    }
}

/// How often a connection that is over is asked whether its caller has taken
/// the rest.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// Keeps a connection that is over, and its place, until its caller has
/// taken what is on its way, or is gone ([`GONE_AFTER`]). Of a socket that is
/// closed, the kernel gives up what waits for a caller that pauses after a
/// few minutes.
async fn taken(_place: Place, mut stream: impl Queued) {
    let _ = stream.shutdown().await;
    // Nothing is answered here any more; a read says that the caller closed.
    let mut more = [0u8; 512];
    while stream.queued() > 0 {
        if let Ok(Ok(0) | Err(_)) = tokio::time::timeout(LOOK_EVERY, stream.read(&mut more)).await {
            return;
        }
    }
}

/// The answers a router gives, as [`serve`] takes one: axum's.
pub trait Answers<B>: tower::Service<hyper::Request<hyper::body::Incoming>, Response = hyper::Response<B>, Error = Infallible, Future: Send> + Clone + Send + 'static {}

impl<B, S> Answers<B> for S where S: tower::Service<hyper::Request<hyper::body::Incoming>, Response = hyper::Response<B>, Error = Infallible, Future: Send> + Clone + Send + 'static {}

/// Answers one connection's requests until it ends: HTTP/1.1, and a
/// WebSocket's upgrade, each said to the [`Held`] below. A request whose
/// head does not come in time ends the connection, between two requests as
/// before the first; a connection that was upgraded is the WebSocket's from
/// there on.
pub async fn serve<B>(io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static, keeps: Keeps, stage: Stage, router: impl Answers<B>)
where
    B: hyper::body::Body<Data: Send, Error: Into<Box<dyn std::error::Error + Send + Sync>>> + Send + 'static,
{
    let router = tower::util::MapResponse::new(router, move |answer: hyper::Response<B>| {
        let upgraded = answer.status() == hyper::StatusCode::SWITCHING_PROTOCOLS;
        stage.0.store(if upgraded { UPGRADED } else { ANSWERED }, Ordering::Relaxed);
        answer
    });
    let connection = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(keeps.patience)
        .serve_connection(hyper_util::rt::TokioIo::new(io), hyper_util::service::TowerToHyperService::new(router))
        .with_upgrades();
    // How a caller's connection ended is the caller's.
    let _ = connection.await;
}

/// Answers on a port in plain HTTP for as long as the process runs. A caller
/// there is no place for is closed at once.
pub async fn answer<B>(listener: TcpListener, places: Places, router: impl Answers<B>)
where
    B: hyper::body::Body<Data: Send, Error: Into<Box<dyn std::error::Error + Send + Sync>>> + Send + 'static,
{
    loop {
        match listener.accept().await {
            Ok((tcp, from)) => {
                if let Some(place) = places.take(from.ip()) {
                    let held = Held::new(tcp, place, places.keeps);
                    let stage = held.stage();
                    tokio::spawn(serve(held, places.keeps, stage, router.clone()));
                }
            }
            // Out of something for a moment: not in a hot loop.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::DuplexStream;
    use tokio::sync::oneshot;
    use tokio::time::Instant;

    const KEEPS: Keeps = Keeps { in_all: 5, of_one: 3, patience: Duration::from_secs(30) };

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    type Asked = hyper::Request<hyper::body::Incoming>;

    /// A router's stand-in: any request is answered with its path.
    fn paths() -> impl Answers<String> {
        tower::service_fn(|req: Asked| async move { Ok::<_, Infallible>(hyper::Response::new(req.uri().path().to_string())) })
    }

    /// Answers one connection through a pipe of 4 KiB, and hands its
    /// caller's end back.
    fn caller_of_one(router: impl Answers<String>) -> (DuplexStream, tokio::task::JoinHandle<()>) {
        let (theirs, ours) = tokio::io::duplex(4096);
        let held = Held::over(ours, Places::new(KEEPS).take(ip("192.0.2.7")).unwrap(), KEEPS);
        let stage = held.stage();
        (theirs, tokio::spawn(serve(held, KEEPS, stage, router)))
    }

    /// A port has so many places, and one caller a share of them: a caller
    /// that takes its share leaves the others theirs. A place goes back when
    /// its connection does. The machine's own connections have a place while
    /// every other is taken, and take none.
    #[test]
    fn a_port_keeps_so_many_connections_and_the_machines_own_beside_them() {
        let places = Places::new(KEEPS);
        let mut first: Vec<Place> = (0..KEEPS.of_one).map(|_| places.take(ip("192.0.2.7")).expect("within its share")).collect();
        assert!(places.take(ip("192.0.2.7")).is_none(), "its share is taken");
        assert!(places.take(ip("::ffff:192.0.2.7")).is_none(), "one caller, written either way");
        let second: Vec<Place> = (0..KEEPS.in_all - KEEPS.of_one).map(|_| places.take(ip("192.0.2.8")).expect("another caller's")).collect();
        assert!(places.take(ip("192.0.2.9")).is_none(), "every place is taken");
        for own in ["127.0.0.1", "127.0.0.2", "::1", "::ffff:127.0.0.1"] {
            let many: Vec<_> = (0..KEEPS.in_all * 2).map(|_| places.take(ip(own))).collect();
            assert!(many.iter().all(Option::is_some), "{own} is this machine");
        }
        first.pop();
        let third = places.take(ip("192.0.2.9")).expect("the place that was given back");
        assert!(places.take(ip("192.0.2.7")).is_none(), "and it is taken again");
        drop((first, second, third));
        assert!(places.taken.lock().unwrap().is_empty(), "nothing is kept of a caller that is gone");
    }

    /// Connections are counted by address and, in a network of IPv6, by the
    /// network, but on the link, where the network is every machine's; what
    /// has to hold one caller through a change of address counts the link as
    /// one.
    #[test]
    fn an_ipv6_caller_is_its_network_and_a_machine_of_the_link_itself() {
        for (from, caller, network) in [
            ("192.0.2.7", "192.0.2.7", "192.0.2.7"),
            ("::ffff:192.0.2.7", "192.0.2.7", "192.0.2.7"),
            ("fe80::200:5eff:fe00:5305", "fe80::200:5eff:fe00:5305", "fe80::"),
            ("2001:db8:1:2:3:4:5:6", "2001:db8:1:2::", "2001:db8:1:2::"),
            ("::1", "::1", "::1"),
            ("127.0.0.1", "127.0.0.1", "127.0.0.1"),
        ] {
            assert_eq!((caller_of(ip(from)), network_of(ip(from))), (ip(caller), ip(network)), "{from}");
        }
    }

    /// Whether the connection has ended, looked at as its caller sees it.
    async fn ended(caller: &mut DuplexStream) -> bool {
        let mut byte = [0u8; 1];
        matches!(tokio::time::timeout(Duration::from_millis(1), caller.read(&mut byte)).await, Ok(Ok(0) | Err(_)))
    }

    /// A caller that connects and says nothing, one that begins a request
    /// and does not end its head, and one that says nothing after its answer
    /// are each let go when the port's patience is over, and not before.
    #[tokio::test(start_paused = true)]
    async fn a_connection_whose_request_does_not_come_ends() {
        for begun in ["", "GET /health HTTP/1.1\r\nHost: x\r\n", "GET /health HTTP/1.1\r\nHost: x\r\n\r\n"] {
            let (mut caller, served) = caller_of_one(paths());
            caller.write_all(begun.as_bytes()).await.unwrap();
            if begun.ends_with("\r\n\r\n") {
                let mut answer = vec![0u8; 4096];
                let n = caller.read(&mut answer).await.unwrap();
                let answer = String::from_utf8_lossy(&answer[..n]).into_owned();
                assert!(answer.starts_with("HTTP/1.1 200 OK") && answer.ends_with("/health"), "{answer}");
            }
            tokio::time::sleep(KEEPS.patience - Duration::from_secs(1)).await;
            assert!(!ended(&mut caller).await, "within its time: {begun:?}");
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(ended(&mut caller).await, "after it: {begun:?}");
            served.await.unwrap();
        }
    }

    /// An answer waits for its caller: a download that is paused for minutes
    /// goes on where it was, and arrives whole.
    #[tokio::test(start_paused = true)]
    async fn a_download_that_is_paused_arrives_whole() {
        let (mut caller, _served) = caller_of_one(tower::service_fn(|_: Asked| async { Ok::<_, Infallible>(hyper::Response::new("x".repeat(100_000))) }));
        caller.write_all(b"GET /big HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut answer = vec![0u8; 100];
        caller.read_exact(&mut answer).await.unwrap();
        tokio::time::sleep(KEEPS.patience * 20).await;
        caller.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer.iter().filter(|byte| **byte == b'x').count(), 100_000);
    }

    /// A WebSocket's write does not wait for good: what waits behind it is
    /// every other console's.
    #[tokio::test(start_paused = true)]
    async fn a_websocket_whose_caller_takes_nothing_ends() {
        let (said, says) = oneshot::channel();
        let said = Arc::new(Mutex::new(Some(said)));
        let (mut caller, _served) = caller_of_one(tower::service_fn(move |mut req: Asked| {
            let said = said.clone();
            async move {
                let socket = hyper::upgrade::on(&mut req);
                tokio::spawn(async move {
                    let mut socket = hyper_util::rt::TokioIo::new(socket.await.unwrap());
                    let began = Instant::now();
                    let wrote = tokio::time::timeout(KEEPS.patience * 20, socket.write_all(&[7u8; 100_000])).await;
                    let _ = said.lock().unwrap().take().unwrap().send((wrote.map(|wrote| wrote.map_err(|e| e.kind())), began.elapsed()));
                });
                let answer = hyper::Response::builder().status(101).header("connection", "upgrade").header("upgrade", "websocket");
                Ok::<_, Infallible>(answer.body(String::new()).unwrap())
            }
        }));
        caller.write_all(b"GET /ws HTTP/1.1\r\nHost: x\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n").await.unwrap();
        assert_eq!(says.await.unwrap(), (Ok(Err(io::ErrorKind::TimedOut)), KEEPS.patience));
    }

    /// A socket whose every write waits, with so much on its way.
    struct Full(Arc<AtomicUsize>);

    impl Queued for Full {
        fn queued(&self) -> usize {
            self.0.load(Ordering::Relaxed)
        }
    }

    impl AsyncRead for Full {
        fn poll_read(self: Pin<&mut Self>, _: &mut Context<'_>, _: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for Full {
        fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
            Poll::Pending
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A caller that takes a little between two looks is a slow one, though
    /// the socket has no room for a write yet.
    #[tokio::test(start_paused = true)]
    async fn a_websocket_that_is_read_slowly_goes_on() {
        let on_its_way = Arc::new(AtomicUsize::new(1000));
        let mut held = Held::over(Full(on_its_way.clone()), Places::new(KEEPS).take(ip("192.0.2.7")).unwrap(), KEEPS);
        held.stage().0.store(UPGRADED, Ordering::Relaxed);
        let began = Instant::now();
        let slowly = async {
            for left in [999, 500, 499] {
                tokio::time::sleep(KEEPS.patience - Duration::from_secs(5)).await;
                on_its_way.store(left, Ordering::Relaxed);
            }
            std::future::pending::<()>().await;
        };
        let wrote = tokio::select! {
            wrote = tokio::time::timeout(KEEPS.patience * 20, held.write_all(b"x")) => wrote.expect("the write ends"),
            () = slowly => unreachable!(),
        };
        assert_eq!(wrote.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(began.elapsed(), KEEPS.patience * 4, "three looks found some of it taken, and the fourth none");
    }

    /// A connection of this machine, both its ends.
    async fn connected() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let caller = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        (caller, listener.accept().await.unwrap().0)
    }

    /// The kernel asks a silent caller whether it is there, and ends the
    /// connection of one that is gone or takes nothing.
    #[tokio::test]
    async fn the_kernel_ends_a_connection_whose_caller_is_gone() {
        let (_caller, tcp) = connected().await;
        let held = Held::new(tcp, Places::new(KEEPS).take(ip("127.0.0.1")).unwrap(), KEEPS);
        let socket = socket2::SockRef::from(held.stream.as_ref().unwrap());
        assert!(socket.keepalive().unwrap());
        let minute = Duration::from_secs(60);
        assert_eq!((socket.tcp_keepalive_time().unwrap(), socket.tcp_keepalive_interval().unwrap()), (minute, minute));
        assert_eq!(socket.tcp_user_timeout().unwrap(), Some(GONE_AFTER));
    }

    /// What a caller has yet to take is asked of the kernel, and falls as it
    /// takes it.
    #[tokio::test]
    async fn what_a_caller_has_yet_to_take_is_seen_to_fall() {
        let (mut caller, tcp) = connected().await;
        assert_eq!(tcp.queued(), 0);
        let mut sent = 0;
        tcp.writable().await.unwrap();
        while let Ok(n) = tcp.try_write(&[7u8; 65_536]) {
            sent += n;
        }
        assert!(tcp.queued() > 0, "{sent} bytes were given to a caller that takes none");
        caller.read_exact(&mut vec![0u8; sent]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), async {
            while tcp.queued() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("all of it was taken");
    }

    /// An answer that is on its way when its connection is over arrives
    /// whole, however long its caller pauses: the connection has its place
    /// until then, or until the caller is gone. A WebSocket, and a caller
    /// whose request was never answered, give theirs back at once.
    #[tokio::test]
    async fn an_answer_on_its_way_keeps_its_connection_until_it_was_taken() {
        let keeps = Keeps { in_all: 5, of_one: 1, patience: Duration::from_secs(3600) };
        let places = Places::counting_this_machine(keeps);
        let free = || places.take(ip("127.0.0.1")).is_some();
        let freed = || async {
            let given_back = async {
                while !free() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(120), given_back).await.expect("the place is given back");
        };
        // A connection that came so far and is over, its socket full of what
        // the caller has yet to take.
        let over = |stage| {
            let place = places.take(ip("127.0.0.1")).expect("a place");
            async move {
                let (caller, tcp) = connected().await;
                let mut held = Held::new(tcp, place, keeps);
                held.stage().0.store(stage, Ordering::Relaxed);
                let mut sent = 0;
                while let Ok(wrote) = tokio::time::timeout(Duration::from_millis(50), held.write(&[7u8; 65_536])).await {
                    sent += wrote.unwrap();
                }
                (caller, sent)
            }
        };
        for stage in [BEGUN, UPGRADED] {
            let _caller = over(stage).await;
            assert!(free(), "{stage}: nothing is waited for");
        }

        let (mut caller, sent) = over(ANSWERED).await;
        assert!(!free(), "its caller has yet to take the rest");
        let mut answer = Vec::new();
        caller.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer.len(), sent, "the whole of it, and then the end");
        freed().await;

        let (caller, _) = over(ANSWERED).await;
        assert!(!free());
        drop(caller);
        freed().await;
    }

    /// One GET on the port, and what comes of it: the whole answer, or
    /// nothing from a port that closes the connection.
    async fn asked(at: std::net::SocketAddr) -> String {
        let mut caller = TcpStream::connect(at).await.unwrap();
        let _ = caller.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await;
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(60), caller.read_to_end(&mut answer)).await.expect("answered or closed");
        String::from_utf8(answer).unwrap()
    }

    /// A caller past what the port keeps of it is closed, and answered again
    /// once a place is free.
    #[tokio::test]
    async fn a_caller_past_its_share_is_closed_until_a_place_is_free() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let keeps = Keeps { in_all: 5, of_one: 1, patience: Duration::from_secs(3600) };
        let answering = tokio::spawn(answer(listener, Places::counting_this_machine(keeps), paths()));
        let silent = TcpStream::connect(at).await.unwrap();
        assert_eq!(asked(at).await, "", "the silent one has its place");
        drop(silent);
        let answered = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let answer = asked(at).await;
                if !answer.is_empty() {
                    return answer;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let answer = answered.await.expect("the place is free again");
        assert!(answer.starts_with("HTTP/1.1 200 OK") && answer.ends_with("/health"), "{answer}");
        answering.abort();
    }
}
