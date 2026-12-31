//! Open reads of item files, for the dashboard, and their optional traces.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, SeekFrom};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

use infinidysk_core::ItemId;
pub use infinidysk_core::trace::ReadStage;
use infinidysk_core::trace::{Event, Reply, Trace};
use infinidysk_core::wait::{Watch, age, now_ns};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};

use crate::{Hosted, Reader};

/// Finished traced reads kept for inspection.
const KEPT_TRACES: usize = 20;
/// Finished reads kept for [`Sessions::take_ended`] before the oldest are dropped.
const KEPT_ENDED: usize = 10_000;
/// Keep a player that closes its file between ranges safe from automatic repair.
const READ_HOLD: Duration = Duration::from_mins(15);
/// Shorter waits for data are covered by a player's buffer, not stalls.
const MIN_STALL: Duration = Duration::from_secs(1);
/// Shorter pauses between a reader's requests are not traced as idle.
const MIN_IDLE: Duration = Duration::from_millis(50);
/// Faster FUSE metadata calls are only counted, not listed, while tracing.
const MIN_OP: Duration = Duration::from_millis(1);
/// Slow FUSE metadata calls listed while tracing; the oldest go first.
const KEPT_OPS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Fuse,
    WebDav,
}

impl Delivery {
    pub const ALL: [Self; 2] = [Self::Fuse, Self::WebDav];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fuse => "fuse",
            Self::WebDav => "webdav",
        }
    }
}

/// Who opened a file.
#[derive(Clone, Debug)]
pub struct Origin {
    pub delivery: Delivery,
    /// Process, pid and uid/gid (FUSE), or user agent and address (`WebDAV`). Best effort.
    pub client: String,
    /// Player id from a `/view` link, which lets the player find its own reads.
    pub player: Option<String>,
}

/// While set and unexpired, every new item read is traced with `capacity` events.
#[derive(Clone, Copy, Debug)]
pub struct Tracing {
    pub until: Instant,
    pub capacity: usize,
}

/// One open of one item file.
pub struct Session {
    pub id: u64,
    pub item: ItemId,
    pub path: String,
    pub delivery: Delivery,
    pub client: String,
    pub player: Option<String>,
    pub opened_at: SystemTime,
    pub size: u64,
    /// The account that serves the file; `None` for a Usenet file.
    pub hosted: Option<Hosted>,
    pub trace: Option<Arc<Trace>>,
    served: AtomicU64,
    pos: AtomicU64,
    /// Nanoseconds the first read that returned bytes waited in the stream: from its
    /// first pending poll to its bytes. `u64::MAX` before it.
    first_byte_ns: AtomicU64,
    stall_ns: AtomicU64,
    stalls: AtomicU64,
    seeks: AtomicU64,
    closed_at: OnceLock<SystemTime>,
    watch: Arc<Watch>,
    /// [`now_ns`] stamps: since when a read waits for data, and when one last returned.
    waiting_since: AtomicU64,
    last_read: AtomicU64,
    /// FUSE reads not answered yet.
    requests: Mutex<Vec<Listed>>,
    /// The FUSE file handle, once the open replied.
    handle: OnceLock<u64>,
}

struct Listed {
    id: u64,
    offset: u64,
    size: u32,
    arrived: Instant,
    stage: ReadStage,
    /// When `stage` began.
    since: Instant,
}

/// A read not answered yet.
#[derive(Clone, Copy, Debug)]
pub struct PendingRead {
    /// The FUSE request id (`unique`).
    pub request: u64,
    pub offset: u64,
    pub size: u32,
    /// Since the request reached the daemon.
    pub age: Duration,
    pub stage: ReadStage,
    /// Since it entered `stage`.
    pub stage_age: Duration,
}

