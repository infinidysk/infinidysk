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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::extract::{ConnectInfo, Request};
use axum::serve::IncomingStream;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::sync::futures::OwnedNotified;
use tokio::time::{Instant, Sleep};
use tower::Service;

/// How long one write may make no progress before the connection closes.
// ponytail: per-write only. A client that drains a few bytes per minute keeps its read;
// 1.x also cut those while other streams waited on article memory. Add a throughput
// floor here if that shows up in Active Reads.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// Shared lock-free cutoff for playback HTTP writes during graceful shutdown.
///
/// Happy-path writes check a single atomic boolean with no mutex contention; pending
/// playback writes wake asynchronously when [`trigger`](Self::trigger) fires. Unrelated
/// HTTP responses (such as admin API replies or backups) are not marked for playback and
/// finish normally inside the HTTP drain budget.
#[derive(Clone, Default)]
pub struct WriteCutoff {
    triggered: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl WriteCutoff {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ends all stalled or trickling playback writes immediately and rejects further writes
    /// on playback-marked connections.
    pub fn trigger(&self) {
        self.triggered.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Whether the shutdown write cutoff has fired (single atomic load, no lock).
    #[must_use]
    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::Acquire)
    }
}

/// Request extension marking the underlying connection as serving a playback stream so the
/// shutdown [`WriteCutoff`] applies to it.
#[derive(Clone)]
pub(crate) struct PlaybackMark(Arc<AtomicBool>);

impl PlaybackMark {
    pub(crate) fn mark(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A TCP listener whose connections close when a write stalls for `timeout` or when a
/// shared shutdown [`WriteCutoff`] fires.
pub struct Listener {
    inner: TcpListener,
    timeout: Duration,
    cutoff: WriteCutoff,
}

impl Listener {
    pub fn new(inner: TcpListener, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            cutoff: WriteCutoff::new(),
        }
    }

    /// Shares a shutdown write cutoff across every accepted connection.
    #[must_use]
    pub fn with_cutoff(mut self, cutoff: WriteCutoff) -> Self {
        self.cutoff = cutoff;
        self
    }
}

impl axum::serve::Listener for Listener {
    type Io = Conn<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, peer) = axum::serve::Listener::accept(&mut self.inner).await;
        (
            Conn::new(io, self.timeout, peer).with_cutoff(self.cutoff.clone()),
            peer,
        )
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A connection whose writes fail after `timeout` without progress, or once its shared
/// shutdown [`WriteCutoff`] fires while serving a playback request.
pub struct Conn<S> {
    inner: S,
    timeout: Duration,
    peer: SocketAddr,
    cutoff: WriteCutoff,
    /// True while the current request on this connection is a playback stream.
    playback: Arc<AtomicBool>,
    /// Boxed on the first stall and reset after, so connections that never stall do not
    /// allocate.
    timer: Option<Pin<Box<Sleep>>>,
    /// Boxed on the first playback stall so pending writes wake when `cutoff` fires.
    cutoff_wait: Option<Pin<Box<OwnedNotified>>>,
    /// A write is pending and `timer` holds its deadline.
    stalled: bool,
    expired: bool,
}

impl<S> Conn<S> {
    pub fn new(inner: S, timeout: Duration, peer: SocketAddr) -> Self {
        Self {
            inner,
            timeout,
            peer,
            cutoff: WriteCutoff::new(),
            playback: Arc::new(AtomicBool::new(false)),
            timer: None,
            cutoff_wait: None,
            stalled: false,
            expired: false,
        }
    }

    /// Attaches a shared shutdown write cutoff to this connection.
    #[must_use]
    pub fn with_cutoff(mut self, cutoff: WriteCutoff) -> Self {
        self.cutoff = cutoff;
        self
    }

