//! The connections of both servers: plain or TLS, counted, and cut on demand. An HTTP
//! framework always answers, so a lost reply is a connection that fails its next write.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::extract::connect_info::Connected;
use axum::serve::IncomingStream;
use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::sync::futures::Notified;
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::net::TcpListener;

/// A number that goes up and down, with its highest value.
#[derive(Debug, Default)]
pub(super) struct Gauge {
    now: AtomicUsize,
    peak: AtomicUsize,
}

impl Gauge {
    pub(super) fn enter(self: &Arc<Self>) -> Inside {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        Inside(Arc::clone(self))
    }

    /// Enters unless `most` are inside already.
    pub(super) fn try_enter(self: &Arc<Self>, most: usize) -> Option<Inside> {
        let now = self
            .now
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |now| {
                (now < most).then_some(now + 1)
            })
            .ok()?;
        self.peak.fetch_max(now + 1, Ordering::SeqCst);
        Some(Inside(Arc::clone(self)))
    }

    pub(super) fn now(&self) -> usize {
        self.now.load(Ordering::SeqCst)
    }

    pub(super) fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

/// Counts as one in a [`Gauge`] until dropped.
#[derive(Debug)]
pub(super) struct Inside(Arc<Gauge>);

impl Drop for Inside {
    fn drop(&mut self) {
        self.0.now.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The connection a request came in on.
#[derive(Clone, Debug)]
pub(super) struct Wire {
    /// Cancelled when the connection is cut.
    pub(super) cut: CancellationToken,
    /// Every byte the client's side has taken, response heads included.
    pub(super) written: Arc<AtomicU64>,
    used: Arc<AtomicBool>,
    flushed: Arc<Notify>,
}

impl Wire {
    /// Waits until everything written so far has left for the client. The HTTP server
    /// drops what it still holds when a body fails, so a body that ends early waits first.
    pub(super) fn flushed(&self) -> Notified<'_> {
        self.flushed.notified()
    }

    /// Whether this is the first request on the connection. True only once.
    pub(super) fn is_new(&self) -> bool {
        !self.used.swap(true, Ordering::SeqCst)
    }
}

impl Connected<IncomingStream<'_, Listener>> for Wire {
    fn connect_info(stream: IncomingStream<'_, Listener>) -> Self {
        stream.io().wire.clone()
    }
}

/// An HTTP server that stops, connections included, when dropped.
pub(super) struct Server {
    pub(super) addr: SocketAddr,
    pub(super) connections: Arc<Gauge>,
    /// Cancelled and replaced to close every open connection.
    open: Arc<Mutex<CancellationToken>>,
    task: JoinHandle<()>,
}

impl Server {
    pub(super) fn start(
        tcp: TcpListener,
        tls: Option<Arc<ServerConfig>>,
        app: Router,
    ) -> io::Result<Self> {
        let addr = tcp.local_addr()?;
        let connections = Arc::<Gauge>::default();
        let open = Arc::<Mutex<CancellationToken>>::default();
        let listener = Listener {
            tcp,
            tls: tls.map(TlsAcceptor::from),
            handshakes: JoinSet::new(),
            connections: Arc::clone(&connections),
            open: Arc::clone(&open),
        };
        let app = app
            .layer(DefaultBodyLimit::disable())
            .into_make_service_with_connect_info::<Wire>();
        let task = tokio::spawn(async move {
            // Serving on never ends by itself.
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            addr,
            connections,
            open,
            task,
        })
    }

    /// Closes every open connection. New ones are welcome.
    pub(super) fn cut_all(&self) {
        std::mem::take(&mut *self.open.lock().unwrap_or_else(PoisonError::into_inner)).cancel();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        self.cut_all();
    }
}

pub(super) struct Listener {
    tcp: TcpListener,
    tls: Option<TlsAcceptor>,
    handshakes: JoinSet<io::Result<(Conn, SocketAddr)>>,
    connections: Arc<Gauge>,
    open: Arc<Mutex<CancellationToken>>,
}

impl axum::serve::Listener for Listener {
    type Io = Conn;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Conn, SocketAddr) {
        loop {
            tokio::select! {
                            Some(done) = self.handshakes.join_next() => {
                                // A failed handshake is the client's business.
                                if let Ok(Ok(ready)) = done {
                                    return ready;
                                }
                            }
                            accepted = self.tcp.accept() => {
                                let Ok((stream, peer)) = accepted else {
                                    // Out of file descriptors, most likely. Some may free up.
                                    tokio::time::sleep(Duration::from_millis(10)).await;
                                    continue;
                                };
                                let inside = self.connections.enter();
                                let cut = self
                                    .open
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .child_token();
                                let tls = self.tls.clone();
                                self.handshakes.spawn(async move {
                                    stream.set_nodelay(true)?;
                                    let io: Box<dyn Io> = match tls {
                                        None => Box::new(stream),
                                        Some(tls) => Box::new(tls.accept(stream).await?),
                                    };
                                    let conn = Conn {
                                        io,
                                        cancelled: Box::pin(cut.clone().cancelled_owned()),
                                        wire: Wire {
            cut,
            written: Arc::default(),
            used: Arc::default(),
            flushed: Arc::default(),
            },
                                        _inside: inside,
                                    };
                                    Ok((conn, peer))
                                });
                            }
                        }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }
}

trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

/// A connection whose reads and writes fail once it is cut.
pub(super) struct Conn {
    io: Box<dyn Io>,
    wire: Wire,
    cancelled: Pin<Box<WaitForCancellationFutureOwned>>,
    _inside: Inside,
}

impl Conn {
    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        match self.cancelled.as_mut().poll(cx) {
            Poll::Ready(()) => Err(io::ErrorKind::ConnectionReset.into()),
            Poll::Pending => Ok(()),
        }
    }
}

impl AsyncRead for Conn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Conn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check(cx)?;
        let wrote = Pin::new(&mut self.io).poll_write(cx, buf);
        if let Poll::Ready(Ok(bytes)) = wrote {
            self.wire.written.fetch_add(bytes as u64, Ordering::SeqCst);
        }
        wrote
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check(cx)?;
        let flushed = Pin::new(&mut self.io).poll_flush(cx);
        if flushed.is_ready() {
            self.wire.flushed.notify_waiters();
        }
        flushed
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
