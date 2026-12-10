use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use bytes::Bytes;
use infinidysk_core::wait::{Wait, age, now_ns};
use rustls::pki_types::ServerName;
use simd_yenc::{DecodeEnd, DecoderState, crc32, decode_incremental};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
    ReadBuf,
};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_util::either::Either;
use tokio_util::sync::CancellationToken;

use crate::article::{Body, DecodingBuffer, Expect, MAX_DECODED_LEN, Placement, crc_field, field};
use crate::socks::{self, Proxy};
use crate::{Bandwidth, Credentials, Error, Usage, Workload, resolve, tls};

/// Socket read buffer; large enough that one TLS record batch fits per fill.
const READ_BUFFER_LEN: usize = 128 * 1024;
/// Longest header/status line accepted.
const MAX_LINE_LEN: u64 = 64 * 1024;
/// RFC 3977 caps message-ids at 250 octets.
const MAX_MESSAGE_ID_LEN: usize = 250;
/// Reply text kept on [`Error::Status`] and [`Error::AuthRejected`].
const MAX_REPLY_LEN: usize = 120;
/// Extra decode capacity so `\r\n=yend` is reached without growing the body buffer.
const DECODE_SLACK: usize = 64;
/// Longest TCP connect to an address with another one after it; also at most half the
/// time left, so a silent address cannot use up the connect deadline.
const ADDRESS_WAIT: Duration = Duration::from_secs(5);
/// Longest goodbye: QUIT, its reply and the close. A provider that is slow to answer
/// only loses the reply.
const QUIT_WAIT: Duration = Duration::from_secs(2);
/// Longest wait for a byte of a reply nobody waits for any more. Draining keeps a
/// connection in step for its next request; a provider that went silent is not worth
/// holding a connection and its download permit for the whole read timeout.
const DRAIN_STALL: Duration = Duration::from_secs(2);
/// Floor for the status-line timeout once a request is at the head of its connection
/// (`Phase::Reply`), scaled as `timeout / 3` and capped at the endpoint timeout.
const MIN_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Floor for active socket wait before checking whether a body transfer is trickling,
/// scaled as `timeout / 6` and capped at the endpoint timeout.
const MIN_PROGRESS_GRACE: Duration = Duration::from_secs(5);
/// Minimum body receive rate (decimal bytes/s) over each `progress_grace` window of
/// active socket wait (excluding configured bandwidth pacing) before declaring the
/// connection stalled. Catches zombie tricklers while tolerating 50 connections sharing
/// a 0.25 MB/s link with uneven TCP sharing.
const MIN_BODY_BPS: u64 = 500;

fn reply_timeout_for(timeout: Duration) -> Duration {
    (timeout / 3).max(MIN_REPLY_TIMEOUT).min(timeout)
}

fn progress_grace_for(timeout: Duration) -> Duration {
    (timeout / 6).max(MIN_PROGRESS_GRACE).min(timeout)
}

type Stream = Either<BufReader<TrackedTcp>, TlsStream<BufReader<TrackedTcp>>>;

/// Wraps `TcpStream` below TLS so incoming ciphertext refreshes socket activity before
/// rustls assembles a complete record. Decrypted byte billing stays above TLS in [`Metered`].
struct TrackedTcp {
    inner: TcpStream,
    link: Arc<Link>,
    /// The wait of the request being read, told each time socket bytes arrive.
    wait: Option<Arc<Wait>>,
}

impl TrackedTcp {
    #[cfg(test)]
    async fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.peek(buf).await
    }
}

impl AsyncRead for TrackedTcp {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            let now = now_ns();
            self.link.last_byte.store(now, Ordering::Relaxed);
            if let Some(wait) = &self.wait {
                wait.progressed(now);
            }
        }
        poll
    }
}

impl AsyncWrite for TrackedTcp {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Tries `addrs` in order, one at a time, until one connects by `deadline`. The last
/// address gets all the time left.
async fn connect_addresses<C, A>(
    addrs: &[std::net::SocketAddr],
    deadline: tokio::time::Instant,
    mut connect: C,
) -> Result<TcpStream, Error>
where
    C: FnMut(std::net::SocketAddr) -> A,
    A: Future<Output = io::Result<TcpStream>>,
{
    let mut last = None;
    for (i, &addr) in addrs.iter().enumerate() {
        let now = tokio::time::Instant::now();
        let Some(left) = deadline
            .checked_duration_since(now)
            .filter(|d| !d.is_zero())
        else {
            return Err(Error::Timeout);
        };
        let until = if i + 1 < addrs.len() {
            now + ADDRESS_WAIT.min(left / 2)
        } else {
            deadline
        };
        match tokio::time::timeout_at(until, connect(addr)).await {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(error)) => last = Some(Error::Io(error)),
            Err(_) => last = Some(Error::Timeout),
        }
    }
    Err(last.unwrap_or_else(|| {
        Error::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "could not resolve to any address",
        ))
    }))
}

/// A failure before the tunnel opened is the proxy's, whatever error it took.
fn proxy_fault(stage: Stage, error: Error) -> Error {
    let reason = match (stage, error) {
        // A provider slow to accept is the provider's, whoever waits for it.
        (Stage::Tunnel, error @ Error::Timeout)
        | (Stage::Tls | Stage::Greeting | Stage::Auth, error)
        // A retired route stopped the dial.
        | (_, error @ (Error::Proxy(_) | Error::Tunnel(_) | Error::Closed)) => return error,
        (_, Error::Timeout) => "did not answer in time".to_owned(),
        (Stage::Tunnel, error) => {
            format!("closed the connection before the tunnel opened: {}", detail(&error))
        }
        (Stage::Resolve, error) => format!("could not be looked up: {}", detail(&error)),
        (Stage::Tcp, error) => format!("is unreachable: {}", detail(&error)),
        (Stage::Proxy, error) => format!("ended the handshake: {}", detail(&error)),
    };
    Error::Proxy(reason.into())
}

/// The I/O error itself, without the "connection i/o failed" wrapper.
fn detail(error: &Error) -> String {
    match error {
        Error::Io(io) => io.to_string(),
        other => other.to_string(),
    }
}

/// Counts the NNTP bytes read (after TLS) into the provider's [`Usage`] and the
/// [`Bandwidth`] bill.
struct Metered {
    inner: Stream,
    usage: Option<Arc<Usage>>,
    unpaid: u64,
    /// Unconsumed bytes currently in `inner`'s exposed buffer that are already accounted
    /// for in `usage` and `unpaid`.
    accounted: usize,
    /// Sticky TLS error surfaced by `is_buffer_empty`'s `decrypt_buffered_tls()`, returned
    /// on the next live read without waiting on the socket.
    tls_error: Option<io::Error>,
    link: Arc<Link>,
    /// The wait of the request being read, told each time bytes arrive.
    wait: Option<Arc<Wait>>,
}

impl Metered {
    /// Whether the next `fill_buf` must wait on the network socket (no exposed bytes,
    /// no queued decrypted TLS plaintext, no pending TLS error, and no buffered ciphertext).
    ///
    /// Buffered TLS ciphertext is decrypted first: a record can start in rustls and end
    /// in the `BufReader`, so its bytes cannot be judged by reading a record header.
    fn is_buffer_empty(&mut self) -> bool {
        if self.accounted > 0 || self.tls_error.is_some() {
            return false;
        }
        if let Either::Right(tls) = &mut self.inner
            && matches!(
                io::BufRead::fill_buf(&mut tls.get_mut().1.reader()),
                Ok(b) if !b.is_empty()
            )
        {
            return false;
        }
        if let Err(err) = self.decrypt_buffered_tls() {
            self.tls_error = Some(err);
            return false;
        }
        match &mut self.inner {
            Either::Left(buf_tcp) => buf_tcp.buffer().is_empty(),
            Either::Right(tls) => {
                let (buf_tcp, conn) = tls.get_mut();
                if matches!(io::BufRead::fill_buf(&mut conn.reader()), Ok(b) if !b.is_empty()) {
                    return false;
                }
                buf_tcp.buffer().is_empty()
            }
        }
    }

    /// Feeds any already-buffered TLS ciphertext from `BufReader<TcpStream>` into rustls
    /// without reading from the TCP socket.
    fn decrypt_buffered_tls(&mut self) -> io::Result<()> {
        let Either::Right(tls) = &mut self.inner else {
            return Ok(());
        };
        let (buf_tcp, conn) = tls.get_mut();
        while !buf_tcp.buffer().is_empty() && conn.wants_read() {
            let mut slice = buf_tcp.buffer();
            match conn.read_tls(&mut slice) {
                // `slice` is an in-memory buffer, so `Err` here is rustls backpressure
                // ("received plaintext buffer full"), not a TLS protocol error.
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    Pin::new(&mut *buf_tcp).consume(n);
                    let io_state = conn
                        .process_new_packets()
                        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                    if io_state.plaintext_bytes_to_read() > 0 {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn has_queued_tls_plaintext(&mut self) -> bool {
        let Either::Right(tls) = &mut self.inner else {
            return false;
        };
        matches!(
            io::BufRead::fill_buf(&mut tls.get_mut().1.reader()),
            Ok(b) if !b.is_empty()
        )
    }

    fn account(&mut self, bytes: u64) {
        if bytes > 0 {
            let now = now_ns();
            self.link.last_byte.store(now, Ordering::Relaxed);
            if let Some(wait) = &self.wait {
                wait.progressed(now);
            }
            if let Some(usage) = &self.usage {
                usage.add(bytes);
            }
            self.unpaid += bytes;
        }
    }
}

impl Drop for Metered {
    fn drop(&mut self) {
        if !matches!(self.inner, Either::Right(_)) {
            return;
        }
        // Account for any already-decrypted TLS plaintext (including complete records
        // buffered below TLS before close) beyond what `poll_fill_buf` exposed. rustls
        // stops taking ciphertext once its plaintext buffer is full, so decrypt and drain
        // in turns until a round yields nothing.
        let mut total = 0usize;
        let mut sink = [0u8; 4096];
        loop {
            let _ = self.decrypt_buffered_tls();
            let Either::Right(tls) = &mut self.inner else {
                return;
            };
            let mut drained = 0usize;
            while let Ok(n) = io::Read::read(&mut tls.get_mut().1.reader(), &mut sink) {
                if n == 0 {
                    break;
                }
                drained += n;
            }
            if drained == 0 {
                break;
            }
            total += drained;
        }
        let extra = total.saturating_sub(self.accounted) as u64;
        if extra > 0
            && let Some(usage) = &self.usage
        {
            usage.add(extra);
        }
    }
}

impl AsyncBufRead for Metered {
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        // `Metered` is `Unpin`, so `get_mut()` is safe.
        let this = self.get_mut();
        if this.accounted == 0
            && !this.has_queued_tls_plaintext()
            && let Some(err) = this.tls_error.take()
        {
            return Poll::Ready(Err(err));
        }
        let buf = ready!(Pin::new(&mut this.inner).poll_fill_buf(cx))?;
        if buf.len() > this.accounted {
            let fresh = (buf.len() - this.accounted) as u64;
            this.accounted = buf.len();
            let now = now_ns();
            this.link.last_byte.store(now, Ordering::Relaxed);
            if let Some(wait) = &this.wait {
                wait.progressed(now);
            }
            if let Some(usage) = &this.usage {
                usage.add(fresh);
            }
            this.unpaid += fresh;
        }
        Poll::Ready(Ok(buf))
    }

    fn consume(mut self: Pin<&mut Self>, amt: usize) {
        Pin::new(&mut self.inner).consume(amt);
        self.accounted = self.accounted.saturating_sub(amt);
    }
}

impl AsyncRead for Metered {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.accounted == 0
            && !self.has_queued_tls_plaintext()
            && let Some(err) = self.tls_error.take()
        {
            return Poll::Ready(Err(err));
        }
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        let read = buf.filled().len() - before;
        let already = read.min(self.accounted);
        self.accounted -= already;
        self.account((read - already) as u64);
        poll
    }
}

/// What a connection is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Nothing to do.
    Idle,
    /// Waiting for the provider to answer its oldest request.
    Reply,
    /// Receiving a body.
    Transfer,
    /// Held to the download limit.
    Bandwidth,
    /// Reading a reply nobody waits for any more.
    Draining,
}

impl Phase {
    const ALL: [Self; 5] = [
        Self::Idle,
        Self::Reply,
        Self::Transfer,
        Self::Bandwidth,
        Self::Draining,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Reply => "reply",
            Self::Transfer => "transfer",
            Self::Bandwidth => "bandwidth",
            Self::Draining => "draining",
        }
    }
}

