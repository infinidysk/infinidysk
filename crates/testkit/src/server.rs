use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_rustls::TlsAcceptor;

use crate::Article;
use crate::net::{LISTEN, TcpListener};

/// Simulated provider latency and per-connection bandwidth.
#[derive(Debug, Clone, Copy, Default)]
pub struct Impairment {
    /// Delay before the greeting and before each AUTHINFO reply.
    pub handshake_delay: Duration,
    /// Delay before each BODY response.
    pub response_delay: Duration,
    /// Article body bytes per second per connection; `None` is unlimited.
    pub bandwidth: Option<u64>,
}

const BODY_CHUNK: usize = 64 * 1024;

#[derive(Clone, Copy, Default)]
struct Behavior {
    close_after: Option<usize>,
    impairment: Impairment,
    /// Zero-based BODY command (counted across connections) delayed by the duration;
    /// with `true`, after half its body is sent.
    stall: Option<(usize, Duration, bool)>,
    /// Connections refused at the greeting get no greeting instead of the refusal.
    hang: bool,
    /// STAT answers 223 for every ID, also one the server does not hold.
    stat_present: bool,
}

/// Where the server enforces its [slot limit](LoopbackServer::limit_slots), and the
/// status line it sends to a connection beyond it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Sends this line instead of the greeting and closes. A slot is taken on accept.
    /// A connection is refused when all slots are held or when more connections are
    /// open than the limit, refused ones included.
    Greeting(String),
    /// Greets, answers the AUTHINFO command that would succeed with this line and
    /// closes. A slot is taken on login, so unauthenticated connections hold none.
    Login(String),
}

impl Default for Refusal {
    /// `502 too many connections` at the greeting, as [`LoopbackServer::start_limited`].
    fn default() -> Self {
        Self::Greeting("502 too many connections".to_owned())
    }
}

/// How the server answers QUIT.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum QuitReply {
    /// `205 closing connection`, then close.
    #[default]
    Closing,
    /// This status line instead of 205, then close.
    Status(String),
    /// No reply. The connection stays open until the client closes it.
    Hang,
}

struct SlotLimit {
    max: usize,
    refusal: Refusal,
}

/// Login, slot and QUIT state shared by all connections.
struct Sessions {
    authenticated: AtomicUsize,
    peak_authenticated: AtomicUsize,
    /// Slots taken by open connections plus closed ones not yet released.
    held_slots: AtomicUsize,
    refusals: AtomicUsize,
    body_drops: AtomicUsize,
    limit: Mutex<SlotLimit>,
    release_delay: Mutex<Duration>,
    release_now: watch::Sender<()>,
    login_holds: Mutex<VecDeque<HeldReply>>,
    quit: Mutex<QuitReply>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            authenticated: AtomicUsize::new(0),
            peak_authenticated: AtomicUsize::new(0),
            held_slots: AtomicUsize::new(0),
            refusals: AtomicUsize::new(0),
            body_drops: AtomicUsize::new(0),
            limit: Mutex::new(SlotLimit {
                max: usize::MAX,
                refusal: Refusal::default(),
            }),
            release_delay: Mutex::new(Duration::ZERO),
            release_now: watch::Sender::new(()),
            login_holds: Mutex::default(),
            quit: Mutex::default(),
        }
    }
}

