use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use infinidysk_core::wait::{Wait, age, now_ns};
use rustls::ClientConfig;
use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::ServerName;
#[cfg(not(turmoil))]
use socket2::{SockRef, TcpKeepalive};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::article::{Body, DecodingBuffer, Expect};
use crate::bandwidth::Lane;
#[cfg(test)]
use crate::framing::DECODE_SLACK;
pub(crate) use crate::framing::validate_message_id;
use crate::framing::{
    BodyFramer, FrameStep, MAX_LINE_LEN, Refusal, WaitKind, check_reply_id, clean_reply,
    greeting_reply, login_reply, parse_status,
};
use crate::pool::Pipeline;
use crate::sim::{Instant, TcpStream};
use crate::socks::{self, Proxy};
use crate::transport::{DrainOutcome, Metered};
use crate::{Bandwidth, Credentials, Error, Usage, Workload, resolve, tls};

/// Socket read buffer; large enough that one TLS record batch fits per fill.
pub(crate) const READ_BUFFER_LEN: usize = 128 * 1024;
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
    /// Still draining earlier replies, but no longer eligible for dispatch.
    pub(crate) write_broken: AtomicBool,
    /// Commands sent behind other replies fail while those still arrive.
    #[cfg(test)]
    pub(crate) fail_followers: AtomicBool,
    /// Nanoseconds until the replies it was asked for have arrived, as its worker last
    /// estimated. `0` when it owes none or has not counted its last fetch yet.
    backlog: AtomicU64,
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
    /// Its replies count for a diagnostic lease: production work sent to it waits
    /// until they are read.
    diagnostic: AtomicBool,
    /// Production work waits behind those replies, so they pay the download limit in
    /// turn instead of yielding to other readers.
    wanted: AtomicBool,
    /// Wakes a yielding reader waiting in [`Bandwidth::take`] when `wanted` is set.
    promoted: Notify,
    /// Wire silence of diagnostic reads, from [`watch`](Self::watch) on.
    quiet: Mutex<Quiet>,
}

/// Wire silence of a connection's diagnostic reads: the gaps between arriving bytes
/// while a reply is being read, not counting local bandwidth pacing.
#[derive(Default)]
struct Quiet {
    /// When the socket first returned Pending, clipped to the measurement window.
    pending: Option<u64>,
    /// Nanoseconds of silence that count as a stall.
    stall: u64,
    /// Longest silence that ended, in nanoseconds.
    longest: u64,
    /// Silences of at least `stall` that ended.
    stalls: u32,
}

/// Wire silence of one connection since [`Diagnostic::watch`](crate::Diagnostic::watch):
/// the longest time it went without receiving a byte while it was reading a reply, and
/// how many such silences reached the stall threshold. Local bandwidth pacing, decode
/// work and time without a request are not silence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Silence {
    /// Longest silence, the one still going on included.
    pub longest: Duration,
    /// Silences of at least the stall threshold, the one still going on included.
    pub stalls: u32,
}