/// Where a connect failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Looking up the first hop: the provider, or the SOCKS5 proxy on that route.
    Resolve,
    Tcp,
    /// SOCKS5 greeting and login, and the rest of a CONNECT reply that said success.
    Proxy,
    /// Waiting for the SOCKS5 proxy to connect to the provider.
    Tunnel,
    Tls,
    Greeting,
    Auth,
}

impl Stage {
    /// Whether the server had accepted the TCP connection; through a proxy, whether the
    /// tunnel to it was open.
    pub(crate) const fn reached(self) -> bool {
        matches!(self, Self::Tls | Self::Greeting | Self::Auth)
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Resolve => "resolve",
            Self::Tcp => "tcp",
            Self::Proxy => "proxy",
            Self::Tunnel => "tunnel",
            Self::Tls => "tls",
            Self::Greeting => "greeting",
            Self::Auth => "auth",
        }
    }
}

/// Live state of one connection, shared with its pool.
pub(crate) struct Link {
    pub(crate) id: u32,
    phase: AtomicU8,
    /// [`now_ns`] stamps: when `phase` began, when the last byte arrived, and when the
    /// connection last resumed after local bandwidth pacing.
    since: AtomicU64,
    last_byte: AtomicU64,
    resumed: AtomicU64,
    /// The caller of the reply being read has left; see [`DRAIN_STALL`].
    left: AtomicBool,
    /// The last read ended because the local [`DRAIN_STALL`] cutoff expired before the
    /// read's own budget.
    drain_cut: AtomicBool,
    /// Wakes a read waiting on the socket when `left` is set.
    leaving: Notify,
}

impl Link {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            phase: AtomicU8::new(Phase::Idle as u8),
            since: AtomicU64::new(now_ns()),
            last_byte: AtomicU64::new(0),
            resumed: AtomicU64::new(0),
            left: AtomicBool::new(false),
            drain_cut: AtomicBool::new(false),
            leaving: Notify::new(),
        }
    }

    /// The caller of the reply being read has left: the rest of it is drained, and a
    /// silent provider is given up on after [`DRAIN_STALL`].
    pub(crate) fn leave(&self) {
        self.left.store(true, Ordering::Relaxed);
        // Keep `since` intact so a socket already suspected stalled stays suspected,
        // and leave `Phase::Bandwidth` to restore `Phase::Draining` when pacing ends.
        let _ = self
            .phase
            .try_update(Ordering::Release, Ordering::Relaxed, |current| {
                matches!(
                    Phase::ALL.get(usize::from(current)),
                    Some(Phase::Reply | Phase::Transfer)
                )
                .then_some(Phase::Draining as u8)
            });
        self.leaving.notify_waiters();
    }

    pub(crate) fn set(&self, phase: Phase) {
        self.since.store(now_ns(), Ordering::Relaxed);
        self.phase.store(phase as u8, Ordering::Release);
    }

    fn phase(&self) -> Phase {
        Phase::ALL
            .get(usize::from(self.phase.load(Ordering::Acquire)))
            .copied()
            .unwrap_or(Phase::Idle)
    }

    pub(crate) fn view(&self, requests: usize) -> ConnectionStats {
        ConnectionStats {
            id: self.id,
            phase: self.phase(),
            elapsed: age(self.since.load(Ordering::Relaxed)).unwrap_or_default(),
            since_byte: age(self.last_byte.load(Ordering::Relaxed)),
            requests,
        }
    }

    /// Whether this connection has been silent in `Reply`, `Transfer` or `Draining` for
    /// at least `threshold`. Excludes local bandwidth pacing.
    pub(crate) fn is_suspected_stalled(&self, threshold: Duration) -> bool {
        self.is_suspected_stalled_at(now_ns(), threshold)
    }

    pub(crate) fn is_suspected_stalled_at(&self, now: u64, threshold: Duration) -> bool {
        match self.phase() {
            Phase::Idle | Phase::Bandwidth => false,
            // A status line arriving in fragments is activity too. `since` keeps bytes
            // read before this phase from extending its silence window.
            Phase::Reply | Phase::Transfer | Phase::Draining => {
                let stamp = self
                    .since
                    .load(Ordering::Relaxed)
                    .max(self.last_byte.load(Ordering::Relaxed))
                    .max(self.resumed.load(Ordering::Relaxed));
                stamp != 0 && Duration::from_nanos(now.saturating_sub(stamp)) >= threshold
            }
        }
    }
}

/// One open connection, as [`ProviderStats`](crate::ProviderStats) lists it.
#[derive(Clone, Copy, Debug)]
pub struct ConnectionStats {
    /// Unique for the process lifetime; matches trace `connection` fields.
    pub id: u32,
    pub phase: Phase,
    /// How long it has been in `phase`.
    pub elapsed: Duration,
    /// Time since it last received a byte; `None` before the first.
    pub since_byte: Option<Duration>,
    /// Requests on it, the one being answered included.
    pub requests: usize,
}

impl AsyncWrite for Metered {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Shares a body's decoded bytes as they arrive with a reader that cannot wait for the
/// whole article. Nothing is shared until `wanted` is set. After that, each response
/// sends its [`Streamed`] body on `tx`, and sends it again each time more bytes are
/// published. A retry, on this provider or another, is a new response with a new
/// [`Streamed`]. Bytes are published before the article's CRC is checked.
#[derive(Clone, Debug)]
pub struct Progress {
    pub tx: tokio::sync::mpsc::UnboundedSender<Arc<Streamed>>,
    /// Set by the reader once it may read this body before the whole article is in.
    /// Never cleared.
    pub wanted: Arc<AtomicBool>,
}

/// One response's decode buffer, shared with a reader while it fills, so the reader
/// copies streamed bytes straight from it. Only published bytes are visible: bytes of a
/// misplaced article are never published.
#[derive(Default)]
pub struct Streamed(Mutex<Shared>);

#[derive(Default)]
struct Shared {
    /// The decode buffer until the article ends.
    filling: DecodingBuffer,
    /// The whole body once the article ended; `filling` is then empty.
    done: Option<Bytes>,
    /// Leading bytes the reader may take.
    published: usize,
}

impl Streamed {
    /// Bytes published so far.
    pub fn len(&self) -> usize {
        self.lock().published
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Calls `f` with the bytes published so far. The decoder waits meanwhile, so `f`
    /// must be short.
    pub fn with<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let shared = self.lock();
        let data = shared
            .done
            .as_deref()
            .unwrap_or_else(|| shared.filling.as_slice());
        f(&data[..shared.published.min(data.len())])
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl std::fmt::Debug for Streamed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Streamed")
            .field("published", &self.len())
            .finish_non_exhaustive()
    }
}

/// A body's decode buffer: owned until a reader wants it, then shared.
enum Sink {
    Owned(DecodingBuffer),
    Shared(Arc<Streamed>),
}

impl Sink {
    /// Runs `f` on the decode buffer, under the lock once shared. `f` must not wait.
    fn with<R>(&mut self, f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
        match self {
            Self::Owned(data) => data.with(f),
            Self::Shared(streamed) => streamed.lock().filling.with(f),
        }
    }

    /// Publishes the first `len` bytes and returns the shared body to send.
    fn publish(&mut self, len: usize) -> Arc<Streamed> {
        let streamed = match self {
            Self::Shared(streamed) => Arc::clone(streamed),
            Self::Owned(data) => {
                let streamed = Arc::new(Streamed(Mutex::new(Shared {
                    filling: std::mem::take(data),
                    done: None,
                    published: 0,
                })));
                *self = Self::Shared(Arc::clone(&streamed));
                streamed
            }
        };
        streamed.lock().published = len;
        streamed
    }

    /// The whole body; a shared one stays readable as it was published.
    fn finish(self) -> Bytes {
        match self {
            Self::Owned(mut data) => data.take_bytes(),
            Self::Shared(streamed) => {
                let mut shared = streamed.lock();
                let body = shared.filling.take_bytes();
                shared.done = Some(body.clone());
                body
            }
        }
    }
}

/// How to reach and log in to one provider. Build once and share: TLS sessions are
/// resumed across connections made from the same endpoint.
#[derive(Clone)]
pub struct Endpoint {
    host: String,
    port: u16,
    tls: Option<(TlsConnector, ServerName<'static>)>,
    credentials: Option<Credentials>,
    timeout: Duration,
    usage: Option<Arc<Usage>>,
    bandwidth: Option<Arc<Bandwidth>>,
    pub(crate) route: ProviderRoute,
}

/// The route used to dial providers. Clones share its lifetime across provider edits.
#[derive(Clone, Debug, Default)]
pub struct ProviderRoute {
    proxy: Option<Arc<Proxy>>,
    pub(crate) retired: CancellationToken,
}

impl ProviderRoute {
    #[must_use]
    pub fn new(proxy: Option<Arc<Proxy>>) -> Self {
        Self {
            proxy,
            retired: CancellationToken::new(),
        }
    }

    #[must_use]
    pub const fn proxied(&self) -> bool {
        self.proxy.is_some()
    }