impl Sessions {
    /// The slot maximum and refusal line when the limit applies at the greeting
    /// (`greeting`) or at login (`!greeting`).
    fn limit_at(&self, greeting: bool) -> Option<(usize, String)> {
        let limit = lock(&self.limit);
        match &limit.refusal {
            Refusal::Greeting(reply) if greeting => Some((limit.max, reply.clone())),
            Refusal::Login(reply) if !greeting => Some((limit.max, reply.clone())),
            _ => None,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One server-held slot. Dropping it releases the slot after the release delay.
struct Slot(Arc<Sessions>);

impl Slot {
    fn acquire(sessions: &Arc<Sessions>, max: usize) -> Option<Self> {
        sessions
            .held_slots
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < max).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(sessions)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let delay = *lock(&self.0.release_delay);
        match Handle::try_current() {
            Ok(runtime) if !delay.is_zero() => {
                let sessions = Arc::clone(&self.0);
                let mut release_now = sessions.release_now.subscribe();
                runtime.spawn(async move {
                    tokio::select! {
                        () = sleep(delay) => {}
                        _ = release_now.changed() => {}
                    }
                    sessions.held_slots.fetch_sub(1, Ordering::SeqCst);
                });
            }
            // No delay, or no runtime left to wait on.
            _ => {
                self.0.held_slots.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }
}

/// Counts one authenticated connection until dropped.
struct Authenticated(Arc<Sessions>);

impl Authenticated {
    fn new(sessions: &Arc<Sessions>) -> Self {
        let now = sessions.authenticated.fetch_add(1, Ordering::SeqCst) + 1;
        sessions.peak_authenticated.fetch_max(now, Ordering::SeqCst);
        Self(Arc::clone(sessions))
    }
}

impl Drop for Authenticated {
    fn drop(&mut self) {
        self.0.authenticated.fetch_sub(1, Ordering::SeqCst);
    }
}

/// NNTP server on `127.0.0.1` serving a fixed set of articles.
///
/// Accepts any AUTHINFO unless told to [refuse logins](Self::refuse_logins), answers BODY with 222 or 430, STAT with 223 or 430, DATE with
/// 111, QUIT with 205 unless told [otherwise](Self::answer_quit) and anything else with 500.
/// Pipelined commands are answered in request order. Stops accepting when dropped.
///
/// Counts open TCP connections, authenticated connections and server-held
/// [slots](Self::limit_slots) separately. A slot can outlive its connection by a
/// [release delay](Self::delay_slot_release), like a provider that frees a session late.
pub struct LoopbackServer {
    addr: SocketAddr,
    accept: Mutex<Option<JoinHandle<()>>>,
    acceptor: Acceptor,
    open: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    bodies: Arc<AtomicUsize>,
    body_counts: Arc<Mutex<HashMap<String, usize>>>,
    stats: Arc<AtomicUsize>,
    quits: Arc<AtomicUsize>,
    logins: Arc<AtomicUsize>,
}

/// Per message-id: BODY replies still to stall, for how long, and how many were.
type Stalls = Arc<Mutex<HashMap<String, (usize, Duration, usize)>>>;

/// Where a held reply waits for its release.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HoldAt {
    /// Before the STAT reply.
    Stat,
    /// Before the status line.
    Reply,
    /// After every data line, before the `=yend` trailer.
    Trailer,
    /// After half the body; the release closes the connection.
    Midway,
    /// After the status line, before any of the body; the release closes the connection.
    Status,
}

struct HeldReply {
    arrived: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
    at: HoldAt,
}

type Holds = Arc<Mutex<HashMap<String, HeldReply>>>;

/// Per message-id: the one-based BODY command from which the article is gone.
type Losses = Arc<Mutex<HashMap<String, usize>>>;

#[derive(Clone)]
struct Acceptor {
    articles: Arc<HashMap<String, Vec<u8>>>,
    primary_bytes: Arc<AtomicUsize>,
    duplicate_bytes: Arc<AtomicUsize>,
    tls: Option<TlsAcceptor>,
    behavior: Behavior,
    open: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    bodies: Arc<AtomicUsize>,
    body_counts: Arc<Mutex<HashMap<String, usize>>>,
    stats: Arc<AtomicUsize>,
    quits: Arc<AtomicUsize>,
    logins: Arc<AtomicUsize>,
    /// Status line for `AUTHINFO PASS`; `None` accepts every login.
    login_reply: LoginReply,
    stalls: Stalls,
    holds: Holds,
    losses: Losses,
    hang_up: Arc<watch::Sender<()>>,
    sessions: Arc<Sessions>,
}

type LoginReply = Arc<Mutex<Option<String>>>;

impl Acceptor {
    fn spawn(self, listener: TcpListener) -> JoinHandle<()> {
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let articles = Arc::clone(&self.articles);
                let tls = self.tls.clone();
                let now = self.open.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                let open_count = Arc::clone(&self.open);
                let (slot, rejected) = self.admit(now);
                let limit = Limit {
                    behavior: self.behavior,
                    primary_bytes: Arc::clone(&self.primary_bytes),
                    duplicate_bytes: Arc::clone(&self.duplicate_bytes),
                    rejected,
                    bodies: Arc::clone(&self.bodies),
                    body_counts: Arc::clone(&self.body_counts),
                    stats: Arc::clone(&self.stats),
                    quits: Arc::clone(&self.quits),
                    logins: Arc::clone(&self.logins),
                    login_reply: Arc::clone(&self.login_reply),
                    stalls: Arc::clone(&self.stalls),
                    holds: Arc::clone(&self.holds),
                    losses: Arc::clone(&self.losses),
                    hang_up: self.hang_up.subscribe(),
                    sessions: Arc::clone(&self.sessions),
                    slot,
                    authenticated: None,
                };
                // A failed connection only affects the test that owns it.
                tokio::spawn(async move {
                    let result = async {
                        stream.set_nodelay(true)?;
                        match tls {
                            None => serve(stream, articles, limit).await,
                            Some(tls) => serve(tls.accept(stream).await?, articles, limit).await,
                        }
                    }
                    .await;
                    open_count.fetch_sub(1, Ordering::SeqCst);
                    result
                });
            }
        })
    }