impl Link {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            phase: AtomicU8::new(Phase::Idle as u8),
            write_broken: AtomicBool::new(false),
            #[cfg(test)]
            fail_followers: AtomicBool::new(false),
            backlog: AtomicU64::new(0),
            since: AtomicU64::new(now_ns()),
            last_byte: AtomicU64::new(0),
            resumed: AtomicU64::new(0),
            left: AtomicBool::new(false),
            drain_cut: AtomicBool::new(false),
            leaving: Notify::new(),
            diagnostic: AtomicBool::new(false),
            wanted: AtomicBool::new(false),
            promoted: Notify::new(),
            quiet: Mutex::default(),
        }
    }

    /// Start a new window. A read pending at the boundary counts from now on.
    pub(crate) fn watch(&self, stall: Duration) {
        let mut quiet = self.quiet.lock().unwrap_or_else(PoisonError::into_inner);
        *quiet = Quiet {
            pending: quiet.pending.map(|_| now_ns()),
            stall: u64::try_from(stall.as_nanos()).unwrap_or(u64::MAX),
            ..Quiet::default()
        };
    }

    /// Only a pending TCP read waits for the provider. Buffered reads, decoding
    /// and local pacing happen between waits, even during the transfer phase.
    pub(crate) fn socket_wait(&self, pending: bool, now: u64) {
        let mut quiet = self.quiet.lock().unwrap_or_else(PoisonError::into_inner);
        if pending {
            quiet.pending.get_or_insert(now);
        } else if let Some(start) = quiet.pending.take() {
            let gap = now.saturating_sub(start);
            quiet.longest = quiet.longest.max(gap);
            quiet.stalls += u32::from(gap >= quiet.stall);
        }
    }

    pub(crate) fn record_byte(&self, now: u64) {
        self.last_byte.store(now, Ordering::Relaxed);
    }

    /// Count a pending wait once, in the same snapshot as the completed waits.
    pub(crate) fn silence(&self, now: u64) -> Silence {
        let quiet = self.quiet.lock().unwrap_or_else(PoisonError::into_inner);
        if quiet.stall == 0 {
            return Silence::default();
        }
        let ongoing = quiet.pending.map_or(0, |start| now.saturating_sub(start));
        Silence {
            longest: Duration::from_nanos(quiet.longest.max(ongoing)),
            stalls: quiet.stalls + u32::from(ongoing >= quiet.stall),
        }
    }

    /// Its next replies count for a diagnostic lease, or for production again.
    fn count_for(&self, diagnostic: bool) {
        self.diagnostic.store(diagnostic, Ordering::Relaxed);
        self.wanted.store(false, Ordering::Relaxed);
    }

    /// Whether its replies count for a diagnostic lease, so production work sent to it
    /// would wait until they are read.
    pub(crate) fn is_diagnostic(&self) -> bool {
        self.diagnostic.load(Ordering::Relaxed)
    }

    /// Production work was sent behind its diagnostic replies: they stop yielding the
    /// download limit to other readers. Until the connection counts for another owner.
    pub(crate) fn want(&self) {
        self.wanted.store(true, Ordering::Relaxed);
        self.promoted.notify_waiters();
    }

    /// Bytes of an abandoned diagnostic reply that no production work waits behind
    /// pay the download limit behind other readers.
    fn yields(&self) -> bool {
        self.diagnostic.load(Ordering::Relaxed)
            && self.left.load(Ordering::Relaxed)
            && !self.wanted.load(Ordering::Relaxed)
    }

    pub(crate) fn set_backlog(&self, time: Duration) {
        let nanos = u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
        self.backlog.store(nanos, Ordering::Relaxed);
    }

    /// When a command sent now could be answered at the earliest, in nanoseconds.
    pub(crate) fn backlog(&self) -> u64 {
        self.backlog.load(Ordering::Relaxed)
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
pub(crate) enum Sink {
    Owned(DecodingBuffer),
    Shared(Arc<Streamed>),
}

impl Sink {
    /// Runs `f` on the decode buffer, under the lock once shared. `f` must not wait.
    pub(crate) fn with<R>(&mut self, f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
        match self {
            Self::Owned(data) => data.with(f),
            Self::Shared(streamed) => streamed.lock().filling.with(f),
        }
    }

    /// Publishes the first `len` bytes and returns the shared body to send.
    pub(crate) fn publish(&mut self, len: usize) -> Arc<Streamed> {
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
    pub(crate) fn finish(self) -> Bytes {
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
    tls: Option<(Arc<ClientConfig>, ServerName<'static>)>,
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

    /// Whether this endpoint currently enforces a download speed limit.
    pub(crate) fn is_bandwidth_limited(&self) -> bool {
        self.bandwidth.as_deref().is_some_and(Bandwidth::is_limited)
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
                Some((Arc::new(config), name))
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
    /// The endpoint's [`Usage`]; replies read for another meter go back to it.
    base_usage: Option<Arc<Usage>>,
    /// Replies are read without paying the download limit, and their bytes are
    /// forgiven, not billed to the next read.
    uncapped: bool,
}

/// Where the last body read spent its time.
#[derive(Clone, Copy, Debug, Default)]
pub struct Timing {
    /// Spent decoding yEnc and checking the CRC.
    pub decode: Duration,
    /// Spent waiting on the socket for reply bytes after the status line: local
    /// bandwidth pacing and decode work excluded, bytes already buffered free.
    pub body_wait: Duration,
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

    /// NNTP bytes the reader consumed so far; the difference across one reply is its
    /// exact wire size.
    pub(crate) const fn consumed(&self) -> u64 {
        self.stream.consumed
    }

    /// Counts the next replies into `meter` (which must count into the endpoint's own
    /// usage, as [`Usage::within`] does) or, with `None`, the endpoint's usage again;
    /// with `uncapped`, reads them without paying the download limit. Bytes already
    /// read under the limit are paid first; bytes read uncapped are never billed to a
    /// later read. Call only between replies of different owners.
    pub(crate) async fn attribute(&mut self, meter: Option<&Arc<Usage>>, uncapped: bool) {
        if uncapped && !self.uncapped {
            self.pay().await;
        }
        if self.uncapped && !uncapped {
            self.stream.unpaid = 0;
        }
        self.uncapped = uncapped;
        self.stream.link.count_for(meter.is_some());
        self.stream.usage = meter.cloned().or_else(|| self.base_usage.clone());
    }

    /// Starts reading the reply to the oldest request: `wait` hears of its progress,
    /// `left` says its caller already left, `watch` measures its wire silence (a
    /// diagnostic's reply), and `progress` records metered wire bytes consumed for it.
    /// Until [`served`](Self::served).
    pub(crate) fn serve(
        &mut self,
        wait: Option<Arc<Wait>>,
        left: bool,
        watch: bool,
        progress: Option<Arc<AtomicU64>>,
    ) {
        let tcp = &mut self.stream.tcp;
        tcp.wait.clone_from(&wait);
        if tcp.watch && !watch {
            // A timeout can end a reply while its socket read is still pending.
            tcp.link.socket_wait(false, now_ns());
        }
        tcp.watch = watch;
        self.stream.wait = wait;
        self.stream.diag_base = self.stream.consumed;
        self.stream.diag_progress = progress;
        self.stream.link.left.store(left, Ordering::Relaxed);
        self.stream.link.drain_cut.store(false, Ordering::Relaxed);
    }

    /// Ends [`serve`](Self::serve) and takes this reply's timing, so a failure
    /// before the next read cannot inherit it. The flag marks a [`DRAIN_STALL`] cut.
    pub(crate) fn served(&mut self) -> (bool, Timing) {
        let drain_cut = self.stream.link.drain_cut.load(Ordering::Relaxed);
        self.serve(None, false, false, None);
        (drain_cut, std::mem::take(&mut self.timing))
    }

    /// Detaches the underlying TCP socket from the current Tokio reactor so the
    /// connection can move to another NNTP I/O shard without dropping TLS or buffered bytes.
    pub(crate) fn detach_tcp(&mut self) -> io::Result<()> {
        self.stream.tcp.detach()
    }

    /// Re-attaches a previously detached TCP socket to the currently entered Tokio reactor.
    pub(crate) fn attach_tcp(&mut self) -> io::Result<()> {
        self.stream.tcp.attach()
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
        Self::connect_staged_until(endpoint, deadline, &endpoint.route.retired, None).await
    }

    /// [`connect_staged`](Self::connect_staged), with all of it ending by `deadline`.
    /// `retired` stops it with [`Error::Closed`] until the provider is reached: through
    /// lookup, TCP connect and SOCKS5. A handshake with the provider runs on.
    ///
    /// `setup` counts the bytes of this connect, failed or not, into another meter
    /// than the endpoint's (one that counts into it, as [`Usage::within`] does), and
    /// whether they are read uncapped; the connection then stays attributed to it
    /// until [`attribute`](Self::attribute) moves it.
    pub(crate) async fn connect_staged_until(
        endpoint: &Endpoint,
        deadline: tokio::time::Instant,
        retired: &CancellationToken,
        setup: Option<(&Arc<Usage>, bool)>,
    ) -> Result<Self, (Stage, Error)> {
        let mut stage = Stage::Resolve;
        let connect = Self::connect_at(endpoint, &mut stage, deadline, retired, setup);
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
        setup: Option<(&Arc<Usage>, bool)>,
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
        link.count_for(setup.is_some());
        let tls = match &endpoint.tls {
            None => None,
            Some((config, name)) => Some(UnbufferedClientConnection::new(
                Arc::clone(config),
                name.clone(),
            )?),
        };
        let usage = setup.map_or_else(
            || endpoint.usage.clone(),
            |(meter, _)| Some(Arc::clone(meter)),
        );
        let mut conn = Self {
            stream: Metered::new(tcp, tls, usage, link),
            line: Vec::with_capacity(1024),
            write_buf: Vec::with_capacity(4096),
            pending: VecDeque::new(),
            timeout: timeout_after,
            timing: Timing::default(),
            // Set after login, so the connect deadline never covers a local limit wait.
            bandwidth: None,
            base_usage: endpoint.usage.clone(),
            // Uncapped setup bytes are forgiven, never billed to a later read.
            uncapped: setup.is_some_and(|(_, uncapped)| uncapped),
        };
        let resumed = timeout(timeout_after, conn.stream.handshake())
            .await
            .map_err(|_| Error::Timeout)??;
        let secured = Instant::now();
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
        #[cfg(not(turmoil))]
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
        self.read_stat_pipelined(None).await
    }

    pub(crate) async fn read_stat_pipelined(
        &mut self,
        pipeline: Option<&mut Pipeline>,
    ) -> Result<(), Error> {
        let requested = self.take_pending()?;
        let mut remaining = self.reply_timeout();
        self.read_line_budget(&mut remaining, pipeline).await?;
        match parse_status(&self.line)? {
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
        self.stream.hung_up().await;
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
    pub async fn quit(self) {
        let _ = self.quit_verified().await;
    }

    /// [`quit`](Self::quit), with its outcome: `Ok` only when the provider answered
    /// 205 and the socket closed cleanly within [`QUIT_WAIT`]. With replies still owed
    /// it only closes and fails as [`Error::InvalidArgument`]; another status fails as
    /// [`Error::Status`].
    pub async fn quit_verified(mut self) -> Result<(), Error> {
        if !self.pending.is_empty() {
            return Err(Error::InvalidArgument("quit with replies owed"));
        }
        self.write_buf.clear();
        self.write_buf.extend_from_slice(b"QUIT\r\n");
        timeout(QUIT_WAIT, async {
            self.flush().await?;
            match self.read_status().await? {
                205 => {}
                code => return Err(self.unexpected(code)),
            }
            self.stream.shutdown().await?;
            Ok::<(), Error>(())
        })
        .await
        .unwrap_or(Err(Error::Timeout))
    }

    /// Sends all queued commands in one write.
    pub async fn flush(&mut self) -> Result<(), Error> {
        if self.write_buf.is_empty() {
            return Ok(());
        }
        let stream = &mut self.stream;
        timeout(self.timeout, stream.write_all_flushed(&self.write_buf))
            .await
            .map_err(|_| Error::Timeout)??;
        self.write_buf.clear();
        Ok(())
    }

    /// The tail was only partially written and is now at the head. Its
    /// original caller can still leave during this wait.
    pub(crate) async fn finish_follower(&mut self) -> Result<(), Error> {
        if self.stream.writing_follower() {
            let link = Arc::clone(self.link());
            bounded(&link, self.timeout, self.stream.flush_tx()).await?;
        }
        Ok(())
    }

    pub(crate) fn poll_follower(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Leave an outstanding TLS control flight to the read loop. This
        // poll is opportunistic and must not consume a request in that case.
        if self.stream.control_pending() {
            return Poll::Pending;
        }
        // All progress lives on the connection. Once staged, polling again
        // resumes at the TCP offset without encrypting the same command twice.
        let write = async {
            if !self.write_buf.is_empty() {
                let staged = self.stream.stage_follower(&self.write_buf);
                self.write_buf.clear();
                if let Err(error) = staged {
                    self.stream.try_flush_alert().await;
                    return Err(error);
                }
            }
            if self.stream.writing_follower() {
                #[cfg(test)]
                if self.link().fail_followers.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                self.stream.flush_tx().await?;
            }
            Ok(())
        };
        let result = std::pin::pin!(write).poll(cx);
        match result {
            Poll::Ready(Err(error)) => {
                self.pending.pop_back();
                self.stream.clear_tx();
                Poll::Ready(Err(error))
            }
            // TLS wants to answer first, so a next command could not leave yet.
            Poll::Ready(Ok(())) if self.stream.control_pending() => Poll::Pending,
            result => result,
        }
    }

    /// One deadline covers all wakeups, including new commands and write
    /// readiness. Only inbound bytes count as progress on the current reply.
    async fn read_more(
        &mut self,
        link: &Link,
        budget: Duration,
        mut pipeline: Option<&mut Pipeline>,
    ) -> Result<(), Error> {
        bounded(
            link,
            budget,
            std::future::poll_fn(|cx| {
                if let Some(pipe) = &mut pipeline {
                    pipe.drive(self, cx);
                }
                std::pin::pin!(self.stream.read_tcp_more()).poll(cx)
            }),
        )
        .await
        .map(|_| ())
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
        self.read_body_for(Workload::Stream, progress, expect, false, |_| replied())
            .await
    }

    /// [`read_body_with`](Self::read_body_with), counting the decode buffer under
    /// `workload` so routine health checks stay apart from foreground decodes.
    /// Passes the status-line wait into `replied`: socket wait from the head of the
    /// queue, without local bandwidth pacing. It is zero when the status line was
    /// already buffered, as it often is with pipelining, so it is no round trip.
    /// With `needs_size`, an article without `=ybegin size=` fails as [`Error::Yenc`].
    pub(crate) async fn read_body_for(
        &mut self,
        workload: Workload,
        progress: Option<&Progress>,
        expect: Option<Expect>,
        needs_size: bool,
        replied: impl FnOnce(Duration),
    ) -> Result<Body, Error> {
        self.read_body_pipelined(workload, progress, expect, needs_size, None, replied)
            .await
    }

    pub(crate) async fn read_body_pipelined(
        &mut self,
        workload: Workload,
        progress: Option<&Progress>,
        expect: Option<Expect>,
        needs_size: bool,
        mut pipeline: Option<&mut Pipeline>,
        replied: impl FnOnce(Duration),
    ) -> Result<Body, Error> {
        let requested = self.take_pending()?;
        self.timing = Timing::default();
        let reply_limit = self.reply_timeout();
        let progress_grace = self.progress_grace();
        let trailer_allowance = progress_grace / 2;
        let mut preamble_remaining = reply_limit;
        let mut line_remaining = reply_limit;
        let mut peek_remaining = reply_limit;
        let mut body_remaining = self.timeout;
        let mut window_wait = Duration::ZERO;
        let mut window_bytes: u64 = 0;
        let mut trailer_until: Option<Duration> = None;
        let mut sent = 0;
        // The response last sent to `progress`, for publishing its terminal bytes.
        let mut streamed: Option<Arc<Streamed>> = None;
        let mut replied = Some(replied);
        let mut body_more = false;
        let mut framer = BodyFramer::new(requested, expect, workload).needs_size(needs_size);

        // Pay any carried-over bandwidth debt before reading the status line.
        self.pay_pipelined(pipeline.as_deref_mut()).await;

        loop {
            let mut done: Option<Result<Body, Error>> = None;
            let link = Arc::clone(self.link());
            let paced =
                !self.uncapped && self.bandwidth.as_deref().is_some_and(Bandwidth::is_limited);

            let drain = self.stream.drain_buffered(|chunk| {
                let mut off = 0;
                if !chunk.is_empty() {
                    body_remaining = self.timeout;
                }
                while off < chunk.len() {
                    let wait_kind = framer.wait_kind();
                    if wait_kind == WaitKind::Peek {
                        // Match per-read Peek timeout budget once plaintext arrives.
                        peek_remaining = reply_limit;
                    }
                    let started = (wait_kind == WaitKind::Body).then(Instant::now);
                    let outcome = framer.advance(&chunk[off..]);
                    if let Some(started) = started {
                        self.timing.decode += started.elapsed();
                    }
                    off += outcome.consumed;
                    if wait_kind == WaitKind::Peek {
                        // A `=ypart` line seen by the peek gets its own full line budget.
                        line_remaining = reply_limit;
                    }
                    if outcome.replied {
                        if let Some(cb) = replied.take() {
                            cb(reply_limit.saturating_sub(line_remaining));
                        }
                        if link.phase() == Phase::Reply {
                            link.set(Phase::Transfer);
                        }
                    }
                    if wait_kind == WaitKind::Body {
                        window_bytes = window_bytes.saturating_add(outcome.consumed as u64);
                        let available = framer.publishable_len();
                        if let Some(progress) = progress
                            && available > sent
                            && progress.wanted.load(Ordering::Relaxed)
                            && !progress.tx.is_closed()
                            && let Some(published) = framer.publish()
                        {
                            let _ = progress.tx.send(Arc::clone(&published));
                            streamed = Some(published);
                            sent = available;
                        }
                    }
                    match outcome.step {
                        FrameStep::Done(result) => {
                            // The terminator ended the body in this read, so the framer
                            // finished before progress saw its last bytes. Only a kept
                            // article reaches here, so wrong, misplaced and oversized
                            // bodies stay unpublished.
                            if wait_kind == WaitKind::Body
                                && let Ok(body) = &result
                                && let Some(progress) = progress
                                && body.data.len() > sent
                                && expect.is_none_or(|e| {
                                    !e.conflicts(body.part) && e.admits(body.offset, body.announced)
                                })
                                && progress.wanted.load(Ordering::Relaxed)
                                && !progress.tx.is_closed()
                            {
                                let published = streamed.take().unwrap_or_default();
                                {
                                    let mut shared = published.lock();
                                    shared.done.get_or_insert_with(|| body.data.clone());
                                    shared.published = body.data.len();
                                }
                                let _ = progress.tx.send(published);
                            }
                            done = Some(result);
                            return (off, true);
                        }
                        FrameStep::More => {
                            body_more = outcome.body_more;
                            let next_wait = framer.wait_kind();
                            match next_wait {
                                WaitKind::Reply { mid_line: false }
                                    if next_wait != wait_kind || outcome.consumed > 0 =>
                                {
                                    line_remaining = reply_limit;
                                }
                                WaitKind::Peek if wait_kind != WaitKind::Peek => {
                                    peek_remaining = reply_limit;
                                }
                                WaitKind::Body if wait_kind != WaitKind::Body => {
                                    body_remaining = self.timeout;
                                }
                                _ => {}
                            }
                            if paced
                                && off > 0
                                && matches!(
                                    next_wait,
                                    WaitKind::Reply { .. } | WaitKind::Preamble | WaitKind::Peek
                                )
                            {
                                // Preserve per-header-phase bandwidth pacing when limited,
                                // even across TLS record boundaries or consecutive Reply states.
                                return (off, true);
                            }
                        }
                    }
                }
                (off, false)
            });

            match drain {
                Ok(DrainOutcome::Stopped) => {
                    if let Some(result) = done {
                        return result;
                    }
                    self.pay_pipelined(pipeline.as_deref_mut()).await;
                }
                Ok(DrainOutcome::Eof) => {
                    return Err(framer.eof());
                }
                Ok(outcome @ (DrainOutcome::NeedFlush | DrainOutcome::NeedRead)) => {
                    let wait_kind = framer.wait_kind();
                    if outcome == DrainOutcome::NeedRead {
                        // Check and reset per `progress_grace` window only while more body
                        // bytes remain and all buffered input / complete TLS records are
                        // drained (`DrainOutcome::NeedRead`). On a low-rate window, allow a
                        // bounded extra active-wait allowance (`trailer_allowance`) so a
                        // fragmented `=yend` trailer still completes even when headers
                        // overstated payload length.
                        if wait_kind == WaitKind::Body
                            && std::mem::take(&mut body_more)
                            && !progress_grace.is_zero()
                            && window_wait >= progress_grace
                        {
                            let wait_ms =
                                u64::try_from(window_wait.as_millis()).unwrap_or(u64::MAX);
                            let slow = window_bytes.saturating_mul(1000)
                                < wait_ms.saturating_mul(MIN_BODY_BPS);
                            if slow {
                                if framer.is_wrong() {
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
                        self.pay_pipelined(pipeline.as_deref_mut()).await;
                    }
                    let budget = match wait_kind {
                        WaitKind::Reply { .. } => line_remaining,
                        WaitKind::Preamble => preamble_remaining,
                        WaitKind::Peek => peek_remaining,
                        WaitKind::Body => body_remaining,
                    };
                    if budget.is_zero() {
                        return Err(Error::Timeout);
                    }
                    let started = Instant::now();
                    let res = if outcome == DrainOutcome::NeedFlush {
                        timeout(budget, self.stream.flush_tx())
                            .await
                            .map_err(|_| Error::Timeout)
                            .and_then(|r| r.map_err(Error::from))
                    } else {
                        self.read_more(&link, budget, pipeline.as_deref_mut()).await
                    };
                    let waited = started.elapsed();
                    match wait_kind {
                        WaitKind::Reply { .. } => {
                            line_remaining = line_remaining.saturating_sub(waited);
                        }
                        WaitKind::Preamble => {
                            preamble_remaining = preamble_remaining.saturating_sub(waited);
                        }
                        WaitKind::Peek => {
                            peek_remaining = peek_remaining.saturating_sub(waited);
                        }
                        WaitKind::Body => {
                            body_remaining = body_remaining.saturating_sub(waited);
                            window_wait += waited;
                        }
                    }
                    if replied.is_none() {
                        self.timing.body_wait += waited;
                    }
                    res?;
                }
                Err(err) => {
                    self.stream.try_flush_alert().await;
                    return Err(err.into());
                }
            }
        }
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

    /// Reads one full line while debiting active socket wait from `remaining` (strictly
    /// excluding local bandwidth pacing in [`pay`](Self::pay)).
    async fn read_line_budget(
        &mut self,
        remaining: &mut Duration,
        mut pipeline: Option<&mut Pipeline>,
    ) -> Result<(), Error> {
        self.pay_pipelined(pipeline.as_deref_mut()).await;
        if remaining.is_zero() {
            return Err(Error::Timeout);
        }
        self.line.clear();
        let link = Arc::clone(self.link());
        loop {
            let mut too_long = false;
            let drain = self.stream.drain_buffered(|chunk| {
                let budget = MAX_LINE_LEN.saturating_sub(self.line.len());
                if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
                    if nl < budget {
                        self.line.extend_from_slice(&chunk[..=nl]);
                        (nl + 1, true)
                    } else {
                        too_long = true;
                        (0, true)
                    }
                } else if chunk.len() >= budget {
                    too_long = true;
                    (0, true)
                } else {
                    self.line.extend_from_slice(chunk);
                    (chunk.len(), false)
                }
            });
            match drain {
                Ok(DrainOutcome::Stopped) => {
                    if too_long {
                        return Err(Error::Protocol);
                    }
                    if self.line.last() == Some(&b'\n') {
                        return Ok(());
                    }
                }
                Ok(DrainOutcome::Eof) => {
                    return Err(if self.line.is_empty() {
                        Error::Closed
                    } else {
                        Error::Protocol
                    });
                }
                Ok(DrainOutcome::NeedFlush) => {
                    if remaining.is_zero() {
                        return Err(Error::Timeout);
                    }
                    let started = Instant::now();
                    let res = timeout(*remaining, self.stream.flush_tx())
                        .await
                        .map_err(|_| Error::Timeout)
                        .and_then(|r| r.map_err(Error::from));
                    *remaining = remaining.saturating_sub(started.elapsed());
                    res?;
                }
                Ok(DrainOutcome::NeedRead) => {
                    if remaining.is_zero() {
                        return Err(Error::Timeout);
                    }
                    let started = Instant::now();
                    let res = self
                        .read_more(&link, *remaining, pipeline.as_deref_mut())
                        .await;
                    *remaining = remaining.saturating_sub(started.elapsed());
                    res?;
                }
                Err(err) => {
                    self.stream.try_flush_alert().await;
                    return Err(err.into());
                }
            }
        }
    }

    /// Waits out the download limit for bytes already read. Outside the read timeout,
    /// so a slow limit never fails a healthy connection.
    async fn pay(&mut self) {
        self.pay_pipelined(None).await;
    }

    async fn pay_pipelined(&mut self, mut pipeline: Option<&mut Pipeline>) {
        if self.uncapped {
            self.stream.unpaid = 0;
            return;
        }
        if let Some(bandwidth) = &self.bandwidth
            && self.stream.unpaid > 0
        {
            let unpaid = std::mem::take(&mut self.stream.unpaid);
            if !bandwidth.is_limited() {
                return;
            }
            let bandwidth = Arc::clone(bandwidth);
            let link = Arc::clone(&self.stream.link);
            let (phase, since) = (link.phase(), link.since.load(Ordering::Relaxed));
            link.set(Phase::Bandwidth);
            let wait = self.stream.wait.clone();
            if let Some(wait) = &wait {
                wait.pacing();
            }
            let lane = || {
                if link.yields() {
                    Lane::Yield
                } else {
                    Lane::Normal
                }
            };
            // Queue the charge once. New commands can still arrive while
            // inbound reads are paused by the limiter.
            let mut payment = std::pin::pin!(bandwidth.take(unpaid, lane, Some(&link.promoted)));
            std::future::poll_fn(|cx| {
                if let Some(pipe) = &mut pipeline {
                    pipe.drive(self, cx);
                }
                payment.as_mut().poll(cx)
            })
            .await;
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
        let mut remaining = self.timeout;
        self.read_line_budget(&mut remaining, None).await?;
        parse_status(&self.line)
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

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::Context;

    use simd_yenc::crc32;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
        // buffer so the 128 KiB ciphertext `rx_buf` pulls both in before STAT is parsed.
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

        // Far more than rustls's 16 KiB plaintext limit, but within one `rx_buf` fill.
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
        // `rx_buf`.
        assert!(conn.stream.is_tls(), "expected a TLS stream");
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
                let n = conn.stream.tcp.peek(&mut peek).await.unwrap();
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
        for test_write_after_err in [false, true] {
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

            // Attach a Usage meter so dropping `conn` exercises `Metered::drop` after a
            // fatal TLS error (must not re-enter `process_tls_records` or panic).
            let usage = Arc::new(Usage::default());
            let endpoint = Endpoint::new(
                "127.0.0.1",
                relay_addr.port(),
                TlsMode::Unverified,
                None,
                Duration::from_secs(5),
            )
            .unwrap()
            .with_usage(usage);
            let mut conn = Connection::connect(&endpoint).await.unwrap();
            let _ = inject_tx.send(());

            // Production idle path: `hung_up()` reads the malformed TLS record, queues the
            // fatal alert, and retains the TLS error.
            tokio::time::timeout(Duration::from_secs(2), conn.hung_up())
                .await
                .expect("hung_up wakes on malformed TLS record");
            assert!(conn.stream.tls_error.is_some());

            // Both the next live read and any write racing ahead of `hung_up` must fail
            // immediately with InvalidData (never sending app data after a fatal alert).
            let result = if test_write_after_err {
                conn.send_stat("after@err").unwrap();
                tokio::time::timeout(Duration::from_millis(200), conn.flush())
                    .await
                    .expect("write after hung_up TLS error must fail immediately")
            } else {
                tokio::time::timeout(Duration::from_millis(200), conn.read_status())
                    .await
                    .expect("retained TLS error must surface without waiting for socket timeout")
                    .map(|_| ())
            };
            let err = result.expect_err("malformed TLS record must fail");
            assert!(
                matches!(&err, Error::Io(io_err) if io_err.kind() == io::ErrorKind::InvalidData),
                "expected InvalidData I/O error, got {err:?}"
            );

            drop(conn);
            relay.abort();
            let _ = relay.await;
        }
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

    #[test]
    fn only_abandoned_diagnostic_replies_nobody_waits_behind_yield_the_limit() {
        let link = Link::new();
        link.left.store(true, Ordering::Relaxed);
        assert!(!link.yields(), "an abandoned production reply pays in turn");
        link.count_for(true);
        assert!(link.yields());
        link.left.store(false, Ordering::Relaxed);
        assert!(!link.yields(), "a diagnostic still measuring pays in turn");
        link.left.store(true, Ordering::Relaxed);
        link.want();
        assert!(!link.yields(), "production work waits behind it");
        link.count_for(true);
        assert!(link.yields(), "a new owner starts unwanted");
        link.count_for(false);
        assert!(!link.yields() && !link.is_diagnostic());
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

        // Wait until multiple TLS records sit in the kernel socket buffer before peeking.
        let mut peek = vec![0u8; READ_BUFFER_LEN];
        tokio::time::timeout(Duration::from_secs(5), async {
            while conn.stream.tcp.peek(&mut peek).await.unwrap() < wire_len {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("BODY reply reaches the socket");

        // `hung_up()` pulls the full buffered flight into `rx_buf` and decrypts only the
        // first TLS record into `plain`, leaving later records encrypted in `rx_buf`.
        tokio::time::timeout(Duration::from_secs(5), conn.hung_up())
            .await
            .expect("hung_up wakes on buffered BODY reply");
        assert!(conn.stream.plain_buffered_len() > 0);
        assert!(
            conn.stream.rx_buffered().len() > 16 * 1024,
            "hung_up must stop after the first TLS record, leaving later records buffered"
        );
        let body = conn.read_body().await.unwrap();
        assert_eq!(body.data.as_ref(), corpus.data.as_slice());
    }

    /// Answers each BODY on one connection `status_delay` after its command arrives,
    /// then sends the reply in four pieces 10 ms apart (status line with the first).
    async fn paced_body_server(
        articles: Vec<infinidysk_testkit::Article>,
        status_delay: Duration,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = stream.set_nodelay(true);
            let (read, mut write) = stream.into_split();
            write.write_all(b"200 ready\r\n").await.unwrap();
            let mut lines = BufReader::new(read);
            for article in &articles {
                let mut line = String::new();
                lines.read_line(&mut line).await.unwrap();
                tokio::time::sleep(status_delay).await;
                let mut reply = format!("222 0 <{}>\r\n", article.message_id).into_bytes();
                reply.extend_from_slice(&article.wire);
                for (i, piece) in reply.chunks(reply.len().div_ceil(4)).enumerate() {
                    if i > 0 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    write.write_all(piece).await.unwrap();
                    write.flush().await.unwrap();
                }
            }
        });
        (port, server)
    }

    /// Reads one BODY; returns its status wait, body wait and wall time after the
    /// status line.
    async fn timed_body(conn: &mut Connection, id: &str) -> (Duration, Duration, Duration) {
        conn.send_body(id).unwrap();
        conn.flush().await.unwrap();
        let mut status = (Duration::MAX, Instant::now());
        conn.read_body_for(Workload::Stream, None, None, false, |wait| {
            status = (wait, Instant::now());
        })
        .await
        .unwrap();
        (status.0, conn.timing().body_wait, status.1.elapsed())
    }

    #[tokio::test]
    async fn status_wait_is_the_unbuffered_wait_at_the_head_on_every_article() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 3, 64 * 1024);
        let (port, server) =
            paced_body_server(corpus.articles.clone(), Duration::from_millis(50)).await;
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        for article in &corpus.articles {
            let (status, body, _) = timed_body(&mut conn, &article.message_id).await;
            assert!(
                status >= Duration::from_millis(45),
                "a request alone on its connection waits out the provider: {status:?}"
            );
            assert!(
                body >= Duration::from_millis(20) && body < Duration::from_millis(500),
                "three 10 ms gaps after the status line: {body:?}"
            );
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_body_that_times_out_counts_its_last_socket_wait() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 1, 64 * 1024);
        let id = corpus.articles[0].message_id.clone();
        let server = infinidysk_testkit::LoopbackServer::start_stalling_midway(
            corpus.articles,
            0,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let timeout = Duration::from_millis(200);
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            timeout,
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        conn.send_body(&id).unwrap();
        conn.flush().await.unwrap();
        let read = conn
            .read_body_for(Workload::Stream, None, None, false, |_| {})
            .await;
        assert!(matches!(read, Err(Error::Timeout)), "{read:?}");
        let body_wait = conn.timing().body_wait;
        assert!(
            body_wait >= timeout.saturating_sub(Duration::from_millis(20)),
            "the stalled half of the body counts: {body_wait:?}"
        );
    }

    #[tokio::test]
    async fn body_wait_leaves_out_local_bandwidth_pacing() {
        // 64 KB articles under a 128 KB/s limit: about 0.5 s of pacing each after the
        // first burst, against about 30 ms of provider gaps.
        let corpus = infinidysk_testkit::Corpus::generate(1025, 3, 64 * 1024);
        let (port, server) = paced_body_server(corpus.articles.clone(), Duration::ZERO).await;
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_bandwidth(Arc::new(Bandwidth::new(Some(128_000))));
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let (mut waited, mut wall) = (Duration::ZERO, Duration::ZERO);
        for article in &corpus.articles {
            let (_, body, elapsed) = timed_body(&mut conn, &article.message_id).await;
            assert!(
                body < Duration::from_millis(250),
                "pacing is not body time: {body:?}"
            );
            waited += body;
            wall += elapsed;
        }
        assert!(
            wall >= waited + Duration::from_millis(400),
            "the limit did pace the bodies: wall {wall:?}, socket wait {waited:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_buffered_pipelined_reply_has_no_status_or_body_wait() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let corpus = infinidysk_testkit::Corpus::generate(1025, 2, 1024);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let articles = corpus.articles.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            write.write_all(b"200 ready\r\n").await.unwrap();
            let mut lines = BufReader::new(read);
            let mut replies = Vec::new();
            for article in &articles {
                let mut line = String::new();
                lines.read_line(&mut line).await.unwrap();
                replies.extend_from_slice(format!("222 0 <{}>\r\n", article.message_id).as_bytes());
                replies.extend_from_slice(&article.wire);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            write.write_all(&replies).await.unwrap();
            write.flush().await.unwrap();
            // Keep the socket open until the client is done.
            let mut rest = String::new();
            let _ = lines.read_line(&mut rest).await;
        });
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        for article in &corpus.articles {
            conn.send_body(&article.message_id).unwrap();
        }
        conn.flush().await.unwrap();
        let mut waits = Vec::new();
        for _ in &corpus.articles {
            let mut status = Duration::MAX;
            conn.read_body_for(Workload::Stream, None, None, false, |wait| status = wait)
                .await
                .unwrap();
            waits.push((status, conn.timing().body_wait));
        }
        assert!(waits[0].0 >= Duration::from_millis(25), "{waits:?}");
        assert_eq!(
            waits[1],
            (Duration::ZERO, Duration::ZERO),
            "the second reply was already buffered behind the first"
        );
        drop(conn);
        server.await.unwrap();
    }

    #[test]
    fn wire_silence_counts_only_pending_reads_once() {
        const MS: u64 = 1_000_000;
        let link = Link::new();
        link.socket_wait(true, 1);
        link.watch(Duration::from_secs(1));
        let from = link.quiet.lock().unwrap().pending.unwrap();
        let poll = |pending, ms: u64| link.socket_wait(pending, from + ms * MS);
        let snapshot = |ms: u64| link.silence(from + ms * MS);

        // A read pending during warmup counts only from the window boundary.
        poll(false, 300);
        assert_eq!(snapshot(300).longest, Duration::from_millis(300));
        // Decode or pace for two seconds, then read more bytes immediately.
        link.set(Phase::Transfer);
        assert_eq!(snapshot(2_300).stalls, 0);
        poll(false, 2_300);
        assert_eq!(snapshot(2_300).longest, Duration::from_millis(300));

        // Another pending poll does not reset the wait. The same stall is
        // visible before and after the socket becomes ready.
        poll(true, 2_500);
        poll(true, 3_400);
        assert_eq!(snapshot(4_000).stalls, 1);
        poll(false, 4_000);
        assert_eq!(
            snapshot(7_000),
            Silence {
                longest: Duration::from_millis(1_500),
                stalls: 1
            }
        );
        link.watch(Duration::from_secs(1));
        assert_eq!(link.silence(now_ns()), Silence::default());
    }

    /// Minimal async `rustls::ServerConnection` driver over a `TcpStream` so tests can
    /// control TLS 1.2/1.3 versions, pipelined handshake greetings, `KeyUpdate`, and
    /// clean vs unclean closure without adding dependencies to `infinidysk-nntp`.
    struct TestTlsServer {
        tcp: TcpStream,
        conn: rustls::ServerConnection,
        buf: Vec<u8>,
    }

    impl TestTlsServer {
        fn new(tcp: TcpStream, config: Arc<rustls::ServerConfig>) -> Self {
            Self {
                tcp,
                conn: rustls::ServerConnection::new(config).unwrap(),
                buf: Vec::new(),
            }
        }

        async fn flush_tls(&mut self) -> io::Result<()> {
            // Coalesce all queued TLS records into a single write so multi-record flights
            // (such as ServerFinished + half-RTT greeting + close_notify) land in one
            // loopback segment rather than splitting across per-record syscalls.
            let mut out = Vec::new();
            while self.conn.wants_write() {
                if self.conn.write_tls(&mut out)? == 0 {
                    break;
                }
            }
            if !out.is_empty() {
                self.tcp.write_all(&out).await?;
                self.tcp.flush().await?;
            }
            Ok(())
        }

        async fn read_once(&mut self) -> io::Result<usize> {
            let mut raw = [0u8; 8192];
            let n = self.tcp.read(&mut raw).await?;
            if n == 0 {
                return Ok(0);
            }
            let mut slice = &raw[..n];
            while !slice.is_empty() {
                let taken = self.conn.read_tls(&mut slice)?;
                if taken == 0 {
                    break;
                }
                self.conn
                    .process_new_packets()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            }
            Ok(n)
        }

        async fn complete_handshake(&mut self) -> io::Result<()> {
            while self.conn.is_handshaking() {
                if self.conn.wants_read() && self.read_once().await? == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                self.flush_tls().await?;
            }
            Ok(())
        }

        /// Processes `ClientHello`, queues `greeting` (and optional `close_notify`) into the
        /// `ServerFinished` flight before reading `ClientFinished` (requires
        /// `ServerConfig::send_half_rtt_data = true`), then finishes the handshake.
        async fn complete_handshake_half_rtt(
            &mut self,
            greeting: &[u8],
            close_after: bool,
        ) -> io::Result<()> {
            while self.conn.wants_read() && !self.conn.wants_write() {
                if self.read_once().await? == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
            }
            io::Write::write_all(&mut self.conn.writer(), greeting)?;
            if close_after {
                self.conn.send_close_notify();
            }
            self.flush_tls().await?;
            while self.conn.is_handshaking() {
                if self.conn.wants_read() && self.read_once().await? == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                self.flush_tls().await?;
            }
            Ok(())
        }

        /// Waits for a real TLS `close_notify` alert from the peer (failing on raw TCP EOF).
        async fn expect_clean_close(&mut self) -> io::Result<()> {
            let mut byte = [0u8; 1];
            loop {
                match io::Read::read(&mut self.conn.reader(), &mut byte) {
                    Ok(0) => return Ok(()),
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected data before close_notify",
                        ));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if self.read_once().await? == 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "TCP EOF before TLS close_notify",
                            ));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        async fn write_plain(&mut self, data: &[u8]) -> io::Result<()> {
            io::Write::write_all(&mut self.conn.writer(), data)?;
            self.flush_tls().await
        }

        async fn read_line(&mut self) -> io::Result<Option<String>> {
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.buf.drain(..=nl).collect();
                    return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
                }
                let mut eof = false;
                loop {
                    match io::Read::read(&mut self.conn.reader(), &mut chunk) {
                        Ok(0) => {
                            eof = true;
                            break;
                        }
                        Ok(n) => {
                            self.buf.extend_from_slice(&chunk[..n]);
                            if self.buf.contains(&b'\n') {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
                if self.buf.contains(&b'\n') {
                    continue;
                }
                if eof || self.read_once().await? == 0 {
                    return Ok(None);
                }
                self.flush_tls().await?;
            }
        }
    }

    #[tokio::test]
    async fn late_tls_commands_overlap_stat_and_body_in_reply_order() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 1, 4096);
        let config =
            infinidysk_testkit::self_signed_server_config_for(rustls::DEFAULT_VERSIONS).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let article = corpus.articles[0].clone();
        let id = article.message_id.clone();
        let (stat_seen, stat) = tokio::sync::oneshot::channel();
        let (body_seen, body) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut srv = TestTlsServer::new(tcp, config);
            srv.complete_handshake().await.unwrap();
            srv.write_plain(b"200 ready\r\n").await.unwrap();
            assert_eq!(srv.read_line().await.unwrap().unwrap(), "STAT <a@test>\r\n");
            stat_seen.send(()).unwrap();
            assert_eq!(
                srv.read_line().await.unwrap().unwrap(),
                format!("BODY <{}>\r\n", article.message_id)
            );
            srv.write_plain(
                format!("223 0 <a@test>\r\n222 0 <{}>\r\n", article.message_id).as_bytes(),
            )
            .await
            .unwrap();
            let (first, rest) = article.wire.split_at(512);
            srv.write_plain(first).await.unwrap();
            body_seen.send(()).unwrap();
            assert_eq!(srv.read_line().await.unwrap().unwrap(), "STAT <b@test>\r\n");
            srv.write_plain(rest).await.unwrap();
            srv.write_plain(b"430 missing\r\n").await.unwrap();
        });
        let endpoint = Endpoint::new(
            "localhost",
            port,
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = crate::PoolConfig {
            max_connections: 1,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = crate::Pool::with_own_downloads(endpoint, config).unwrap();
        let (first, fetched, last) = timeout(Duration::from_secs(4), async {
            tokio::join!(
                pool.stat("a@test"),
                async {
                    stat.await.unwrap();
                    pool.body(&id).await
                },
                async {
                    body.await.unwrap();
                    pool.stat("b@test").await
                },
            )
        })
        .await
        .unwrap();
        first.unwrap();
        assert_eq!(fetched.unwrap().data.as_ref(), corpus.data.as_slice());
        assert!(matches!(last, Err(Error::NotFound)));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn staged_tls_write_does_not_block_an_earlier_reply() {
        let server = LoopbackServer::start_tls(Vec::new()).await.unwrap();
        let endpoint = Endpoint::new(
            "localhost",
            server.addr().port(),
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let (seen, release) = server.hold_stat("first@test");
        conn.send_stat("first@test").unwrap();
        conn.flush().await.unwrap();
        seen.await.unwrap();
        // Keep the next encrypted command pending until its turn at the head.
        conn.send_stat("next@test").unwrap();
        conn.stream.stage_follower(&conn.write_buf).unwrap();
        conn.write_buf.clear();
        conn.stream.write_prefix().await;
        release.send(()).unwrap();
        assert!(matches!(conn.read_stat().await, Err(Error::NotFound)));
        assert!(conn.stream.writing_follower());
        conn.finish_follower().await.unwrap();
        assert!(matches!(conn.read_stat().await, Err(Error::NotFound)));
        conn.quit_verified().await.unwrap();
        assert_eq!(server.stat_commands(), 2);
    }

    /// Without the error the worker would keep a command that never left.
    #[tokio::test]
    async fn a_failed_follower_is_reported_while_tls_has_something_to_answer() {
        let server = LoopbackServer::start_tls(Vec::new()).await.unwrap();
        let endpoint = Endpoint::new(
            "localhost",
            server.addr().port(),
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        conn.send_stat("next@test").unwrap();
        conn.stream.stage_follower(&conn.write_buf).unwrap();
        conn.write_buf.clear();
        conn.stream.break_write().await;
        let sent = std::future::poll_fn(|cx| Poll::Ready(conn.poll_follower(cx))).await;
        assert!(matches!(sent, Poll::Ready(Err(_))), "{sent:?}");
        assert!(conn.pending.is_empty());
    }

    #[tokio::test]
    async fn tls_12_handshake_pipelined_bodies_and_clean_quit() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 2, 24 * 1024);
        let config =
            infinidysk_testkit::self_signed_server_config_for(&[&rustls::version::TLS12]).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let articles = corpus.articles.clone();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut srv = TestTlsServer::new(tcp, config);
            srv.complete_handshake().await.unwrap();
            assert_eq!(
                srv.conn.protocol_version(),
                Some(rustls::ProtocolVersion::TLSv1_2)
            );
            srv.write_plain(b"200 ready\r\n").await.unwrap();
            for article in &articles {
                let cmd = srv.read_line().await.unwrap().unwrap();
                assert!(cmd.starts_with("BODY <"), "{cmd}");
                let mut reply = format!("222 0 <{}>\r\n", article.message_id).into_bytes();
                reply.extend_from_slice(&article.wire);
                srv.write_plain(&reply).await.unwrap();
            }
            let quit = srv.read_line().await.unwrap().unwrap();
            assert_eq!(quit, "QUIT\r\n");
            srv.write_plain(b"205 bye\r\n").await.unwrap();
            // Client must send a genuine TLS close_notify during `quit_verified`.
            srv.expect_clean_close().await.unwrap();
        });

        let endpoint = Endpoint::new(
            "localhost",
            port,
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        for article in &corpus.articles {
            conn.send_body(&article.message_id).unwrap();
        }
        conn.flush().await.unwrap();
        for (i, _) in corpus.articles.iter().enumerate() {
            let body = conn.read_body().await.unwrap();
            let start = i * 24 * 1024;
            assert_eq!(body.data.as_ref(), &corpus.data[start..start + 24 * 1024]);
        }
        conn.quit_verified().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn tls_server_pipelined_greeting_during_handshake_is_preserved() {
        let mut raw_cfg = Arc::unwrap_or_clone(
            infinidysk_testkit::self_signed_server_config_for(&[&rustls::version::TLS13]).unwrap(),
        );
        raw_cfg.send_half_rtt_data = true;
        let config = Arc::new(raw_cfg);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let greeting = b"200 pipelined greeting\r\n";
        let refusal = b"502 too many connections\r\n";
        let server = tokio::spawn(async move {
            // Case 1: half-RTT 200 greeting sent in the ServerFinished flight.
            let (tcp, _) = listener.accept().await.unwrap();
            let mut srv = TestTlsServer::new(tcp, Arc::clone(&config));
            srv.complete_handshake_half_rtt(greeting, false)
                .await
                .unwrap();
            let cmd = srv.read_line().await.unwrap().unwrap();
            assert_eq!(cmd, "STAT <ok@test>\r\n");
            srv.write_plain(b"223 0 <ok@test>\r\n").await.unwrap();

            // Case 2: half-RTT 502 refusal + immediate close_notify in the same flight.
            let (tcp2, _) = listener.accept().await.unwrap();
            let mut srv2 = TestTlsServer::new(tcp2, config);
            srv2.complete_handshake_half_rtt(refusal, true)
                .await
                .unwrap();
            let _ = srv2.tcp.shutdown().await;
        });

        // Case 1: verify `Metered::handshake()` itself decrypted & buffered the greeting
        // before any NNTP line read runs, then verify `STAT` works on the connection.
        let usage = Arc::new(Usage::default());
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let client_cfg = Arc::new(tls::client_config(false).unwrap());
        let name = ServerName::try_from("localhost".to_owned()).unwrap();
        let tls_conn = UnbufferedClientConnection::new(client_cfg, name).unwrap();
        let mut metered = Metered::new(
            tcp,
            Some(tls_conn),
            Some(Arc::clone(&usage)),
            Arc::new(Link::new()),
        );
        metered.handshake().await.unwrap();
        assert_eq!(
            metered.plain_buffered_len(),
            greeting.len(),
            "handshake() must preserve half-RTT greeting in plain before greeting read"
        );
        assert_eq!(usage.used(), greeting.len() as u64);
        assert_eq!(metered.unpaid, greeting.len() as u64);
        let mut conn = Connection {
            stream: metered,
            line: Vec::new(),
            write_buf: Vec::new(),
            pending: VecDeque::new(),
            timeout: Duration::from_secs(5),
            timing: Timing::default(),
            bandwidth: None,
            base_usage: Some(usage),
            uncapped: false,
        };
        assert_eq!(conn.read_status().await.unwrap(), 200);
        conn.send_stat("ok@test").unwrap();
        conn.flush().await.unwrap();
        conn.read_stat().await.unwrap();
        drop(conn);

        // Case 2: half-RTT 502 refusal + close_notify must classify as ConnectionLimit,
        // not a TLS handshake EOF error.
        let endpoint = Endpoint::new(
            "localhost",
            port,
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let Err(err) = Connection::connect(&endpoint).await else {
            panic!("half-RTT 502 refusal must fail connect");
        };
        assert!(
            matches!(err, Error::ConnectionLimit { .. }),
            "expected ConnectionLimit from half-RTT 502 + close_notify, got {err:?}"
        );

        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn tls_post_handshake_key_update_mid_pipeline() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 2, 20 * 1024);
        let config =
            infinidysk_testkit::self_signed_server_config_for(&[&rustls::version::TLS13]).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let articles = corpus.articles.clone();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut srv = TestTlsServer::new(tcp, config);
            srv.complete_handshake().await.unwrap();
            srv.write_plain(b"200 ready\r\n").await.unwrap();

            let cmd1 = srv.read_line().await.unwrap().unwrap();
            assert!(cmd1.starts_with("BODY <"), "{cmd1}");
            let mut r1 = format!("222 0 <{}>\r\n", articles[0].message_id).into_bytes();
            r1.extend_from_slice(&articles[0].wire);
            srv.write_plain(&r1).await.unwrap();

            let cmd2 = srv.read_line().await.unwrap().unwrap();
            assert!(cmd2.starts_with("BODY <"), "{cmd2}");

            // Force a TLS 1.3 KeyUpdate(UpdateRequested) before sending r2: the client
            // must rotate its rx key inside `drain_buffered` to decrypt r2, then piggyback
            // its KeyUpdate reply and rotate its tx key on the next command (STAT).
            srv.conn.refresh_traffic_keys().unwrap();
            srv.flush_tls().await.unwrap();

            let mut r2 = format!("222 0 <{}>\r\n", articles[1].message_id).into_bytes();
            r2.extend_from_slice(&articles[1].wire);
            srv.write_plain(&r2).await.unwrap();

            let cmd3 = srv.read_line().await.unwrap().unwrap();
            assert_eq!(cmd3, format!("STAT <{}>\r\n", articles[1].message_id));
            srv.write_plain(format!("223 0 <{}>\r\n", articles[1].message_id).as_bytes())
                .await
                .unwrap();
        });

        let endpoint = Endpoint::new(
            "localhost",
            port,
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let b1 = conn.body(&corpus.articles[0].message_id).await.unwrap();
        assert_eq!(b1.data.as_ref(), &corpus.data[..20 * 1024]);
        let b2 = conn.body(&corpus.articles[1].message_id).await.unwrap();
        assert_eq!(b2.data.as_ref(), &corpus.data[20 * 1024..]);
        conn.send_stat(&corpus.articles[1].message_id).unwrap();
        conn.flush().await.unwrap();
        conn.read_stat().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn tls_pipelined_flush_preserves_buffered_unread_replies_without_copying_to_plain() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 2, 24 * 1024);
        let id0 = corpus.articles[0].message_id.clone();
        let id1 = corpus.articles[1].message_id.clone();
        let wire1_len = corpus.articles[1].wire.len();
        let server = LoopbackServer::start_tls(corpus.articles.clone())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "localhost",
            server.addr().port(),
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();

        conn.send_body(&id0).unwrap();
        conn.send_body(&id1).unwrap();
        conn.flush().await.unwrap();

        // Wait until both full BODY replies sit in the kernel socket buffer before
        // reading BODY 0, so BODY 0 pulls BODY 1's ciphertext into `rx_buf`.
        let total_wire = corpus.articles[0].wire.len() + wire1_len;
        let mut peek = vec![0u8; READ_BUFFER_LEN];
        tokio::time::timeout(Duration::from_secs(5), async {
            while conn.stream.tcp.peek(&mut peek).await.unwrap() < total_wire {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both BODY replies reach socket");

        let b0 = conn.read_body().await.unwrap();
        assert_eq!(b0.data.as_ref(), &corpus.data[..24 * 1024]);
        let rx_before_flush = conn.stream.rx_buffered().len();
        let plain_before_flush = conn.stream.plain_buffered_len();
        assert!(
            rx_before_flush > 16 * 1024,
            "BODY 1 ciphertext should remain buffered in rx_buf: {rx_before_flush}"
        );

        // Flush a new pipelined STAT while BODY 1 ciphertext is buffered in `rx_buf`.
        // `write_all_flushed` must not decrypt or copy BODY 1 into `plain`.
        conn.send_stat(&id1).unwrap();
        conn.flush().await.unwrap();
        assert_eq!(conn.stream.rx_buffered().len(), rx_before_flush);
        assert_eq!(conn.stream.plain_buffered_len(), plain_before_flush);

        let b1 = conn.read_body().await.unwrap();
        assert_eq!(b1.data.as_ref(), &corpus.data[24 * 1024..]);
        conn.read_stat().await.unwrap();
    }

    #[tokio::test]
    async fn tls_clean_close_notify_vs_unclean_tcp_eof() {
        for (clean, with_key_update) in [(true, false), (true, true), (false, false)] {
            let config =
                infinidysk_testkit::self_signed_server_config_for(&[&rustls::version::TLS13])
                    .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut srv = TestTlsServer::new(tcp, config);
                srv.complete_handshake().await.unwrap();
                srv.write_plain(b"200 ready\r\n").await.unwrap();
                let _ = close_rx.await;
                if with_key_update {
                    srv.conn.refresh_traffic_keys().unwrap();
                }
                if clean {
                    srv.conn.send_close_notify();
                    srv.flush_tls().await.unwrap();
                }
                let _ = srv.tcp.shutdown().await;
            });

            let endpoint = Endpoint::new(
                "localhost",
                port,
                TlsMode::Unverified,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            let mut conn = Connection::connect(&endpoint).await.unwrap();
            let _ = close_tx.send(());
            let err = conn.read_status().await.unwrap_err();
            if clean {
                assert!(
                    matches!(err, Error::Closed),
                    "close_notify must report Error::Closed, got {err:?}"
                );
            } else {
                assert!(
                    matches!(&err, Error::Io(io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof),
                    "unclean TCP EOF without close_notify must report UnexpectedEof, got {err:?}"
                );
            }
            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn tls_hung_up_ignores_key_update_and_wakes_on_notice_without_double_billing() {
        let config =
            infinidysk_testkit::self_signed_server_config_for(&[&rustls::version::TLS13]).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let notice = b"400 idle timeout\r\n";
        let (send_ku_tx, send_ku_rx) = tokio::sync::oneshot::channel::<()>();
        let (ku_sent_tx, ku_sent_rx) = tokio::sync::oneshot::channel::<()>();
        let (send_notice_tx, send_notice_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut srv = TestTlsServer::new(tcp, config);
            srv.complete_handshake().await.unwrap();
            srv.write_plain(b"200 ready\r\n").await.unwrap();
            send_ku_rx.await.unwrap();
            srv.conn.refresh_traffic_keys().unwrap();
            srv.flush_tls().await.unwrap();
            let _ = ku_sent_tx.send(());
            send_notice_rx.await.unwrap();
            srv.write_plain(notice).await.unwrap();
            // Keep socket open until client reads the notice.
            let _ = srv.read_line().await;
        });

        let usage = Arc::new(Usage::default());
        let endpoint = Endpoint::new(
            "localhost",
            port,
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage));
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        let after_greeting = usage.used();

        let _ = send_ku_tx.send(());
        ku_sent_rx.await.unwrap();
        // `hung_up()` must consume the KeyUpdate silently and stay pending.
        assert!(
            tokio::time::timeout(Duration::from_millis(80), conn.hung_up())
                .await
                .is_err(),
            "hung_up must not wake on a post-handshake KeyUpdate"
        );
        assert_eq!(usage.used(), after_greeting);

        let _ = send_notice_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), conn.hung_up())
            .await
            .expect("hung_up wakes on unasked 400 notice");
        assert_eq!(usage.used(), after_greeting + notice.len() as u64);
        assert_eq!(conn.stream.unpaid, after_greeting + notice.len() as u64);

        let reason = conn.hang_up_reason().await;
        assert!(
            matches!(reason, Error::Status { code: 400, .. }),
            "{reason:?}"
        );
        assert_eq!(usage.used(), after_greeting + notice.len() as u64);
        assert_eq!(conn.stream.unpaid, after_greeting + notice.len() as u64);
        drop(conn);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn tls_session_resumption_across_endpoint_connections() {
        let config =
            infinidysk_testkit::self_signed_server_config_for(&[&rustls::version::TLS13]).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut srv = TestTlsServer::new(tcp, Arc::clone(&config));
                srv.complete_handshake().await.unwrap();
                // rustls emits TLS 1.3 NewSessionTicket messages on handshake completion;
                // flush them together with the greeting so the client stores a ticket.
                srv.write_plain(b"200 ready\r\n").await.unwrap();
                let cmd = srv.read_line().await.unwrap().unwrap();
                assert_eq!(cmd, "STAT <ticket@test>\r\n");
                srv.write_plain(b"223 0 <ticket@test>\r\n").await.unwrap();
            }
        });

        let endpoint = Endpoint::new(
            "localhost",
            port,
            TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut first = Connection::connect(&endpoint).await.unwrap();
        assert_eq!(
            first.stream.handshake_kind(),
            Some(rustls::HandshakeKind::Full)
        );
        first.send_stat("ticket@test").unwrap();
        first.flush().await.unwrap();
        first.read_stat().await.unwrap();
        drop(first);

        let mut second = Connection::connect(&endpoint).await.unwrap();
        assert_eq!(
            second.stream.handshake_kind(),
            Some(rustls::HandshakeKind::Resumed),
            "second connection from the same Endpoint must resume the TLS session"
        );
        second.send_stat("ticket@test").unwrap();
        second.flush().await.unwrap();
        second.read_stat().await.unwrap();
        drop(second);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn tls_trickled_odd_chunks_and_compaction_across_multiple_articles() {
        // 3 * 64 KB > READ_BUFFER_LEN (128 KB), relayed in 333-byte chunks so every TLS
        // record splits across odd boundaries and forces repeated compaction shifts.
        let corpus = infinidysk_testkit::Corpus::generate(1025, 3, 64 * 1024);
        let server = LoopbackServer::start_tls(corpus.articles.clone())
            .await
            .unwrap();
        let backend_addr = server.addr();
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            let (client_sock, _) = relay_listener.accept().await.unwrap();
            let _ = client_sock.set_nodelay(true);
            let backend_sock = TcpStream::connect(backend_addr).await.unwrap();
            let _ = backend_sock.set_nodelay(true);
            let (mut c_read, mut c_write) = client_sock.into_split();
            let (mut b_read, mut b_write) = backend_sock.into_split();
            let c2b = tokio::spawn(async move {
                let _ = tokio::io::copy(&mut c_read, &mut b_write).await;
            });
            let mut buf = [0u8; 333];
            loop {
                match b_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if c_write.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        let _ = c_write.flush().await;
                    }
                }
            }
            c2b.abort();
        });

        let endpoint = Endpoint::new(
            "localhost",
            relay_addr.port(),
            TlsMode::Unverified,
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        for article in &corpus.articles {
            conn.send_body(&article.message_id).unwrap();
        }
        conn.flush().await.unwrap();
        for (i, _) in corpus.articles.iter().enumerate() {
            let body = conn.read_body().await.unwrap();
            let start = i * 64 * 1024;
            assert_eq!(body.data.as_ref(), &corpus.data[start..start + 64 * 1024]);
        }
        drop(conn);
        relay.abort();
        let _ = relay.await;
    }
}