    fn playback_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.playback)
    }

    #[cfg(test)]
    fn mark_playback(&self) {
        self.playback.store(true, Ordering::Release);
    }

    fn cutoff_active(&self) -> bool {
        self.cutoff.is_triggered() && self.playback.load(Ordering::Acquire)
    }

    fn shutdown_error(&mut self) -> io::Error {
        if !self.expired {
            self.expired = true;
            tracing::debug!(
                peer = %self.peer,
                reason = "server shutting down",
                "closing an open playback connection for shutdown"
            );
        }
        io::Error::new(io::ErrorKind::TimedOut, "server shutting down")
    }

    /// Passes `poll` through, failing it once the write it belongs to has stalled for
    /// `timeout` or the shutdown cutoff fires on a playback connection. Any progress starts
    /// a new normal deadline, but a playback write never extends past the shared shutdown
    /// cutoff.
    fn deadline<T>(
        &mut self,
        cx: &mut Context<'_>,
        poll: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if poll.is_ready() {
            self.stalled = false;
            return poll;
        }
        if self.playback.load(Ordering::Acquire) {
            let wait = self
                .cutoff_wait
                .get_or_insert_with(|| Box::pin(Arc::clone(&self.cutoff.notify).notified_owned()));
            wait.as_mut().enable();
            if self.cutoff.is_triggered() || wait.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(self.shutdown_error()));
            }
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
        if this.cutoff_active() {
            return Poll::Ready(Err(this.shutdown_error()));
        }
        let poll = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.deadline(cx, poll)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.cutoff_active() {
            return Poll::Ready(Err(this.shutdown_error()));
        }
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

/// Answers HTTP/2 requests with 505. The S3 client's dependencies compile HTTP/2 into
/// the server as well, which would then accept cleartext HTTP/2 (h2c). Its multiplexed
/// requests would share one connection's write timeout and playback cutoff.
pub async fn refuse_http2(request: Request) -> Result<Request, axum::http::StatusCode> {
    if request.version() >= axum::http::Version::HTTP_2 {
        Err(axum::http::StatusCode::HTTP_VERSION_NOT_SUPPORTED)
    } else {
        Ok(request)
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
            addr: *stream.remote_addr(),
            playback: stream.io().playback_flag(),
        }))
    }
}

/// `inner` with every request tagged with the connection's peer and playback cutoff handle.
#[derive(Clone)]
pub struct Peer<S> {
    inner: S,
    addr: SocketAddr,
    playback: Arc<AtomicBool>,
}