    /// Takes a slot for the `now`th open connection under a greeting limit, or returns
    /// the refusal line. Login limits take their slot later.
    fn admit(&self, now: usize) -> (Option<Slot>, Option<String>) {
        let Some((max, reply)) = self.sessions.limit_at(true) else {
            return (None, None);
        };
        let slot = (now <= max)
            .then(|| Slot::acquire(&self.sessions, max))
            .flatten();
        if slot.is_some() {
            return (slot, None);
        }
        self.sessions.refusals.fetch_add(1, Ordering::SeqCst);
        (None, Some(reply))
    }
}

impl LoopbackServer {
    pub async fn start(articles: impl IntoIterator<Item = Article>) -> io::Result<Self> {
        Self::start_with(articles, None, Behavior::default()).await
    }

    /// Delays handshakes and responses and throttles bodies like a remote provider.
    pub async fn start_impaired(
        articles: impl IntoIterator<Item = Article>,
        impairment: Impairment,
    ) -> io::Result<Self> {
        let behavior = Behavior {
            impairment,
            ..Behavior::default()
        };
        Self::start_with(articles, None, behavior).await
    }

    /// Greets connections beyond `max_connections` open at once with
    /// `502 too many connections` and closes them. Same as [`start`](Self::start)
    /// followed by [`limit_slots`](Self::limit_slots) with the default [`Refusal`].
    pub async fn start_limited(
        articles: impl IntoIterator<Item = Article>,
        max_connections: usize,
    ) -> io::Result<Self> {
        let server = Self::start(articles).await?;
        server.limit_slots(max_connections, Refusal::default());
        Ok(server)
    }

    /// Every connection is closed abruptly after answering `bodies` BODY commands,
    /// discarding any further pipelined requests.
    pub async fn start_dropping(
        articles: impl IntoIterator<Item = Article>,
        bodies: usize,
    ) -> io::Result<Self> {
        let behavior = Behavior {
            close_after: Some(bodies),
            ..Behavior::default()
        };
        Self::start_with(articles, None, behavior).await
    }

    /// Holds the reply to the `nth` (zero-based) BODY command received for `delay`,
    /// stalling that connection like a provider stuck on one article.
    pub async fn start_stalling(
        articles: impl IntoIterator<Item = Article>,
        nth: usize,
        delay: Duration,
    ) -> io::Result<Self> {
        let behavior = Behavior {
            stall: Some((nth, delay, false)),
            ..Behavior::default()
        };
        Self::start_with(articles, None, behavior).await
    }

    /// Like [`start_stalling`](Self::start_stalling), but sends half the body first.
    pub async fn start_stalling_midway(
        articles: impl IntoIterator<Item = Article>,
        nth: usize,
        delay: Duration,
    ) -> io::Result<Self> {
        let behavior = Behavior {
            stall: Some((nth, delay, true)),
            ..Behavior::default()
        };
        Self::start_with(articles, None, behavior).await
    }

    /// Like [`start_stalling`](Self::start_stalling), but connections beyond
    /// `max_connections` open at once are accepted and never greeted.
    pub async fn start_hanging(
        articles: impl IntoIterator<Item = Article>,
        max_connections: usize,
        nth: usize,
        delay: Duration,
    ) -> io::Result<Self> {
        let behavior = Behavior {
            stall: Some((nth, delay, false)),
            hang: true,
            ..Behavior::default()
        };
        let server = Self::start_with(articles, None, behavior).await?;
        server.limit_slots(max_connections, Refusal::default());
        Ok(server)
    }

    /// Answers STAT with 223 for every ID, like a provider whose index outlives its
    /// articles. BODY still answers 430 for an ID not in `articles`.
    pub async fn start_stat_present(
        articles: impl IntoIterator<Item = Article>,
    ) -> io::Result<Self> {
        let behavior = Behavior {
            stat_present: true,
            ..Behavior::default()
        };
        Self::start_with(articles, None, behavior).await
    }

