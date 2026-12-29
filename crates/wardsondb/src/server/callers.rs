//! A caller that has not shown an API key keeps a connection for a while
//! alone.
//!
//! A connection is kept between two requests for as long as its caller
//! keeps it, and one that says nothing costs its caller nothing: whoever
//! reaches the port held as many as the process has descriptors. Behind an
//! acceptor that is [`Keyless`] a caller has [`KEYLESS_FOR`] for a request,
//! from the connection's start and again from each answer, and as long to
//! take that answer; then the connection is closed. Once a request was let
//! in, with a key or where the server asks for none, the connection is its
//! caller's.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::Response;
use axum_server::accept::Accept;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;
use tower::Service;

/// How long a caller that was not let in yet has for its next request, the
/// whole head of it, and for the answer before it.
pub const KEYLESS_FOR: Duration = Duration::from_secs(30);

/// Stands among the extensions of an answer whose request was let in.
#[derive(Clone, Copy, Debug)]
pub struct LetIn;

/// What is known of a connection's caller.
#[derive(Default)]
struct Caller {
    let_in: AtomicBool,
    /// How many requests it began, and how many of them were answered.
    begun: AtomicUsize,
    answered: AtomicUsize,
}

/// A request that is being answered, for as long as this is there.
struct Asking(Arc<Caller>);

impl Asking {
    fn of(caller: &Arc<Caller>) -> Self {
        caller.begun.fetch_add(1, Ordering::AcqRel);
        Self(caller.clone())
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        self.0.answered.fetch_add(1, Ordering::AcqRel);
    }
}

/// An acceptor whose connections end as this module says.
#[derive(Clone)]
pub struct Keyless<A> {
    inner: A,
    within: Duration,
}

impl<A> Keyless<A> {
    pub fn over(inner: A, within: Duration) -> Self {
        Self { inner, within }
    }
}

impl<I, S, A> Accept<I, S> for Keyless<A>
where
    A: Accept<I, S>,
    A::Future: Send + 'static,
{
    type Stream = Timed<A::Stream>;
    type Service = Counted<A::Service>;
    type Future = Pin<Box<dyn Future<Output = io::Result<(Self::Stream, Self::Service)>> + Send>>;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        let (accepted, within) = (self.inner.accept(stream, service), self.within);
        Box::pin(async move {
            let (io, service) = accepted.await?;
            let caller = Arc::new(Caller::default());
            let timed = Timed {
                io,
                within,
                caller: caller.clone(),
                answered: 0,
                late: None,
            };
            Ok((timed, Counted { service, caller }))
        })
    }
}

/// A connection that fails its reads and its writes once its caller is late.
pub struct Timed<IO> {
    io: IO,
    within: Duration,
    caller: Arc<Caller>,
    /// When it is, while it has a request to begin, and how many of them
    /// were answered when that was set.
    late: Option<Pin<Box<Sleep>>>,
    answered: usize,
}

impl<IO> Timed<IO> {
    /// Fails when the caller is late, and has `cx` woken when it will be.
    /// Asked with every write too, with every flush and at the close (over
    /// TLS that writes a last word): what serves the connection reads nothing
    /// more while an answer waits for room, nor behind one before something
    /// arrived.
    fn in_time(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        let answered = self.caller.answered.load(Ordering::Acquire);
        let asking = self.caller.begun.load(Ordering::Acquire) != answered;
        if asking || self.caller.let_in.load(Ordering::Acquire) {
            self.late = None;
            return Ok(());
        }
        if self.answered != answered {
            self.answered = answered;
            self.late = None;
        }
        let within = self.within;
        let late = self
            .late
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(within)));
        match late.as_mut().poll(cx) {
            Poll::Ready(()) => Err(io::ErrorKind::TimedOut.into()),
            Poll::Pending => Ok(()),
        }
    }
}

impl<IO: AsyncRead + Unpin> AsyncRead for Timed<IO> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let read = Pin::new(&mut self.io).poll_read(cx, buf);
        if read.is_pending() {
            // Asked behind the read: what has arrived came in time, however
            // late it is looked at.
            self.in_time(cx)?;
        }
        read
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for Timed<IO> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.in_time(cx)?;
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.in_time(cx)?;
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.in_time(cx)?;
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.in_time(cx)?;
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// The service of one connection: it notes when a request of its caller is
/// answered, and that one was let in.
#[derive(Clone)]
pub struct Counted<S> {
    service: S,
    caller: Arc<Caller>,
}

impl<S, R, B> Service<R> for Counted<S>
where
    S: Service<R, Response = Response<B>>,
    S::Future: Send + 'static,
{
    type Response = Response<B>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&mut self, request: R) -> Self::Future {
        let asking = Asking::of(&self.caller);
        let answered = self.service.call(request);
        Box::pin(async move {
            let answer = answered.await?;
            if answer.extensions().get::<LetIn>().is_some() {
                asking.0.let_in.store(true, Ordering::Release);
            }
            Ok(answer)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum_server::accept::DefaultAcceptor;
    use std::future::poll_fn;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::timeout;

    /// A caller that sends nothing and takes nothing.
    struct Stuck;

    impl AsyncRead for Stuck {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for Stuck {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Pending
        }

        fn poll_write_vectored(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[io::IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    /// A caller whose request lies there is not late, whenever the server
    /// comes to look.
    #[tokio::test]
    async fn what_has_arrived_is_read_however_late_it_is_looked_at() {
        let (mut caller, taken) = tokio::io::duplex(64);
        let keyless = Keyless::over(DefaultAcceptor::new(), Duration::from_millis(20));
        let (mut io, _service) = keyless.accept(taken, ()).await.unwrap();
        // The clock starts at a read that finds nothing.
        let mut bytes = [0; 8];
        poll_fn(|cx| {
            assert!(
                Pin::new(&mut io)
                    .poll_read(cx, &mut ReadBuf::new(&mut bytes))
                    .is_pending()
            );
            Poll::Ready(())
        })
        .await;
        caller.write_all(b"GET").await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(io.read(&mut bytes).await.unwrap(), 3);
    }

    /// Whatever the server waits for, a read, room for an answer, that an
    /// answer it handed to a layer between them (TLS) is on its way, or room
    /// for that layer's last word, it waits for such a caller no longer than
    /// that.
    #[tokio::test]
    async fn nothing_waits_for_such_a_caller_for_good() {
        type Half = fn(Pin<&mut Timed<Stuck>>, &mut Context<'_>) -> Poll<io::Result<()>>;
        let halves: [(&str, Half); 5] = [
            ("a read", |io, cx| {
                io.poll_read(cx, &mut ReadBuf::new(&mut [0; 8]))
            }),
            ("a write", |io, cx| io.poll_write(cx, b"a").map_ok(|_| ())),
            ("a write of several", |io, cx| {
                io.poll_write_vectored(cx, &[io::IoSlice::new(b"a")])
                    .map_ok(|_| ())
            }),
            ("a flush", |io, cx| io.poll_flush(cx)),
            ("the close", |io, cx| io.poll_shutdown(cx)),
        ];
        for (what, half) in halves {
            let keyless = Keyless::over(DefaultAcceptor::new(), Duration::from_millis(20));
            let (mut io, _service) = keyless.accept(Stuck, ()).await.unwrap();
            let waited = poll_fn(|cx| half(Pin::new(&mut io), cx));
            let ended = timeout(Duration::from_secs(60), waited).await;
            let error = ended.expect(what).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{what}");
        }
    }
}