    /// Stop outstanding and future dials on this route, including standalone checks.
    pub fn retire(&self) {
        self.retired.cancel();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMode {
    Plain,
    /// Implicit TLS with certificate and hostname verification.
    Verified,
    /// Implicit TLS that accepts any certificate.
    Unverified,
}

impl Endpoint {
    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub(crate) const fn port(&self) -> u16 {
        self.port
    }

    pub(crate) const fn usage(&self) -> Option<&Arc<Usage>> {
        self.usage.as_ref()
    }

    pub(crate) fn proxy(&self) -> Option<&Proxy> {
        self.route.proxy.as_deref()
    }

    /// Connects through `proxy`, or directly when `None`. TLS still checks the
    /// provider's certificate and name.
    #[must_use]
    pub fn with_proxy(self, proxy: Option<Arc<Proxy>>) -> Self {
        self.with_route(ProviderRoute::new(proxy))
    }

    /// Use the same route as other endpoints and standalone checks.
    #[must_use]
    pub fn with_route(mut self, route: ProviderRoute) -> Self {
        self.route = route;
        self
    }

    pub(crate) const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Replaces the timeout [`new`](Self::new) took, for a one-off check with a shorter
    /// limit.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Counts every byte read on connections from this endpoint into `usage`.
    #[must_use]
    pub fn with_usage(mut self, usage: Arc<Usage>) -> Self {
        self.usage = Some(usage);
        self
    }

    /// Holds reads on connections from this endpoint to `bandwidth`'s limit.
    #[must_use]
    pub fn with_bandwidth(mut self, bandwidth: Arc<Bandwidth>) -> Self {
        self.bandwidth = Some(bandwidth);
        self
    }

    /// `timeout` bounds the whole connect and login, and every later single read or
    /// write.
    pub fn new(
        host: impl Into<String>,
        port: u16,
        tls: TlsMode,
        credentials: Option<Credentials>,
        timeout: Duration,
    ) -> Result<Self, Error> {
        let host = host.into();
        let tls = match tls {
            TlsMode::Plain => None,
            TlsMode::Verified | TlsMode::Unverified => {
                let name = ServerName::try_from(host.clone())
                    .map_err(|_| Error::InvalidArgument("host"))?;
                let config = tls::client_config(tls == TlsMode::Verified)?;
                Some((TlsConnector::from(Arc::new(config)), name))
            }
        };
        Ok(Self {
            host,
            port,
            tls,
            credentials,
            timeout,
            usage: None,
            bandwidth: None,
            route: ProviderRoute::default(),
        })
    }
}

/// One NNTP connection. BODY and STAT requests may be pipelined: queue with
/// [`send_body`](Self::send_body) / [`send_stat`](Self::send_stat),
/// [`flush`](Self::flush), then read the replies in order with
/// [`read_body`](Self::read_body) / [`read_stat`](Self::read_stat). A 222 or 223 that
/// names another article than the one its request asked for fails as
/// [`Error::WrongArticle`].
pub struct Connection {
    stream: Metered,
    line: Vec<u8>,
    write_buf: Vec<u8>,
    /// Message-ids of the requests sent or queued and not yet answered, oldest first.
    pending: VecDeque<String>,
    timeout: Duration,
    timing: Timing,
    bandwidth: Option<Arc<Bandwidth>>,
}

/// Where the last body read spent its time.
#[derive(Clone, Copy, Debug, Default)]
pub struct Timing {
    /// Spent decoding yEnc and checking the CRC.
    pub decode: Duration,
}

impl Connection {
    /// Timing of the last [`read_body`](Self::read_body).
    #[must_use]
    pub const fn timing(&self) -> Timing {
        self.timing
    }

    pub(crate) fn link(&self) -> &Arc<Link> {
        &self.stream.link
    }

    /// Starts reading the reply to the oldest request: `wait` hears of its progress,
    /// and `left` says its caller already left. Until [`served`](Self::served).
    pub(crate) fn serve(&mut self, wait: Option<Arc<Wait>>, left: bool) {
        let tcp = match &mut self.stream.inner {
            Either::Left(buf_tcp) => buf_tcp.get_mut(),
            Either::Right(tls) => tls.get_mut().0.get_mut(),
        };
        tcp.wait.clone_from(&wait);
        self.stream.wait = wait;
        self.stream.link.left.store(left, Ordering::Relaxed);
        self.stream.link.drain_cut.store(false, Ordering::Relaxed);
    }

    /// Ends what [`serve`](Self::serve) started; returns whether a read timed out on the
    /// local [`DRAIN_STALL`] cutoff before its own budget expired.
    pub(crate) fn served(&mut self) -> bool {
        let drain_cut = self.stream.link.drain_cut.load(Ordering::Relaxed);
        self.serve(None, false);
        drain_cut
    }

    /// Connects, reads the greeting and authenticates.
    pub async fn connect(endpoint: &Endpoint) -> Result<Self, Error> {
        Self::connect_staged(endpoint)
            .await
            .map_err(|(_, error)| error)
    }

    /// [`connect`](Self::connect), with the stage a failure happened in.
    pub(crate) async fn connect_staged(endpoint: &Endpoint) -> Result<Self, (Stage, Error)> {
        let deadline = tokio::time::Instant::now() + endpoint.timeout;
        Self::connect_staged_until(endpoint, deadline, &endpoint.route.retired).await
    }

    /// [`connect_staged`](Self::connect_staged), with all of it ending by `deadline`.
    /// `retired` stops it with [`Error::Closed`] until the provider is reached: through
    /// lookup, TCP connect and SOCKS5. A handshake with the provider runs on.
    pub(crate) async fn connect_staged_until(
        endpoint: &Endpoint,
        deadline: tokio::time::Instant,
        retired: &CancellationToken,
    ) -> Result<Self, (Stage, Error)> {
        let mut stage = Stage::Resolve;
        let connect = Self::connect_at(endpoint, &mut stage, deadline, retired);
        let result = tokio::time::timeout_at(deadline, connect)
            .await
            .unwrap_or(Err(Error::Timeout));
        result.map_err(|error| match endpoint.proxy() {
            Some(_) => (stage, proxy_fault(stage, error)),
            None => (stage, error),
        })
    }

    async fn connect_at(
        endpoint: &Endpoint,
        stage: &mut Stage,
        deadline: tokio::time::Instant,
        retired: &CancellationToken,
    ) -> Result<Self, Error> {
        let timeout_after = endpoint.timeout;
        let started = Instant::now();
        // Checked first, so a retired route never dials.
        let (tcp, resolved, connected, peer) = tokio::select! {
            biased;
            () = retired.cancelled() => return Err(Error::Closed),
            dialed = Self::dial(endpoint, stage, deadline) => dialed?,
        };
        let tunneled = Instant::now();
        *stage = Stage::Tls;
        let link = Arc::new(Link::new());
        let tcp = BufReader::with_capacity(
            READ_BUFFER_LEN,
            TrackedTcp {
                inner: tcp,
                link: Arc::clone(&link),
                wait: None,
            },
        );
        let stream = match &endpoint.tls {
            None => Either::Left(tcp),
            Some((connector, name)) => Either::Right(
                timeout(timeout_after, connector.connect(name.clone(), tcp))
                    .await
                    .map_err(|_| Error::Timeout)??,
            ),
        };
        let resumed = match &stream {
            Either::Left(_) => None,
            Either::Right(tls) => {
                Some(tls.get_ref().1.handshake_kind() == Some(rustls::HandshakeKind::Resumed))
            }
        };
        let secured = Instant::now();

        let mut conn = Self {
            stream: Metered {
                inner: stream,
                usage: endpoint.usage.clone(),
                unpaid: 0,
                accounted: 0,
                tls_error: None,
                link,
                wait: None,
            },
            line: Vec::with_capacity(1024),
            write_buf: Vec::with_capacity(4096),
            pending: VecDeque::new(),
            timeout: timeout_after,
            timing: Timing::default(),
            // Set after login, so the connect deadline never covers a local limit wait.
            bandwidth: None,
        };
        *stage = Stage::Greeting;
        match conn.read_status().await? {
            200 | 201 => {}
            code => {
                let reply = conn.reply();
                return Err(match greeting_reply(code, &reply) {
                    Refusal::Limit => Error::ConnectionLimit { code, reply },
                    _ => Error::Status { code, reply },
                });
            }
        }
        let greeted = Instant::now();
        *stage = Stage::Auth;
        if let Some(credentials) = &endpoint.credentials {
            conn.authenticate(credentials).await?;
        }
        // Login bytes stay unpaid until the first read after this.
        conn.bandwidth = endpoint.bandwidth.clone();
        let ms = |from: Instant, to: Instant| to.duration_since(from).as_millis();
        tracing::debug!(
            host = endpoint.host.as_str(),
            peer = ?peer,
            dns_ms = ms(started, resolved),
            tcp_ms = ms(resolved, connected),
            proxied = endpoint.route.proxied(),
            proxy_ms = ms(connected, tunneled),
            tls_ms = ms(tunneled, secured),
            tls_resumed = resumed,
            greeting_ms = ms(secured, greeted),
            auth_ms = ms(greeted, Instant::now()),
            total_ms = ms(started, Instant::now()),
            "connection opened"
        );
        Ok(conn)
    }

    /// Opens TCP to the provider, or to the proxy and through it to the provider. Returns
    /// when the lookup and the TCP connect finished, and the TCP peer: the proxy on
    /// that route.
    async fn dial(
        endpoint: &Endpoint,
        stage: &mut Stage,
        deadline: tokio::time::Instant,
    ) -> Result<(TcpStream, Instant, Instant, Option<std::net::SocketAddr>), Error> {
        // The first hop. A proxy looks up the provider's name itself.
        let (hop, hop_port, lookups) = endpoint.proxy().map_or(
            (endpoint.host.as_str(), endpoint.port, &resolve::PROVIDERS),
            |proxy| (proxy.host(), proxy.port(), &resolve::PROXIES),
        );
        let addrs = lookups.resolve(hop, hop_port, resolve::system).await?;
        let resolved = Instant::now();
        *stage = Stage::Tcp;
        let mut tcp = connect_addresses(&addrs, deadline, TcpStream::connect).await?;
        let connected = Instant::now();
        let peer = tcp.peer_addr().ok();
        tcp.set_nodelay(true)?;
        SockRef::from(&tcp).set_tcp_keepalive(
            &TcpKeepalive::new()
                .with_time(Duration::from_secs(60))
                .with_interval(Duration::from_secs(5))
                .with_retries(3),
        )?;
        if let Some(proxy) = endpoint.proxy() {
            *stage = Stage::Proxy;
            socks::connect(&mut tcp, proxy, &endpoint.host, endpoint.port, stage).await?;
        }
        Ok((tcp, resolved, connected, peer))
    }

    /// Requests not yet answered by [`read_body`](Self::read_body).
    #[must_use]
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Fetches and decodes one body (message-id without angle brackets).
    pub async fn body(&mut self, message_id: &str) -> Result<Body, Error> {
        self.send_body(message_id)?;
        self.flush().await?;
        self.read_body().await
    }

    /// Queues a BODY command; nothing is sent until [`flush`](Self::flush).
    pub fn send_body(&mut self, message_id: &str) -> Result<(), Error> {
        self.queue(b"BODY <", message_id)
    }

    /// Queues a STAT command; nothing is sent until [`flush`](Self::flush).
    pub fn send_stat(&mut self, message_id: &str) -> Result<(), Error> {
        self.queue(b"STAT <", message_id)
    }

    fn queue(&mut self, command: &[u8], message_id: &str) -> Result<(), Error> {
        validate_message_id(message_id)?;
        self.write_buf.extend_from_slice(command);
        self.write_buf.extend_from_slice(message_id.as_bytes());
        self.write_buf.extend_from_slice(b">\r\n");
        self.pending.push_back(message_id.to_owned());
        Ok(())
    }

    /// Reads the reply to the oldest pending STAT request: `Ok` when the article exists.
    pub async fn read_stat(&mut self) -> Result<(), Error> {
        let requested = self.take_pending()?;
        let reply_limit = self.reply_timeout();
        match self.read_status_timeout(reply_limit).await? {
            223 => check_reply_id(&self.line, &requested),
            423 | 430 | 451 => Err(Error::NotFound),
            code => Err(self.unexpected(code)),
        }
    }

    fn reply_timeout(&self) -> Duration {
        reply_timeout_for(self.timeout)
    }

    fn progress_grace(&self) -> Duration {
        progress_grace_for(self.timeout)
    }

    fn take_pending(&mut self) -> Result<String, Error> {
        self.pending
            .pop_front()
            .ok_or(Error::InvalidArgument("no pending request"))
    }

    /// Waits silently on an idle connection until the provider closes it or sends
    /// something unasked (an idle-timeout notice); either way the connection is done.
    /// Sends nothing, since downloaders never ping idle connections. Cancel safe: it
    /// consumes no bytes, so a request may still use the connection if this loses a race.
    pub(crate) async fn hung_up(&mut self) {
        let _ = self.stream.fill_buf().await;
    }

    /// After [`hung_up`](Self::hung_up): why the provider ended the connection.
    pub(crate) async fn hang_up_reason(&mut self) -> Error {
        match timeout(QUIT_WAIT, self.read_status()).await {
            Ok(Ok(code)) => self.unexpected(code),
            Ok(Err(error)) => error,
            Err(_) => Error::Timeout,
        }
    }

    /// Ends the connection the way downloaders do: QUIT, the 205 reply, then a clean
    /// close. Best effort within [`QUIT_WAIT`]. With replies still owed it only closes,
    /// since QUIT would queue behind them.
    pub async fn quit(mut self) {
        if !self.pending.is_empty() {
            return;
        }
        self.write_buf.clear();
        self.write_buf.extend_from_slice(b"QUIT\r\n");
        let _ = timeout(QUIT_WAIT, async {
            self.flush().await?;
            self.read_status().await?;
            self.stream.shutdown().await?;
            Ok::<(), Error>(())
        })
        .await;
    }

    /// Sends all queued commands in one write.
    pub async fn flush(&mut self) -> Result<(), Error> {
        if self.write_buf.is_empty() {
            return Ok(());
        }
        let stream = &mut self.stream;
        timeout(self.timeout, async {
            stream.write_all(&self.write_buf).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| Error::Timeout)??;
        self.write_buf.clear();
        Ok(())
    }

    /// Reads the reply to the oldest pending BODY request.
    pub async fn read_body(&mut self) -> Result<Body, Error> {
        self.read_body_with(None, None, || {}).await
    }

    /// [`read_body`](Self::read_body), sending decoded bytes to `progress` as they arrive
    /// once it is wanted.
    /// With `expect`, an article posted elsewhere (its `=ypart` offset
    /// does not fit) fails as [`Error::Placement`] before any byte reaches `progress`, and
    /// a mismatched announced length withholds progress until decoded length is known.
    /// `replied` runs once the status line is in.
    pub async fn read_body_with(
        &mut self,
        progress: Option<&Progress>,
        expect: Option<Expect>,
        replied: impl FnOnce(),
    ) -> Result<Body, Error> {
        self.read_body_for(Workload::Stream, progress, expect, replied)
            .await
    }

    /// [`read_body_with`](Self::read_body_with), counting the decode buffer under
    /// `workload` so routine health checks stay apart from foreground decodes.
    pub(crate) async fn read_body_for(
        &mut self,
        workload: Workload,
        progress: Option<&Progress>,
        expect: Option<Expect>,
        replied: impl FnOnce(),
    ) -> Result<Body, Error> {
        let requested = self.take_pending()?;
        self.timing = Timing::default();
        let reply_limit = self.reply_timeout();
        let code = self.read_status_timeout(reply_limit).await?;
        replied();
        let link = self.link();
        if link.phase() == Phase::Reply {
            link.set(Phase::Transfer);
        }
        match code {
            // Before any line of the article is read, so nothing of another article is
            // decoded, published or delivered.
            222 => check_reply_id(&self.line, &requested)?,
            // 451 is a provider-specific "article unavailable".
            423 | 430 | 451 => return Err(Error::NotFound),
            code => return Err(self.unexpected(code)),
        }

        let mut preamble_remaining = reply_limit;
        let (file_size, part, total) = loop {
            self.read_line_budget(&mut preamble_remaining).await?;
            if is_terminator(&self.line) {
                return Err(Error::Yenc("missing =ybegin"));
            }
            if self.line.starts_with(b"=ybegin ") {
                break (
                    field::<u64>(&self.line, b"size"),
                    field::<u32>(&self.line, b"part"),
                    field::<u32>(&self.line, b"total"),
                );
            }
        };
        let Some(file_size) = file_size else {
            return self.fail_drained(Error::Yenc("missing =ybegin size")).await;
        };

        let wrong_offset = |offset| expect.is_some_and(|expect| expect.offset != offset);
        let misplaced = |offset: u64, len: usize| {
            expect.is_some_and(|expect| !expect.admits(offset, len as u64))
        };
        let placement = move |offset: u64, len: usize, decoded: Option<usize>| {
            Error::Placement(Box::new(Placement {
                offset,
                len: len as u64,
                decoded: decoded.map(|n| n as u64),
                file_size,
                part,
                total,
                provider: 0,
                providers: 1,
                agree: true,
            }))
        };
        let mut offset = 0;
        let mut expected = usize::try_from(file_size).unwrap_or(usize::MAX);
        // Whether the placement was checked against `expect`; a `=ypart` line split across
        // reads is only seen by the decoder, so the check waits for it or the first byte.
        let mut checked = false;
        if self
            .fill_timeout(reply_limit)
            .await?
            .starts_with(b"=ypart ")
        {
            self.read_line_timeout(reply_limit).await?;
            match parse_ypart(&self.line) {
                Some((begin, len)) => (offset, expected) = (begin, len),
                None => return self.fail_drained(Error::Yenc("invalid =ypart")).await,
            }
            if wrong_offset(offset) {
                return self.fail_drained(placement(offset, expected, None)).await;
            }
            checked = true;
        }

        // Avoid pre-allocating `file_size` (up to 32 MiB) when a multipart `=ypart ` line
        // was split across read boundaries; the control-line handler allocates `fits` once
        // `=ypart` is parsed.
        let initial_cap = if checked || part.is_none() {
            expected.min(MAX_DECODED_LEN) + DECODE_SLACK
        } else {
            0
        };
        let mut sink = Sink::Owned(DecodingBuffer::with_capacity(initial_cap, workload));
        // Decoded bytes kept, and of those, published to `progress`.
        let (mut len, mut sent) = (0, 0);
        let mut state = DecoderState::default();
        let mut crc = 0;
        // A misplaced article found mid-data: decoded to its end and discarded, so the
        // connection stays in step without draining from inside an encoded line.
        let mut wrong = false;
        let progress_grace = self.progress_grace();
        let trailer_allowance = progress_grace / 2;
        let mut window_wait = Duration::ZERO;
        let mut window_bytes: u64 = 0;
        let mut trailer_until: Option<Duration> = None;
        loop {
            if len > MAX_DECODED_LEN {
                return Err(Error::TooLarge);
            }
            let buf = self.fill_timed(&mut window_wait).await?;
            let started = Instant::now();
            // A reader of a shared buffer waits for this decode, never for the socket.
            let (used, end) = sink.with(|data| {
                if data.capacity() == data.len() {
                    let extra = if !checked && part.is_some() {
                        DECODE_SLACK
                    } else {
                        READ_BUFFER_LEN
                    };
                    data.reserve(extra);
                }
                let decoded = data.len();
                let (used, end) = decode_incremental(buf, data, &mut state);
                crc = crc32(crc, &data[decoded..]);
                if !checked && data.len() > decoded {
                    checked = true;
                    wrong = wrong_offset(offset);
                }
                // Before anything of it is published: `checked` is set by the first
                // decoded byte, and nothing is published before that.
                if wrong {
                    data.clear();
                }
                len = data.len();
                (used, end)
            });
            self.timing.decode += started.elapsed();
            self.stream.consume(used);
            window_bytes = window_bytes.saturating_add(used as u64);
            if !wrong
                && !misplaced(offset, expected)
                && let Some(progress) = progress
                && len > sent
                && progress.wanted.load(Ordering::Relaxed)
                && !progress.tx.is_closed()
            {
                let _ = progress.tx.send(sink.publish(len));
                sent = len;
            }
            match end {
                DecodeEnd::None => {
                    // Check and reset per `progress_grace` window only while more body
                    // bytes remain, so completed small articles are never discarded and a
                    // fast initial burst cannot mask a later mid-body trickle. `None` also
                    // means the decode buffer filled up, so wait until the buffered input
                    // is consumed: bytes already received are not a stall. On a low-rate
                    // window, allow a bounded extra active-wait allowance (`trailer_allowance`)
                    // so a fragmented `=yend` trailer (e.g. `=` then `yend`) still completes
                    // even when headers overstated payload length.
                    if !progress_grace.is_zero()
                        && window_wait >= progress_grace
                        && self.stream.is_buffer_empty()
                    {
                        let wait_ms = u64::try_from(window_wait.as_millis()).unwrap_or(u64::MAX);
                        let slow = window_bytes.saturating_mul(1000)
                            < wait_ms.saturating_mul(MIN_BODY_BPS);
                        if slow {
                            if wrong {
                                return Err(Error::Timeout);
                            }
                            let limit = *trailer_until
                                .get_or_insert_with(|| window_wait + trailer_allowance);
                            if window_wait > limit {
                                return Err(Error::Timeout);
                            }
                        } else {
                            trailer_until = None;
                            window_wait = Duration::ZERO;
                            window_bytes = 0;
                        }
                    }
                }
                DecodeEnd::Article => {
                    if wrong || (!checked && wrong_offset(offset)) {
                        return Err(placement(offset, expected, None));
                    }
                    // Without `=yend`, only the length shows the article is whole.
                    if len < expected {
                        return Err(Error::Yenc("article ended before its announced size"));
                    }
                    if misplaced(offset, len) {
                        return Err(placement(offset, expected, Some(len)));
                    }
                    break;
                }
                DecodeEnd::Control => {
                    // Rest of a `=y…` line; data resumes at a line start.
                    self.read_line_timeout(reply_limit).await?;
                    state = DecoderState::default();
                    if wrong {
                        if self.line.starts_with(b"end") {
                            self.drain().await?;
                            return Err(placement(offset, expected, None));
                        }
                    } else if self.line.starts_with(b"part ") {
                        match parse_ypart(&self.line) {
                            Some((begin, len)) if wrong_offset(begin) => {
                                return self.fail_drained(placement(begin, len, None)).await;
                            }
                            Some((begin, len)) => {
                                (offset, expected) = (begin, len);
                                let fits = len.min(MAX_DECODED_LEN) + DECODE_SLACK;
                                sink.with(|data| {
                                    if data.is_empty() && data.capacity() != fits {
                                        *data = Vec::with_capacity(fits);
                                    }
                                });
                            }
                            None if !checked => {
                                return self.fail_drained(Error::Yenc("invalid =ypart")).await;
                            }
                            None => {}
                        }
                        checked = true;
                    } else if self.line.starts_with(b"end") {
                        let key: &[u8] = if part.is_some() { b"pcrc32" } else { b"crc32" };
                        let posted = crc_field(&self.line, key);
                        self.drain().await?;
                        if !checked && wrong_offset(offset) {
                            return Err(placement(offset, expected, None));
                        }
                        if let Some(expected) = posted
                            && expected != crc
                        {
                            return Err(Error::CrcMismatch {
                                expected,
                                actual: crc,
                            });
                        }
                        // SABnzbd keeps an article whose decoded length differs from its
                        // headers; only a caller's layout makes that length wrong.
                        if misplaced(offset, len) {
                            return Err(placement(offset, expected, Some(len)));
                        }
                        break;
                    }
                }
            }
        }
        Ok(Body {
            data: sink.finish(),
            offset,
            file_size,
            part,
            total,
            announced: expected as u64,
        })
    }

    async fn authenticate(&mut self, credentials: &Credentials) -> Result<(), Error> {
        let Credentials { username, password } = credentials;
        if username.is_empty()
            || !username.bytes().all(|b| b.is_ascii_graphic())
            || password.bytes().any(|b| b == b'\r' || b == b'\n')
        {
            return Err(Error::InvalidArgument("credentials"));
        }

        self.write_buf.extend_from_slice(b"AUTHINFO USER ");
        self.write_buf.extend_from_slice(username.as_bytes());
        self.write_buf.extend_from_slice(b"\r\n");
        self.flush().await?;
        match self.read_status().await? {
            281 => return Ok(()),
            381 => {}
            code => return Err(self.login_failed(code, password)),
        }
        self.write_buf.extend_from_slice(b"AUTHINFO PASS ");
        self.write_buf.extend_from_slice(password.as_bytes());
        self.write_buf.extend_from_slice(b"\r\n");
        self.flush().await?;
        match self.read_status().await? {
            281 => Ok(()),
            code => Err(self.login_failed(code, password)),
        }
    }

    /// Buffered bytes, reading more from the socket if none are buffered.
    async fn fill_timeout(&mut self, limit: Duration) -> Result<&[u8], Error> {
        if self.stream.is_buffer_empty() {
            self.pay().await;
        }
        let link = Arc::clone(self.link());
        let buf = bounded(&link, limit, self.stream.fill_buf()).await?;
        if buf.is_empty() {
            return Err(Error::Closed);
        }
        Ok(buf)
    }

    /// [`fill_timeout`](Self::fill_timeout) using the endpoint timeout, accumulating
    /// active socket wait time (strictly excluding user-configured bandwidth pacing in
    /// [`pay`](Self::pay)) into `wait_acc`.
    async fn fill_timed(&mut self, wait_acc: &mut Duration) -> Result<&[u8], Error> {
        let empty = self.stream.is_buffer_empty();
        if empty {
            self.pay().await;
        }
        let started = empty.then(Instant::now);
        let link = Arc::clone(self.link());
        let buf = bounded(&link, self.timeout, self.stream.fill_buf()).await?;
        if let Some(started) = started {
            *wait_acc += started.elapsed();
        }
        if buf.is_empty() {
            return Err(Error::Closed);
        }
        Ok(buf)
    }

    /// Reads one full line, including its `\n`, into `self.line`, timing out after `limit`.
    async fn read_line_timeout(&mut self, limit: Duration) -> Result<(), Error> {
        let mut remaining = limit;
        self.read_line_budget(&mut remaining).await
    }

    /// Reads one full line while debiting active socket wait from `remaining` (strictly
    /// excluding local bandwidth pacing in [`pay`](Self::pay)).
    async fn read_line_budget(&mut self, remaining: &mut Duration) -> Result<(), Error> {
        self.pay().await;
        if remaining.is_zero() {
            return Err(Error::Timeout);
        }
        let started = Instant::now();
        self.line.clear();
        let link = Arc::clone(self.link());
        let mut limited = (&mut self.stream).take(MAX_LINE_LEN);
        let res = bounded(&link, *remaining, limited.read_until(b'\n', &mut self.line)).await;
        *remaining = remaining.saturating_sub(started.elapsed());
        let n = res?;
        if n == 0 {
            return Err(Error::Closed);
        }
        if self.line.last() != Some(&b'\n') {
            // Over-long line, or EOF mid-line.
            return Err(Error::Protocol);
        }
        Ok(())
    }

    /// Waits out the download limit for bytes already read. Outside the read timeout,
    /// so a slow limit never fails a healthy connection.
    async fn pay(&mut self) {
        if let Some(bandwidth) = &self.bandwidth
            && self.stream.unpaid > 0
        {
            let unpaid = std::mem::take(&mut self.stream.unpaid);
            if !bandwidth.is_limited() {
                return;
            }
            let link = &self.stream.link;
            let (phase, since) = (link.phase(), link.since.load(Ordering::Relaxed));
            link.set(Phase::Bandwidth);
            let wait = self.stream.wait.clone();
            if let Some(wait) = &wait {
                wait.pacing();
            }
            bandwidth.take(unpaid).await;
            let now = now_ns();
            if let Some(wait) = &wait {
                wait.progressed(now);
            }
            let next = if link.left.load(Ordering::Relaxed) {
                Phase::Draining
            } else {
                phase
            };
            link.since.store(since, Ordering::Relaxed);
            link.resumed.store(now, Ordering::Relaxed);
            link.phase.store(next as u8, Ordering::Release);
        }
    }

    async fn read_status(&mut self) -> Result<u16, Error> {
        self.read_status_timeout(self.timeout).await
    }

    async fn read_status_timeout(&mut self, limit: Duration) -> Result<u16, Error> {
        self.read_line_timeout(limit).await?;
        self.line
            .get(..3)
            .filter(|digits| digits.iter().all(u8::is_ascii_digit))
            .map(|digits| {
                digits
                    .iter()
                    .fold(0, |code, &d| code * 10 + u16::from(d - b'0'))
            })
            .ok_or(Error::Protocol)
    }

    /// [`Error::Status`] with the text of the status line just read.
    fn unexpected(&self, code: u16) -> Error {
        Error::Status {
            code,
            reply: self.reply(),
        }
    }

    /// A failed AUTHINFO reply as a rejected login, a connection limit, or an
    /// unexplained status. Classified on the server's own words; the password is masked
    /// in the whole reply before it is cut to length, in case the server echoes it.
    fn login_failed(&self, code: u16, password: &str) -> Error {
        let text = String::from_utf8_lossy(self.line.get(3..).unwrap_or_default());
        let refusal = login_reply(code, &text);
        let reply = if password.is_empty() {
            clean_reply(&text)
        } else {
            clean_reply(&text.replace(password, "***"))
        };
        match refusal {
            Refusal::Limit => Error::ConnectionLimit { code, reply },
            Refusal::Login => Error::AuthRejected { code, reply },
            Refusal::Unexplained => Error::Status { code, reply },
        }
    }

    /// Text of the status line just read, cleaned for logs.
    fn reply(&self) -> Box<str> {
        clean_reply(&String::from_utf8_lossy(
            self.line.get(3..).unwrap_or_default(),
        ))
    }

    /// Skips lines through the article terminator.
    async fn drain(&mut self) -> Result<(), Error> {
        let limit = self.reply_timeout();
        while !is_terminator(&self.line) {
            self.read_line_timeout(limit).await?;
        }
        Ok(())
    }

    /// Drains the rest of the article so the connection stays usable, then fails.
    async fn fail_drained<T>(&mut self, error: Error) -> Result<T, Error> {
        self.line.clear();
        self.drain().await?;
        Err(error)
    }
}

/// Waits for one socket read: [`Error::Timeout`] after `limit`, or after
/// [`DRAIN_STALL`] without a byte once the caller of the reply being read left,
/// whichever comes first. A line still trickling in keeps its read.
async fn bounded<T>(
    link: &Link,
    limit: Duration,
    read: impl Future<Output = io::Result<T>>,
) -> Result<T, Error> {
    let mut read = std::pin::pin!(read);
    // Buffered bytes need no timer or Notify registration. On Pending, `read` has already
    // registered the task's waker on the socket reactor, so we skip re-polling it until
    // the next wakeup.
    let mut already_polled = false;
    if let Some(result) = std::future::poll_fn(|cx| {
        if let Poll::Ready(result) = read.as_mut().poll(cx) {
            return Poll::Ready(Some(result));
        }
        already_polled = true;
        Poll::Ready(None)
    })
    .await
    {
        return Ok(result?);
    }
    let budget = tokio::time::Instant::now() + limit;
    let mut deadline = budget;
    let mut capped = false;
    let mut sleep = std::pin::pin!(tokio::time::sleep_until(deadline));
    let mut leaving = std::pin::pin!(link.leaving.notified());
    // Registered before `left` is checked, so a leave in between still wakes it.
    leaving.as_mut().enable();
    if link.left.load(Ordering::Relaxed) {
        capped = true;
        deadline = deadline.min(tokio::time::Instant::now() + DRAIN_STALL);
        sleep.as_mut().reset(deadline);
    }
    std::future::poll_fn(|cx| {
        if already_polled {
            already_polled = false;
        } else if let Poll::Ready(result) = read.as_mut().poll(cx) {
            return Poll::Ready(Ok(result?));
        }
        loop {
            if !capped
                && (leaving.as_mut().poll(cx).is_ready() || link.left.load(Ordering::Relaxed))
            {
                capped = true;
                let next = budget.min(tokio::time::Instant::now() + DRAIN_STALL);
                if next < deadline {
                    deadline = next;
                    sleep.as_mut().reset(deadline);
                }
            }
            if sleep.as_mut().poll(cx).is_ready() {
                // Silence counts from the last byte, not from the start of the read.
                let quiet = age(link.last_byte.load(Ordering::Relaxed)).unwrap_or(DRAIN_STALL);
                let now = tokio::time::Instant::now();
                let next = budget.min(now + DRAIN_STALL.saturating_sub(quiet));
                if !capped || quiet >= DRAIN_STALL || next <= deadline {
                    if capped && deadline < budget && now < budget {
                        link.drain_cut.store(true, Ordering::Relaxed);
                    }
                    return Poll::Ready(Err(Error::Timeout));
                }
                deadline = next;
                sleep.as_mut().reset(deadline);
                continue;
            }
            return Poll::Pending;
        }
    })
    .await
}

/// Reply text without control characters, trimmed and cut to [`MAX_REPLY_LEN`] bytes.
fn clean_reply(text: &str) -> Box<str> {
    let reply: String = text.chars().filter(|c| !c.is_control()).collect();
    let reply = reply.trim();
    let mut end = reply.len().min(MAX_REPLY_LEN);
    while !reply.is_char_boundary(end) {
        end -= 1;
    }
    reply[..end].into()
}

/// What a refused greeting or login says about the provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// No free connection for this account; the login itself may be fine.
    Limit,
    /// The credentials or the account were refused.
    Login,
    /// Nothing definite: treated like any other failed connect.
    Unexplained,
}

/// A greeting other than 200 or 201: only explicit connection-limit text is definite.
fn greeting_reply(code: u16, reply: &str) -> Refusal {
    if matches!(code, 400 | 481 | 482 | 502) && names_connection_limit(reply) {
        Refusal::Limit
    } else {
        Refusal::Unexplained
    }
}

/// A refused `AUTHINFO USER` or `AUTHINFO PASS`. Connection-limit text comes first:
/// providers send it with 481 too (as SABnzbd and the C# client also treat it).
fn login_reply(code: u16, reply: &str) -> Refusal {
    match code {
        400 | 481 | 482 | 502 if names_connection_limit(reply) => Refusal::Limit,
        // RFC 4643 §2.3.2: 481 rejected, 482 out of sequence; RFC 2980: 452 rejected.
        452 | 481 | 482 => Refusal::Login,
        500 | 502 if names_login_problem(reply) => Refusal::Login,
        _ => Refusal::Unexplained,
    }
}

/// "Too many connections", "connection limit (8) reached", "maximum 20 connections".
/// Byte and download quotas are account problems, not connection limits.
fn names_connection_limit(reply: &str) -> bool {
    let lower = reply.to_ascii_lowercase();
    if ["quota", "byte", "download"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return false;
    }
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let connections = |w: &&str| matches!(*w, "connection" | "connections" | "sessions" | "logins");
    words.iter().enumerate().any(|(i, word)| {
        let ahead = |skip: usize, within: usize| words.iter().skip(i + skip).take(within);
        match *word {
            "connection" | "connections" => words.get(i + 1) == Some(&"limit"),
            "too" if words.get(i + 1) == Some(&"many") => {
                ahead(2, 3).any(|w| connections(w) || *w == "users")
            }
            "max" | "maximum" => ahead(1, 3).any(connections),
            _ => false,
        }
    })
}

/// Words a 500 or 502 to AUTHINFO uses for refused credentials or a closed account.
fn names_login_problem(reply: &str) -> bool {
    let lower = reply.to_ascii_lowercase();
    [
        "username",
        "password",
        "authen",
        "invalid",
        "access denied",
        "account",
        "expired",
        "suspended",
        "disabled",
        "credits",
        "paym",
        "quota",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

pub(crate) fn validate_message_id(message_id: &str) -> Result<(), Error> {
    if !is_message_id(message_id.as_bytes()) {
        return Err(Error::InvalidArgument("message-id"));
    }
    Ok(())
}

/// A message-id without its angle brackets that we would send.
fn is_message_id(id: &[u8]) -> bool {
    !id.is_empty()
        && id.len() <= MAX_MESSAGE_ID_LEN
        && id
            .iter()
            .all(|&b| b.is_ascii_graphic() && b != b'<' && b != b'>')
}

/// Checks the message-id a 222 or 223 status line names against the one requested.
/// The id is the first word after the code, or the second when the first is the article
/// number; later words are free text. A reply without one (`222 body follows`, `223 0`)
/// passes. A named id must match byte for byte: two ids differing only in case are two
/// articles. A word that starts like an id but is not one we could have sent (`<`, `<>`,
/// `<a`, `<a><b>`) fails as [`Error::Protocol`], never as another article.
fn check_reply_id(line: &[u8], requested: &str) -> Result<(), Error> {
    let mut words = line
        .get(3..)
        .unwrap_or_default()
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty());
    let mut word = words.next();
    if word.is_some_and(|w| w.iter().all(u8::is_ascii_digit)) {
        word = words.next();
    }
    let Some(word) = word.filter(|w| w.first() == Some(&b'<')) else {
        return Ok(());
    };
    match word.strip_prefix(b"<").and_then(|w| w.strip_suffix(b">")) {
        Some(id) if is_message_id(id) => {
            if id == requested.as_bytes() {
                Ok(())
            } else {
                Err(Error::WrongArticle)
            }
        }
        _ => Err(Error::Protocol),
    }
}

fn is_terminator(line: &[u8]) -> bool {
    matches!(line, b".\r\n" | b".\n")
}

/// `(offset, len)` from `=ypart begin=… end=…` (one-based, inclusive).
fn parse_ypart(line: &[u8]) -> Option<(u64, usize)> {
    let begin = field::<u64>(line, b"begin")?;
    let end = field::<u64>(line, b"end")?;
    let len = end.checked_sub(begin)?.checked_add(1)?;
    Some((begin.checked_sub(1)?, usize::try_from(len).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinidysk_testkit::LoopbackServer;

    struct Dropped(Arc<AtomicBool>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_drained_line_that_keeps_trickling_in_is_not_given_up_on() {
        let link = Arc::new(Link::new());
        link.leave();
        // A byte every 500 ms for twice the drain limit, then the end of the line.
        let trickle = {
            let link = Arc::clone(&link);
            async move {
                for _ in 0..8 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    link.last_byte.store(now_ns(), Ordering::Relaxed);
                }
                Ok(())
            }
        };
        let started = Instant::now();
        bounded(&link, Duration::from_secs(10), trickle)
            .await
            .unwrap();
        assert!(started.elapsed() > DRAIN_STALL, "{:?}", started.elapsed());

        // A drained read that stays silent still gives up after the drain limit.
        let started = Instant::now();
        let silent = std::future::pending::<io::Result<()>>();
        let res = bounded(&link, Duration::from_secs(10), silent).await;
        assert!(matches!(res, Err(Error::Timeout)), "{res:?}");
        let waited = started.elapsed();
        assert!(
            waited >= DRAIN_STALL && waited < 2 * DRAIN_STALL,
            "{waited:?}"
        );

        // The read budget still caps a line that keeps trickling in.
        let started = Instant::now();
        let endless = {
            let link = Arc::clone(&link);
            async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    link.last_byte.store(now_ns(), Ordering::Relaxed);
                }
            }
        };
        let res: Result<(), Error> = bounded(&link, Duration::from_secs(3), endless).await;
        assert!(matches!(res, Err(Error::Timeout)), "{res:?}");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_connect_failing_at_the_proxy_never_counts_as_reaching_the_provider() {
        // `reached` limits the pool as if the provider turned a connect away.
        assert!(!Stage::Proxy.reached());
        assert!(!Stage::Tunnel.reached());
        assert!(Stage::Tls.reached());
        let fault = proxy_fault(Stage::Tunnel, Error::Timeout);
        assert!(
            matches!(fault, Error::Timeout),
            "the provider was slow: {fault:?}"
        );
        let fault = proxy_fault(Stage::Proxy, Error::Timeout);
        assert!(matches!(fault, Error::Proxy(_)), "{fault:?}");
    }

    #[tokio::test]
    async fn connect_addresses_skips_a_stalled_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = listener.local_addr().unwrap();
        let stalled: std::net::SocketAddr = "192.0.2.1:119".parse().unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_first = Arc::new(AtomicBool::new(false));
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_secs(1);

        let tcp = connect_addresses(&[stalled, good], deadline, |addr| {
            let guard = (addr == stalled).then(|| Dropped(Arc::clone(&dropped)));
            if addr == good {
                dropped_first.store(dropped.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            async move {
                if let Some(_guard) = guard {
                    std::future::pending::<()>().await;
                }
                TcpStream::connect(addr).await
            }
        })
        .await
        .unwrap();
        assert_eq!(tcp.peer_addr().unwrap(), good);
        assert!(
            dropped_first.load(Ordering::SeqCst),
            "the stalled attempt ended first"
        );
        // Half the budget went to the stalled address, not all of it.
        assert!(
            start.elapsed() < Duration::from_millis(900),
            "{:?}",
            start.elapsed()
        );

        // A single address keeps the whole budget.
        let tcp = connect_addresses(
            &[good],
            tokio::time::Instant::now() + Duration::from_secs(1),
            |addr| async move {
                tokio::time::sleep(Duration::from_millis(700)).await;
                TcpStream::connect(addr).await
            },
        )
        .await
        .unwrap();
        assert_eq!(tcp.peer_addr().unwrap(), good);
    }

    #[tokio::test]
    async fn login_preserves_bandwidth_debt_until_the_limiter_is_attached() {
        let server = LoopbackServer::start(Vec::new()).await.unwrap();
        let usage = Arc::new(Usage::default());
        let bandwidth = Arc::new(Bandwidth::new(Some(1)));
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            Some(Credentials {
                username: "user".into(),
                password: "pass".into(),
            }),
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage))
        .with_bandwidth(Arc::clone(&bandwidth));
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let debt = usage.used();
        assert!(debt > 0);
        assert_eq!(conn.stream.unpaid, debt);

        let mut payment = Box::pin(conn.pay());
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(payment.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        bandwidth.set_limit(None);
        payment.await;
        assert_eq!(conn.stream.unpaid, 0);
        assert_eq!(usage.used(), debt);
    }

    #[test]
    fn a_reply_id_is_checked_only_where_the_id_belongs() {
        let check = |line: &str| check_reply_id(line.as_bytes(), "a@test");
        // Named and matching, with or without the article number.
        assert!(check("222 0 <a@test> body follows\r\n").is_ok());
        assert!(check("223 <a@test>\r\n").is_ok());
        assert!(check("222 12\t<a@test>\r\n").is_ok());
        // Omitted: short replies pass, and free text after the id field is never read.
        assert!(check("222 body follows\r\n").is_ok());
        assert!(check("223 0\r\n").is_ok());
        assert!(check("222\r\n").is_ok());
        assert!(check("222 0 body follows <b@test>\r\n").is_ok());
        // Another article, including one differing only in case.
        assert!(matches!(
            check("223 0 <b@test>\r\n"),
            Err(Error::WrongArticle)
        ));
        assert!(matches!(
            check("222 <A@test>\r\n"),
            Err(Error::WrongArticle)
        ));
        // A damaged id where the server meant to send one.
        for line in [
            "222 0 <\r\n",
            "222 0 <>\r\n",
            "223 <a@test\r\n",
            "222 0 <a b>\r\n",
            "222 0 <a@test><b@test>\r\n",
            "223 0 <<a@test>>\r\n",
        ] {
            assert!(matches!(check(line), Err(Error::Protocol)), "{line:?}");
        }
    }

    #[tokio::test]
    async fn split_ypart_across_reads_decodes_without_oversized_preallocation() {
        const PART_LEN: usize = 786_432;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Plain ASCII byte whose +42 shift never collides with yEnc control/escape bytes.
        let payload = vec![b'A'; PART_LEN];
        let encoded = vec![b'A'.wrapping_add(42); PART_LEN];
        let crc = crc32(0, &payload);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"200 ready\r\n").await.unwrap();
            let mut req = [0u8; 128];
            let _ = sock.read(&mut req).await.unwrap();
            // Split right inside `=ypart `.
            sock.write_all(
                b"222 0 <split@test>\r\n=ybegin part=1 total=100 line=128 size=500000000 name=a.bin\r\n=yp",
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut rest = format!("art begin=1 end={PART_LEN}\r\n").into_bytes();
            for line in encoded.chunks(128) {
                rest.extend_from_slice(line);
                rest.extend_from_slice(b"\r\n");
            }
            rest.extend_from_slice(
                format!("=yend size={PART_LEN} part=1 pcrc32={crc:08x}\r\n.\r\n").as_bytes(),
            );
            sock.write_all(&rest).await.unwrap();
            sock.flush().await.unwrap();
        });
        let endpoint = Endpoint::new(
            "127.0.0.1",
            addr.port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let body = conn.body("split@test").await.unwrap();
        assert_eq!(body.data.as_ref(), payload.as_slice());
        assert_eq!(body.offset, 0);
        assert_eq!(body.announced, PART_LEN as u64);
        // The buffer must be sized to the part (+ slack), neither 32 MiB nor geometrically grown.
        let cap = body.data.try_into_mut().unwrap().capacity();
        assert_eq!(cap, PART_LEN + DECODE_SLACK);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn hung_up_does_not_consume_buffered_bytes_and_accounts_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let notice = b"400 idle timeout\r\n";
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"200 ready\r\n").await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            sock.write_all(notice).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        let usage = Arc::new(Usage::default());
        let endpoint = Endpoint::new(
            "127.0.0.1",
            addr.port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage));
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let after_greeting = usage.used();
        assert_eq!(conn.stream.unpaid, after_greeting);

        // `hung_up()` wakes on the unasked notice and accounts for it on receipt without
        // consuming the buffered bytes.
        conn.hung_up().await;
        assert_eq!(usage.used(), after_greeting + notice.len() as u64);
        assert_eq!(conn.stream.unpaid, after_greeting + notice.len() as u64);

        // Reading the notice consumes those exact buffered bytes without double-counting.
        let reason = conn.hang_up_reason().await;
        assert!(matches!(reason, Error::Status { code: 400, .. }));
        assert_eq!(usage.used(), after_greeting + notice.len() as u64);
        assert_eq!(conn.stream.unpaid, after_greeting + notice.len() as u64);
        server.await.unwrap();
    }

    #[test]
    fn reply_and_progress_timeouts_scale_with_endpoint_timeout() {
        assert_eq!(
            (
                reply_timeout_for(Duration::from_secs(1)),
                progress_grace_for(Duration::from_secs(1)),
            ),
            (Duration::from_secs(1), Duration::from_secs(1))
        );
        assert_eq!(
            (
                reply_timeout_for(Duration::from_secs(30)),
                progress_grace_for(Duration::from_secs(30)),
            ),
            (Duration::from_secs(10), Duration::from_secs(5))
        );
        assert_eq!(
            (
                reply_timeout_for(Duration::from_secs(60)),
                progress_grace_for(Duration::from_secs(60)),
            ),
            (Duration::from_secs(20), Duration::from_secs(10))
        );
    }

    #[tokio::test]
    async fn zombie_trickler_times_out_after_fast_initial_burst() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = stream.set_nodelay(true);
            let (read, mut write) = stream.into_split();
            write.write_all(b"200 ready\r\n").await.unwrap();
            let mut lines = BufReader::new(read);
            let mut line = String::new();
            lines.read_line(&mut line).await.unwrap();
            // Send a fast 32 KB initial burst, then trickle 32 bytes every 150 ms
            // (~213 B/s << MIN_BODY_BPS). The resetting window must still catch it.
            write
                .write_all(b"222 0 <trickle@test>\r\n=ybegin line=128 size=200000 name=t.bin\r\n")
                .await
                .unwrap();
            let burst = vec![b'a'; 32 * 1024];
            write.write_all(&burst).await.unwrap();
            write.flush().await.unwrap();
            let chunk = [b'a'; 32];
            for _ in 0..40 {
                tokio::time::sleep(Duration::from_millis(150)).await;
                if write.write_all(&chunk).await.is_err() || write.flush().await.is_err() {
                    break;
                }
            }
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_millis(600),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let started = Instant::now();
        let result = conn.body("trickle@test").await;
        assert!(
            matches!(result, Err(Error::Timeout)),
            "expected Timeout, got {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "mid-body trickler should time out soon after progress grace: {:?}",
            started.elapsed()
        );
        server.abort();
    }