    /// Implicit TLS with a fresh self-signed certificate for `localhost`.
    pub async fn start_tls(articles: impl IntoIterator<Item = Article>) -> io::Result<Self> {
        Self::start_with(articles, Some(self_signed()?), Behavior::default()).await
    }

    async fn start_with(
        articles: impl IntoIterator<Item = Article>,
        tls: Option<TlsAcceptor>,
        behavior: Behavior,
    ) -> io::Result<Self> {
        let articles: Arc<HashMap<String, Vec<u8>>> = Arc::new(
            articles
                .into_iter()
                .map(|a| (a.message_id, a.wire))
                .collect(),
        );
        let listener = TcpListener::bind((LISTEN, 0)).await?;
        let addr = listener.local_addr()?;
        let acceptor = Acceptor {
            articles,
            primary_bytes: Arc::default(),
            duplicate_bytes: Arc::default(),
            tls,
            behavior,
            open: Arc::default(),
            peak: Arc::default(),
            bodies: Arc::default(),
            body_counts: Arc::default(),
            stats: Arc::default(),
            quits: Arc::default(),
            logins: Arc::default(),
            login_reply: Arc::default(),
            stalls: Arc::default(),
            holds: Arc::default(),
            losses: Arc::default(),
            hang_up: Arc::new(watch::Sender::new(())),
            sessions: Arc::default(),
        };
        Ok(Self {
            addr,
            accept: Mutex::new(Some(acceptor.clone().spawn(listener))),
            open: Arc::clone(&acceptor.open),
            peak: Arc::clone(&acceptor.peak),
            bodies: Arc::clone(&acceptor.bodies),
            body_counts: Arc::clone(&acceptor.body_counts),
            stats: Arc::clone(&acceptor.stats),
            quits: Arc::clone(&acceptor.quits),
            logins: Arc::clone(&acceptor.logins),
            acceptor,
        })
    }

    /// Stops listening, so new connects are refused; open connections keep serving.
    pub async fn refuse(&self) {
        let accept = self
            .accept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(accept) = accept {
            accept.abort();
            let _ = accept.await;
        }
    }

    /// Listens again on the same port after [`refuse`](Self::refuse).
    pub async fn resume(&self) -> io::Result<()> {
        let listener = TcpListener::bind(self.addr).await?;
        let accept = self.acceptor.clone().spawn(listener);
        if let Some(old) = self
            .accept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(accept)
        {
            old.abort();
        }
        Ok(())
    }

    /// From now on, answers `AUTHINFO PASS` with `reply` (a full status line such as
    /// `481 Authentication failed`); `None` accepts logins again.
    pub fn refuse_logins(&self, reply: Option<&str>) {
        *self
            .acceptor
            .login_reply
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = reply.map(str::to_owned);
    }

    /// From now on, allows at most `max` server-held slots and refuses connections
    /// beyond them as `refusal` says. Slots already held stay held, even beyond `max`.
    pub fn limit_slots(&self, max: usize, refusal: Refusal) {
        *lock(&self.acceptor.sessions.limit) = SlotLimit { max, refusal };
    }

    /// Keeps the slot of each connection that closes from now on for `delay` after
    /// the close, so new connections may be refused while no connection is open.
    /// [`release_slots`](Self::release_slots) ends every pending delay early.
    pub fn delay_slot_release(&self, delay: Duration) {
        *lock(&self.acceptor.sessions.release_delay) = delay;
    }

    /// Wakes pending slot releases. Wait for [`held_slots`](Self::held_slots) to fall
    /// before attempting a replacement login.
    pub fn release_slots(&self) {
        self.acceptor.sessions.release_now.send_replace(());
    }

    /// Slots held right now: open connections that took one plus closed connections
    /// whose [release delay](Self::delay_slot_release) has not passed.
    #[must_use]
    pub fn held_slots(&self) -> usize {
        self.acceptor.sessions.held_slots.load(Ordering::SeqCst)
    }

    /// Connections refused by the [slot limit](Self::limit_slots), at the greeting or
    /// at login. Excludes logins refused by [`refuse_logins`](Self::refuse_logins).
    #[must_use]
    pub fn limit_refusals(&self) -> usize {
        self.acceptor.sessions.refusals.load(Ordering::SeqCst)
    }