impl Session {
    /// Bytes returned to the reader.
    pub fn served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }

    /// Read position.
    pub fn pos(&self) -> u64 {
        self.pos.load(Ordering::Relaxed)
    }

    pub fn closed_at(&self) -> Option<SystemTime> {
        self.closed_at.get().copied()
    }

    /// Stream wait of the first read that returned bytes: from its first pending poll to
    /// its bytes, zero when they were ready. Excludes time before that read reached the
    /// stream (FUSE ordering and handle-lock waits, the kernel, the player): not
    /// click-to-play time.
    pub fn first_byte(&self) -> Option<Duration> {
        match self.first_byte_ns.load(Ordering::Relaxed) {
            u64::MAX => None,
            ns => Some(Duration::from_nanos(ns)),
        }
    }

    /// Waits for data of at least 1 s, other than for the first byte and the first byte
    /// after a seek: how many, and their total.
    pub fn stalls(&self) -> (u64, Duration) {
        (
            self.stalls.load(Ordering::Relaxed),
            Duration::from_nanos(self.stall_ns.load(Ordering::Relaxed)),
        )
    }

    pub fn seeks(&self) -> u64 {
        self.seeks.load(Ordering::Relaxed)
    }

    /// The segment the reader is blocked on and the read-ahead budget it holds.
    pub fn watch(&self) -> &Watch {
        &self.watch
    }

    /// How long the current read has waited for data.
    pub fn waiting(&self) -> Option<Duration> {
        age(self.waiting_since.load(Ordering::Relaxed))
    }

    /// Time since a read last returned data.
    pub fn since_read(&self) -> Option<Duration> {
        age(self.last_read.load(Ordering::Relaxed))
    }

    /// FUSE reads not answered yet, oldest first.
    pub fn requests(&self) -> Vec<PendingRead> {
        self.requests_at(Instant::now())
    }

    /// FUSE reads that arrived by `now` and were not answered yet, with ages at `now`.
    pub fn requests_at(&self, now: Instant) -> Vec<PendingRead> {
        let requests = self.lock_requests();
        let mut pending: Vec<_> = requests
            .iter()
            .filter(|r| r.arrived <= now)
            .map(|r| PendingRead {
                request: r.id,
                offset: r.offset,
                size: r.size,
                age: now.saturating_duration_since(r.arrived),
                stage: r.stage,
                stage_age: now.saturating_duration_since(r.since),
            })
            .collect();
        drop(requests);
        pending.sort_by_key(|p| std::cmp::Reverse(p.age));
        pending
    }

    /// The FUSE file handle, once the open replied.
    pub fn handle(&self) -> Option<u64> {
        self.handle.get().copied()
    }

    /// FUSE open `request`, which reached the daemon at `arrived`, replied with `handle`.
    pub fn opened(&self, request: u64, handle: u64, inode: u64, arrived: Instant) {
        let _ = self.handle.set(handle);
        if let Some(trace) = &self.trace {
            let before = trace.started().saturating_duration_since(arrived);
            trace.record(Event::Opened {
                request,
                handle,
                inode,
                before_ns: u64::try_from(before.as_nanos()).unwrap_or(u64::MAX),
            });
        }
    }

    /// Lists FUSE read `id`, which reached the daemon at `arrived`, until the returned
    /// guard ends or drops.
    pub fn request(self: &Arc<Self>, id: u64, offset: u64, size: u32, arrived: Instant) -> Request {
        if let Some(trace) = &self.trace {
            trace.record_at(
                arrived,
                Event::Request {
                    request: id,
                    offset,
                    size,
                },
            );
        }
        self.lock_requests().push(Listed {
            id,
            offset,
            size,
            arrived,
            stage: ReadStage::Order,
            since: arrived,
        });
        Request {
            session: Arc::clone(self),
            id,
            ended: false,
        }
    }

    fn lock_requests(&self) -> MutexGuard<'_, Vec<Listed>> {
        self.requests.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A FUSE read listed on its session until it ends or drops. Dropped without
/// [`end`](Self::end), it was cancelled (or failed, when dropped by a panic).
pub struct Request {
    session: Arc<Session>,
    id: u64,
    ended: bool,
}

impl Request {
    pub fn stage(&self, stage: ReadStage) {
        if let Some(request) = self
            .session
            .lock_requests()
            .iter_mut()
            .find(|r| r.id == self.id)
        {
            request.stage = stage;
            request.since = Instant::now();
        }
        if let Some(trace) = &self.session.trace {
            trace.record(Event::RequestStage {
                request: self.id,
                stage,
            });
        }
    }

    /// The daemon answers with `bytes`, or an error.
    pub fn end(mut self, bytes: Option<usize>) {
        self.ended = true;
        let result = if bytes.is_some() {
            Reply::Data
        } else {
            Reply::Error
        };
        self.close(result, bytes.unwrap_or(0));
    }

    fn close(&self, result: Reply, bytes: usize) {
        if let Some(trace) = &self.session.trace {
            trace.record(Event::Replied {
                request: self.id,
                bytes: u32::try_from(bytes).unwrap_or(u32::MAX),
                result,
            });
        }
        self.session.lock_requests().retain(|r| r.id != self.id);
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if !self.ended {
            let result = if std::thread::panicking() {
                Reply::Error
            } else {
                Reply::Cancelled
            };
            self.close(result, 0);
        }
    }
}

/// A FUSE metadata call listed while tracing.
#[derive(Clone, Copy, Debug)]
pub struct FuseOp {
    pub op: &'static str,
    /// The FUSE request id (`unique`).
    pub request: u64,
    /// For lookup, the parent directory.
    pub inode: u64,
    /// For lookup, the inode found: the one a later open names.
    pub child: Option<u64>,
    /// Wall clock when it reached the daemon.
    pub arrived: SystemTime,
    pub took: Duration,
    /// `0` for success.
    pub errno: i32,
}