    #[tokio::test]
    async fn small_article_arriving_after_progress_grace_is_not_discarded() {
        use infinidysk_testkit::Corpus;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let corpus = Corpus::generate(1025, 1, 256);
        let wire = corpus.articles[0].wire.clone();
        let id = corpus.articles[0].message_id.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn({
            let id = id.clone();
            async move {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = stream.set_nodelay(true);
                let (read, mut write) = stream.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                let mut lines = BufReader::new(read);
                let mut line = String::new();
                lines.read_line(&mut line).await.unwrap();
                let ypart = wire.windows(7).position(|w| w == b"=ypart ").unwrap();
                let data_start =
                    ypart + wire[ypart..].iter().position(|&b| b == b'\n').unwrap() + 1;
                write
                    .write_all(format!("222 0 <{id}>\r\n").as_bytes())
                    .await
                    .unwrap();
                write.write_all(&wire[..data_start + 16]).await.unwrap();
                write.flush().await.unwrap();
                // Two tracked waits, each under the 500 ms timeout and the progress
                // grace, add up past the 500 ms grace; the last piece ends the article.
                let cuts = [data_start + 16, data_start + 32, wire.len()];
                for piece in cuts.windows(2) {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    write.write_all(&wire[piece[0]..piece[1]]).await.unwrap();
                    write.flush().await.unwrap();
                }
            }
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_millis(500),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let body = conn
            .body(&id)
            .await
            .expect("completed small article must not be discarded");
        assert_eq!(body.data.as_ref(), corpus.data.as_slice());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn closing_with_buffered_pipelined_reply_charges_all_received_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let greeting = b"200 ready\r\n";
        let reply1 = b"223 0 <a@test> ok\r\n";
        let reply2 = b"223 0 <b@test> ok\r\n";
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(greeting).await.unwrap();
            sock.flush().await.unwrap();
            let mut req = [0u8; 128];
            let mut got = 0;
            while got < b"STAT <a@test>\r\nSTAT <b@test>\r\n".len() {
                let n = sock.read(&mut req[got..]).await.unwrap();
                if n == 0 {
                    break;
                }
                got += n;
            }
            // Send both pipelined replies in one write so the second sits in the read buffer.
            let mut both = Vec::with_capacity(reply1.len() + reply2.len());
            both.extend_from_slice(reply1);
            both.extend_from_slice(reply2);
            sock.write_all(&both).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        let usage = Arc::new(Usage::default());
        let endpoint = Endpoint::new(
            "127.0.0.1",
            addr.port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage));
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        conn.send_stat("a@test").unwrap();
        conn.send_stat("b@test").unwrap();
        conn.flush().await.unwrap();
        conn.read_stat().await.unwrap();
        // Close with the second STAT reply still buffered unread.
        drop(conn);
        let expected = (greeting.len() + reply1.len() + reply2.len()) as u64;
        assert_eq!(usage.used(), expected);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn closing_tls_with_large_buffered_pipelined_reply_charges_all_received_bytes() {
        use infinidysk_testkit::Corpus;

        let corpus = Corpus::generate(1025, 1, 12 * 1024);
        let id = corpus.articles[0].message_id.clone();
        let wire_len = corpus.articles[0].wire.len() as u64;
        assert!(wire_len > 8 * 1024);
        let server = LoopbackServer::start_tls(corpus.articles).await.unwrap();
        let usage = Arc::new(Usage::default());
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage));
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let after_greeting = usage.used();
        conn.send_stat(&id).unwrap();
        conn.send_body(&id).unwrap();
        conn.flush().await.unwrap();
        // Let both the STAT reply and the >12 KiB TLS BODY record arrive in the socket
        // buffer so the 128 KiB ciphertext BufReader pulls both in before STAT is parsed.
        tokio::time::sleep(Duration::from_millis(50)).await;
        conn.read_stat().await.unwrap();
        let after_stat = usage.used();
        assert!(after_stat > after_greeting);
        drop(conn);
        assert!(
            usage.used() >= after_greeting + wire_len,
            "buffered TLS BODY record ({wire_len} B) must be accounted on close: got {} after_greeting={after_greeting} after_stat={after_stat}",
            usage.used()
        );
    }