    /// Open connections whose login the server has accepted.
    #[must_use]
    pub fn authenticated_connections(&self) -> usize {
        self.acceptor.sessions.authenticated.load(Ordering::SeqCst)
    }

    /// Most connections that were ever authenticated at the same time.
    #[must_use]
    pub fn peak_authenticated(&self) -> usize {
        self.acceptor
            .sessions
            .peak_authenticated
            .load(Ordering::SeqCst)
    }

    /// Holds the final AUTHINFO reply of the next login on any connection until
    /// released, before the slot limit is checked. Each call holds one more login, in
    /// arrival order. Returns the signals as [`hold_article`](Self::hold_article) does.
    pub fn hold_login(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived, arrival) = oneshot::channel();
        let (release, released) = oneshot::channel();
        lock(&self.acceptor.sessions.login_holds).push_back(HeldReply {
            arrived,
            release: released,
            at: HoldAt::Reply,
        });
        (arrival, release)
    }

    /// From now on, answers QUIT as `reply` says.
    pub fn answer_quit(&self, reply: QuitReply) {
        *lock(&self.acceptor.sessions.quit) = reply;
    }

    /// `AUTHINFO USER` commands received across all connections: logins tried.
    #[must_use]
    pub fn logins(&self) -> usize {
        self.logins.load(Ordering::SeqCst)
    }

    /// BODY commands received across all connections.
    #[must_use]
    pub fn body_commands(&self) -> usize {
        self.bodies.load(Ordering::SeqCst)
    }

    /// Connections closed by [`Self::start_dropping`] on the first BODY beyond the limit.
    #[must_use]
    pub fn body_drops(&self) -> usize {
        self.acceptor.sessions.body_drops.load(Ordering::SeqCst)
    }

    /// Encoded payload bytes written for all BODYs, including partial writes
    /// and drains. Excludes status lines.
    #[must_use]
    pub fn total_wire_bytes(&self) -> usize {
        self.acceptor.primary_bytes.load(Ordering::Relaxed) + self.duplicate_wire_bytes()
    }

    /// Encoded payload bytes written for second and subsequent BODYs per id,
    /// including partial writes and drained replies. Excludes the status line.
    #[must_use]
    pub fn duplicate_wire_bytes(&self) -> usize {
        self.acceptor.duplicate_bytes.load(Ordering::Relaxed)
    }

    /// BODY commands received per message-id across all connections.
    #[must_use]
    pub fn body_counts(&self) -> HashMap<String, usize> {
        self.body_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn stat_commands(&self) -> usize {
        self.stats.load(Ordering::SeqCst)
    }

    /// QUIT commands received across all connections.
    #[must_use]
    pub fn quit_commands(&self) -> usize {
        self.quits.load(Ordering::SeqCst)
    }

    /// Closes every open connection with `400 idle timeout`, like a provider dropping
    /// idle clients. New connections are unaffected.
    pub fn hang_up(&self) {
        self.acceptor.hang_up.send_replace(());
    }

    /// Like [`Self::hold_article`], for a STAT. A BODY for the same ID passes through.
    pub fn hold_stat(&self, message_id: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        self.hold(message_id, HoldAt::Stat)
    }

    /// Holds the next BODY reply until released; returns its arrival and release signals.
    pub fn hold_article(&self, message_id: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        self.hold(message_id, HoldAt::Reply)
    }

    /// Sends every data line of the next BODY reply, then holds its `=yend` trailer
    /// until released; returns the signals as [`hold_article`](Self::hold_article) does.
    pub fn hold_trailer(&self, message_id: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        self.hold(message_id, HoldAt::Trailer)
    }

    /// Sends the status line and half the body of the next BODY reply, then holds it.
    /// The release closes the connection mid-body, like a provider dropping it; the
    /// article's next BODY is answered whole. Returns the signals as
    /// [`hold_article`](Self::hold_article) does.
    pub fn drop_midway(&self, message_id: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        self.hold(message_id, HoldAt::Midway)
    }

    /// Sends the status line of the next BODY reply and nothing of its body, then holds
    /// it. The release closes the connection, as [`drop_midway`](Self::drop_midway)'s does.
    pub fn drop_after_status(
        &self,
        message_id: &str,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        self.hold(message_id, HoldAt::Status)
    }

    fn hold(&self, message_id: &str, at: HoldAt) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived, arrival) = oneshot::channel();
        let (release, released) = oneshot::channel();
        self.acceptor
            .holds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                message_id.to_owned(),
                HeldReply {
                    arrived,
                    release: released,
                    at,
                },
            );
        (arrival, release)
    }

    /// Holds the next `times` BODY replies for `message_id` for `delay` each.
    pub fn stall_article(&self, message_id: &str, times: usize, delay: Duration) {
        self.acceptor
            .stalls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(message_id.to_owned(), (times, delay, 0));
    }

    /// Answers 430 to the `nth` (one-based, per id) BODY for `message_id` and every later
    /// one, like a provider that drops the article between two reads. STAT is unaffected.
    pub fn lose_article(&self, message_id: &str, nth: usize) {
        lock(&self.acceptor.losses).insert(message_id.to_owned(), nth);
    }

    /// BODY replies for `message_id` stalled so far by [`stall_article`](Self::stall_article).
    #[must_use]
    pub fn stalled(&self, message_id: &str) -> usize {
        self.acceptor
            .stalls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(message_id)
            .map_or(0, |&(_, _, stalled)| stalled)
    }

    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Connections open right now.
    #[must_use]
    pub fn open_connections(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// Most connections that were ever open at the same time.
    #[must_use]
    pub fn peak_connections(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        if let Some(accept) = self
            .accept
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            accept.abort();
        }
    }
}