/// A FUSE metadata call in the daemon without a reply yet, while tracing.
#[derive(Clone, Copy, Debug)]
pub struct PendingOp {
    pub op: &'static str,
    pub request: u64,
    pub inode: u64,
    /// Wall clock when it reached the daemon.
    pub arrived: SystemTime,
    pub age: Duration,
}

/// Lists a metadata call as pending until dropped; see [`Sessions::begin_op`].
#[must_use]
pub struct OpInFlight<'a> {
    sessions: &'a Sessions,
    request: u64,
}

impl Drop for OpInFlight<'_> {
    fn drop(&mut self) {
        self.sessions.lock().pending.remove(&self.request);
    }
}

/// Slow FUSE metadata calls while tracing, with counts of what was not listed.
#[derive(Clone, Debug, Default)]
pub struct FuseOps {
    /// Oldest first.
    pub listed: VecDeque<FuseOp>,
    /// Calls seen while tracing, listed or not.
    pub seen: u64,
    /// Calls faster than the listing threshold.
    pub fast: u64,
    /// Listed calls pushed out by newer ones.
    pub dropped: u64,
}

impl FuseOps {
    /// Calls from this long are listed.
    pub const MIN: Duration = MIN_OP;
    /// Listed calls kept at most.
    pub const KEPT: usize = KEPT_OPS;
}

#[derive(Default)]
pub struct Sessions {
    next: AtomicU64,
    /// Bytes served since start, indexed like [`Delivery::ALL`].
    served: [AtomicU64; 2],
    /// A tracing window was set, so metadata calls take the lock to be noted.
    traced: AtomicBool,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    open: Vec<Arc<Session>>,
    playback: Playback,
    /// Newest last.
    finished: VecDeque<Arc<Session>>,
    /// Every finished read since the last [`Sessions::take_ended`].
    ended: VecDeque<Arc<Session>>,
    /// Set during final shutdown accounting; refuses any new tracked read.
    sealed: bool,
    /// Marked on every tracked read start, for [`Sessions::watch_while_idle`].
    started: tokio::sync::watch::Sender<()>,
    tracing: Option<Tracing>,
    ops: FuseOps,
    /// Metadata calls without a reply, by request id: op, inode, arrival.
    pending: HashMap<u64, (&'static str, u64, Instant)>,
}

/// Only the last positive read matters. Dashboard history can be drained or evicted.
struct Playback {
    started: Instant,
    swept: Instant,
    recent: HashMap<ItemId, Instant>,
}

impl Default for Playback {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            swept: now,
            recent: HashMap::new(),
        }
    }
}

impl Playback {
    fn prune(&mut self, now: Instant) {
        if now.duration_since(self.swept) >= READ_HOLD {
            self.recent
                .retain(|_, at| now.duration_since(*at) < READ_HOLD);
            self.swept = now;
        }
    }
}

impl Sessions {
    /// Finished reads [`take_ended`](Self::take_ended) holds at most; a full list may
    /// have dropped older ones.
    pub const ENDED_CAPACITY: usize = KEPT_ENDED;

    /// Bytes served since start by `delivery`.
    pub fn served(&self, delivery: Delivery) -> u64 {
        self.served[delivery as usize].load(Ordering::Relaxed)
    }

    /// Reads finished since the last call, oldest first.
    pub fn take_ended(&self) -> Vec<Arc<Session>> {
        self.lock().ended.drain(..).collect()
    }

    /// Stops any future tracked read from starting and returns whether none is still open.
    /// Runs under the same lock as registration and `Guard::drop`, so `true` proves every
    /// tracked read has already moved into [`take_ended`](Self::take_ended) and none can follow.
    pub fn seal_and_check_empty(&self) -> bool {
        let mut inner = self.lock();
        inner.sealed = true;
        inner.open.is_empty()
    }

    /// `None` while a tracked read is open or the registry is sealed. Otherwise a receiver
    /// that is marked changed by the next tracked read start, even one that closes before
    /// the receiver is checked. Runs under the same lock as registration, so no start can
    /// fall between the idle check and the subscription. The receiver errors once the
    /// registry is dropped.
    pub fn watch_while_idle(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        let inner = self.lock();
        (!inner.sealed && inner.open.is_empty()).then(|| inner.started.subscribe())
    }

    /// Whether a read of one of `ids` is open, or finished and not yet taken by
    /// [`take_ended`](Self::take_ended); also `true` while that list is full, since it may
    /// have dropped one. Takes nothing.
    pub fn has_unread_activity(&self, ids: &HashSet<ItemId>) -> bool {
        let inner = self.lock();
        inner.ended.len() >= KEPT_ENDED
            || inner
                .open
                .iter()
                .chain(&inner.ended)
                .any(|s| ids.contains(&s.item))
    }

    pub fn set_tracing(&self, tracing: Option<Tracing>) {
        let mut inner = self.lock();
        self.traced.store(tracing.is_some(), Ordering::Relaxed);
        inner.tracing = tracing;
    }