    #[tokio::test]
    async fn closing_tls_charges_buffered_records_past_the_plaintext_limit() {
        use infinidysk_testkit::Corpus;

        // Far more than rustls's 16 KiB plaintext limit, but within one `BufReader` fill.
        let corpus = Corpus::generate(1025, 1, 64 * 1024);
        let id = corpus.articles[0].message_id.clone();
        let wire_len = corpus.articles[0].wire.len();
        let server = LoopbackServer::start_tls(corpus.articles).await.unwrap();
        let usage = Arc::new(Usage::default());
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage));
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let after_greeting = usage.used();
        conn.send_stat(&id).unwrap();
        conn.send_body(&id).unwrap();
        // Follow with a second STAT so complete TLS records past the whole BODY are
        // unambiguous in the socket peek buffer.
        conn.send_stat(&id).unwrap();
        conn.flush().await.unwrap();
        let stat_len = format!("223 0 <{id}>\r\n").len();
        let body_status_len = format!("222 0 <{id}>\r\n").len();
        let expected_plain = stat_len + body_status_len + wire_len + stat_len;
        // Wait until complete TLS records covering STAT + full BODY + trailing STAT are
        // in the socket, so reading the first STAT pulls the entire BODY ciphertext into
        // the `BufReader`.
        let Either::Right(tls) = &conn.stream.inner else {
            panic!("expected a TLS stream");
        };
        let complete_tls_plaintext = |buf: &[u8]| -> usize {
            let mut off = 0;
            let mut plain = 0;
            while buf.len() - off >= 5 {
                let len = usize::from(u16::from_be_bytes([buf[off + 3], buf[off + 4]]));
                if buf.len() - off < 5 + len {
                    break;
                }
                // TLS 1.3 record payload = plaintext + 1-byte content type + 16-byte AEAD tag.
                plain += len.saturating_sub(17);
                off += 5 + len;
            }
            plain
        };
        let mut peek = vec![0u8; READ_BUFFER_LEN];
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let n = tls.get_ref().0.get_ref().peek(&mut peek).await.unwrap();
                if complete_tls_plaintext(&peek[..n]) >= expected_plain {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("complete STAT and BODY TLS records reach the socket");
        conn.read_stat().await.unwrap();
        drop(conn);
        assert!(
            usage.used() >= after_greeting + (stat_len + body_status_len + wire_len) as u64,
            "buffered TLS BODY ({wire_len} B) must be charged on close: got {} after_greeting={after_greeting}",
            usage.used()
        );
    }