struct Limit {
    behavior: Behavior,
    primary_bytes: Arc<AtomicUsize>,
    duplicate_bytes: Arc<AtomicUsize>,
    /// The greeting refusal line for a connection beyond the slot limit.
    rejected: Option<String>,
    bodies: Arc<AtomicUsize>,
    body_counts: Arc<Mutex<HashMap<String, usize>>>,
    stats: Arc<AtomicUsize>,
    quits: Arc<AtomicUsize>,
    logins: Arc<AtomicUsize>,
    login_reply: LoginReply,
    stalls: Stalls,
    holds: Holds,
    losses: Losses,
    hang_up: watch::Receiver<()>,
    sessions: Arc<Sessions>,
    // Drop this count before another login can take the slot.
    authenticated: Option<Authenticated>,
    /// Released when the connection ends, after the release delay.
    slot: Option<Slot>,
}

impl Limit {
    /// Takes a slot for a login under a login limit, or returns the refusal line.
    fn login_slot(&mut self) -> Result<(), String> {
        if self.slot.is_some() {
            return Ok(());
        }
        let Some((max, reply)) = self.sessions.limit_at(false) else {
            return Ok(());
        };
        self.slot = Some(Slot::acquire(&self.sessions, max).ok_or_else(|| {
            self.sessions.refusals.fetch_add(1, Ordering::SeqCst);
            reply
        })?);
        Ok(())
    }

    fn take_hold(&self, id: &str, stat: bool) -> Option<HeldReply> {
        let mut holds = self.holds.lock().unwrap_or_else(PoisonError::into_inner);
        if (holds.get(id)?.at == HoldAt::Stat) == stat {
            holds.remove(id)
        } else {
            None
        }
    }
}

async fn delay(duration: Duration) {
    if !duration.is_zero() {
        sleep(duration).await;
    }
}

async fn write_body(
    write: &mut (impl AsyncWrite + Unpin),
    mut bytes: &[u8],
    count: &AtomicUsize,
) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = write.write(bytes).await?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        count.fetch_add(n, Ordering::Relaxed);
        bytes = &bytes[n..];
    }
    Ok(())
}