    /// The tracing window, if still running.
    pub fn tracing(&self) -> Option<Tracing> {
        self.lock().tracing.filter(|t| t.until > Instant::now())
    }

    /// Lists FUSE metadata call `op` as pending while tracing, until the guard drops, so
    /// a pack exported during a hang shows calls that never finished.
    pub fn begin_op(
        &self,
        op: &'static str,
        request: u64,
        inode: u64,
        arrived: Instant,
    ) -> Option<OpInFlight<'_>> {
        if !self.traced.load(Ordering::Relaxed) {
            return None;
        }
        let mut inner = self.lock();
        if inner.tracing.is_none_or(|t| t.until <= Instant::now()) {
            return None;
        }
        // The kernel bounds the requests in flight, so this map stays small.
        inner.pending.insert(request, (op, inode, arrived));
        drop(inner);
        Some(OpInFlight {
            sessions: self,
            request,
        })
    }

    /// Metadata calls without a reply, oldest first.
    pub fn pending_ops(&self) -> Vec<PendingOp> {
        let now = Instant::now();
        let wall = SystemTime::now();
        let mut pending: Vec<_> = self
            .lock()
            .pending
            .iter()
            .map(|(&request, &(op, inode, arrived))| {
                let age = now.saturating_duration_since(arrived);
                PendingOp {
                    op,
                    request,
                    inode,
                    arrived: wall.checked_sub(age).unwrap_or(SystemTime::UNIX_EPOCH),
                    age,
                }
            })
            .collect();
        pending.sort_by_key(|p| std::cmp::Reverse(p.age));
        pending
    }

    /// Notes FUSE metadata call `op` that reached the daemon at `arrived`, while tracing.
    pub fn fuse_op(
        &self,
        op: &'static str,
        request: u64,
        inode: u64,
        child: Option<u64>,
        arrived: Instant,
        errno: i32,
    ) {
        if !self.traced.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let took = now.saturating_duration_since(arrived);
        let op = (took >= MIN_OP).then(|| FuseOp {
            op,
            request,
            inode,
            child,
            arrived: SystemTime::now()
                .checked_sub(took)
                .unwrap_or(SystemTime::UNIX_EPOCH),
            took,
            errno,
        });
        let mut inner = self.lock();
        if inner.tracing.is_none_or(|t| t.until <= now) {
            return;
        }
        let ops = &mut inner.ops;
        ops.seen += 1;
        let Some(op) = op else {
            ops.fast += 1;
            return;
        };
        if ops.listed.len() == KEPT_OPS {
            ops.listed.pop_front();
            ops.dropped += 1;
        }
        ops.listed.push_back(op);
        drop(inner);
    }

    /// Slow FUSE metadata calls noted while tracing.
    pub fn fuse_ops(&self) -> FuseOps {
        self.lock().ops.clone()
    }

    /// Whether any file session is open, without copying the session list.
    pub fn has_open(&self) -> bool {
        !self.lock().open.is_empty()
    }

    /// Whether a Usenet file is open. For work that only competes for provider connections,
    /// which a hosted file does not use.
    pub fn has_open_usenet(&self) -> bool {
        self.lock().open.iter().any(|s| s.hosted.is_none())
    }

    /// Time until Health can try a destructive action. Explicit requests skip
    /// startup grace. Open handles and positive reads still protect the file.
    pub fn repair_delay(&self, item: ItemId, manual: bool) -> Option<Duration> {
        self.repair_delay_at(item, manual, Instant::now())
    }

    fn repair_delay_at(&self, item: ItemId, manual: bool, now: Instant) -> Option<Duration> {
        let mut inner = self.lock();
        if inner.open.iter().any(|s| s.item == item) {
            return Some(READ_HOLD);
        }
        let playback = &mut inner.playback;
        playback.prune(now);
        let since = playback
            .recent
            .get(&item)
            .copied()
            .or_else(|| (!manual).then_some(playback.started))?;
        drop(inner);
        READ_HOLD
            .checked_sub(now.saturating_duration_since(since))
            .filter(|d| !d.is_zero())
    }

    pub fn open(&self) -> Vec<Arc<Session>> {
        self.lock().open.clone()
    }

    /// Traced reads, open and finished, newest first.
    pub fn traced(&self) -> Vec<Arc<Session>> {
        let inner = self.lock();
        let mut traced: Vec<_> = inner
            .finished
            .iter()
            .chain(inner.open.iter().filter(|s| s.trace.is_some()))
            .cloned()
            .collect();
        drop(inner);
        traced.sort_by_key(|s| std::cmp::Reverse(s.id));
        traced
    }

    pub fn get(&self, id: u64) -> Option<Arc<Session>> {
        let inner = self.lock();
        inner
            .open
            .iter()
            .chain(&inner.finished)
            .find(|s| s.id == id)
            .cloned()
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        item: ItemId,
        path: String,
        size: u64,
        origin: Origin,
    ) -> Option<Guard> {
        self.start_from(item, path, size, origin, None)
    }

    /// [`start`](Self::start) for a file that `hosted` may serve.
    pub(crate) fn start_from(
        self: &Arc<Self>,
        item: ItemId,
        path: String,
        size: u64,
        origin: Origin,
        hosted: Option<Hosted>,
    ) -> Option<Guard> {
        let mut inner = self.lock();
        if inner.sealed {
            return None;
        }
        let trace = inner
            .tracing
            .filter(|t| t.until > Instant::now())
            .map(|t| Arc::new(Trace::new(t.capacity)));
        if let Some(trace) = &trace {
            trace.record(Event::Open { size });
        }
        let session = Arc::new(Session {
            id: self.next.fetch_add(1, Ordering::Relaxed),
            item,
            path,
            delivery: origin.delivery,
            client: origin.client,
            player: origin.player,
            opened_at: SystemTime::now(),
            size,
            hosted,
            trace,
            served: AtomicU64::new(0),
            pos: AtomicU64::new(0),
            first_byte_ns: AtomicU64::new(u64::MAX),
            stall_ns: AtomicU64::new(0),
            stalls: AtomicU64::new(0),
            seeks: AtomicU64::new(0),
            closed_at: OnceLock::new(),
            watch: Arc::default(),
            waiting_since: AtomicU64::new(0),
            last_read: AtomicU64::new(0),
            requests: Mutex::default(),
            handle: OnceLock::new(),
        });
        inner.open.push(Arc::clone(&session));
        inner.started.send_replace(());
        drop(inner);
        Some(Guard {
            session,
            sessions: Arc::clone(self),
            last_served: None,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps a session listed as open until dropped.
pub(crate) struct Guard {
    session: Arc<Session>,
    sessions: Arc<Sessions>,
    last_served: Option<Instant>,
}

impl Guard {
    pub(crate) fn trace(&self) -> Option<Arc<Trace>> {
        self.session.trace.clone()
    }

    pub(crate) fn watch(&self) -> Arc<Watch> {
        Arc::clone(&self.session.watch)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let session = &self.session;
        let _ = session.closed_at.set(SystemTime::now());
        let mut inner = self.sessions.lock();
        inner.open.retain(|s| !Arc::ptr_eq(s, session));
        if let Some(at) = self.last_served {
            let now = Instant::now();
            inner.playback.prune(now);
            if now.duration_since(at) < READ_HOLD {
                // Two handles can close in reverse read order.
                let last = inner.playback.recent.entry(session.item).or_insert(at);
                *last = (*last).max(at);
            }
        }
        if inner.ended.len() == KEPT_ENDED {
            inner.ended.pop_front();
        }
        inner.ended.push_back(Arc::clone(session));
        if let Some(trace) = &session.trace {
            trace.record(Event::End {
                bytes: session.served(),
            });
            if inner.finished.len() == KEPT_TRACES {
                inner.finished.pop_front();
            }
            inner.finished.push_back(Arc::clone(session));
        }
    }
}

/// An open file: its [`Reader`], and for item files the session counting its reads.
pub struct Handle {
    reader: Reader,
    session: Option<Guard>,
    /// Since when the reader has been waiting for data.
    waiting: Option<Instant>,
    /// When the last read returned, to trace pauses between reads.
    returned: Option<Instant>,
    /// A seek moved the position and no byte came since: the wait is seek latency.
    seeked: bool,
}

impl Handle {
    pub(crate) const fn new(reader: Reader, session: Option<Guard>) -> Self {
        Self {
            reader,
            session,
            waiting: None,
            returned: None,
            seeked: false,
        }
    }

    pub fn session(&self) -> Option<&Arc<Session>> {
        self.session.as_ref().map(|g| &g.session)
    }

    /// The caller reads no further than `end`, so read-ahead stops there.
    pub fn set_end(&mut self, end: u64) {
        self.reader.set_end(end);
    }

    /// Reads up to `max` bytes as a [`bytes::Bytes`] chunk (zero-copy for segment and
    /// archive reads), updating session accounting identically to [`AsyncRead::poll_read`].
    pub fn poll_chunk(
        &mut self,
        cx: &mut Context<'_>,
        max: usize,
    ) -> Poll<io::Result<Option<bytes::Bytes>>> {
        let result = self.reader.poll_chunk(cx, max);
        let outcome = match &result {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(Some(bytes))) => Poll::Ready(Ok(bytes.len() as u64)),
            Poll::Ready(Ok(None)) => Poll::Ready(Ok(0)),
            Poll::Ready(Err(_)) => Poll::Ready(Err(())),
        };
        self.account(outcome);
        result
    }

    /// Async wrapper around [`poll_chunk`](Self::poll_chunk).
    pub async fn read_chunk(&mut self, max: usize) -> io::Result<Option<bytes::Bytes>> {
        std::future::poll_fn(|cx| self.poll_chunk(cx, max)).await
    }

    fn account(&mut self, outcome: Poll<Result<u64, ()>>) {
        let Some(guard) = &mut self.session else {
            return;
        };
        let session = &guard.session;
        let now = Instant::now();
        if let (Some(trace), Some(returned)) = (&session.trace, self.returned.take()) {
            let idle = now.saturating_duration_since(returned);
            if idle >= MIN_IDLE {
                trace.record(Event::Idle {
                    ns: u64::try_from(idle.as_nanos()).unwrap_or(u64::MAX),
                });
            }
        }
        match outcome {
            Poll::Pending => {
                if self.waiting.is_none() {
                    session.waiting_since.store(now_ns(), Ordering::Relaxed);
                }
                self.waiting.get_or_insert(now);
            }
            Poll::Ready(Ok(n)) => {
                session.waiting_since.store(0, Ordering::Relaxed);
                session.last_read.store(now_ns(), Ordering::Relaxed);
                session.served.fetch_add(n, Ordering::Relaxed);
                session.pos.fetch_add(n, Ordering::Relaxed);
                guard.sessions.served[session.delivery as usize].fetch_add(n, Ordering::Relaxed);
                let waited = self
                    .waiting
                    .take()
                    .map(|at| now.saturating_duration_since(at));
                if n > 0 && session.first_byte_ns.load(Ordering::Relaxed) == u64::MAX {
                    let ns = waited.unwrap_or_default().as_nanos();
                    session
                        .first_byte_ns
                        .store(u64::try_from(ns).unwrap_or(u64::MAX - 1), Ordering::Relaxed);
                } else if let Some(waited) = waited.filter(|w| *w >= MIN_STALL && !self.seeked) {
                    let ns = u64::try_from(waited.as_nanos()).unwrap_or(u64::MAX);
                    session.stall_ns.fetch_add(ns, Ordering::Relaxed);
                    session.stalls.fetch_add(1, Ordering::Relaxed);
                }
                if n > 0 {
                    guard.last_served = Some(now);
                    self.seeked = false;
                }
                self.returned = Some(now);
            }
            Poll::Ready(Err(())) => {
                session.waiting_since.store(0, Ordering::Relaxed);
                self.waiting = None;
            }
        }
    }
}

#[allow(clippy::significant_drop_tightening)] // False positive: `this` borrows, it drops nothing.
impl AsyncRead for Handle {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.reader).poll_read(cx, buf);
        let outcome = match &result {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => Poll::Ready(Ok((buf.filled().len() - before) as u64)),
            Poll::Ready(Err(_)) => Poll::Ready(Err(())),
        };
        this.account(outcome);
        result
    }
}