impl<S: Service<Request>> Service<Request> for Peer<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        self.playback.store(false, Ordering::Release);
        let extensions = request.extensions_mut();
        extensions.insert(ConnectInfo(self.addr));
        extensions.insert(PlaybackMark(Arc::clone(&self.playback)));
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

    #[tokio::test]
    async fn cleartext_http2_gets_505_and_http1_is_served() {
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let app = tower::Layer::layer(&axum::middleware::map_request(refuse_http2), app);
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", tcp.local_addr().unwrap());
        let listener = Listener::new(tcp, WRITE_TIMEOUT);
        tokio::spawn(async move { axum::serve(listener, WithPeer(app)).await });
        let get = |client: reqwest::Client| {
            let url = url.clone();
            async move { client.get(url).send().await.unwrap().status() }
        };
        let h2 = reqwest::Client::builder()
            .http2_prior_knowledge()
            .build()
            .unwrap();
        assert_eq!(
            get(h2).await,
            axum::http::StatusCode::HTTP_VERSION_NOT_SUPPORTED
        );
        let h1 = reqwest::Client::builder().http1_only().build().unwrap();
        assert_eq!(get(h1).await, axum::http::StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_write_wakes_immediately_when_shutdown_cutoff_fires() {
        let (near, _far) = tokio::io::duplex(64);
        let cutoff = WriteCutoff::new();
        let mut conn = Conn::new(near, WRITE_TIMEOUT, PEER).with_cutoff(cutoff.clone());
        conn.mark_playback();
        let trigger = cutoff.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            trigger.trigger();
        });
        let started = Instant::now();
        let error = conn.write_all(&[0; 1024]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "server shutting down");
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_stall_and_trickling_write_cannot_extend_past_shutdown_cutoff() {
        let cutoff = WriteCutoff::new();

        // A responsive non-playback write still succeeds before and after the cutoff.
        let (near_ok, mut far_ok) = tokio::io::duplex(128);
        let mut conn_ok = Conn::new(near_ok, WRITE_TIMEOUT, PEER).with_cutoff(cutoff.clone());
        conn_ok
            .write_all(b"HTTP/1.1 202 Accepted\r\n\r\n")
            .await
            .unwrap();
        let mut reply = [0; 25];
        far_ok.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"HTTP/1.1 202 Accepted\r\n\r\n");

        // A trickling playback peer still stops when the shared cutoff fires.
        let (near, mut far) = tokio::io::duplex(64);
        let mut conn = Conn::new(near, WRITE_TIMEOUT, PEER).with_cutoff(cutoff.clone());
        conn.mark_playback();
        let reader = tokio::spawn(async move {
            let mut buf = [0; 64];
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if far.read(&mut buf).await.unwrap_or(0) == 0 {
                    break;
                }
            }
        });
        let trigger = cutoff.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            trigger.trigger();
        });
        let started = Instant::now();
        let error = conn.write_all(&[0; 4096]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "server shutting down");
        assert_eq!(started.elapsed(), Duration::from_millis(250));
        reader.abort();

        // Vectored writes and late playback connections fail immediately after the cutoff.
        let vectored_err = conn
            .write_vectored(&[io::IoSlice::new(b"more")])
            .await
            .unwrap_err();
        assert_eq!(vectored_err.kind(), io::ErrorKind::TimedOut);

        let (near_late, _far_late) = tokio::io::duplex(64);
        let mut conn_late = Conn::new(near_late, WRITE_TIMEOUT, PEER).with_cutoff(cutoff.clone());
        conn_late.mark_playback();
        let late_start = Instant::now();
        let late_err = conn_late.write_all(&[0; 1024]).await.unwrap_err();
        assert_eq!(late_err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(late_start.elapsed(), Duration::ZERO);

        // Unmarked (non-playback) connections keep writing cleanly after the cutoff fires.
        conn_ok.write_all(b"still-ok").await.unwrap();
        let mut after = [0; 8];
        far_ok.read_exact(&mut after).await.unwrap();
        assert_eq!(&after, b"still-ok");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_client_drops_body_on_shutdown_cutoff() {
        struct Dropped(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        static CHUNK: [u8; 64 * 1024] = [0; 64 * 1024];
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
        let guard = Arc::new(std::sync::Mutex::new(Some(Dropped(Some(drop_tx)))));
        let first_sent = Arc::new(std::sync::Mutex::new(Some(sent_tx)));
        let app = axum::Router::new()
            .route(
                "/play",
                axum::routing::get(
                    move |axum::Extension(playback): axum::Extension<PlaybackMark>| {
                        playback.mark();
                        let dropped = guard.lock().unwrap().take();
                        let first_sent = Arc::clone(&first_sent);
                        let chunks = futures_util::stream::repeat_with(move || {
                            let _ = &dropped;
                            if let Some(tx) = first_sent.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            Ok::<_, Infallible>(axum::body::Bytes::from_static(&CHUNK))
                        });
                        async move { axum::body::Body::from_stream(chunks) }
                    },
                ),
            )
            .route(
                "/short-play",
                axum::routing::get(
                    |axum::Extension(playback): axum::Extension<PlaybackMark>| async move {
                        playback.mark();
                        "ok"
                    },
                ),
            )
            .route("/api", axum::routing::get(|| async { "unrelated-ok" }));
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let cutoff = WriteCutoff::new();
        // Normal WRITE_TIMEOUT is 60 s; only `cutoff` can drop the body within 5 s.
        let listener = Listener::new(tcp, WRITE_TIMEOUT).with_cutoff(cutoff.clone());
        tokio::spawn(async move { axum::serve(listener, WithPeer(app)).await });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /play HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), sent_rx)
            .await
            .expect("handler started streaming")
            .unwrap();

        // Reuse one keep-alive connection for a playback request followed by a non-playback
        // request after cutoff fires: Peer::call must clear the playback flag on the new request.
        let mut reuse = TcpStream::connect(addr).await.unwrap();
        reuse
            .write_all(b"GET /short-play HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        // TCP keeps no write boundaries: read until the headers and the 2-byte body are in,
        // without waiting for EOF so the connection stays open for `/api`.
        let mut first = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut buf = [0_u8; 256];
            while !first.ends_with(b"\r\n\r\nok") {
                let n = reuse.read(&mut buf).await.unwrap();
                assert!(
                    n > 0,
                    "connection closed before the /short-play response ended"
                );
                first.extend_from_slice(&buf[..n]);
            }
        })
        .await
        .expect("/short-play response arrives");
        assert!(first.starts_with(b"HTTP/1.1 200 OK\r\n"));

        cutoff.trigger();
        tokio::time::timeout(Duration::from_secs(5), drop_rx)
            .await
            .expect("the body drops promptly once the shutdown cutoff fires")
            .unwrap();
        drop(client);

        reuse
            .write_all(b"GET /api HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut api_reply = String::new();
        tokio::time::timeout(Duration::from_secs(5), reuse.read_to_string(&mut api_reply))
            .await
            .expect("non-playback response completes after cutoff")
            .unwrap();
        assert!(api_reply.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(api_reply.ends_with("unrelated-ok"));
    }
}