async fn serve<S: AsyncRead + AsyncWrite>(
    stream: S,
    articles: Arc<HashMap<String, Vec<u8>>>,
    mut limit: Limit,
) -> io::Result<()> {
    let (mut read, mut write) = tokio::io::split(stream);
    if limit.rejected.is_some() && limit.behavior.hang {
        tokio::io::copy(&mut read, &mut tokio::io::sink()).await?;
        return Ok(());
    }
    if let Some(reply) = &limit.rejected {
        write.write_all(format!("{reply}\r\n").as_bytes()).await?;
        return write.flush().await;
    }
    let impairment = limit.behavior.impairment;
    let mut lines = BufReader::new(read).lines();
    let mut remaining = limit.behavior.close_after.unwrap_or(usize::MAX);
    delay(impairment.handshake_delay).await;
    write.write_all(b"200 loopback ready\r\n").await?;

    loop {
        let line = tokio::select! {
            line = lines.next_line() => match line? {
                Some(line) => line,
                None => break,
            },
            _ = limit.hang_up.changed() => {
                write.write_all(b"400 idle timeout\r\n").await?;
                break;
            }
        };
        let (command, arg) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        match command.to_ascii_uppercase().as_str() {
            "AUTHINFO" => {
                delay(impairment.handshake_delay).await;
                let user = arg.get(..4).is_some_and(|w| w.eq_ignore_ascii_case("USER"));
                if user {
                    limit.logins.fetch_add(1, Ordering::SeqCst);
                }
                let refusal = limit
                    .login_reply
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                if refusal.is_some() && user {
                    write.write_all(b"381 password required\r\n").await?;
                } else {
                    let hold = lock(&limit.sessions.login_holds).pop_front();
                    if let Some(hold) = hold {
                        let _ = hold.arrived.send(());
                        let mut release = hold.release;
                        // A client that hangs up while held gives its slot back at once.
                        tokio::select! {
                            _ = &mut release => {}
                            gone = async {
                                lines.get_mut().fill_buf().await.map_or(true, <[u8]>::is_empty)
                            } => {
                                if gone {
                                    return Ok(());
                                }
                                // Pipelined input stays buffered until the release.
                                let _ = release.await;
                            }
                        }
                    }
                    if let Some(reply) = refusal {
                        write.write_all(format!("{reply}\r\n").as_bytes()).await?;
                    } else if let Err(reply) = limit.login_slot() {
                        write.write_all(format!("{reply}\r\n").as_bytes()).await?;
                        return write.flush().await;
                    } else {
                        // The client can check the count as soon as it reads the reply.
                        if limit.authenticated.is_none() {
                            limit.authenticated = Some(Authenticated::new(&limit.sessions));
                        }
                        write.write_all(b"281 authentication accepted\r\n").await?;
                    }
                }
            }
            "BODY" if remaining == 0 => {
                limit.sessions.body_drops.fetch_add(1, Ordering::SeqCst);
                // Signal EOF before dropping unread pipelined commands. On macOS
                // a bare close here can leave the client waiting for a timeout.
                return write.shutdown().await;
            }
            "BODY" => {
                remaining -= 1;
                let nth = limit.bodies.fetch_add(1, Ordering::SeqCst);
                let stall = limit
                    .behavior
                    .stall
                    .filter(|&(stalled, _, _)| stalled == nth);
                if let Some((_, duration, false)) = stall {
                    delay(duration).await;
                }
                delay(impairment.response_delay).await;
                let id = arg.trim().trim_start_matches('<').trim_end_matches('>');
                let (payload_bytes, received) = {
                    let mut counts = limit
                        .body_counts
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let count = counts.entry(id.to_owned()).or_default();
                    *count += 1;
                    let received = *count;
                    drop(counts);
                    let bytes = if received > 1 {
                        &limit.duplicate_bytes
                    } else {
                        &limit.primary_bytes
                    };
                    (bytes, received)
                };
                let lost = lock(&limit.losses)
                    .get(id)
                    .is_some_and(|&nth| received >= nth);
                let hold = limit.take_hold(id, false);
                let (hold, mut later_hold) = match hold {
                    Some(hold) if hold.at != HoldAt::Reply => (None, Some(hold)),
                    hold => (hold, None),
                };
                if let Some(hold) = hold {
                    let _ = hold.arrived.send(());
                    let _ = hold.release.await;
                }
                let held = limit
                    .stalls
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get_mut(id)
                    .filter(|(left, _, _)| *left > 0)
                    .map(|(left, duration, stalled)| {
                        *left -= 1;
                        *stalled += 1;
                        *duration
                    });
                if let Some(duration) = held {
                    delay(duration).await;
                }
                if let Some(wire) = articles.get(id).filter(|_| !lost) {
                    write
                        .write_all(format!("222 0 <{id}> body follows\r\n").as_bytes())
                        .await?;
                    let mut wire = wire.as_slice();
                    if let Some((_, duration, true)) = stall {
                        let (head, tail) = wire.split_at(wire.len() / 2);
                        write_body(&mut write, head, payload_bytes).await?;
                        write.flush().await?;
                        delay(duration).await;
                        wire = tail;
                    }
                    if let Some(hold) = later_hold
                        .take_if(|hold| matches!(hold.at, HoldAt::Midway | HoldAt::Status))
                    {
                        let sent = if hold.at == HoldAt::Midway {
                            wire.len() / 2
                        } else {
                            0
                        };
                        write_body(&mut write, &wire[..sent], payload_bytes).await?;
                        write.flush().await?;
                        let _ = hold.arrived.send(());
                        let _ = hold.release.await;
                        // Ends this connection; the client sees EOF mid-body.
                        return Ok(());
                    }
                    if let Some(hold) = later_hold {
                        let at = wire
                            .windows(5)
                            .rposition(|w| w == b"=yend")
                            .unwrap_or(wire.len());
                        let (data, trailer) = wire.split_at(at);
                        write_body(&mut write, data, payload_bytes).await?;
                        write.flush().await?;
                        let _ = hold.arrived.send(());
                        let _ = hold.release.await;
                        wire = trailer;
                    }
                    match impairment.bandwidth {
                        None => write_body(&mut write, wire, payload_bytes).await?,
                        Some(rate) => {
                            // Pace against a deadline so timer rounding does not accumulate.
                            let start = Instant::now();
                            let mut sent = 0u128;
                            for chunk in wire.chunks(BODY_CHUNK) {
                                write_body(&mut write, chunk, payload_bytes).await?;
                                sent += chunk.len() as u128;
                                let nanos = sent * 1_000_000_000 / u128::from(rate.max(1));
                                let nanos = u64::try_from(nanos).unwrap_or(u64::MAX);
                                sleep_until(start + Duration::from_nanos(nanos)).await;
                            }
                        }
                    }
                } else {
                    write.write_all(b"430 no such article\r\n").await?;
                }
            }
            "STAT" => {
                limit.stats.fetch_add(1, Ordering::SeqCst);
                delay(impairment.response_delay).await;
                let id = arg.trim().trim_start_matches('<').trim_end_matches('>');
                if let Some(hold) = limit.take_hold(id, true) {
                    let _ = hold.arrived.send(());
                    let _ = hold.release.await;
                }
                let reply = if limit.behavior.stat_present || articles.contains_key(id) {
                    format!("223 0 <{id}>\r\n")
                } else {
                    "430 no such article\r\n".to_owned()
                };
                write.write_all(reply.as_bytes()).await?;
            }
            "DATE" => write.write_all(b"111 20261013000000\r\n").await?,
            "QUIT" => {
                limit.quits.fetch_add(1, Ordering::SeqCst);
                let reply = lock(&limit.sessions.quit).clone();
                match reply {
                    QuitReply::Closing => write.write_all(b"205 closing connection\r\n").await?,
                    QuitReply::Status(reply) => {
                        write.write_all(format!("{reply}\r\n").as_bytes()).await?;
                    }
                    QuitReply::Hang => {
                        write.flush().await?;
                        // Silent until the client closes, or until `hang_up`.
                        loop {
                            tokio::select! {
                                line = lines.next_line() => if line?.is_none() {
                                    return Ok(());
                                },
                                _ = limit.hang_up.changed() => {
                                    write.write_all(b"400 idle timeout\r\n").await?;
                                    return write.flush().await;
                                }
                            }
                        }
                    }
                }
                break;
            }
            _ => write.write_all(b"500 unsupported command\r\n").await?,
        }
        write.flush().await?;
    }
    write.flush().await
}

/// A self-signed TLS server config for `localhost` supporting the given protocol versions.
pub fn self_signed_server_config_for(
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> io::Result<Arc<ServerConfig>> {
    self_signed_config(vec!["localhost".to_owned()], versions).map(|(_, config)| config)
}

/// A TLS config with a fresh self-signed certificate for `names`, which may be addresses,
/// and that certificate for a client to trust.
pub fn self_signed_config(
    names: Vec<String>,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> io::Result<(CertificateDer<'static>, Arc<ServerConfig>)> {
    let cert = rcgen::generate_simple_self_signed(names).map_err(io::Error::other)?;
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_protocol_versions(versions)
        .and_then(|b| {
            b.with_no_client_auth()
                .with_single_cert(vec![cert.cert.der().clone()], key)
        })
        .map_err(io::Error::other)?;
    Ok((cert.cert.der().clone(), Arc::new(config)))
}

/// A TLS acceptor with a fresh self-signed certificate for `localhost`.
pub(crate) fn self_signed() -> io::Result<TlsAcceptor> {
    let config = self_signed_server_config_for(rustls::DEFAULT_VERSIONS)?;
    Ok(TlsAcceptor::from(config))
}