#[allow(clippy::significant_drop_tightening)] // False positive: `this` borrows, it drops nothing.
impl AsyncSeek for Handle {
    fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        // The caller gave up a read that still waited.
        if this.waiting.take().is_some()
            && let Some(guard) = &this.session
        {
            guard.session.waiting_since.store(0, Ordering::Relaxed);
        }
        Pin::new(&mut this.reader).start_seek(position)
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.reader).poll_complete(cx);
        if let (Some(guard), Poll::Ready(Ok(to))) = (&this.session, &result) {
            let session = &guard.session;
            let from = session.pos.swap(*to, Ordering::Relaxed);
            if from != *to {
                session.seeks.fetch_add(1, Ordering::Relaxed);
                // A seek is the reader's request, not a pause.
                this.returned = None;
                this.seeked = true;
                if let Some(trace) = &session.trace {
                    trace.record(Event::Seek { from, to: *to });
                }
            }
        }
        result
    }
}

#[cfg(test)]
#[allow(clippy::significant_drop_tightening)] // Readers stay open to the end of a test.
mod tests {
    use std::io::Cursor;

    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    use super::*;

    /// Reads one byte after a simulated wait of `MIN_STALL`.
    async fn read_after_wait(handle: &mut Handle) {
        handle.waiting = Instant::now().checked_sub(MIN_STALL);
        handle.read_exact(&mut [0; 1]).await.unwrap();
    }

