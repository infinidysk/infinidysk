//! The HTTP listener: closes connections whose client stops reading.
//!
//! A player that pauses or hangs but keeps its connection open stops draining the
//! socket. hyper then stops polling the response body, so a `WebDAV` or `/view` body
//! would keep its reader, its read session and its prefetch until the peer goes away.
//! Each write therefore has a deadline. A write that makes no progress for the timeout
//! fails, hyper closes the connection, and dropping the body ends the read. Time spent
//! waiting on Usenet does not count: nothing is written then. 1.x had the same rule
//! (`usenet.streaming-write-timeout-seconds`, default 60 s).

use std::convert::Infallible;
use std::future::{Future as _, Ready, ready};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::extract::{ConnectInfo, Request};
use axum::serve::IncomingStream;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, Sleep};
use tower::Service;

/// How long one write may make no progress before the connection closes.
// ponytail: per-write only. A client that drains a few bytes per minute keeps its read;
// 1.x also cut those while other streams waited on article memory. Add a throughput
// floor here if that shows up in Active Reads.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// A TCP listener whose connections close when a write stalls for `timeout`.
pub struct Listener {
    inner: TcpListener,
    timeout: Duration,
}

impl Listener {
    pub const fn new(inner: TcpListener, timeout: Duration) -> Self {
        Self { inner, timeout }
    }
}

impl axum::serve::Listener for Listener {
    type Io = Conn<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, peer) = axum::serve::Listener::accept(&mut self.inner).await;
        (Conn::new(io, self.timeout, peer), peer)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A connection whose writes fail after `timeout` without progress.
pub struct Conn<S> {
    inner: S,
    timeout: Duration,
    peer: SocketAddr,
    /// Boxed on the first stall and reset after, so connections that never stall do not
    /// allocate.
    timer: Option<Pin<Box<Sleep>>>,
    /// A write is pending and `timer` holds its deadline.
    stalled: bool,
    expired: bool,
}

impl<S> Conn<S> {
    pub const fn new(inner: S, timeout: Duration, peer: SocketAddr) -> Self {
        Self {
            inner,
            timeout,
            peer,
            timer: None,
            stalled: false,
            expired: false,
        }
    }

    /// Passes `poll` through, failing it once the write it belongs to has stalled for
    /// `timeout`. Any progress starts a new deadline.
    fn deadline<T>(
        &mut self,
        cx: &mut Context<'_>,
        poll: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if poll.is_ready() {
            self.stalled = false;
            return poll;
        }
        let timeout = self.timeout;
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        if !self.stalled {
            self.stalled = true;
            timer.as_mut().reset(Instant::now() + timeout);
        }
        if timer.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        if !self.expired {
            self.expired = true;
            tracing::warn!(
                peer = %self.peer,
                timeout_s = self.timeout.as_secs(),
                reason = "the client stopped reading",
                "closing a stalled connection"
            );
        }
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the client stopped reading",
        )))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Conn<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Conn<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.deadline(cx, poll)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.deadline(cx, poll)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    /// Not timed: a TCP flush never waits, and a ready flush is no write progress.
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Serves `app` on each [`Listener`] connection with the peer as
/// `ConnectInfo<SocketAddr>`, as `into_make_service_with_connect_info` does for a plain
/// `TcpListener`.
#[derive(Clone)]
pub struct WithPeer<S>(pub S);

impl<S: Clone> Service<IncomingStream<'_, Listener>> for WithPeer<S> {
    type Response = Peer<S>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, stream: IncomingStream<'_, Listener>) -> Self::Future {
        ready(Ok(Peer {
            inner: self.0.clone(),
            peer: *stream.remote_addr(),
        }))
    }
}

/// `inner` with every request tagged with the connection's peer.
#[derive(Clone)]
pub struct Peer<S> {
    inner: S,
    peer: SocketAddr,
}

impl<S: Service<Request>> Service<Request> for Peer<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        request.extensions_mut().insert(ConnectInfo(self.peer));
        self.inner.call(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const PEER: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 1);

    #[tokio::test(start_paused = true)]
    async fn a_write_nobody_reads_fails_after_the_timeout() {
        let (near, _far) = tokio::io::duplex(64);
        let mut conn = Conn::new(near, WRITE_TIMEOUT, PEER);
        let started = Instant::now();
        let error = conn.write_all(&[0; 1024]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(started.elapsed(), WRITE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_reader_keeps_the_connection_past_the_timeout() {
        let (near, mut far) = tokio::io::duplex(64);
        let mut conn = Conn::new(near, WRITE_TIMEOUT, PEER);
        let reader = tokio::spawn(async move {
            let mut buf = [0; 64];
            let mut read = 0;
            while read < 1024 {
                tokio::time::sleep(WRITE_TIMEOUT / 2).await;
                read += far.read(&mut buf).await.unwrap();
            }
        });
        let started = Instant::now();
        conn.write_all(&[0; 1024]).await.unwrap();
        reader.await.unwrap();
        assert!(started.elapsed() > WRITE_TIMEOUT * 4);
    }

    /// End to end through hyper: a client that sends a GET and never reads loses the
    /// connection, and the response body (the reader, in production) is dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_client_drops_the_response_body() {
        struct Dropped(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        static CHUNK: [u8; 64 * 1024] = [0; 64 * 1024];
        let (tx, rx) = tokio::sync::oneshot::channel();
        let guard = std::sync::Arc::new(std::sync::Mutex::new(Some(Dropped(Some(tx)))));
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |ConnectInfo(peer): ConnectInfo<SocketAddr>| {
                assert!(peer.ip().is_loopback());
                let dropped = guard.lock().unwrap().take();
                let chunks = futures_util::stream::repeat_with(move || {
                    let _ = &dropped;
                    Ok::<_, Infallible>(axum::body::Bytes::from_static(&CHUNK))
                });
                async move { axum::body::Body::from_stream(chunks) }
            }),
        );
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let listener = Listener::new(tcp, Duration::from_millis(200));
        tokio::spawn(async move { axum::serve(listener, WithPeer(app)).await });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), rx)
            .await
            .expect("the body is dropped once the write stalls")
            .unwrap();
        drop(client);
    }
}