    #[tokio::test]
    async fn malformed_buffered_tls_record_fails_next_read_immediately() {
        let server = LoopbackServer::start_tls(Vec::new()).await.unwrap();
        let backend_addr = server.addr();
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_listener.local_addr().unwrap();
        let (inject_tx, inject_rx) = tokio::sync::oneshot::channel::<()>();
        let relay = tokio::spawn(async move {
            let (client_sock, _) = relay_listener.accept().await.unwrap();
            let backend_sock = TcpStream::connect(backend_addr).await.unwrap();
            let (mut c_read, mut c_write) = client_sock.into_split();
            let (mut b_read, mut b_write) = backend_sock.into_split();
            let c2b = tokio::spawn(async move {
                let _ = tokio::io::copy(&mut c_read, &mut b_write).await;
            });
            let mut buf = [0u8; 4096];
            let mut inject = inject_rx;
            loop {
                tokio::select! {
                    _ = &mut inject => break,
                    res = b_read.read(&mut buf) => match res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if c_write.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
            // Write a syntactically framed TLS record with corrupted ciphertext and hold
            // the socket open silently so any socket wait would time out.
            let mut bad = vec![0x17, 0x03, 0x03, 0x00, 0x20];
            bad.extend_from_slice(&[0xde; 32]);
            let _ = c_write.write_all(&bad).await;
            let _ = c_write.flush().await;
            tokio::time::sleep(Duration::from_secs(10)).await;
            c2b.abort();
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            relay_addr.port(),
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let _ = inject_tx.send(());

        // Pull the malformed TLS record into the ciphertext `BufReader` below TLS.
        let Either::Right(tls) = &mut conn.stream.inner else {
            panic!("expected a TLS stream");
        };
        let mut peek = [0u8; 64];
        tokio::time::timeout(Duration::from_secs(2), async {
            while tls.get_ref().0.get_ref().peek(&mut peek).await.unwrap() < 37 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("malformed TLS record arrives at socket");
        let n = tls.get_mut().0.fill_buf().await.unwrap().len();
        assert!(n >= 37);

        // `is_buffer_empty()` consumes the malformed record and retains the TLS error.
        assert!(!conn.stream.is_buffer_empty());
        assert!(conn.stream.tls_error.is_some());

        // The next live read must surface the TLS error immediately without waiting on
        // the silent socket.
        let result = tokio::time::timeout(Duration::from_millis(200), conn.stream.fill_buf())
            .await
            .expect("retained TLS error must surface without waiting for socket timeout");
        let err = result.expect_err("malformed TLS record must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        relay.abort();
        let _ = relay.await;
    }

    /// Connects over TLS, asks for one 32 KiB BODY and pulls its ciphertext into the
    /// `BufReader` without letting rustls see any of it. Returns the connection and the
    /// length of the first TLS record at the front of the `BufReader`.
    async fn tls_body_in_tcp_buffer() -> (LoopbackServer, Connection, usize) {
        use infinidysk_testkit::Corpus;

        let corpus = Corpus::generate(1025, 1, 32 * 1024);
        let id = corpus.articles[0].message_id.clone();
        let wire_len = corpus.articles[0].wire.len();
        let server = LoopbackServer::start_tls(corpus.articles).await.unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        conn.send_body(&id).unwrap();
        conn.flush().await.unwrap();
        let Either::Right(tls) = &mut conn.stream.inner else {
            panic!("expected a TLS stream");
        };
        let (buf_tcp, rustls_conn) = tls.get_mut();
        assert_eq!(buf_tcp.buffer().len(), 0);
        assert!(io::BufRead::fill_buf(&mut rustls_conn.reader()).is_err());
        // Wait until the socket holds at least the reply's plaintext length in
        // ciphertext, so one `BufReader` fill takes several whole TLS records.
        let mut peek = vec![0u8; READ_BUFFER_LEN];
        tokio::time::timeout(Duration::from_secs(5), async {
            while buf_tcp.get_ref().peek(&mut peek).await.unwrap() < wire_len {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("BODY reply reaches the socket");
        let buffered = buf_tcp.fill_buf().await.unwrap();
        assert!(buffered.len() >= wire_len);
        let first = 5 + usize::from(u16::from_be_bytes([buffered[3], buffered[4]]));
        assert!(buffered.len() > first);
        (server, conn, first)
    }

    #[tokio::test]
    async fn tls_queued_plaintext_is_not_treated_as_empty_buffer() {
        let (_server, mut conn, first) = tls_body_in_tcp_buffer().await;
        let Either::Right(tls) = &mut conn.stream.inner else {
            unreachable!();
        };
        let (buf_tcp, rustls_conn) = tls.get_mut();
        // Decrypt the first record and leave its plaintext queued in rustls; drop the
        // rest of the ciphertext so only the queued plaintext is left.
        let mut record = &buf_tcp.buffer()[..first];
        assert_eq!(rustls_conn.read_tls(&mut record).unwrap(), first);
        rustls_conn.process_new_packets().unwrap();
        let rest = buf_tcp.buffer().len();
        Pin::new(&mut *buf_tcp).consume(rest);
        assert_ne!(
            io::BufRead::fill_buf(&mut rustls_conn.reader())
                .unwrap()
                .len(),
            0
        );
        assert_eq!(conn.stream.accounted, 0);
        assert!(!conn.stream.is_buffer_empty());
    }

    #[tokio::test]
    async fn tls_record_split_between_rustls_and_tcp_buffer_is_not_treated_as_empty() {
        let (_server, mut conn, first) = tls_body_in_tcp_buffer().await;
        let Either::Right(tls) = &mut conn.stream.inner else {
            unreachable!();
        };
        let (buf_tcp, rustls_conn) = tls.get_mut();
        // Hand rustls only the start of the first record; its continuation stays in the
        // `BufReader`, where it does not begin with a record header. Split where the
        // continuation, read as a header, announces more bytes than are buffered, so a
        // header check would call the buffer empty.
        let buffered = buf_tcp.buffer();
        let split = (1..first - 5)
            .find(|&at| {
                let rest = &buffered[at..];
                5 + usize::from(u16::from_be_bytes([rest[3], rest[4]])) > rest.len()
            })
            .expect("some split point misreads as an incomplete record");
        let mut head = &buf_tcp.buffer()[..split];
        assert_eq!(rustls_conn.read_tls(&mut head).unwrap(), split);
        Pin::new(&mut *buf_tcp).consume(split);
        rustls_conn.process_new_packets().unwrap();
        assert!(io::BufRead::fill_buf(&mut rustls_conn.reader()).is_err());
        assert_eq!(conn.stream.accounted, 0);
        assert!(!conn.stream.is_buffer_empty());
    }

    #[tokio::test]
    async fn small_article_with_split_trailer_is_not_discarded() {
        use infinidysk_testkit::Corpus;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let corpus = Corpus::generate(1025, 1, 256);
        let wire = corpus.articles[0].wire.clone();
        let id = corpus.articles[0].message_id.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn({
            let id = id.clone();
            async move {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = stream.set_nodelay(true);
                let (read, mut write) = stream.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                let mut lines = BufReader::new(read);
                let mut line = String::new();
                lines.read_line(&mut line).await.unwrap();
                let ypart = wire.windows(7).position(|w| w == b"=ypart ").unwrap();
                let data_start =
                    ypart + wire[ypart..].iter().position(|&b| b == b'\n').unwrap() + 1;
                let yend = wire.windows(6).position(|w| w == b"=yend ").unwrap();
                write
                    .write_all(format!("222 0 <{id}>\r\n").as_bytes())
                    .await
                    .unwrap();
                write.write_all(&wire[..data_start + 16]).await.unwrap();
                write.flush().await.unwrap();
                // Two tracked waits under the 500 ms timeout add up past the 500 ms grace,
                // ending right after the full announced payload while `=yend` arrives next.
                for piece in [data_start + 16, data_start + 32, yend].windows(2) {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    write.write_all(&wire[piece[0]..piece[1]]).await.unwrap();
                    write.flush().await.unwrap();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
                write.write_all(&wire[yend..]).await.unwrap();
                write.flush().await.unwrap();
            }
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_millis(500),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let body = conn
            .body(&id)
            .await
            .expect("completed payload awaiting split trailer must not be discarded");
        assert_eq!(body.data.as_ref(), corpus.data.as_slice());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn small_article_with_overstated_header_and_split_trailer_is_not_discarded() {
        use infinidysk_testkit::Corpus;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let corpus = Corpus::generate(1025, 1, 256);
        let original = &corpus.articles[0].wire;
        let ypart = original.windows(7).position(|w| w == b"=ypart ").unwrap();
        let header_end = ypart + original[ypart..].iter().position(|&b| b == b'\n').unwrap() + 1;
        // Overstate both `=ybegin size=` and `=ypart end=` to 1024 in the ASCII header
        // while keeping the binary yEnc payload and valid `=yend` CRC intact.
        let header = std::str::from_utf8(&original[..header_end])
            .unwrap()
            .replacen("size=256", "size=1024", 1)
            .replacen("end=256", "end=1024", 1);
        let mut wire = header.into_bytes();
        wire.extend_from_slice(&original[header_end..]);
        let id = corpus.articles[0].message_id.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn({
            let id = id.clone();
            async move {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = stream.set_nodelay(true);
                let (read, mut write) = stream.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                let mut lines = BufReader::new(read);
                let mut line = String::new();
                lines.read_line(&mut line).await.unwrap();
                let ypart = wire.windows(7).position(|w| w == b"=ypart ").unwrap();
                let data_start =
                    ypart + wire[ypart..].iter().position(|&b| b == b'\n').unwrap() + 1;
                let yend = wire.windows(6).position(|w| w == b"=yend ").unwrap();
                write
                    .write_all(format!("222 0 <{id}>\r\n").as_bytes())
                    .await
                    .unwrap();
                write.write_all(&wire[..data_start + 16]).await.unwrap();
                write.flush().await.unwrap();
                for piece in [data_start + 16, data_start + 32, yend].windows(2) {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    write.write_all(&wire[piece[0]..piece[1]]).await.unwrap();
                    write.flush().await.unwrap();
                }
                // Fragment `=yend` between `=` and `y`: the first read returns `None`
                // with an empty buffer; the bounded trailer allowance lets `yend` arrive.
                tokio::time::sleep(Duration::from_millis(10)).await;
                write.write_all(&wire[yend..=yend]).await.unwrap();
                write.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                write.write_all(&wire[yend + 1..]).await.unwrap();
                write.flush().await.unwrap();
            }
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_millis(500),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let body = conn
            .body(&id)
            .await
            .expect("overstated-header payload awaiting fragmented trailer must not be discarded");
        assert_eq!(body.data.as_ref(), corpus.data.as_slice());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn endless_preamble_before_ybegin_times_out_within_reply_budget() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = stream.set_nodelay(true);
            let (read, mut write) = stream.into_split();
            write.write_all(b"200 ready\r\n").await.unwrap();
            let mut lines = BufReader::new(read);
            let mut line = String::new();
            lines.read_line(&mut line).await.unwrap();
            write.write_all(b"222 0 <preamble@test>\r\n").await.unwrap();
            write.flush().await.unwrap();
            // Send complete preamble lines every 120 ms (each well under the 400 ms
            // endpoint timeout) without ever sending `=ybegin`.
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(120)).await;
                if write.write_all(b"preamble line\r\n").await.is_err()
                    || write.flush().await.is_err()
                {
                    break;
                }
            }
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_millis(400),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let started = Instant::now();
        let result = conn.body("preamble@test").await;
        assert!(
            matches!(result, Err(Error::Timeout)),
            "expected Timeout, got {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "preamble loop must time out within shared reply budget: {:?}",
            started.elapsed()
        );
        server.abort();
    }

    #[tokio::test]
    async fn buffered_escaped_article_is_not_a_stall() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        // Every byte of 214 encodes as an escape pair, so the wire is about twice the
        // announced size and one decode fills the buffer before the input runs out.
        let data = vec![214u8; 1024];
        let article = infinidysk_testkit::post("escaped", "e.bin", &data, data.len()).remove(0);
        let wire = article.wire;
        let id = article.message_id;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn({
            let id = id.clone();
            async move {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = stream.set_nodelay(true);
                let (read, mut write) = stream.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                let mut lines = BufReader::new(read);
                let mut line = String::new();
                lines.read_line(&mut line).await.unwrap();
                let ypart = wire.windows(7).position(|w| w == b"=ypart ").unwrap();
                let data_start =
                    ypart + wire[ypart..].iter().position(|&b| b == b'\n').unwrap() + 1;
                write
                    .write_all(format!("222 0 <{id}>\r\n").as_bytes())
                    .await
                    .unwrap();
                write.write_all(&wire[..data_start + 128]).await.unwrap();
                write.flush().await.unwrap();
                // Two waits under the 1 s timeout add up past the 1 s progress grace;
                // the last piece is the rest of the article in one read.
                tokio::time::sleep(Duration::from_millis(650)).await;
                write
                    .write_all(&wire[data_start + 128..data_start + 192])
                    .await
                    .unwrap();
                write.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(650)).await;
                write.write_all(&wire[data_start + 192..]).await.unwrap();
                write.flush().await.unwrap();
            }
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(1),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let body = conn
            .body(&id)
            .await
            .expect("an article already received must not be a stall");
        assert_eq!(body.data.as_ref(), data.as_slice());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn bandwidth_paced_connection_survives_progress_guard() {
        use infinidysk_testkit::Corpus;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        // 1 KB article delivered in 256 B pieces spaced 25 ms apart (~10 KB/s server rate,
        // well above MIN_BODY_BPS = 500 B/s) so `fill_timed` loops with an empty buffer and
        // sleeps inside `pay()` under a 300 B/s Bandwidth cap (below MIN_BODY_BPS).
        let corpus = Corpus::generate(1025, 1, 1000);
        let wire = corpus.articles[0].wire.clone();
        let id = corpus.articles[0].message_id.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn({
            let id = id.clone();
            async move {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = stream.set_nodelay(true);
                let (read, mut write) = stream.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                let mut lines = BufReader::new(read);
                let mut line = String::new();
                lines.read_line(&mut line).await.unwrap();
                write
                    .write_all(format!("222 0 <{id}>\r\n").as_bytes())
                    .await
                    .unwrap();
                for piece in wire.chunks(256) {
                    write.write_all(piece).await.unwrap();
                    write.flush().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
        });

        let bandwidth = Arc::new(Bandwidth::new(Some(300)));
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_millis(500),
        )
        .unwrap()
        .with_bandwidth(bandwidth);
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let started = Instant::now();
        let body = conn
            .body(&id)
            .await
            .expect("bandwidth pacing must not trip progress guard");
        assert_eq!(body.data.as_ref(), corpus.data.as_slice());
        assert!(
            started.elapsed() >= Duration::from_secs(2),
            "transfer should actually be paced by Bandwidth: {:?}",
            started.elapsed()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn suspected_stalled_tracks_active_silence_and_excludes_bandwidth_pacing() {
        let link = Link::new();
        let threshold = Duration::from_millis(100);

        tokio::time::sleep(Duration::from_millis(130)).await;
        assert!(
            !link.is_suspected_stalled(threshold),
            "idle connections are never suspected stalled"
        );

        link.last_byte.store(now_ns(), Ordering::Relaxed);
        link.set(Phase::Reply);
        assert!(!link.is_suspected_stalled(threshold));
        tokio::time::sleep(Duration::from_millis(60)).await;
        link.last_byte.store(now_ns(), Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !link.is_suspected_stalled(threshold),
            "status-line fragments keep a reply healthy"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            link.is_suspected_stalled(threshold),
            "silent reply past threshold is suspected stalled"
        );

        link.set(Phase::Transfer);
        assert!(!link.is_suspected_stalled(threshold));
        tokio::time::sleep(Duration::from_millis(30)).await;
        link.last_byte.store(now_ns(), Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !link.is_suspected_stalled(threshold),
            "recent bytes keep an active transfer healthy"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            link.is_suspected_stalled(threshold),
            "silent transfer past threshold is suspected stalled"
        );

        link.set(Phase::Draining);
        assert!(!link.is_suspected_stalled(threshold));
        tokio::time::sleep(Duration::from_millis(130)).await;
        assert!(
            link.is_suspected_stalled(threshold),
            "silent draining connection past threshold is suspected stalled"
        );

        // Simulate local bandwidth pacing pausing a transfer and then resuming it with
        // the original phase start stamp intact.
        link.set(Phase::Transfer);
        let (phase, since) = (link.phase(), link.since.load(Ordering::Relaxed));
        link.set(Phase::Bandwidth);
        tokio::time::sleep(Duration::from_millis(130)).await;
        assert!(
            !link.is_suspected_stalled(threshold),
            "bandwidth pacing is not a stall"
        );
        link.since.store(since, Ordering::Relaxed);
        link.resumed.store(now_ns(), Ordering::Relaxed);
        link.phase.store(phase as u8, Ordering::Release);
        assert!(
            !link.is_suspected_stalled(threshold),
            "resuming from bandwidth pacing must not immediately look stalled"
        );
        tokio::time::sleep(Duration::from_millis(130)).await;
        assert!(
            link.is_suspected_stalled(threshold),
            "silence after resuming from bandwidth pacing is still detected"
        );
    }

    #[tokio::test]
    async fn bounded_does_not_double_poll_pending_read() {
        use std::sync::atomic::AtomicUsize;

        struct CountingRead {
            polls: Arc<AtomicUsize>,
            rx: tokio::sync::oneshot::Receiver<io::Result<usize>>,
        }

        impl Future for CountingRead {
            type Output = io::Result<usize>;

            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                self.polls.fetch_add(1, Ordering::SeqCst);
                match Pin::new(&mut self.rx).poll(cx) {
                    Poll::Ready(Ok(res)) => Poll::Ready(res),
                    Poll::Ready(Err(_)) => Poll::Ready(Err(io::Error::other("closed"))),
                    Poll::Pending => Poll::Pending,
                }
            }
        }

        let link = Link::new();
        let polls = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let read = CountingRead {
            polls: Arc::clone(&polls),
            rx,
        };
        let mut fut = std::pin::pin!(bounded(&link, Duration::from_secs(5), read));
        std::future::poll_fn(|cx| {
            assert!(fut.as_mut().poll(cx).is_pending(), "read is still pending");
            Poll::Ready(())
        })
        .await;
        assert_eq!(
            polls.load(Ordering::SeqCst),
            1,
            "bounded must not poll a pending read a second time before yielding"
        );

        tx.send(Ok(42)).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(1), fut)
            .await
            .expect("bounded completes once the read becomes ready")
            .unwrap();
        assert_eq!(got, 42);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn decrypt_buffered_tls_stops_once_plaintext_is_ready() {
        let (_server, mut conn, first) = tls_body_in_tcp_buffer().await;
        let total_before = {
            let Either::Right(tls) = &mut conn.stream.inner else {
                unreachable!();
            };
            tls.get_mut().0.buffer().len()
        };
        assert!(total_before > first);

        conn.stream.decrypt_buffered_tls().unwrap();

        let (remaining, plaintext_len) = {
            let Either::Right(tls) = &mut conn.stream.inner else {
                unreachable!();
            };
            let (buf_tcp, rustls_conn) = tls.get_mut();
            let remaining = buf_tcp.buffer().len();
            let plaintext_len = io::BufRead::fill_buf(&mut rustls_conn.reader())
                .unwrap()
                .len();
            (remaining, plaintext_len)
        };
        assert!(plaintext_len > 0);
        let consumed = total_before - remaining;
        assert!(
            consumed < 16 * 1024 && plaintext_len < 16 * 1024,
            "decrypt_buffered_tls should stop as soon as plaintext is ready (consumed={consumed}, plaintext={plaintext_len}) instead of filling rustls's 16 KiB plaintext buffer"
        );
    }
}