    #[tokio::test]
    async fn the_wait_after_a_seek_is_not_a_stall() {
        let sessions = Arc::new(Sessions::default());
        let origin = Origin {
            delivery: Delivery::WebDav,
            client: "test".into(),
            player: None,
        };
        let guard = sessions
            .start(ItemId::new(), "/f".into(), 8, origin)
            .expect("session open");
        let mut handle = Handle::new(Reader::Memory(Cursor::new(vec![0; 8])), Some(guard));
        let session = Arc::clone(handle.session().unwrap());
        handle.read_exact(&mut [0; 1]).await.unwrap();

        handle.seek(SeekFrom::Start(4)).await.unwrap();
        read_after_wait(&mut handle).await;
        assert_eq!(session.stalls().0, 0, "first byte after a seek");

        read_after_wait(&mut handle).await;
        assert_eq!(session.stalls().0, 1, "bytes clear the seek");
    }

    #[tokio::test]
    async fn repair_waits_from_the_latest_bytes_across_range_closes() {
        let sessions = Arc::new(Sessions::default());
        let item = ItemId::new();
        let start = sessions.lock().playback.started;
        let delay = |at| sessions.repair_delay_at(item, false, at);
        assert_eq!(delay(start), Some(READ_HOLD));
        assert_eq!(sessions.repair_delay_at(item, true, start), None);
        let open = |delivery| {
            let origin = Origin {
                delivery,
                client: String::new(),
                player: None,
            };
            let guard = sessions.start(item, "/f".into(), 2, origin).unwrap();
            Handle::new(Reader::Memory(Cursor::new(vec![1, 2])), Some(guard))
        };
        let mut first = open(Delivery::WebDav);
        assert_eq!(first.read_chunk(1).await.unwrap().unwrap()[0], 1);
        let earlier = first.session.as_ref().unwrap().last_served.unwrap();
        let mut second = open(Delivery::Fuse);
        second.seek(SeekFrom::Start(1)).await.unwrap();
        assert_eq!(second.read_u8().await.unwrap(), 2);
        // Model distinct read times even on a coarse monotonic clock.
        let served = second.session.as_ref().unwrap().last_served.unwrap();
        let latest = served.max(earlier + Duration::from_secs(1));
        second.session.as_mut().unwrap().last_served = Some(latest);
        assert_eq!(second.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(second.session.as_ref().unwrap().last_served, Some(latest));
        drop(second);
        assert_eq!(delay(latest + READ_HOLD), Some(READ_HOLD), "still open");
        drop(first);
        drop(open(Delivery::WebDav));
        for _ in 0..=KEPT_ENDED {
            drop(sessions.start(
                ItemId::new(),
                "/x".into(),
                1,
                Origin {
                    delivery: Delivery::Fuse,
                    client: String::new(),
                    player: None,
                },
            ));
        }
        assert!(sessions.take_ended().iter().all(|entry| entry.item != item));
        let tick = Duration::from_nanos(1);
        let before_expiry = latest + READ_HOLD.checked_sub(tick).unwrap();
        assert_eq!(
            sessions.repair_delay_at(item, true, before_expiry),
            Some(tick)
        );
        assert_eq!(delay(before_expiry), Some(tick));
        assert_eq!(delay(latest + READ_HOLD), None);
        assert_eq!(delay(latest + READ_HOLD * 2), None);
        assert!(sessions.lock().playback.recent.is_empty());
    }

    fn traced_session(sessions: &Arc<Sessions>) -> Guard {
        sessions.set_tracing(Some(Tracing {
            until: Instant::now() + Duration::from_secs(60),
            capacity: 100,
        }));
        let origin = Origin {
            delivery: Delivery::Fuse,
            client: "test".into(),
            player: None,
        };
        sessions
            .start(ItemId::new(), "/f".into(), 8, origin)
            .expect("session open")
    }

    #[test]
    fn unread_snapshot_sees_a_close_until_drain() {
        let sessions = Arc::new(Sessions::default());
        let guard = traced_session(&sessions);
        let member = guard.session.item;
        let ids = HashSet::from([member]);
        let other = HashSet::from([ItemId::new()]);
        assert!(sessions.has_unread_activity(&ids), "open");
        assert!(!sessions.has_unread_activity(&other));
        drop(guard);
        assert!(sessions.has_unread_activity(&ids), "closed, not taken yet");
        assert!(!sessions.has_unread_activity(&other));
        let ended = sessions.take_ended();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].item, member);
        assert!(!sessions.has_unread_activity(&ids), "taken");
    }

    #[test]
    fn requests_trace_their_stages_and_a_drop_is_a_cancellation() {
        let sessions = Arc::new(Sessions::default());
        let guard = traced_session(&sessions);
        let session = &guard.session;
        let arrived = Instant::now();
        session.opened(7, 3, 42, arrived);
        assert_eq!(session.handle(), Some(3));

        let done = session.request(8, 0, 4096, Instant::now());
        let dropped = session.request(9, 4096, 4096, Instant::now());
        done.stage(ReadStage::Lock);
        let pending = session.requests();
        assert_eq!(pending.len(), 2);
        let first = pending.iter().find(|p| p.request == 8).unwrap();
        assert_eq!(first.stage, ReadStage::Lock);
        assert!(first.stage_age <= first.age);

        done.stage(ReadStage::Read);
        done.end(Some(4096));
        drop(dropped);
        assert!(session.requests().is_empty());

        let summary = session.trace.as_ref().unwrap().summary();
        assert_eq!(summary.requests, 2);
        assert_eq!(summary.requests_cancelled, 1);
        assert_eq!(summary.requests_failed, 0);
        assert_eq!(summary.requests_pending, 0);
        assert!(summary.first_reply_ns.is_some());
        assert!(summary.open_before_ns.is_some());
    }

    #[test]
    fn metadata_calls_are_listed_only_while_tracing_and_when_slow() {
        let sessions = Arc::new(Sessions::default());
        let slow = Instant::now()
            .checked_sub(Duration::from_millis(5))
            .unwrap();
        sessions.fuse_op("lookup", 1, 1, None, slow, 0);
        assert_eq!(sessions.fuse_ops().seen, 0, "not tracing");
        assert!(sessions.begin_op("lookup", 1, 1, slow).is_none());

        let _guard = traced_session(&sessions);
        sessions.fuse_op("lookup", 2, 1, Some(7), Instant::now(), 0);
        sessions.fuse_op("lookup", 3, 5, Some(8), slow, 2);
        let ops = sessions.fuse_ops();
        assert_eq!(ops.seen, 2);
        let op = ops.listed.iter().find(|op| op.request == 3).unwrap();
        assert_eq!(
            (op.op, op.request, op.inode, op.child, op.errno),
            ("lookup", 3, 5, Some(8), 2)
        );
        assert!(op.took >= Duration::from_millis(5));
    }

    #[test]
    fn metadata_calls_without_a_reply_are_pending_until_they_finish() {
        let sessions = Arc::new(Sessions::default());
        let _guard = traced_session(&sessions);
        let slow = Instant::now()
            .checked_sub(Duration::from_millis(5))
            .unwrap();
        let stuck = sessions.begin_op("open", 4, 9, slow).unwrap();
        let fresh = sessions.begin_op("getattr", 5, 9, Instant::now()).unwrap();
        let pending = sessions.pending_ops();
        let listed: Vec<_> = pending.iter().map(|p| (p.op, p.request, p.inode)).collect();
        assert_eq!(listed, [("open", 4, 9), ("getattr", 5, 9)], "oldest first");
        assert!(pending[0].age >= Duration::from_millis(5));
        drop(fresh);
        drop(stuck);
        assert!(sessions.pending_ops().is_empty());
    }

    #[tokio::test]
    async fn watch_while_idle_refuses_open_reads_or_sees_the_next_start() {
        let sessions = Arc::new(Sessions::default());
        let open = || {
            let origin = Origin {
                delivery: Delivery::WebDav,
                client: String::new(),
                player: None,
            };
            sessions.start(ItemId::new(), "/f".into(), 1, origin)
        };

        // A read that opens first refuses the watch until it closes.
        let read = open().expect("session open");
        assert!(sessions.watch_while_idle().is_none(), "read open");
        drop(read);

        // A watch taken first sees a read that opened and closed before the check.
        let mut watch = sessions.watch_while_idle().expect("idle");
        assert!(!watch.has_changed().unwrap(), "nothing started yet");
        drop(open().expect("session open"));
        assert!(watch.has_changed().unwrap(), "short read seen after close");
        watch.changed().await.unwrap();

        assert!(sessions.seal_and_check_empty());
        assert!(sessions.watch_while_idle().is_none(), "sealed");
    }

    #[test]
    fn seal_and_check_empty_rejects_future_opens_and_reports_active_reads() {
        let sessions = Arc::new(Sessions::default());
        let origin = |delivery| Origin {
            delivery,
            client: "test".into(),
            player: None,
        };
        let dav = sessions
            .start(ItemId::new(), "/dav".into(), 8, origin(Delivery::WebDav))
            .expect("dav open before seal");
        let fuse = sessions
            .start(ItemId::new(), "/fuse".into(), 8, origin(Delivery::Fuse))
            .expect("fuse open before seal");

        assert!(
            !sessions.seal_and_check_empty(),
            "open sessions keep the check false"
        );
        assert!(
            sessions
                .start(
                    ItemId::new(),
                    "/late-dav".into(),
                    8,
                    origin(Delivery::WebDav)
                )
                .is_none(),
            "WebDAV opens are refused after sealing"
        );
        assert!(
            sessions
                .start(
                    ItemId::new(),
                    "/late-fuse".into(),
                    8,
                    origin(Delivery::Fuse)
                )
                .is_none(),
            "FUSE opens are refused after sealing"
        );

        drop(dav);
        assert!(!sessions.seal_and_check_empty(), "FUSE read is still open");
        drop(fuse);
        assert!(
            sessions.seal_and_check_empty(),
            "all tracked reads closed and registry stays sealed"
        );
        assert_eq!(sessions.take_ended().len(), 2);
        assert!(
            sessions
                .start(ItemId::new(), "/after".into(), 8, origin(Delivery::WebDav))
                .is_none()
        );
    }
}
