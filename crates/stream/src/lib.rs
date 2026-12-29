//! Seekable reads over a file's Usenet segments, fetched ahead of the reader in order.

mod cache;
mod disk;
mod early;
mod gaps;

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::{self, SeekFrom};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use infinidysk_core::repair::Omitted;
use infinidysk_core::trace::{Event, Probe, Step, Trace};
use infinidysk_core::wait::{Stage, Wait, Watch};
use infinidysk_nntp::{
    Blocker, Client, Demand, Error, Expect, HedgeHint, Placement, Progress, RepairKey, Streamed,
    Workload,
};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tokio::runtime::Handle;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, Sleep, sleep_until};

use cache::Priority;
pub use cache::{Cache, CacheConfig, CacheStats, DiskConfig};
pub use disk::{DiskStats, PinArticle, PinError, PinLease, PinMode, free_space};
#[cfg(feature = "bench")]
pub use early::ReadAheadHedge;
use early::{Completed, Early, FetchTask};
pub use gaps::Gaps;

/// Least segments fetched ahead for large-segment initial sizing.
const MIN_INITIAL_AHEAD: usize = 8;
/// Opening read-ahead byte floor for `< RAMP_SEGMENT_BYTES` segments on open-ended reads.
/// Covers a 2 s playback startup buffer at 25 Mbps (6.25 MB) plus worst-case intra-segment
/// start alignment in a single wave, while keeping cold probes and short seeks well below
/// full steady-state prefetch.
const SMALL_INITIAL_AHEAD_BYTES: u64 = 8_000_000;
/// Progressive ramp multiplier (`5 / 2 = 2.5x` delivered bytes) for open-ended reads:
/// reaches 20 MB at 8 MB delivered and full 60 MB at 24 MB delivered.
const RAMP_NUM: u64 = 5;
const RAMP_DEN: u64 = 2;
/// Cached opening reads stay lazy (ahead = 1, no prewarm) until the caller actually reads
/// past this many bytes, keeping warm header/open probes at zero provider traffic.
const LAZY_CACHE_BYTES: u64 = 2_000_000;
/// Open-ended read-ahead caps per-connection pipeline depth while delivered bytes are
/// below this threshold, then restores full `pipeline_depth` for steady-state throughput.
const PIPELINE_RAMP_BYTES: u64 = 12_000_000;
/// Limit page rereads to two default kernel read-ahead windows. Bound the gap
/// in articles as well, even when the file contains many small articles.
const REREAD_BYTES: u64 = 10_000_000;
const REREAD_SEGMENTS: usize = 16;
/// Cap on initial segment bytes queued for `>= RAMP_SEGMENT_BYTES` articles before
/// sequential reading ramps up.
const INITIAL_AHEAD_BYTES: u64 = 16 * 1024 * 1024;
/// Segments at least this large open with [`INITIAL_AHEAD_BYTES`] instead of
/// [`SMALL_INITIAL_AHEAD_BYTES`].
const RAMP_SEGMENT_BYTES: u64 = 1024 * 1024;
/// Reads shorter than this (to end of file) do not prewarm connections.
const MIN_PREWARM_BYTES: u64 = 8 * 1024 * 1024;
/// A head fetch slower than this multiple of the reader's median fetch time, and at
/// least [`MIN_HEDGE_DELAY`], is raced by a duplicate once a later segment has arrived,
/// or sooner while it still waits for a response and the preferred provider has room.
const HEDGE_FACTOR: u32 = 2;
const MIN_HEDGE_DELAY: Duration = Duration::from_millis(500);
/// Shortest silence that makes a body transfer hedgeable. A live provider sends a
/// body in small, steady reads; a longer gap is a lost connection or a stuck provider.
const MIN_TRANSFER_STALL: Duration = Duration::from_secs(1);
/// Upper bound on how long initial read-ahead waits for the window head to claim a
/// connection, so read-ahead can never stall indefinitely behind a blocked head.
const HEAD_GATE_TIMEOUT: Duration = Duration::from_secs(2);
/// Fetch times kept for the median.
const LATENCY_SAMPLES: usize = 32;
/// How often a late head checks again for a later arrival or spare capacity.
const HEDGE_RECHECK: Duration = Duration::from_millis(50);
/// Traced reads sample their read-ahead this often, while being read.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// Fetches at the front of the window whose bodies stream in as they arrive, so the
/// next segment's first bytes are ready when the reader gets there. The rest arrive
/// whole: streaming them too would hold a second copy of each body, outside the
/// budget, until it is read.
const STREAMED_FETCHES: usize = 2;

/// Why a segment was zero-filled: no provider has it, or every copy fails to decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Missing,
    Corrupt,
}

/// Told the layout index of every segment zero-filled for a [`Fault`].
pub type Report = Arc<dyn Fn(usize, Fault) + Send + Sync>;

/// Admit a segment before reading repairs, caches, filler or providers.
pub type Access = Arc<
    dyn for<'a> Fn(&'a str) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>
        + Send
        + Sync,
>;

/// Bytes standing in for a segment no provider can serve.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filler {
    #[default]
    Zeros,
    /// MPEG-TS null packets, which demuxers drop and resync after.
    Ts188,
    /// M2TS null packets: a zero 4-byte timestamp before each MPEG-TS packet.
    Ts192,
}

const TS_NULL_HEADER: [u8; 4] = [0x47, 0x1F, 0xFF, 0x10];

impl Filler {
    /// The filler for a file named `name`, by extension.
    pub fn for_name(name: &str) -> Self {
        let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
        if ext.eq_ignore_ascii_case("ts") {
            Self::Ts188
        } else if ext.eq_ignore_ascii_case("m2ts") || ext.eq_ignore_ascii_case("mts") {
            Self::Ts192
        } else {
            Self::Zeros
        }
    }

    /// `size` bytes for a gap at file offset `at`. Packets cut by the gap's edges stay
    /// zero: marking them null would make a demuxer drop real bytes around the gap.
    pub fn fill(self, at: u64, size: usize) -> Vec<u8> {
        let mut out = vec![0; size];
        let (packet, prefix) = match self {
            Self::Zeros => return out,
            Self::Ts188 => (188_usize, 0),
            Self::Ts192 => (192, 4),
        };
        let skew = usize::try_from(at % packet as u64).expect("below the packet size");
        let first = (packet - skew) % packet;
        for start in (first..).step_by(packet).take_while(|s| s + packet <= size) {
            let header = start + prefix;
            out[header..header + 4].copy_from_slice(&TS_NULL_HEADER);
            out[header + 4..start + packet].fill(0xFF);
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct Segment {
    /// Without angle brackets.
    pub message_id: String,
    /// Exact decoded size.
    pub size: u64,
    /// Where the layout puts the article in its posted file; a provider serving a copy
    /// posted elsewhere then fails over to one that fits.
    pub expect: Option<Expect>,
    /// The layout's sizes are measured, so a copy that fits nowhere is corrupt. Without
    /// it a fitting copy is only preferred, and with none the provider's copy is played.
    pub trusted: bool,
}

/// A file's segments in order.
#[derive(Debug)]
pub struct Layout {
    segments: Vec<Segment>,
    /// Cumulative end offset of each segment.
    ends: Vec<u64>,
    omitted: HashMap<usize, Omitted>,
}

impl Layout {
    pub fn new(segments: Vec<Segment>) -> Self {
        let ends = segments
            .iter()
            .scan(0_u64, |end, segment| {
                *end = end.saturating_add(segment.size);
                Some(*end)
            })
            .collect();
        Self {
            segments,
            ends,
            omitted: HashMap::new(),
        }
    }

    /// Attach trusted source identities only to exact, omitted layout slots.
    pub fn with_omitted(
        mut self,
        keys: impl IntoIterator<Item = (usize, Omitted)>,
    ) -> io::Result<Self> {
        for (index, key) in keys {
            let Some(segment) = self.segments.get(index) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "omitted segment index",
                ));
            };
            if !segment.message_id.is_empty()
                || !segment.trusted
                || segment.expect.map(|expect| expect.offset) != Some(key.range.start)
                || key.range.is_empty()
                || segment.size != key.range.len()
                || key.range.end > key.file_length
                || key.generation < 0
                || self.omitted.insert(index, key).is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "omitted segment identity",
                ));
            }
        }
        Ok(self)
    }

    pub fn len(&self) -> u64 {
        self.ends.last().copied().unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn start(&self, index: usize) -> u64 {
        index.checked_sub(1).map_or(0, |prev| self.ends[prev])
    }

    /// Exclusive segment end for the half-open byte range ending at `end`.
    fn end_index(&self, end: u64) -> usize {
        match end.min(self.len()) {
            0 => 0,
            end => self.locate(end - 1) + 1,
        }
    }

    /// Segment holding `offset`, which must be below [`len`](Self::len).
    fn locate(&self, offset: u64) -> usize {
        self.ends.partition_point(|&end| end <= offset)
    }
}

/// Decoded bytes all readers sharing it may hold, from before a segment's request until
/// the reader moves past it. Waiters are served first come, first served; a segment
/// larger than the whole budget waits until nothing else is held.
///
/// Only read-ahead waits: a segment a read is blocked on stops waiting and goes over
/// budget, so readers that hold their read-ahead without reading (an idle handle, a
/// client blocked on another file) can slow others but never freeze them.
/// Under contention a reader with ample ready data can defer refilling its
/// window. No reader reserves a share or gives up leases it already holds.
#[derive(Debug, Clone)]
pub struct Budget {
    semaphore: Arc<Semaphore>,
    bytes: usize,
    waiting: Arc<AtomicUsize>,
    account: Account,
    #[cfg(test)]
    waiter_entered: Arc<Notify>,
}

#[derive(Clone, Debug, Default)]
struct Account {
    usage: Arc<Mutex<Usage>>,
    /// Set on a playback reader's private clone. Its fetches share the identity.
    reader: Option<u64>,
}

#[derive(Debug, Default)]
struct Usage {
    next_reader: u64,
    playback: Share,
    other: Share,
    readers: HashMap<u64, Share>,
}

#[derive(Debug, Default)]
struct Share {
    bytes: usize,
    waiting: usize,
}

impl Account {
    fn usage(&self) -> std::sync::MutexGuard<'_, Usage> {
        self.usage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // Keep one entry per reader holding or waiting for bytes. Strict
    // analysis shares the semaphore but cannot make playback yield.
    fn update(&self, change: impl Fn(&mut Share)) {
        let mut usage = self.usage();
        let Some(id) = self.reader else {
            change(&mut usage.other);
            return;
        };
        change(&mut usage.playback);
        let share = usage.readers.entry(id).or_default();
        change(share);
        if share.bytes == 0 && share.waiting == 0 {
            usage.readers.remove(&id);
        }
    }
}

impl Budget {
    /// Return the advisory window and our charged bytes while a different
    /// playback reader waits. Stop extending if we already exceed our share.
    fn refill_limit(&self) -> Option<(usize, usize)> {
        let id = self.account.reader?;
        if self.waiters() == 0 {
            return None;
        }
        let usage = self.account.usage();
        let own = usage.readers.get(&id)?;
        if usage.playback.waiting <= own.waiting {
            return None;
        }
        let share = (self.bytes - usage.other.bytes) / usage.readers.len();
        Some((if own.bytes > share { 0 } else { share }, own.bytes))
    }

    fn hold(&self, permit: OwnedSemaphorePermit, watch: Option<Arc<Watch>>) -> Held {
        let bytes = permit.num_permits() as u64;
        if let Some(watch) = &watch {
            watch.hold(bytes);
        }
        self.account.update(|s| s.bytes += permit.num_permits());
        Held {
            permit,
            bytes,
            watch,
            account: self.account.clone(),
        }
    }

    pub fn new(bytes: usize) -> Self {
        let bytes = bytes.clamp(1, Semaphore::MAX_PERMITS);
        Self {
            semaphore: Arc::new(Semaphore::new(bytes)),
            bytes,
            waiting: Arc::default(),
            account: Account::default(),
            #[cfg(test)]
            waiter_entered: Arc::default(),
        }
    }

    /// Largest single lease: a lease is a u32, and any real segment is far below that.
    fn max_lease(&self) -> u32 {
        u32::try_from(self.bytes).unwrap_or(u32::MAX)
    }

    /// Bytes a new lease can take now: not held by a reader and not reserved for a
    /// waiting one.
    pub fn available(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Bytes held by completed leases; excludes bytes reserved for a waiting lease.
    pub fn held(&self) -> usize {
        let usage = self.account.usage();
        usage.playback.bytes + usage.other.bytes
    }

    /// All bytes the budget holds, held or not.
    pub const fn capacity(&self) -> usize {
        self.bytes
    }

    /// Lease acquisitions waiting for bytes to free up.
    pub fn waiters(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }
}

/// Counts a reader waiting on the [`Budget`] until dropped.
struct Waiting<'a>(&'a Budget);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.account.update(|s| s.waiting -= 1);
        self.0.waiting.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Budget one segment holds, counted on its reader's [`Watch`] until dropped.
struct Held {
    permit: OwnedSemaphorePermit,
    bytes: u64,
    watch: Option<Arc<Watch>>,
    account: Account,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.account
            .update(|s| s.bytes -= self.permit.num_permits());
        if let Some(watch) = &self.watch {
            watch.release(self.bytes);
        }
    }
}

/// One fetch's claim on the [`Budget`], taken only after the previous fetch of the same
/// reader took its own, so a reader's segments acquire in order and its head is never
/// starved by segments queued behind it.
struct Lease {
    budget: Budget,
    bytes: u32,
    previous: Option<oneshot::Receiver<()>>,
    acquired: oneshot::Sender<()>,
    /// Fires when the reader blocks on this segment: stop waiting, fetch unbudgeted.
    urgent: Arc<Notify>,
    watch: Option<Arc<Watch>>,
}

impl Lease {
    async fn acquire(self) -> Option<Held> {
        let Self {
            budget,
            bytes,
            previous,
            acquired,
            urgent,
            watch,
        } = self;
        // Keep the reader counted through the handoff to Held.
        let mut waiting = None;
        let wait = async {
            if let Some(previous) = previous {
                // An error means the previous fetch is gone, which also unblocks this one.
                let _ = previous.await;
            }
            let semaphore = Arc::clone(&budget.semaphore);
            if let Ok(permit) = Arc::clone(&semaphore).try_acquire_many_owned(bytes) {
                return Some(permit);
            }
            budget.waiting.fetch_add(1, Ordering::Relaxed);
            budget.account.update(|s| s.waiting += 1);
            waiting = Some(Waiting(&budget));
            #[cfg(test)]
            budget.waiter_entered.notify_one();
            semaphore.acquire_many_owned(bytes).await.ok()
        };
        let permit = tokio::select! {
            biased;
            permit = wait => permit,
            () = urgent.notified() => None,
        };
        let _ = acquired.send(());
        permit.map(|permit| budget.hold(permit, watch))
    }
}

/// A segment's bytes, their budget lease, and whether they are filler.
type Fetched = (Bytes, Option<Held>, bool);

struct Buffered {
    index: usize,
    data: Bytes,
    /// Only filler becomes stale when a pin finishes.
    filler_epoch: Option<u64>,
}

/// Releases the window head's gate when the head's task ends, including when the task
/// is aborted before its first poll, so initial read-ahead never waits out the timeout.
/// Only this reader's gate opens: a shared flight the head leads may outlive the task,
/// and readers that joined it wait for the flight's own connection claim.
struct ReleaseGate(Option<Demand>);

impl Drop for ReleaseGate {
    fn drop(&mut self) {
        if let Some(demand) = &self.0 {
            demand.release_gate();
        }
    }
}

struct Fetch {
    gap_epoch: u64,
    /// Also yields how long the request itself took and whether it hit a provider, for
    /// the hedge threshold.
    task: FetchTask,
    /// One early decision per scheduled primary, independent of head hedging.
    checked: bool,
    /// Primary error deferred during a race and whether it still gets a demand retry.
    failed: Option<(io::Error, bool)>,
    started: Instant,
    /// Active placement expectation of this head attempt, reused by its hedge.
    expect: Arc<Mutex<Option<Expect>>>,
    /// The reader has needed this fetch as its head.
    waited: bool,
    /// This segment already used its one transfer-timeout retry at a range or gap end.
    timeout_retried: bool,
    /// Bytes of a fetch the reader was already waiting on when it started, served
    /// before the whole article is in.
    partial: Option<Partial>,
    /// Its lease's [`Lease::urgent`], until fired.
    urgent: Option<Arc<Notify>>,
    /// Promotes this fetch from read-ahead to blocking when the reader reaches it.
    demand: Option<Demand>,
    /// Active blocking claim held while this reader waits on this fetch.
    blocker: Option<Blocker>,
    /// What it waits on, for hedging a stuck fetch and the reader's [`Watch`].
    wait: Option<Arc<Wait>>,
}

struct Partial {
    rx: mpsc::UnboundedReceiver<Arc<Streamed>>,
    /// Carries [`Progress::wanted`].
    wanted: Arc<AtomicBool>,
    /// The response the reader takes bytes from: its decode buffer, not a copy.
    body: Option<Arc<Streamed>>,
    /// Bytes of `body` published when last polled. The decoder publishes more
    /// meanwhile; a cancel goes by what the reader saw arrive.
    polled: usize,
    /// Ranges of `body` the reader has taken, sorted and merged; a seek can start one
    /// anywhere in the segment.
    served: Vec<std::ops::Range<usize>>,
    /// A new response began after the reader took bytes of an earlier one, so nothing
    /// more streams: the whole body is awaited and compared with what was served.
    stopped: bool,
}

impl Partial {
    fn new(rx: mpsc::UnboundedReceiver<Arc<Streamed>>, wanted: Arc<AtomicBool>) -> Self {
        Self {
            rx,
            wanted,
            body: None,
            polled: 0,
            served: Vec::new(),
            stopped: false,
        }
    }

    /// Bytes received so far that may be served.
    fn poll(&mut self, cx: &mut Context<'_>) -> usize {
        while let Poll::Ready(Some(streamed)) = self.rx.poll_recv(cx) {
            match &self.body {
                Some(body) if Arc::ptr_eq(body, &streamed) => {}
                // A retry, on this provider or another. Its bytes may differ from the
                // response that failed, which stays for the comparison.
                Some(_) if !self.served.is_empty() => self.stopped = true,
                _ => self.body = Some(streamed),
            }
        }
        self.polled = self.body.as_ref().map_or(0, |body| body.len());
        self.received()
    }

    /// Bytes received so far that may be served, as last polled.
    fn received(&self) -> usize {
        // Bytes the reader has not taken came from a copy that may have failed.
        if self.stopped {
            return 0;
        }
        self.polled
    }

    /// Records that the reader took `range` of the streamed bytes.
    fn serve(&mut self, range: std::ops::Range<usize>, trace: Option<&Trace>, index: usize) {
        if self.served.is_empty()
            && let Some(trace) = trace
        {
            trace.record(Event::Partial {
                segment: segment_id(index),
            });
        }
        self.served.push(range);
        self.served.sort_unstable_by_key(|r| r.start);
        self.served.dedup_by(|next, kept| {
            let joins = next.start <= kept.end;
            if joins {
                kept.end = kept.end.max(next.end);
            }
            joins
        });
    }

    /// Whether `body`, the whole article, holds every byte already served.
    fn served_from(&self, body: &[u8]) -> bool {
        let Some(streamed) = &self.body else {
            return true;
        };
        streamed.with(|data| {
            // The response that streamed is the body itself, not a copy of it.
            (std::ptr::eq(data.as_ptr(), body.as_ptr()) && data.len() <= body.len())
                || self
                    .served
                    .iter()
                    .all(|range| body.get(range.clone()) == data.get(range.clone()))
        })
    }
}

/// Whether a segment's bytes may stream to the reader before decoding finishes and any
/// posted CRC is validated.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArticleDelivery {
    Streamed,
    Whole,
    Paged,
}

/// A contiguous prefix of finished fetches kept across a short page reread.
/// Each still owns its original lease. No task here is waiting for the budget.
struct Forward {
    head: usize,
    ready: Vec<Fetch>,
}

/// Progression of the current read-ahead window since the last out-of-window reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowState {
    /// Fresh window not yet prewarmed or scheduled.
    Fresh,
    /// Serving a memory-cached prefix below [`LAZY_CACHE_BYTES`] with `ahead = 1`
    /// and no connection prewarm yet.
    LazyCache,
    /// Active prefetch window (prewarmed) still below [`PIPELINE_RAMP_BYTES`], so
    /// open-ended read-ahead caps per-connection pipeline depth.
    Ramping,
    /// Steady-state window past [`PIPELINE_RAMP_BYTES`] with full `pipeline_depth`.
    Steady,
}

/// [`AsyncRead`] + [`AsyncSeek`] over a [`Layout`]. A seek inside the current window
/// keeps the segments already in flight.
pub struct SegmentReader {
    client: Arc<Client>,
    layout: Arc<Layout>,
    prefetch: usize,
    /// The ramp for open-ended playback may grow past the ordinary window.
    sequential_prefetch: usize,
    prewarm: bool,
    /// Background-priority reads that fail instead of filling, padding or cutting.
    strict: bool,
    /// Whether segments wait for decoding to finish and any posted CRC to validate before
    /// any bytes are served.
    delivery: ArticleDelivery,
    budget: Option<Budget>,
    cache: Option<Arc<Cache>>,
    /// Segments from here on are fetched only when read: the caller's range ends before.
    end: usize,
    /// The caller's range ends before the file does, so it is read whole: the window
    /// opens fully at once.
    bounded: bool,
    /// Don't retry a deferred target on every small read of the same segment.
    deferred: Option<usize>,
    /// Fires once the newest scheduled fetch holds its budget.
    acquired: Option<oneshot::Receiver<()>>,
    pos: u64,
    /// Fetches for segments `head..next`, in order.
    pending: VecDeque<Fetch>,
    forward: Option<Forward>,
    head: usize,
    next: usize,
    /// Bytes delivered to the caller since the window last reset on an out-of-window seek.
    consumed_bytes: u64,
    /// Opening read-ahead segment cap for `>= RAMP_SEGMENT_BYTES` segments.
    initial: usize,
    /// Lifecycle state of the current read-ahead window (lazy cache -> ramping -> steady).
    window: WindowState,
    /// Demand of the opening window head; initial read-ahead waits briefly for it to
    /// claim a connection before racing it for connections.
    head_gate: Option<Demand>,
    /// Finish an uninterrupted read from the same copy, even if a pin recovers it.
    continuing: Option<usize>,
    current: Option<(Buffered, Option<Held>)>,
    /// The segment read before `current`, kept outside the budget so reads that arrive
    /// slightly out of order (kernel readahead) do not reset the window.
    previous: Option<Buffered>,
    latencies: VecDeque<Duration>,
    /// The last primary, if fast enough to expose a slow peer in this window.
    last_primary: Option<(Instant, u16, u32)>,
    /// Cached median-based hedge threshold, recomputed on provider completions only.
    cached_hedge_delay: Duration,
    /// Duplicate request racing a slow head fetch; unbudgeted.
    hedge: Option<JoinHandle<io::Result<(Bytes, bool, bool)>>>,
    early: Early,
    recheck: Option<Pin<Box<Sleep>>>,
    recheck_at: Option<Instant>,
    /// Earliest time another hedge may start after one failed on this head.
    hedge_after: Option<Instant>,
    trace: Option<Arc<Trace>>,
    watch: Option<Arc<Watch>>,
    report: Option<Report>,
    access: Option<Access>,
    filler: Filler,
    gaps: Option<Arc<Gaps>>,
    /// The library item read, for warnings.
    item: Option<Arc<str>>,
    /// Segment the reader has been waiting for, and since when; traced reads only.
    waiting: Option<(usize, Instant)>,
    /// When the last [`Event::Sample`] was recorded.
    sampled: Option<Instant>,
    /// Runtime the fetches run on, so a CRC observer started from `Drop` outside it
    /// can still be spawned.
    runtime: Option<Handle>,
}

impl SegmentReader {
    pub fn new(client: Arc<Client>, layout: Arc<Layout>, prefetch: usize) -> Self {
        let end = layout.segments.len();
        let prefetch = prefetch.max(1);
        let initial = client
            .max_connections()
            .min(prefetch / 2)
            .max(MIN_INITIAL_AHEAD)
            .min(prefetch);
        Self {
            client,
            layout,
            prefetch,
            sequential_prefetch: prefetch,
            prewarm: true,
            strict: false,
            delivery: ArticleDelivery::Streamed,
            budget: None,
            cache: None,
            end,
            bounded: false,
            deferred: None,
            acquired: None,
            pos: 0,
            pending: VecDeque::new(),
            forward: None,
            // Outside any window, so the first read starts one like a far seek.
            head: usize::MAX,
            next: usize::MAX,
            consumed_bytes: 0,
            initial,
            window: WindowState::Fresh,
            head_gate: None,
            continuing: None,
            current: None,
            previous: None,
            latencies: VecDeque::with_capacity(LATENCY_SAMPLES),
            last_primary: None,
            cached_hedge_delay: MIN_HEDGE_DELAY,
            hedge: None,
            early: Early::default(),
            recheck: None,
            recheck_at: None,
            hedge_after: None,
            trace: None,
            watch: None,
            report: None,
            access: None,
            filler: Filler::Zeros,
            gaps: None,
            item: None,
            waiting: None,
            sampled: None,
            runtime: None,
        }
    }

    /// Let sustained playback grow beyond the window used for prewarming and bounded reads.
    #[must_use]
    pub fn with_sequential_prefetch(mut self, segments: usize) -> Self {
        self.sequential_prefetch = self.prefetch.max(segments);
        self
    }

    /// Whether opening or a far seek opens connections for the window ahead (default on).
    #[must_use]
    pub const fn with_prewarm(mut self, prewarm: bool) -> Self {
        self.prewarm = prewarm;
        self
    }

    /// Reads for analysis: health-priority fetches, no prewarm, hedges or partial bodies,
    /// and an error instead of any byte that is not exactly as posted.
    #[must_use]
    pub const fn with_strict(mut self) -> Self {
        self.strict = true;
        if let Some(budget) = &mut self.budget {
            budget.account.reader = None;
        }
        self.prewarm = false;
        self
    }

    /// Waits for each article to finish decoding and validate any posted CRC before
    /// serving any of its bytes, while keeping streaming priority, prewarm, hedging and
    /// gap handling. Stops any in-flight partial streams while keeping served ranges for
    /// the divergence check.
    #[must_use]
    pub fn with_whole_articles(mut self) -> Self {
        self.delivery = ArticleDelivery::Whole;
        for partial in self
            .pending
            .iter_mut()
            .filter_map(|fetch| fetch.partial.as_mut())
        {
            partial.stopped = true;
            partial.wanted.store(false, Ordering::Relaxed);
        }
        self
    }

    /// Whole-article delivery for a direct file read through a kernel page cache.
    /// A short reread need not throw away the work ahead of the original cursor.
    #[must_use]
    pub fn with_paged_reads(self) -> Self {
        let mut reader = self.with_whole_articles();
        reader.delivery = ArticleDelivery::Paged;
        reader
    }

    /// Shares `budget` with other readers to bound decoded bytes held in memory.
    #[must_use]
    pub fn with_budget(mut self, mut budget: Budget) -> Self {
        budget.account.reader = if self.strict {
            None
        } else {
            let mut usage = budget.account.usage();
            usage.next_reader += 1;
            Some(usage.next_reader)
        };
        self.budget = Some(budget);
        self
    }

    /// Serves and keeps segments through `cache`, shared with other readers.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<Cache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Limits read-ahead to bytes before `end`, where the caller's range stops. Reads
    /// past it still work, one segment at a time.
    pub fn set_end(&mut self, end: u64) {
        self.set_end_bounded(end, end < self.layout.len());
    }

    /// Like [`Self::set_end`], taking whether the caller's logical range stopped before EOF
    /// so archive wrappers whose inner layout includes trailing headers or other members
    /// keep open-ended progressive ramp and lazy cache behavior.
    pub fn set_end_bounded(&mut self, end: u64, bounded: bool) {
        self.abandon_reread();
        self.deferred = None;
        self.bounded = bounded;
        self.end = self.layout.end_index(end);
        if self.early_target().is_some_and(|target| target >= self.end) {
            self.cancel_early();
        }
    }

    /// Records every segment's fetch steps and the reader's waits into `trace`.
    #[must_use]
    pub fn with_trace(mut self, trace: Arc<Trace>) -> Self {
        self.trace = Some(trace);
        self
    }

    /// Keeps `watch` up to date with the segment the reader is blocked on and the budget
    /// it holds.
    #[must_use]
    pub fn with_watch(mut self, watch: Arc<Watch>) -> Self {
        self.watch = Some(watch);
        self
    }

    /// Tells `report` about every segment zero-filled for a [`Fault`].
    #[must_use]
    pub fn with_report(mut self, report: Report) -> Self {
        self.report = Some(report);
        self
    }

    /// Checks publication admission before fetching each segment, including cache hits.
    #[must_use]
    pub fn with_access(mut self, access: Access) -> Self {
        self.access = Some(access);
        self
    }

    /// Fills unavailable segments with `filler` instead of zeros. Layout offsets must be
    /// the file's own, or packets land off the file's grid.
    #[must_use]
    pub const fn with_filler(mut self, filler: Filler) -> Self {
        self.filler = filler;
        self
    }

    /// Shares the file's holes with its other readers: known holes are filled without
    /// asking providers, and reads fail once [`Gaps`] says the damage is too much.
    #[must_use]
    pub fn with_gaps(mut self, gaps: Arc<Gaps>) -> Self {
        self.gaps = Some(gaps);
        self
    }

    /// Names the library item read in warnings.
    #[must_use]
    pub fn with_item(mut self, item: impl std::fmt::Display) -> Self {
        self.item = Some(item.to_string().into());
        self
    }

    fn gap_epoch(&self) -> u64 {
        self.gaps.as_deref().map_or(0, Gaps::epoch)
    }

    fn hole(&self, index: usize, gap_epoch: u64) -> Hole {
        Hole {
            gap_epoch,
            index,
            at: self.layout.start(index),
            filler: self.filler,
            report: self.report.clone(),
            access: self.access.clone(),
            gaps: self.gaps.clone(),
            omitted: self.layout.omitted.get(&index).copied(),
            item: self.item.clone(),
            speculative: false,
            expect: ExpectPolicy::Fixed(None),
        }
    }

    fn note(&self, event: Event) {
        if let Some(trace) = &self.trace {
            trace.record(event);
        }
    }

    /// Records the read-ahead's state at most once per [`SAMPLE_EVERY`], and as each
    /// stall begins.
    fn sample(&mut self) {
        let Some(trace) = &self.trace else { return };
        let now = Instant::now();
        if self
            .sampled
            .is_some_and(|at| now.duration_since(at) < SAMPLE_EVERY)
        {
            return;
        }
        self.sampled = Some(now);
        let ready = self.pending.iter().filter(|f| f.task.is_finished()).count();
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let (connections, idle) = self.client.connections();
        trace.record(Event::Sample {
            in_flight: count(self.pending.len() - ready),
            ready: count(ready + self.forward.as_ref().map_or(0, |f| f.ready.len())),
            budget_free: self.budget.as_ref().map_or(0, |b| b.available() as u64),
            permits_free: count(self.client.free_permits().unwrap_or(0)),
            window: count(self.ahead()),
            connections: count(connections),
            idle_connections: count(idle),
        });
    }

    fn probe(&self, index: usize, wait: Option<Arc<Wait>>, hedge: bool) -> Probe {
        Probe {
            trace: self.trace.clone(),
            wait,
            watch: self.watch.clone(),
            segment: segment_id(index),
            hedge,
            size: u32::try_from(self.layout.segments[index].size).unwrap_or(u32::MAX),
            held: None,
        }
    }

    fn clear_head(&self) {
        if let Some(watch) = &self.watch {
            watch.set_head(None);
        }
    }

    /// Side-effect-free check for whether `index` is currently a memory cache hit eligible
    /// for lazy prefetch deferral (open-ended, non-strict reads below [`LAZY_CACHE_BYTES`]).
    fn peek_memory_hit(&self, index: usize) -> bool {
        if self.bounded || self.strict || self.consumed_bytes >= LAZY_CACHE_BYTES {
            return false;
        }
        self.memory_hit(index)
    }

    fn memory_hit(&self, index: usize) -> bool {
        let Some(cache) = &self.cache else {
            return false;
        };
        let Some(segment) = self.layout.segments.get(index) else {
            return false;
        };
        if segment.message_id.is_empty() {
            return false;
        }
        let expect = segment
            .expect
            .filter(|_| segment.trusted || self.gaps.as_deref().is_none_or(|g| g.validates(index)));
        cache.has_memory_hit(&segment.message_id, expect)
    }

    fn retain_forward(&mut self, index: usize) -> Option<Forward> {
        if self.delivery != ArticleDelivery::Paged
            || self.strict
            || self.bounded
            || self.access.is_some()
            || self.pending.front()?.waited
            || self.early_target().is_some()
            || index >= self.head
            || self.head - index > REREAD_SEGMENTS
            || self.layout.start(self.head).saturating_sub(self.pos) > REREAD_BYTES
            // If the next article is still cached, release the leases as usual.
            || self.memory_hit(self.head)
        {
            return None;
        }
        // Even a staircase of rewinds must fit in one read-ahead window.
        let room = self.sequential_prefetch.saturating_sub(self.head - index);
        let mut count = 0;
        for (i, fetch) in self.pending.iter_mut().take(room).enumerate() {
            if !fetch.task.is_finished() {
                break;
            }
            // A pin can restore placement checks suspended by an earlier miss.
            let segment = &self.layout.segments[self.head + i];
            if !segment.trusted
                && segment.expect != *fetch.expect.lock().unwrap_or_else(PoisonError::into_inner)
            {
                break;
            }
            match fetch.task.take_ready() {
                Some(Ok(mut done))
                    if !done.fetched.2 && (self.budget.is_none() || done.fetched.1.is_some()) =>
                {
                    // Do not tune this window's hedge delay with an old transfer.
                    done.provider = None;
                    fetch.task = FetchTask::Retained(Box::new(done));
                }
                Some(other) => {
                    fetch.task = FetchTask::Ready(Box::new(other));
                    break;
                }
                None => break,
            }
            count += 1;
        }
        if count == 0 {
            return None;
        }
        let head = self.head;
        // Leave the unfinished tail at its real indices for abort_all.
        self.head += count;
        Some(Forward {
            head,
            ready: self.pending.drain(..count).collect(),
        })
    }

    /// Align read-ahead with the next segment the caller needs.
    fn align(&mut self, index: usize) {
        // A seek can skip the gap. Align against the original prefix again
        // so another rewind cannot stack a second one.
        if let Some(forward) = self
            .forward
            .take_if(|queue| index >= queue.head || index < self.head || index > self.next)
        {
            self.abort_all();
            self.head = forward.head;
            self.pending = forward.ready.into();
            self.next = self.head + self.pending.len();
            if self.window == WindowState::LazyCache {
                self.window = WindowState::Fresh;
            }
        }
        if self.early_target().is_some_and(|target| target < index) {
            self.cancel_early();
        }
        if index < self.head || index > self.next {
            let forward = self.retain_forward(index);
            self.abort_all();
            self.forward = forward;
            (self.head, self.next, self.consumed_bytes) = (index, index, 0);
            self.note(Event::Window {
                segment: segment_id(index),
            });
            if self.peek_memory_hit(index) {
                self.window = WindowState::Fresh;
            } else {
                self.window = WindowState::Ramping;
                self.start_prewarm(index);
            }
        }
        while self.head < index {
            if let Some(fetch) = self.pending.pop_front() {
                self.cancel(fetch, self.head);
            }
            self.drop_hedge();
            self.head += 1;
            self.deferred = None;
        }
    }

    /// Aborts the fetch of segment `index`, unless it already finished with a gap error
    /// (which is still reported) or the reader already streamed all of it (that one
    /// finishes in the background so a CRC failure is still reported).
    fn cancel(&self, mut fetch: Fetch, index: usize) {
        let size = usize::try_from(self.layout.segments[index].size).unwrap_or(usize::MAX);
        let streamed = fetch.partial.is_some_and(|p| p.received() >= size);
        let error = if let Some((error, _)) = fetch.failed {
            error
        } else {
            match fetch.task.take_ready() {
                Some(Err(error)) => error,
                Some(Ok(_)) => return,
                None => {
                    if let FetchTask::Running(task) = fetch.task {
                        if streamed {
                            self.detach_for_crc(task, index, fetch.gap_epoch);
                        } else {
                            task.abort();
                        }
                    }
                    return;
                }
            }
        };
        if !self.strict
            && let Some(error) = provider_error(&error).filter(|e| is_gap(e))
        {
            let hole = self.hole(index, fetch.gap_epoch);
            let _ = gap(&self.layout.segments[index], &hole, size, error);
        }
    }

    /// Observes a still-running fetch whose bytes were fully streamed so a late CRC
    /// failure is still reported after cancellation.
    fn detach_for_crc<T: Send + 'static>(
        &self,
        task: JoinHandle<io::Result<T>>,
        index: usize,
        gap_epoch: u64,
    ) {
        if self.strict {
            return;
        }
        let layout = Arc::clone(&self.layout);
        let hole = self.hole(index, gap_epoch);
        let size = usize::try_from(layout.segments[index].size).unwrap_or(usize::MAX);
        // The reader may be dropped outside the runtime its fetches run on.
        let Some(runtime) = self.runtime.clone().or_else(|| Handle::try_current().ok()) else {
            return;
        };
        runtime.spawn(async move {
            if let Ok(Err(error)) = task.await
                && let Some(error) = provider_error(&error).filter(|e| is_gap(e))
            {
                let _ = gap(&layout.segments[index], &hole, size, error);
            }
        });
    }

    /// Opens connections in the background so the opening burst skips handshakes.
    fn start_prewarm(&self, index: usize) {
        let end = self.end.max(index + 1);
        let after = end - index - 1;
        let target = after.min(self.prefetch);
        if !self.prewarm
            || target < 2
            || self.layout.start(end) - self.layout.start(index) < MIN_PREWARM_BYTES
        {
            return;
        }
        let client = Arc::clone(&self.client);
        infinidysk_nntp::spawn_named("prewarm", async move { client.prewarm(target).await });
    }

    /// Segments to keep in flight ahead of the reader. Open-ended reads ramp smoothly with
    /// delivered bytes (`2.5x`) from a segment-size-appropriate floor so short seeks stay
    /// bounded. A 60 MB window fills after 24 MB delivered.
    fn ahead(&self) -> usize {
        if self.bounded {
            return self.prefetch;
        }
        let step = self.layout.segments.first().map_or(1, |s| s.size.max(1));
        let ramped = self.consumed_bytes.saturating_mul(RAMP_NUM) / RAMP_DEN;
        if step >= RAMP_SEGMENT_BYTES {
            let floor = usize::try_from((INITIAL_AHEAD_BYTES / step).max(4))
                .unwrap_or(usize::MAX)
                .min(self.initial);
            let ramped_segments = usize::try_from(ramped.div_ceil(step)).unwrap_or(usize::MAX);
            let ceiling = if self.strict {
                self.prefetch
            } else {
                self.sequential_prefetch
            };
            return floor.max(ramped_segments).min(ceiling);
        }
        let target_bytes = SMALL_INITIAL_AHEAD_BYTES.max(ramped);
        usize::try_from(target_bytes.div_ceil(step))
            .unwrap_or(usize::MAX)
            .clamp(1, self.prefetch)
    }

    fn schedule(&mut self, read_index: usize) {
        if self.runtime.is_none() {
            self.runtime = Handle::try_current().ok();
        }
        let lazy = (self.pending.is_empty()
            && self.head == read_index
            && self.peek_memory_hit(read_index))
            || (self.window == WindowState::LazyCache
                && self.head == read_index
                && self.pending.len() == 1
                && self.consumed_bytes < LAZY_CACHE_BYTES);
        let ahead = if lazy {
            self.window = WindowState::LazyCache;
            1
        } else {
            if matches!(self.window, WindowState::Fresh | WindowState::LazyCache) {
                self.window = if self.consumed_bytes >= PIPELINE_RAMP_BYTES {
                    WindowState::Steady
                } else {
                    WindowState::Ramping
                };
                self.start_prewarm(read_index);
            }
            self.ahead()
        };
        // The segment being read is always fetched, even past the range end.
        let mut end = self.end.max(read_index + 1).min(self.layout.segments.len());
        // FIFO protects the first grant, but a fresh tail can take every
        // later one. Count queued bytes towards the window too, so dipping
        // below our share doesn't put the whole tail back in line.
        if self.next < end && self.next > read_index && self.next - self.head < ahead {
            if self.deferred == Some(ahead) {
                end = self.next;
            } else if let Some((limit, held)) = self.budget.as_ref().and_then(Budget::refill_limit)
                && self.has_ready_lead(read_index, held)
            {
                let stop = self.layout.start(read_index).saturating_add(limit as u64);
                if stop < self.layout.start(end) {
                    end = self.layout.end_index(stop);
                    self.deferred = Some(ahead);
                }
            }
        }
        while self.next < end && self.next - self.head < ahead {
            // Normal read-ahead has reached work we already finished. Splice it
            // back in before scheduling anything beyond it.
            if let Some(forward) = self.forward.take_if(|q| self.next == q.head) {
                self.next += forward.ready.len();
                self.pending.extend(forward.ready);
                continue;
            }
            let (client, layout, cache, hole, index, strict) = (
                Arc::clone(&self.client),
                Arc::clone(&self.layout),
                self.cache.clone(),
                self.hole(self.next, self.gap_epoch()),
                self.next,
                self.strict,
            );
            let is_head = index == read_index;
            let ramping = !self.bounded && !is_head && self.window == WindowState::Ramping;
            // What tokio-console calls the task: the segment a read waits for now, one ahead
            // of it, or a segment of a strict read, which checks data instead of playing it.
            let name = if strict {
                "analysis-fetch"
            } else if is_head {
                "playback-fetch"
            } else {
                "prefetch"
            };
            let (mode, demand, blocker) = if strict {
                (Mode::Strict, None, None)
            } else if is_head {
                let demand = Demand::read_ahead();
                let blocker = demand.block();
                (
                    Mode::Stream {
                        demand: demand.clone(),
                        ramping: false,
                    },
                    Some(demand),
                    Some(blocker),
                )
            } else {
                let demand = Demand::read_ahead();
                (
                    Mode::Stream {
                        demand: demand.clone(),
                        ramping,
                    },
                    Some(demand),
                    None,
                )
            };
            if self.pending.is_empty() && is_head {
                self.head_gate.clone_from(&demand);
            } else if self.consumed_bytes > 0 {
                self.head_gate = None;
            }
            if !strict
                && !client.may_repair(match &hole.omitted {
                    Some(key) => RepairKey::Omitted(key),
                    None => RepairKey::Article(&layout.segments[index].message_id),
                })
                && hole.gaps.as_ref().is_some_and(|g| g.is_hole(index))
            {
                if is_head && let Some(demand) = &demand {
                    demand.mark_connected();
                }
                let expect = Arc::new(Mutex::new(None));
                let hole = Hole {
                    expect: ExpectPolicy::Head(Arc::clone(&expect)),
                    ..hole
                };
                self.pending.push_back(Fetch {
                    gap_epoch: hole.gap_epoch,
                    checked: false,
                    task: FetchTask::Running(infinidysk_nntp::spawn_named(name, async move {
                        let started = Instant::now();
                        let (data, filled, from_provider) = fetch(
                            &client,
                            cache.as_ref().map_or(Source::Direct, Source::Shared),
                            &layout.segments[index],
                            None,
                            None,
                            &hole,
                            mode,
                        )
                        .await?;
                        Ok(Completed::primary(
                            (data, None, filled),
                            started,
                            from_provider,
                        ))
                    })),
                    failed: None,
                    started: Instant::now(),
                    expect,
                    waited: false,
                    timeout_retried: false,
                    partial: None,
                    urgent: None,
                    demand,
                    blocker,
                    wait: None,
                });
                self.next += 1;
                continue;
            }
            let urgent = self.budget.as_ref().map(|_| Arc::new(Notify::new()));
            let lease = self
                .budget
                .as_ref()
                .zip(urgent.clone())
                .map(|(budget, urgent)| {
                    let (acquired, next) = oneshot::channel();
                    Lease {
                        budget: budget.clone(),
                        bytes: u32::try_from(layout.segments[index].size)
                            .unwrap_or(u32::MAX)
                            .min(budget.max_lease()),
                        previous: self.acquired.replace(next),
                        acquired,
                        urgent,
                        watch: self.watch.clone(),
                    }
                });
            let wait = (!strict || self.watch.is_some()).then(|| Arc::new(Wait::default()));
            let probe = self.probe(index, wait.clone(), false);
            probe.step(Step::Queued);
            // Bodies stream in once armed below, so a segment is readable before it
            // fully arrives; strict and whole-article reads never stream.
            let (progress, partial) = self.partial_fetch(false, None);
            let expect = Arc::new(Mutex::new(None));
            let hole = Hole {
                expect: ExpectPolicy::Head(Arc::clone(&expect)),
                ..hole
            };
            let gate = (self.head == read_index && !is_head)
                .then(|| self.head_gate.clone())
                .flatten();
            let release_gate = ReleaseGate(is_head.then(|| demand.clone()).flatten());
            self.pending.push_back(Fetch {
                gap_epoch: hole.gap_epoch,
                checked: false,
                task: FetchTask::Running(infinidysk_nntp::spawn_named(name, async move {
                    let _release_gate = release_gate;
                    if let Some(gate) = gate {
                        let _ =
                            tokio::time::timeout(HEAD_GATE_TIMEOUT, gate.wait_connected()).await;
                    }
                    // Waiting for publication must not hold memory needed to drain other readers.
                    if let Some(access) = &hole.access {
                        access(&layout.segments[index].message_id).await?;
                    }
                    let leased = lease.is_some();
                    let permit = match lease {
                        Some(lease) => lease.acquire().await,
                        None => None,
                    };
                    probe.step(if leased && permit.is_none() {
                        Step::Bypassed
                    } else {
                        Step::Budgeted
                    });
                    let started = Instant::now();
                    let source = match &cache {
                        Some(cache) => Source::Shared(cache),
                        None => Source::Direct,
                    };
                    let (data, filled, from_provider) = fetch(
                        &client,
                        source,
                        &layout.segments[index],
                        Some(&probe),
                        progress,
                        &hole,
                        mode,
                    )
                    .await?;
                    Ok(Completed::primary(
                        (data, permit, filled),
                        started,
                        from_provider,
                    ))
                })),
                failed: None,
                started: Instant::now(),
                expect,
                waited: false,
                timeout_retried: false,
                partial,
                urgent,
                demand,
                blocker,
                wait,
            });
            self.next += 1;
        }
        // A finished body is served whole; its streamed copy only costs memory.
        for fetch in self.pending.iter_mut().skip(1) {
            if fetch.partial.is_some() && fetch.task.is_finished() {
                fetch.partial = None;
            }
        }
        // Only the segments read next stream in early: the rest are served whole, and
        // streaming them would hold a second copy of each body until it is read.
        for partial in self
            .pending
            .iter_mut()
            .take(STREAMED_FETCHES)
            .filter_map(|fetch| fetch.partial.as_mut())
        {
            partial.wanted.store(true, Ordering::Relaxed);
        }
    }

    /// Release both parked and requeued articles when the range ends or a read fails.
    fn abandon_reread(&mut self) {
        if self.forward.is_some() || self.pending.iter().any(|f| f.task.is_retained()) {
            self.abort_all();
            self.head = usize::MAX;
            self.next = usize::MAX;
        }
    }

    fn abort_all(&mut self) {
        self.forward = None;
        self.last_primary = None;
        self.cancel_early();
        for (i, fetch) in std::mem::take(&mut self.pending).into_iter().enumerate() {
            self.cancel(fetch, self.head + i);
        }
        self.drop_hedge();
        self.acquired = None;
        self.head_gate = None;
        self.deferred = None;
        self.clear_head();
    }

    /// The head's error, or filler for a copy no provider has whole when a hedge left
    /// the gap policy to the reader.
    fn settle(&self, error: io::Error, gap_epoch: u64) -> io::Result<Fetched> {
        let gap_error = provider_error(&error).filter(|e| !self.strict && is_gap(e));
        let Some(gap_error) = gap_error else {
            return Err(error);
        };
        let segment = &self.layout.segments[self.head];
        let size = usize::try_from(segment.size).unwrap_or(usize::MAX);
        Ok((
            gap(segment, &self.hole(self.head, gap_epoch), size, gap_error),
            None,
            true,
        ))
    }

    fn drop_hedge(&mut self) {
        if let Some(hedge) = self.hedge.take() {
            hedge.abort();
        }
        self.recheck_at = None;
        self.hedge_after = None;
    }

    fn record_latency(&mut self, took: Duration) {
        if self.latencies.len() == LATENCY_SAMPLES {
            self.latencies.pop_front();
        }
        self.latencies.push_back(took);
        let mut sorted = [Duration::ZERO; LATENCY_SAMPLES];
        let len = self.latencies.len();
        for (slot, &sample) in sorted.iter_mut().zip(self.latencies.iter()) {
            *slot = sample;
        }
        let slice = &mut sorted[..len];
        slice.sort_unstable();
        self.cached_hedge_delay = slice.get(len / 2).map_or(MIN_HEDGE_DELAY, |median| {
            (*median * HEDGE_FACTOR).max(MIN_HEDGE_DELAY)
        });
    }

    const fn hedge_delay(&self) -> Duration {
        self.cached_hedge_delay
    }

    /// Partial-body progress channel for a fetch, or `(None, None)` when this reader
    /// serves only whole verified articles. On a retry after bytes were already served,
    /// streaming stops and the prior partial state stays for the divergence check, also
    /// when the reader switched to whole articles after serving them.
    fn partial_fetch(
        &self,
        armed: bool,
        previous: Option<Partial>,
    ) -> (Option<Progress>, Option<Partial>) {
        if self.strict {
            return (None, None);
        }
        if let Some(mut old) = previous.filter(|p| !p.served.is_empty()) {
            // Compare the replacement with every byte already delivered before serving more.
            old.stopped = true;
            return (None, Some(old));
        }
        if self.delivery != ArticleDelivery::Streamed {
            return (None, None);
        }
        let wanted = Arc::new(AtomicBool::new(armed));
        let (tx, rx) = mpsc::unbounded_channel();
        let progress = Progress {
            tx,
            wanted: Arc::clone(&wanted),
        };
        (Some(progress), Some(Partial::new(rx, wanted)))
    }

    /// Replace just the head, keeping read-ahead. A blocking retry skips the budget.
    fn refetch_head(
        &mut self,
        cx: &mut Context<'_>,
        index: usize,
        previous: Option<Partial>,
        timeout_retried: bool,
    ) -> Poll<io::Result<()>> {
        self.head = index;
        let gap_epoch = self.gap_epoch();
        let client = Arc::clone(&self.client);
        let layout = Arc::clone(&self.layout);
        let cache = self.cache.clone();
        let hole = self.hole(index, gap_epoch);
        let wait = Some(Arc::new(Wait::default()));
        let probe = self.probe(index, wait.clone(), false);
        probe.step(Step::Queued);
        let (progress, partial) = self.partial_fetch(true, previous);
        let expect = Arc::new(Mutex::new(None));
        let hole = Hole {
            expect: ExpectPolicy::Head(Arc::clone(&expect)),
            ..hole
        };
        let demand = Demand::read_ahead();
        let blocker = demand.block();
        let task = infinidysk_nntp::spawn_named("playback-fetch", {
            let demand = demand.clone();
            async move {
                probe.step(Step::Bypassed);
                let started = Instant::now();
                let source = match &cache {
                    Some(cache) => Source::Shared(cache),
                    None => Source::Direct,
                };
                let (data, filled, from_provider) = fetch(
                    &client,
                    source,
                    &layout.segments[index],
                    Some(&probe),
                    progress,
                    &hole,
                    Mode::Stream {
                        demand,
                        ramping: false,
                    },
                )
                .await?;
                Ok(Completed::primary(
                    (data, None, filled),
                    started,
                    from_provider,
                ))
            }
        });
        self.drop_hedge();
        self.recheck = None;
        if let Some(watch) = &self.watch {
            watch.set_head(Some((segment_id(index), wait.clone())));
        }
        self.pending.push_front(Fetch {
            gap_epoch,
            task: FetchTask::Running(task),
            checked: true,
            failed: None,
            started: Instant::now(),
            expect,
            waited: true,
            timeout_retried,
            partial,
            urgent: None,
            demand: Some(demand),
            blocker: Some(blocker),
            wait,
        });
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    /// Polls the head or its hedge. The caller removes the head once either wins.
    /// Returns the fetched segment together with whether it came from a provider transfer.
    fn poll_head(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<(Fetched, bool)>> {
        if self.early_target() == Some(self.head) {
            self.reap_early(Some(cx));
        }
        let racing = self.early_target() == Some(self.head);
        let now = Instant::now();
        let head = self
            .pending
            .front_mut()
            .expect("index is below the segment count, so schedule queued it");
        if let Some(urgent) = head.urgent.take() {
            urgent.notify_one();
        }
        if head.blocker.is_none()
            && let Some(demand) = &head.demand
            && !head.task.is_finished()
        {
            head.blocker = Some(demand.block());
        }
        let first = !head.waited;
        if first {
            if let Some(trace) = &self.trace {
                trace.record(Event::Demand {
                    segment: segment_id(self.head),
                });
            }
            if let Some(watch) = &self.watch {
                watch.set_head(Some((segment_id(self.head), head.wait.clone())));
            }
        }
        head.waited = true;
        let started = head.started;
        let gap_epoch = head.gap_epoch;

        // Poll an active hedge first so a winning hedge is never aborted by a concurrent
        // failure on the stalled head fetch.
        if let Some(hedge) = &mut self.hedge {
            match Pin::new(hedge).poll(cx) {
                Poll::Ready(Ok(Ok((data, filled, _)))) => {
                    self.hedge = None;
                    self.recheck_at = None;
                    self.hedge_after = None;
                    head.task.abort();
                    self.clear_head();
                    self.note(Event::HedgeWon {
                        segment: segment_id(self.head),
                    });
                    return Poll::Ready(Ok(((data, None, filled), true)));
                }
                // A failed hedge leaves the head fetch to finish on its own (or lets the
                // check below settle a head that already failed).
                Poll::Ready(_) => {
                    self.hedge = None;
                    self.hedge_after = Some(now + self.hedge_delay());
                }
                Poll::Pending => {}
            }
        }

        // If the head already failed while a rescue hedge was running and no hedge
        // remains (it failed, or a seek cancelled it), settle the deferred head error.
        if self.hedge.is_none()
            && !racing
            && let Some((head_err, _)) =
                self.pending.front_mut().and_then(|head| head.failed.take())
        {
            self.recheck_at = None;
            self.hedge_after = None;
            let settled = self.settle(head_err, gap_epoch);
            self.clear_head();
            return Poll::Ready(settled.map(|fetched| (fetched, true)));
        }

        let head_failed = self
            .pending
            .front()
            .expect("head checked above")
            .failed
            .is_some();
        if !head_failed
            && let Poll::Ready(result) = self
                .pending
                .front_mut()
                .expect("head checked above")
                .task
                .poll(cx)
        {
            match result {
                Ok(Completed {
                    fetched,
                    from_provider,
                    provider,
                }) => {
                    if racing {
                        self.cancel_early();
                    }
                    self.drop_hedge();
                    self.clear_head();
                    if let Some((at, took)) = provider {
                        if self.delivery == ArticleDelivery::Paged {
                            self.last_primary = self.pending[0].wait.as_ref().and_then(|wait| {
                                let v = wait.view();
                                (v.stage == Stage::Done
                                    && !v.joined
                                    && took.saturating_mul(HEDGE_FACTOR) <= self.hedge_delay())
                                .then_some((at, v.provider?, v.connection?))
                            });
                        }
                        self.record_latency(took);
                    }
                    return Poll::Ready(Ok((fetched, from_provider)));
                }
                Err(error) => {
                    if self.hedge.is_some() || racing {
                        // Keep the active rescue hedge running instead of failing now. The
                        // failed copy serves no more bytes; what it served stays for the
                        // hedge's comparison, and abandoning this fetch still reports a gap.
                        let head = self.pending.front_mut().expect("head checked above");
                        if let Some(partial) = head.partial.as_mut() {
                            partial.stopped = true;
                        }
                        let retry = racing
                            && first
                            && is_transient(&error)
                            && head.partial.as_ref().is_none_or(|p| p.served.is_empty());
                        head.failed = Some((error, retry));
                        return Poll::Pending;
                    }
                    self.drop_hedge();
                    let settled = self.settle(error, gap_epoch);
                    self.clear_head();
                    return Poll::Ready(settled.map(|fetched| (fetched, true)));
                }
            }
        }
        if self.strict || self.hedge.is_some() || racing {
            return Poll::Pending;
        }
        // Do not hedge before the fetch has cleared budget, permit, disk or shared queue.
        let wait = self.pending[0].wait.as_ref();
        let view = wait.map(|w| w.view());
        let ineligible = view.is_none_or(|v| {
            matches!(
                v.stage,
                Stage::Budget | Stage::Permit | Stage::Disk | Stage::Shared | Stage::Done
            )
        });
        let delay = self.hedge_delay();
        let total_elapsed = now.saturating_duration_since(started);
        let raw_stalled_for = if ineligible {
            Duration::ZERO
        } else if let Some(v) = view
            && v.stage == Stage::Transfer
        {
            // A body that stopped arriving. Quiet leaves out the download limit, and a
            // joined fetch is as quiet as the fetch it follows.
            v.quiet
        } else {
            view.map_or(Duration::ZERO, |v| v.elapsed)
        };
        // Bound by tokio clock elapsed since fetch creation so paused-clock tests stay
        // deterministic regardless of host wall time.
        let stalled_for = raw_stalled_for.min(total_elapsed);
        let cooling = self.hedge_after.is_some_and(|after| now < after);
        // A live provider sends a body in small, steady reads, so a body needs a longer
        // silence than a reply before it is hedged on spare capacity alone.
        let threshold = match view.map(|v| v.stage) {
            Some(Stage::Transfer) => delay.max(MIN_TRANSFER_STALL),
            _ => delay,
        };
        let is_due = !ineligible && !cooling && stalled_for >= threshold;
        let can_use_spare = view
            .is_some_and(|v| matches!(v.stage, Stage::Pipeline | Stage::Reply | Stage::Transfer));
        let mut later = self
            .pending
            .iter()
            .skip(1)
            .filter(|f| !f.task.is_retained())
            .peekable();
        let at_tail = later.peek().is_none();
        let gap_tail = at_tail && (self.forward.is_some() || self.pending.len() > 1);
        let pacing = view.is_some_and(|v| v.pacing);
        // Measure unpaced provider-wire time over the active provider attempt (`from`),
        // excluding local gate/admission/budget/permit waits and local bandwidth pacing,
        // while keeping paused-clock test determinism via `total_elapsed`.
        // Only active body time can expose a trickle at the end of the gap.
        let wire_elapsed = match (gap_tail, view) {
            (true, Some(v)) if !v.pacing => v.body_elapsed,
            (false, Some(v)) => v.wire_elapsed,
            _ => Duration::ZERO,
        }
        .min(total_elapsed);
        // A later completion exposes a slow head. If none can follow the gap,
        // require a fast peer on another connection during this body transfer.
        // A joined reader can use the leader's clock for spare capacity, but
        // its own earlier completion cannot establish that the leader is slow.
        let peer_finished = match (gap_tail, self.last_primary, view) {
            (true, Some((at, provider, connection)), Some(v)) => {
                !v.joined
                    && v.provider == Some(provider)
                    && v.connection.is_some_and(|c| c != connection)
                    && now.saturating_duration_since(at) < wire_elapsed
            }
            _ => later.any(|f| f.task.is_finished()),
        };
        let slow_outlier =
            peer_finished && !ineligible && !cooling && !pacing && wire_elapsed >= delay;
        // Without a fresh comparison, wait the full stall interval and use only spare capacity.
        let gap_trickle = gap_tail && !cooling && wire_elapsed >= threshold;
        let hint = HedgeHint {
            provider: view.and_then(|v| v.provider),
            connection: view.and_then(|v| v.connection),
        };
        let silent_tail = at_tail
            && (!gap_tail
                || view.is_some_and(|v| matches!(v.stage, Stage::Reply | Stage::Transfer)));
        if slow_outlier
            || (is_due && (silent_tail || peer_finished))
            || ((gap_trickle || (is_due && can_use_spare))
                && self.client.can_hedge_for(
                    &self.layout.segments[self.head].message_id,
                    u32::try_from(self.layout.segments[self.head].size).unwrap_or(u32::MAX),
                    hint,
                ))
        {
            let (client, layout, cache, hole, index) = (
                Arc::clone(&self.client),
                Arc::clone(&self.layout),
                self.cache.clone(),
                self.hole(self.head, gap_epoch),
                self.head,
            );
            let head_expect = *self
                .pending
                .front()
                .expect("head checked above")
                .expect
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let hole = Hole {
                speculative: true,
                expect: ExpectPolicy::Fixed(head_expect),
                ..hole
            };
            self.cancel_early();
            tracing::debug!(segment = index, "hedging slow segment");
            self.note(Event::Hedge {
                segment: segment_id(index),
            });
            let probe = self.probe(index, None, true);
            self.hedge = Some(infinidysk_nntp::spawn_named("hedge-fetch", async move {
                let source = Source::Hedge {
                    cache: cache.as_ref(),
                    hint,
                };
                fetch(
                    &client,
                    source,
                    &layout.segments[index],
                    Some(&probe),
                    None,
                    &hole,
                    Mode::Stream {
                        demand: Demand::blocking(),
                        ramping: false,
                    },
                )
                .await
            }));
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let at = if let Some(after) = self.hedge_after.filter(|&after| now < after) {
            after
        } else if ineligible || is_due || gap_trickle {
            now + HEDGE_RECHECK
        } else {
            let mut wait_for = threshold.saturating_sub(stalled_for);
            if peer_finished && !pacing {
                wait_for = wait_for.min(delay.saturating_sub(wire_elapsed));
            } else if gap_tail {
                wait_for = wait_for.min(threshold.saturating_sub(wire_elapsed));
            }
            now + wait_for
        };
        let recheck = self
            .recheck
            .get_or_insert_with(|| Box::pin(sleep_until(at)));
        let should_reset = self
            .recheck_at
            .is_none_or(|prev| recheck.is_elapsed() || at + Duration::from_millis(5) < prev);
        if should_reset {
            recheck.as_mut().reset(at);
            self.recheck_at = Some(at);
        }
        if recheck.as_mut().poll(cx).is_ready() {
            self.recheck_at = None;
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }
}

impl AsyncRead for SegmentReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let cap = buf.remaining();
        self.get_mut().poll_read_capped(cx, buf, cap)
    }
}

impl SegmentReader {
    /// Ensures the segment holding `index` is loaded in `self.current` or `self.previous`.
    /// Returns `Poll::Pending` if the head fetch is still in flight.
    fn poll_segment(&mut self, cx: &mut Context<'_>, index: usize) -> Poll<io::Result<()>> {
        if self.buffered(index).is_some_and(|held| {
            held.filler_epoch
                .is_none_or(|epoch| self.continuing == Some(index) || self.gap_epoch() == epoch)
        }) {
            self.continuing = Some(index);
            return Poll::Ready(Ok(()));
        }
        if let Some((held, _)) = self.current.take() {
            // Its budget must not block the segment replacing it.
            self.previous = Some(held);
        }
        self.align(index);
        self.schedule(index);
        // An early race may have deferred the error from the first demand.
        let head = &self.pending[0];
        let retry_on_demand = !head.waited || matches!(head.failed, Some((_, true)));
        let Poll::Ready(result) = self.poll_head(cx) else {
            return Poll::Pending;
        };
        let Fetch {
            gap_epoch,
            partial,
            wait,
            timeout_retried,
            ..
        } = self
            .pending
            .pop_front()
            .expect("poll_head completed the queued head");
        self.head += 1;
        self.deferred = None;
        if let Err(error) = &result
            && !self.strict
            && is_transient(error)
        {
            // No later completion can expose a trickle at the range or gap end. Retry a
            // transfer timeout once, even if a seek has yet to reach its first byte.
            // refetch_head keeps any served ranges for the divergence check.
            // A lazy cache hit can turn into a transfer before the prefix rejoins.
            let gap_tail = (self.forward.is_some() || !self.pending.is_empty())
                && self.pending.iter().all(|f| f.task.is_retained());
            let tail_timeout = (self.head == self.end || gap_tail)
                && matches!(provider_error(error), Some(Error::Timeout))
                && wait.is_some_and(|w| w.transfer_timed_out());
            // A replacement's second transfer timeout reaches the caller, even after a
            // pin. Only the timeout retry counts toward that limit, so an earlier demand
            // retry (after `Closed`) still leaves it for the replacement.
            let retry = if tail_timeout {
                !timeout_retried || retry_on_demand
            } else {
                // Also retry failed read-ahead on demand or a stale failure after a pin.
                retry_on_demand || self.gap_epoch() != gap_epoch
            };
            if retry {
                return self.refetch_head(cx, index, partial, timeout_retried || tail_timeout);
            }
        }
        // A failed segment is fetched again by the next read at this position.
        let (data, from_provider) = result?;
        if let Some(gaps) = self.gaps.as_ref().filter(|_| !self.strict) {
            if data.2 {
                let layout = &self.layout;
                let sizes = || layout.segments.iter().map(|s| s.size).collect();
                let client = &self.client;
                let may_repair = |i: usize| {
                    layout.segments.get(i).is_some_and(|segment| {
                        client.may_repair(match layout.omitted.get(&i) {
                            Some(key) => RepairKey::Omitted(key),
                            None => RepairKey::Article(&segment.message_id),
                        })
                    })
                };
                match gaps.filled(gap_epoch, index, sizes, may_repair) {
                    Ok(true) => (),
                    Ok(false) => {
                        return self.refetch_head(cx, index, partial, timeout_retried);
                    }
                    Err(error) => {
                        if let Some(suppressed) = gaps.log() {
                            tracing::warn!(reason = %error, suppressed, "stopping a read over too much damage");
                        }
                        return Poll::Ready(Err(error));
                    }
                }
            } else {
                gaps.good();
            }
        }
        let segment = segment_id(index);
        if let Some((at, since)) = self.waiting.take()
            && at == index
        {
            let ns = u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.note(Event::Stall { segment, ns });
        }
        self.note(Event::Served { segment });
        self.head_gate = None;
        let diverged = diverged(partial.as_ref(), &data);
        let segment = Buffered {
            index,
            data: data.0,
            filler_epoch: data.2.then_some(gap_epoch),
        };
        self.current = Some((segment, data.1));
        self.continuing = Some(index);
        let stay_lazy = self.window == WindowState::LazyCache
            && !from_provider
            && !data.2
            && self.pending.is_empty()
            && self.consumed_bytes < LAZY_CACHE_BYTES;
        if !stay_lazy {
            if self.window == WindowState::LazyCache {
                self.window = WindowState::Fresh;
            }
            self.schedule(index);
        }
        if diverged {
            tracing::warn!(
                segment = index,
                reason = "a provider's copy differs from bytes already read",
                "failing a read that would mix two copies of a segment"
            );
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "segment bytes already read differ from the article",
            )));
        }
        Poll::Ready(Ok(()))
    }

    fn buffered(&self, index: usize) -> Option<&Buffered> {
        self.current
            .iter()
            .map(|(held, _)| held)
            .chain(&self.previous)
            .find(|held| held.index == index)
    }

    fn held_segment(&self, index: usize) -> &Bytes {
        &self
            .buffered(index)
            .expect("poll_segment returned Ready(Ok(())) for this index")
            .data
    }

    fn record_stall(&mut self, index: usize) {
        if self.trace.is_some() && self.waiting.is_none_or(|(at, _)| at != index) {
            // Sampled first so the summary finds it at or before the stall.
            self.sampled = None;
            self.sample();
            self.waiting = Some((index, Instant::now()));
            self.note(Event::Blocked {
                segment: segment_id(index),
            });
        }
    }

    fn end_partial_stall(&mut self, index: usize) {
        // Bytes reached the reader: the wait ends here, not when the body does.
        // Release the blocking claim until the caller polls for more bytes and blocks again.
        if let Some(head) = self.pending.front_mut() {
            head.blocker = None;
        }
        if let Some((at, since)) = self.waiting.take()
            && at == index
        {
            let ns = u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.note(Event::Stall {
                segment: segment_id(index),
                ns,
            });
        }
    }

    /// Advances position and delivered-byte progress after handing `n` bytes to the caller,
    /// waking lazy cache deferral or advancing the progressive read-ahead window when due.
    fn record_delivered(&mut self, index: usize, n: usize) {
        self.pos += n as u64;
        self.consumed_bytes = self.consumed_bytes.saturating_add(n as u64);
        if self.window != WindowState::Steady && self.consumed_bytes >= PIPELINE_RAMP_BYTES {
            if matches!(self.window, WindowState::Fresh | WindowState::LazyCache) {
                self.start_prewarm(index);
            }
            self.window = WindowState::Steady;
            for fetch in &self.pending {
                if let Some(demand) = &fetch.demand {
                    demand.unramp();
                }
            }
        } else if self.window == WindowState::LazyCache && self.consumed_bytes >= LAZY_CACHE_BYTES {
            self.window = WindowState::Ramping;
            self.start_prewarm(index);
        }
        if matches!(self.window, WindowState::Ramping | WindowState::Steady)
            && self.head <= self.next
            && self.next < self.end
            && {
                let target = self.ahead();
                self.next - self.head < target && self.deferred != Some(target)
            }
        {
            self.schedule(index);
        }
        self.after_read(index);
    }

    /// Like [`AsyncRead::poll_read`], but copies at most `max` bytes into `buf` without
    /// requiring the caller to shrink or zero-initialize `buf`.
    pub fn poll_read_capped(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
        max: usize,
    ) -> Poll<io::Result<()>> {
        let cap = buf.remaining().min(max);
        if self.pos >= self.layout.len() || cap == 0 {
            return Poll::Ready(Ok(()));
        }
        self.sample();
        let index = self.layout.locate(self.pos);
        match self.poll_segment(cx, index) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(err)) => {
                self.abandon_reread();
                return Poll::Ready(Err(err));
            }
            Poll::Pending => {
                let n = self.read_partial(cx, index, buf, cap);
                if n > 0 {
                    self.end_partial_stall(index);
                    self.record_delivered(index, n);
                    return Poll::Ready(Ok(()));
                }
                self.record_stall(index);
                return Poll::Pending;
            }
        }
        let data = self.held_segment(index);
        let offset = usize::try_from(self.pos - self.layout.start(index))
            .expect("offset lies within a segment held in memory");
        let n = cap.min(data.len() - offset);
        buf.put_slice(&data[offset..offset + n]);
        self.record_delivered(index, n);
        Poll::Ready(Ok(()))
    }

    /// Reads up to `max` bytes as a zero-copy [`Bytes`] slice directly from the held
    /// segment (or a copied slice for in-flight partial reads). Returns `Ok(None)` at EOF.
    pub fn poll_chunk(
        &mut self,
        cx: &mut Context<'_>,
        max: usize,
    ) -> Poll<io::Result<Option<Bytes>>> {
        if self.pos >= self.layout.len() || max == 0 {
            return Poll::Ready(Ok(None));
        }
        self.sample();
        let index = self.layout.locate(self.pos);
        match self.poll_segment(cx, index) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(err)) => {
                self.abandon_reread();
                return Poll::Ready(Err(err));
            }
            Poll::Pending => {
                if let Some(chunk) = self.read_partial_chunk(cx, index, max) {
                    let n = chunk.len();
                    self.end_partial_stall(index);
                    self.record_delivered(index, n);
                    return Poll::Ready(Ok(Some(chunk)));
                }
                self.record_stall(index);
                return Poll::Pending;
            }
        }
        let data = self.held_segment(index);
        let offset = usize::try_from(self.pos - self.layout.start(index))
            .expect("offset lies within a segment held in memory");
        let n = max.min(data.len() - offset);
        let slice = data.slice(offset..offset + n);
        self.record_delivered(index, n);
        Poll::Ready(Ok(Some(slice)))
    }

    /// Serves the head segment's bytes already received; `0` when none are new.
    /// Streamed bytes are served before the article's CRC is checked; a copy that fails
    /// later stops the stream, and the whole body must start with what was served.
    /// Callers with a persistent page cache (such as FUSE) disable this via
    /// [`Self::with_whole_articles`].
    fn read_partial(
        &mut self,
        cx: &mut Context<'_>,
        index: usize,
        buf: &mut ReadBuf<'_>,
        cap: usize,
    ) -> usize {
        let Some(partial) = self.pending.front_mut().and_then(|f| f.partial.as_mut()) else {
            return 0;
        };
        let received = partial.poll(cx);
        let size = usize::try_from(self.layout.segments[index].size).unwrap_or(usize::MAX);
        let offset = usize::try_from(self.pos - self.layout.start(index))
            .expect("offset lies within a segment held in memory");
        // The last byte waits for the whole article, so the reader cannot finish a
        // segment whose copy may still fail and be replaced.
        let available = received.min(size.saturating_sub(1));
        let Some(body) = partial.body.as_ref().filter(|_| available > offset) else {
            return 0;
        };
        let n = cap.min(available - offset);
        // Published bytes only grow, so the range polled above is still there.
        let copied = body.with(|data| {
            data.get(offset..offset + n)
                .map(|bytes| buf.put_slice(bytes))
                .is_some()
        });
        if !copied {
            return 0;
        }
        partial.serve(offset..offset + n, self.trace.as_deref(), index);
        n
    }

    fn read_partial_chunk(
        &mut self,
        cx: &mut Context<'_>,
        index: usize,
        cap: usize,
    ) -> Option<Bytes> {
        let partial = self.pending.front_mut().and_then(|f| f.partial.as_mut())?;
        let received = partial.poll(cx);
        let size = usize::try_from(self.layout.segments[index].size).unwrap_or(usize::MAX);
        let offset = usize::try_from(self.pos - self.layout.start(index))
            .expect("offset lies within a segment held in memory");
        let available = received.min(size.saturating_sub(1));
        let body = partial.body.as_ref().filter(|_| available > offset)?;
        let n = cap.min(available - offset);
        let chunk = body.with(|data| data.get(offset..offset + n).map(Bytes::copy_from_slice))?;
        partial.serve(offset..offset + n, self.trace.as_deref(), index);
        Some(chunk)
    }
}

impl AsyncSeek for SegmentReader {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let pos = match position {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(delta) => self.layout.len().checked_add_signed(delta),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
        };
        let pos = pos.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek before start of file")
        })?;
        if pos != self.pos {
            if pos >= self.layout.len() {
                self.abandon_reread();
            }
            self.deferred = None;
            self.early.last = None;
            if let Some(target) = self.early_target()
                && (pos >= self.layout.len() || self.layout.locate(pos) != target)
            {
                self.cancel_early();
            }
            self.continuing = None;
            self.pos = pos;
        }
        // Release the head's blocking claim immediately if the seek leaves the head
        // segment (including EOF), while keeping `head.demand` so seeking back re-promotes.
        // Its hedge always waits in the blocking lane, so it stops too; seeking back
        // starts a new one if the head is still slow.
        let in_head = self.pos < self.layout.len()
            && self.head < self.layout.segments.len()
            && self.layout.locate(self.pos) == self.head;
        if !in_head {
            if let Some(head) = self.pending.front_mut() {
                head.blocker = None;
            }
            self.drop_hedge();
            self.recheck = None;
        }
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(self.pos))
    }
}

impl Drop for SegmentReader {
    fn drop(&mut self) {
        self.abort_all();
    }
}

/// Whether the reader took streamed bytes that `fetched` does not start with. Filler
/// replaces only what is not yet read, so it never diverges.
fn diverged(partial: Option<&Partial>, fetched: &Fetched) -> bool {
    !fetched.2 && partial.is_some_and(|partial| !partial.served_from(&fetched.0))
}

/// Segment index as recorded in traces.
fn segment_id(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// A failure another request may not repeat: a dropped or stalled connection, no
/// provider free in time, every provider over its download quota, or a SOCKS5 proxy
/// or the provider behind it failing.
fn is_transient(error: &io::Error) -> bool {
    provider_error(error).is_some_and(|error| {
        matches!(
            *error,
            Error::Closed
                    | Error::Io(_)
                    | Error::Timeout
                    | Error::Unavailable
                    | Error::QuotaExhausted
                    // A SOCKS5 proxy or the provider behind it may answer on a retry.
                    | Error::Proxy(_)
                    | Error::Tunnel(_)
                    // Repair storage may be back on the next read; never a gap.
                    | Error::RepairUnavailable
        )
    })
}

/// Where [`fetch`] gets a body.
#[derive(Clone, Copy)]
enum Source<'a> {
    Direct,
    /// Through the cache, joining a fetch already in flight.
    Shared(&'a Arc<Cache>),
    /// From providers even when a fetch is in flight, keeping the result when cached.
    Hedge {
        cache: Option<&'a Arc<Cache>>,
        hint: HedgeHint,
    },
}

/// Placement expectation for a [`fetch`] call.
enum ExpectPolicy {
    /// Head fetch: resolves from the layout and current [`Gaps`] after admission/budget
    /// waits, and publishes the active expectation so a later hedge matches it (including
    /// after an untrusted as-posted retry drops the expectation to `None`).
    Head(Arc<Mutex<Option<Expect>>>),
    /// Fixed expectation, used by speculative hedges to mirror the active head request.
    Fixed(Option<Expect>),
}

impl ExpectPolicy {
    fn resolve(&self, segment: &Segment, gaps: Option<&Gaps>, index: usize) -> Option<Expect> {
        match self {
            Self::Head(slot) => {
                // An untrusted layout's guess is checked until the file has shown it is wrong.
                let expect = segment
                    .expect
                    .filter(|_| segment.trusted || gaps.is_none_or(|gaps| gaps.validates(index)));
                *slot.lock().unwrap_or_else(PoisonError::into_inner) = expect;
                expect
            }
            Self::Fixed(expect) => *expect,
        }
    }

    fn set(&self, expect: Option<Expect>) {
        if let Self::Head(slot) = self {
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = expect;
        }
    }
}

/// Where a segment sits, should it need filling.
struct Hole {
    gap_epoch: u64,
    index: usize,
    /// File offset of the segment's first byte.
    at: u64,
    filler: Filler,
    report: Option<Report>,
    access: Option<Access>,
    gaps: Option<Arc<Gaps>>,
    omitted: Option<Omitted>,
    item: Option<Arc<str>>,
    /// A hedge racing a live fetch: a copy posted somewhere else fails the hedge instead
    /// of playing as posted, and leaves the live fetch to finish.
    speculative: bool,
    /// Placement expectation resolved when this attempt begins fetching.
    expect: ExpectPolicy,
}

/// Playback stream fetch (with its permit [`Demand`]) or strict analysis read.
enum Mode {
    Stream { demand: Demand, ramping: bool },
    Strict,
}

/// Body sized exactly to the segment, whether it was zero-filled, and whether it was
/// fetched directly from a provider. Articles unusable on every provider are filled so
/// playback continues and later offsets stay right, and reported with their layout
/// index; `Mode::Strict` fails instead.
async fn fetch(
    client: &Arc<Client>,
    source: Source<'_>,
    segment: &Segment,
    probe: Option<&Probe>,
    progress: Option<Progress>,
    hole: &Hole,
    mode: Mode,
) -> io::Result<(Bytes, bool, bool)> {
    let strict = matches!(mode, Mode::Strict);
    let priority = match mode {
        Mode::Strict => Priority::Background(Workload::Health),
        Mode::Stream { demand, ramping } => Priority::Stream { demand, ramping },
    };
    if let Some(access) = &hole.access {
        access(&segment.message_id).await?;
    }
    let size = usize::try_from(segment.size)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "segment too large"))?;
    let id = &segment.message_id;
    // Strict reads always enforce the layout, even if earlier playback stopped
    // checking an untrusted guess. Only normal playback can retry without it.
    let expect = if strict {
        segment.expect
    } else {
        hole.expect
            .resolve(segment, hole.gaps.as_deref(), hole.index)
    };
    let allow_unplaced = !strict && !segment.trusted && !hole.speculative;
    let strict_prefix = strict
        && !segment.trusted
        && expect.is_some_and(|e| {
            e.min_len != 0 && u64::from(e.min_len) == segment.size && e.max_len == u32::MAX
        });
    let repaired = match &hole.omitted {
        Some(key) => client.repaired_omitted(key).await,
        None if strict => client.repaired(id, expect).await,
        None => {
            let placed = segment.expect.filter(|_| segment.trusted);
            client
                .repaired(id, placed.map(|expect| Expect::at(expect.offset)))
                .await
        }
    };
    // A damaged local repair must not hide a provider's copy. Its error is reported only
    // when no provider has the article, and it skips the gap filler: a repair existed.
    let (repaired, mut local) = match repaired {
        Ok(repaired) => (repaired, None),
        Err(error) => (None, Some(io::Error::other(Arc::new(error)))),
    };
    // A repair that misses an untrusted guess is a copy as posted: a provider copy that
    // fits is preferred, and the repair plays when no provider has one.
    let mut as_posted = None;
    if let Some(mut body) = repaired {
        if strict_prefix {
            body.data.truncate(size);
        }
        if body.data.len() == size {
            if let Some(gaps) = &hole.gaps {
                gaps.repaired(hole.index);
            }
            return Ok((body.data, false, false));
        }
        if !segment.trusted && !strict {
            as_posted = Some(body.data);
        }
        local = Some(io::Error::new(
            io::ErrorKind::InvalidData,
            "repair size differs from layout",
        ));
    }
    if local.is_none()
        && !strict
        && !hole.speculative
        && hole.gaps.as_ref().is_some_and(|g| g.is_hole(hole.index))
    {
        return Ok((hole.filler.fill(hole.at, size).into(), true, false));
    }
    let body = if id.is_empty() {
        Err(Arc::new(Error::NotFound))
    } else {
        let resend = progress.clone();
        let body = request(client, source, id, &priority, expect, probe, progress).await;
        match body {
            Ok((mut data, from_provider)) if strict_prefix => {
                data.truncate(size);
                Ok((data, false, from_provider))
            }
            // No provider has a copy that fits an untrusted guess: play one as posted.
            Err(error) if allow_unplaced => match &*error {
                Error::Placement(placement) => {
                    unresolved(segment, hole, expect, placement);
                    hole.expect.set(None);
                    request(client, source, id, &priority, None, probe, resend)
                        .await
                        .map(|(data, from_provider)| (data, true, from_provider))
                }
                _ => Err(error),
            },
            body => body.map(|(data, from_provider)| (data, false, from_provider)),
        }
    };
    if let Some(local) = local {
        // A wrong-size cache entry must not stand in for a provider's copy of a repair.
        // It is asked again as the copy was found: a copy that fit nowhere, without
        // the layout's guess.
        let body = match body {
            Ok((data, explained, from_provider)) if !from_provider && data.len() != size => {
                // Stop following the completed cache flight before starting a direct
                // provider re-fetch so hedging observes the new request's wait state.
                if let Some(wait) = probe.and_then(|p| p.wait.as_ref()) {
                    wait.leave();
                }
                let expect = expect.filter(|_| !explained);
                hole.expect.set(expect);
                match priority
                    .provider_body(client, id, probe, None, expect)
                    .await
                {
                    // As above: no copy fits an untrusted guess, so play one as posted.
                    Err(Error::Placement(placement)) if allow_unplaced => {
                        unresolved(segment, hole, expect, &placement);
                        hole.expect.set(None);
                        priority
                            .provider_body(client, id, probe, None, None)
                            .await
                            .map(|body| (body.data, true, true))
                            .map_err(Arc::new)
                    }
                    body => body
                        .map(|body| (body.data, explained, true))
                        .map_err(Arc::new),
                }
            }
            body => body,
        };
        let (data, explained, from_provider) = match body.map_err(io::Error::other) {
            Ok(body) => body,
            // A provider outage stays transient, so read-ahead still refetches.
            Err(error) if is_transient(&error) => return Err(error),
            Err(error) => match as_posted {
                Some(data) if !hole.speculative => {
                    if let Some(gaps) = &hole.gaps {
                        gaps.repaired(hole.index);
                    }
                    // Warns, throttled, that the repair is aligned to the layout.
                    return sized(&data, segment, size, hole, strict)
                        .map(|(bytes, filled)| (bytes, filled, false));
                }
                Some(_) => return Err(error),
                None => return Err(local),
            },
        };
        if data.len() == size {
            // A later read whose repair is gone must ask providers, not fill.
            if let Some(gaps) = &hole.gaps {
                gaps.served(hole.index);
            }
            return Ok((data, false, from_provider));
        }
        if !strict && (explained || expect.is_some()) {
            if let Some(gaps) = &hole.gaps {
                gaps.served(hole.index);
            }
            return Ok((resized(&data, size), false, from_provider));
        }
        return sized(&data, segment, size, hole, strict)
            .map(|(bytes, filled)| (bytes, filled, from_provider));
    }
    match body {
        Ok((data, _, from_provider)) if data.len() == size => Ok((data, false, from_provider)),
        // The copy fits the layout's guess (the end of untrusted data needs only the bytes
        // a reader uses), or it was named above as fitting nowhere.
        Ok((data, explained, from_provider)) if !strict && (explained || expect.is_some()) => {
            Ok((resized(&data, size), false, from_provider))
        }
        Ok((data, _, from_provider)) => sized(&data, segment, size, hole, strict)
            .map(|(bytes, filled)| (bytes, filled, from_provider)),
        Err(error) => Err(io::Error::other(error)),
    }
}

/// An article no provider has whole, which playback fills instead of failing.
const fn is_gap(error: &Error) -> bool {
    matches!(
        error,
        Error::NotFound | Error::CrcMismatch { .. } | Error::Yenc(_) | Error::Placement(_)
    )
}

/// Records, warns about and reports segment `hole` as a gap, and returns its filler.
fn gap(segment: &Segment, hole: &Hole, size: usize, error: &Error) -> Bytes {
    let suppressed = if let Some(gaps) = &hole.gaps {
        if !gaps.found(hole.index, hole.gap_epoch) {
            return hole.filler.fill(hole.at, size).into();
        }
        gaps.log()
    } else {
        Some(0)
    };
    if let Some(suppressed) = suppressed {
        tracing::warn!(
            message_id = %segment.message_id,
            size,
            reason = %error,
            suppressed,
            "filling unavailable segment"
        );
    }
    if let Some(report) = &hole.report {
        let fault = match error {
            Error::NotFound => Fault::Missing,
            _ => Fault::Corrupt,
        };
        report(hole.index, fault);
    }
    hole.filler.fill(hole.at, size).into()
}

/// The [`Error`] inside a failed [`fetch`], when it came from a provider.
fn provider_error(error: &io::Error) -> Option<&Error> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Arc<Error>>())
        .map(AsRef::as_ref)
}

/// A body from `source` and whether it came directly from a provider; `expect` as in
/// [`Client::body_with`].
async fn request(
    client: &Arc<Client>,
    source: Source<'_>,
    id: &str,
    priority: &Priority,
    expect: Option<Expect>,
    probe: Option<&Probe>,
    progress: Option<Progress>,
) -> Result<(Bytes, bool), Arc<Error>> {
    match source {
        Source::Direct => priority
            .provider_body(client, id, probe, progress.as_ref(), expect)
            .await
            .map(|body| (body.data, true))
            .map_err(Arc::new),
        Source::Shared(cache) => {
            cache
                .body(client, id, priority, expect, probe, progress)
                .await
        }
        Source::Hedge {
            cache: Some(cache),
            hint,
        } => cache.hedge(client, id, expect, probe, hint).await,
        Source::Hedge { cache: None, hint } => client
            .provider_hedge_with(id, probe, None, expect, hint)
            .await
            .map(|body| (body.data, true))
            .map_err(Arc::new),
    }
}

/// No provider has a copy of an untrusted segment posted where the layout guesses: the
/// guess or every provider is wrong. Remembered for the file so it is asked once.
fn unresolved(segment: &Segment, hole: &Hole, expect: Option<Expect>, placement: &Placement) {
    let paused = hole
        .gaps
        .as_ref()
        .is_some_and(|gaps| gaps.unresolved(hole.index));
    let expect = expect.unwrap_or(Expect::at(0));
    // Analysis reads share no file state; playback names the file once a minute.
    if let Some(suppressed) = hole.gaps.as_ref().and_then(|gaps| gaps.log()) {
        tracing::warn!(
            item = hole.item.as_deref(),
            segment = hole.index,
            expected_offset = expect.offset,
            expected_min_len = expect.min_len,
            expected_max_len = expect.max_len,
            offset = placement.offset,
            len = placement.len,
            decoded = placement.decoded,
            file_size = placement.file_size,
            part = placement.part,
            total = placement.total,
            layout_offset = hole.at,
            basis = "untrusted",
            provider = placement.provider,
            providers = placement.providers,
            agree = placement.agree,
            size = segment.size,
            reason = "no provider has a copy posted where the layout guesses",
            suppressed,
            "playing a segment as posted"
        );
    }
    if paused {
        tracing::warn!(
            item = hole.item.as_deref(),
            reason = "segments disagree with the file's untrusted layout",
            "no longer checking where this file's segments are posted until it is idle"
        );
    }
}

/// A provider body whose size disagrees with the layout: strict reads fail, playback aligns it.
fn sized(
    data: &[u8],
    segment: &Segment,
    size: usize,
    hole: &Hole,
    strict: bool,
) -> io::Result<(Bytes, bool)> {
    if strict {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "decoded size differs from layout",
        ));
    }
    if let Some(suppressed) = hole.gaps.as_ref().map_or(Some(0), |gaps| gaps.log()) {
        tracing::warn!(
            message_id = %segment.message_id,
            size,
            decoded = data.len(),
            reason = "decoded size differs from layout",
            suppressed,
            "aligning segment to layout size"
        );
    }
    // ponytail: a size that still disagrees without an expectation is padded or cut
    // with a warning.
    Ok((resized(data, size), false))
}

/// `data` padded with zeros or cut to `size`.
fn resized(data: &[u8], size: usize) -> Bytes {
    let mut data = data.to_vec();
    data.resize(size, 0);
    data.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_short_page_reread_keeps_ready_forward_articles_after_eviction() {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};

        const SIZE: usize = 1_000_000;
        let cache = Arc::new(Cache::new(true, 100_000_000));
        let after = Arc::new(Cache::new(true, 100_000_000));
        let segments = (1..=6)
            .map(|byte| {
                let message_id = format!("{byte}@test");
                let body = infinidysk_nntp::Body {
                    data: Bytes::from(vec![byte; SIZE]),
                    offset: 0,
                    file_size: SIZE as u64,
                    part: None,
                    total: None,
                    announced: SIZE as u64,
                };
                cache.insert(&message_id, &body);
                if byte == 1 {
                    after.insert(&message_id, &body);
                }
                Segment {
                    message_id,
                    size: SIZE as u64,
                    expect: None,
                    trusted: true,
                }
            })
            .collect();
        let budget = Budget::new(4 * SIZE);
        let mut reader = SegmentReader::new(
            Arc::new(Client::new([])),
            Arc::new(Layout::new(segments)),
            6,
        )
        .with_paged_reads()
        .with_budget(budget.clone())
        .with_cache(cache);
        let mut buf = vec![0; 3 * SIZE];
        reader.read_exact(&mut buf).await.unwrap();
        // Finish the fetches before evicting them. Only their original leases
        // and the queue still own the bytes. There is no provider to ask again.
        assert_eq!(reader.pending.len(), 3);
        for fetch in &mut reader.pending {
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                std::future::poll_fn(|cx| fetch.task.poll(cx)),
            )
            .await
            .unwrap();
            fetch.task = FetchTask::Ready(Box::new(result));
        }
        reader = reader.with_cache(after);
        // This page is older than both reader buffers.
        reader.rewind().await.unwrap();
        reader.read_exact(&mut buf[..4096]).await.unwrap();
        assert_eq!(buf[..4096], [1; 4096]);
        reader.seek(SeekFrom::Start(3_000_000)).await.unwrap();
        reader.read_exact(&mut buf[..SIZE]).await.unwrap();
        assert!(reader.has_ready_lead(3, budget.held()));
        reader.read_exact(&mut buf[SIZE..2 * SIZE]).await.unwrap();
        assert!(buf[..SIZE].iter().all(|&b| b == 4));
        assert!(buf[SIZE..2 * SIZE].iter().all(|&b| b == 5));
        assert_eq!(budget.held(), 2 * SIZE);
        reader.seek(SeekFrom::End(0)).await.unwrap();
        assert_eq!(budget.held(), SIZE, "only the current article is held");
        drop(reader);
        assert_eq!(budget.available(), budget.capacity());
    }

    #[test]
    fn sequential_prefetch_preserves_opening_seek_and_bounded_windows() {
        let layout = Arc::new(Layout::new(vec![
            Segment {
                message_id: "large@test".into(),
                size: 4_194_304,
                expect: None,
                trusted: true,
            };
            100
        ]));
        let mut reader = SegmentReader::new(Arc::new(Client::new([])), layout, 14)
            .with_sequential_prefetch(40)
            .with_prewarm(false);
        reader.align(0);
        assert_eq!(reader.ahead(), 4);
        reader.consumed_bytes = 8_000_000;
        assert_eq!(reader.ahead(), 5);
        reader.consumed_bytes = 32_000_000;
        assert_eq!(reader.ahead(), 20);
        reader.consumed_bytes = 80_000_000;
        assert_eq!(reader.ahead(), 40);
        reader.align(50);
        assert_eq!(reader.ahead(), 4);
        reader.set_end(400_000_000);
        assert_eq!(reader.ahead(), 14);
        reader.set_end(reader.layout.len());
        reader.consumed_bytes = 80_000_000;
        assert_eq!(reader.with_strict().ahead(), 14);
    }

    #[tokio::test]
    async fn pin_completion_supersedes_queued_filler_and_late_gap_reports() {
        use futures_util::FutureExt;
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let gaps = Arc::new(Gaps::default());
        let cache = Arc::new(Cache::new(true, 1024));
        let layout = Arc::new(Layout::new(vec![Segment {
            message_id: "pin@test".into(),
            size: 3,
            expect: None,
            trusted: true,
        }]));
        let open = || {
            SegmentReader::new(Arc::new(Client::new([])), Arc::clone(&layout), 1)
                .with_cache(Arc::clone(&cache))
                .with_gaps(Arc::clone(&gaps))
        };
        let mut data = [0xff; 3];
        let mut waiting = open();
        assert!(waiting.read(&mut data).now_or_never().is_none());
        // Complete this already blocking request with a timeout after the pin.
        waiting.pending[0].task.abort();
        let mut paused = open();
        let delayed = paused.hole(0, paused.gap_epoch());
        let _ = gap(&layout.segments[0], &delayed, 3, &Error::NotFound);
        let mut held = open();
        held.read_exact(&mut data[..1]).await.unwrap();
        assert_eq!(data[0], 0);
        paused.align(0);
        paused.schedule(0);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !paused.pending[0].task.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cache.insert(
            "pin@test",
            &infinidysk_nntp::Body {
                data: Bytes::from_static(b"abc"),
                offset: 0,
                file_size: 3,
                part: None,
                total: None,
                announced: 3,
            },
        );
        gaps.clear_playback_gaps();
        held.read_exact(&mut data[1..]).await.unwrap();
        assert_eq!(data, [0; 3], "finish the segment with the same copy");
        held.rewind().await.unwrap();
        held.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"abc");
        waiting.pending[0].task = FetchTask::Running(tokio::spawn(async {
            Err(io::Error::other(Arc::new(Error::Timeout)))
        }));
        waiting.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"abc");
        paused.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"abc");
        let _ = gap(&layout.segments[0], &delayed, 3, &Error::NotFound);
        open().read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"abc");
    }

    #[test]
    fn a_proxy_or_tunnel_failure_is_fetched_again() {
        let wrap = |error: Error| io::Error::other(Arc::new(error));
        assert!(is_transient(&wrap(Error::Proxy(
            "did not answer in time".into()
        ))));
        assert!(is_transient(&wrap(Error::Tunnel(4))));
        assert!(is_transient(&wrap(Error::QuotaExhausted)));
        assert!(is_transient(&wrap(Error::RepairUnavailable)));
        assert!(!is_gap(&Error::RepairUnavailable));
        assert!(!is_transient(&wrap(Error::NotFound)));
    }

    #[test]
    fn a_budget_above_4_gb_keeps_its_full_capacity_but_caps_one_lease() {
        let budget = Budget::new(8_000_000_000);
        assert_eq!(budget.capacity(), 8_000_000_000);
        assert_eq!(budget.available(), 8_000_000_000);
        assert_eq!(budget.max_lease(), u32::MAX);
        assert_eq!(Budget::new(2_000_000_000).max_lease(), 2_000_000_000);
    }

    #[tokio::test]
    async fn a_late_reader_can_build_lead_before_its_next_demand() {
        use tokio::io::AsyncReadExt;

        // Warm, disjoint entries remove provider timing. Even a cache hit needs
        // a byte lease before fetching. Each reader can fill the entire budget.
        const SIZE: usize = 1_000_000;
        const AHEAD: usize = 7;
        // Observe successful prefetch without polling the head (which would
        // make it urgent and let it bypass the budget).
        async fn ready(fetch: &mut Fetch, tag: u8) {
            let result = std::future::poll_fn(|cx| fetch.task.poll(cx))
                .await
                .unwrap();
            let (body, permit, filled) = &result.fetched;
            assert!(!filled && permit.is_some());
            assert_eq!(body[0], tag);
            fetch.task = FetchTask::Ready(Box::new(Ok(result)));
        }

        let budget = Budget::new((AHEAD + 1) * SIZE);
        // Either 64 MB shard must fit all 56 entries regardless of the hash split.
        let cache = Arc::new(Cache::new(true, 128_000_000));
        let open = |tag: u8| {
            let body = infinidysk_nntp::Body {
                data: Bytes::from(vec![tag; SIZE]),
                offset: 0,
                file_size: SIZE as u64,
                part: None,
                total: None,
                announced: SIZE as u64,
            };
            let layout = Layout::new(
                (0..28)
                    .map(|i| {
                        let message_id = format!("{tag}-{i}@test");
                        cache.insert(&message_id, &body);
                        Segment {
                            message_id,
                            size: SIZE as u64,
                            expect: None,
                            trusted: true,
                        }
                    })
                    .collect(),
            );
            SegmentReader::new(Arc::new(Client::new([])), Arc::new(layout), AHEAD)
                .with_whole_articles()
                .with_budget(budget.clone())
                .with_cache(cache.clone())
        };

        let mut donor = open(1);
        let mut peer = open(2);
        let mut buf = vec![0; SIZE];
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in 0..12 {
                donor.read_exact(&mut buf).await.unwrap();
            }
            for fetch in &mut donor.pending {
                ready(fetch, 1).await;
            }
            assert_eq!(budget.available(), 0);
            for _ in 0..12 {
                peer.read_exact(&mut buf).await.unwrap();
            }
            assert_eq!(buf[0], 2);
            assert_eq!(donor.window, WindowState::Steady);
            assert_eq!(peer.window, WindowState::Steady);

            // Arm each successor before releasing the next article. The
            // first grant alone would pass even without the refill guard.
            let end = donor.next;
            // The fourth release leaves exactly half the budget with the donor.
            for fetch in peer.pending.range_mut(..4) {
                while budget.waiters() == 0 {
                    budget.waiter_entered.notified().await;
                }
                donor.read_exact(&mut buf).await.unwrap();
                assert_eq!(buf[0], 1);
                assert_eq!(donor.next, end);
                ready(fetch, 2).await;
            }
            drop((donor, peer));
            let _drained = budget
                .semaphore
                .acquire_many(u32::try_from(budget.capacity()).unwrap())
                .await
                .unwrap();
            assert_eq!((budget.held(), budget.waiters()), (0, 0));
            assert!(budget.account.usage().readers.is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn held_budget_counts_completed_leases_not_bytes_reserved_for_a_waiter() {
        use futures_util::FutureExt;

        fn lease(budget: &Budget, bytes: u32) -> Lease {
            Lease {
                budget: budget.clone(),
                bytes,
                previous: None,
                acquired: oneshot::channel().0,
                urgent: Arc::new(Notify::new()),
                watch: None,
            }
        }
        let budget = Budget::new(100);
        let mut donor = budget.clone();
        donor.account.reader = Some(1);
        let mut peer = budget.clone();
        peer.account.reader = Some(2);

        let first = lease(&donor, 60).acquire().await.unwrap();
        let small = lease(&peer, 1).acquire().await.unwrap();
        for other in [&budget, &donor, &peer] {
            let mut cancelled = std::pin::pin!(lease(other, 80).acquire());
            assert!(cancelled.as_mut().now_or_never().is_none());
            // Neither analysis nor our own waiter can ask us to yield.
            assert_eq!(
                donor.refill_limit(),
                (other.account.reader == Some(2)).then_some((0, 60))
            );
        }
        drop(small);
        assert_eq!(donor.refill_limit(), None);
        assert_eq!(budget.waiters(), 0);
        assert_eq!(budget.available(), 40);
        let mut waiter = std::pin::pin!(lease(&peer, 80).acquire());
        assert!(waiter.as_mut().now_or_never().is_none());
        // Tokio reserves the free 40 bytes for the waiter, but nothing holds them yet.
        assert_eq!(budget.available(), 0);
        assert_eq!(budget.held(), 60);

        drop(first);
        let second = waiter.await.unwrap();
        assert_eq!(budget.held(), 80);
        drop(second);
        assert_eq!(budget.held(), 0);
        assert_eq!(budget.available(), 100);
        assert!(budget.account.usage().readers.is_empty());
    }

    #[test]
    fn fills_whole_ts_packets_inside_the_gap_only() {
        assert_eq!(Filler::for_name("a.MKV").fill(5, 400), vec![0; 400]);

        // Gap 100..600: packets at 188 and 376 fit, 564 runs past the end.
        let ts = Filler::for_name("a.ts").fill(100, 500);
        let null = |at: usize| {
            ts[at..at + 4] == TS_NULL_HEADER && ts[at + 4..at + 188].iter().all(|&b| b == 0xFF)
        };
        assert!(null(88) && null(276));
        assert!(ts[..88].iter().all(|&b| b == 0));
        assert!(ts[464..].iter().all(|&b| b == 0));

        let m2ts = Filler::for_name("a.m2ts").fill(0, 384);
        assert_eq!(m2ts[..4], [0; 4]);
        assert_eq!(m2ts[4..8], TS_NULL_HEADER);
        assert_eq!(m2ts[196..200], TS_NULL_HEADER);
    }

    /// Bytes the head fetch's decoder has published, read without polling the reader.
    fn published(reader: &SegmentReader) -> usize {
        let partial = reader.pending.front().and_then(|f| f.partial.as_ref());
        partial.and_then(|p| p.body.as_ref()).map_or(0, |b| b.len())
    }

    #[tokio::test]
    async fn closing_a_reader_mid_segment_releases_the_memory_of_its_fetch() {
        use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_testkit::{Corpus, LoopbackServer};
        use tokio::io::AsyncReadExt;

        const SIZE: usize = 256 * 1024;
        let corpus = Corpus::generate(1025, 2, SIZE);
        // Half the first article, a pause for the reader to see only that much, then the
        // rest of its data lines. Its trailer is held.
        let server = LoopbackServer::start_stalling_midway(
            corpus.articles.clone(),
            0,
            Duration::from_millis(300),
        )
        .await
        .unwrap();
        let (arrival, _release) = server.hold_trailer(&corpus.articles[0].message_id);
        // Longer than the test, so a fetch left running keeps its lease.
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(60),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Client::new([Provider {
            pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]);
        let layout = Layout::new(
            corpus
                .articles
                .iter()
                .map(|a| Segment {
                    message_id: a.message_id.clone(),
                    size: SIZE as u64,
                    expect: None,
                    trusted: false,
                })
                .collect(),
        );
        let budget = Budget::new(4 * SIZE);
        let mut reader =
            SegmentReader::new(Arc::new(client), Arc::new(layout), 1).with_budget(budget.clone());

        let mut head = vec![0; 1000];
        reader.read_exact(&mut head).await.unwrap();
        assert_eq!(head, corpus.data[..1000]);
        // Every data line is decoded and published, but the reader never polled for it.
        arrival.await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while published(&reader) < SIZE && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            published(&reader),
            SIZE,
            "the decoder published every data line"
        );
        drop(reader);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while budget.available() < 4 * SIZE && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            budget.available(),
            4 * SIZE,
            "the abandoned fetch still holds memory"
        );
    }

    #[tokio::test]
    async fn poll_chunk_is_zero_copy_and_releases_budget_when_reader_drops() {
        use infinidysk_nntp::{Body, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_testkit::{Corpus, LoopbackServer};
        use tokio::io::AsyncSeekExt;

        const SIZE: usize = 64 * 1024;
        let corpus = Corpus::generate(77, 2, SIZE);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Arc::new(Client::new([Provider {
            pool: Pool::new(endpoint, config, Downloads::new(4)).unwrap(),
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]));
        let layout = Arc::new(Layout::new(
            corpus
                .articles
                .iter()
                .map(|a| Segment {
                    message_id: a.message_id.clone(),
                    size: SIZE as u64,
                    expect: None,
                    trusted: true,
                })
                .collect(),
        ));
        let cache = Arc::new(Cache::new(true, (8 * SIZE) as u64));
        let budget = Budget::new(4 * SIZE);

        // Pre-insert a completed segment 0 so we know its exact backing buffer address.
        let backing = Bytes::from(corpus.data[..SIZE].to_vec());
        let base_ptr = backing.as_ptr();
        cache.insert(
            &corpus.articles[0].message_id,
            &Body {
                data: backing,
                offset: 0,
                file_size: (2 * SIZE) as u64,
                part: Some(1),
                total: Some(2),
                announced: SIZE as u64,
            },
        );
        assert_eq!(cache.stats().memory_items, 1);

        // Strict mode serves no partial bodies, so every chunk is a slice of a whole segment.
        let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 1)
            .with_strict()
            .with_budget(budget.clone())
            .with_cache(Arc::clone(&cache));
        let first = std::future::poll_fn(|cx| reader.poll_chunk(cx, 16 * 1024))
            .await
            .unwrap()
            .unwrap();
        let second = std::future::poll_fn(|cx| reader.poll_chunk(cx, 16 * 1024))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.as_ref(), &corpus.data[..16 * 1024]);
        assert_eq!(second.as_ref(), &corpus.data[16 * 1024..32 * 1024]);
        // Both chunks must point directly into segment 0's backing buffer at their exact offsets.
        assert_eq!(
            first.as_ptr(),
            base_ptr,
            "first chunk must slice segment 0's backing buffer without copying"
        );
        assert_eq!(
            second.as_ptr(),
            base_ptr.wrapping_add(16 * 1024),
            "second chunk must slice segment 0's backing buffer at offset 16 KiB"
        );
        assert_eq!(
            cache.stats().memory_hits,
            1,
            "segment 0 served from completed cache"
        );
        // Seek to segment 1, read a chunk, then drop the reader to verify Budget release.
        reader.seek(SeekFrom::Start(SIZE as u64)).await.unwrap();
        let third = std::future::poll_fn(|cx| reader.poll_chunk(cx, 16 * 1024))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(third.as_ref(), &corpus.data[SIZE..SIZE + 16 * 1024]);
        drop(reader);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while budget.available() < 4 * SIZE && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(budget.available(), 4 * SIZE);
        // Clearing the cache leaves in-flight Bytes slices valid and intact.
        cache
            .configure(&CacheConfig {
                memory_enabled: false,
                memory_bytes: 0,
                disk: None,
            })
            .await;
        assert_eq!(cache.stats().memory_items, 0);
        assert_eq!(first.as_ref(), &corpus.data[..16 * 1024]);
        assert_eq!(second.as_ref(), &corpus.data[16 * 1024..32 * 1024]);
    }

    #[tokio::test]
    async fn partial_read_releases_head_blocker_until_caller_polls_again() {
        use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_testkit::{Corpus, LoopbackServer};
        use std::task::{Context, Waker};

        const SIZE: usize = 64 * 1024;
        let corpus = Corpus::generate(1025, 1, SIZE);
        // Sends the first half of segment 0 immediately, then pauses before the second half.
        let server = LoopbackServer::start_stalling_midway(
            corpus.articles.clone(),
            0,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(60),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Client::new([Provider {
            pool: Pool::new(endpoint, config, Downloads::new(4)).unwrap(),
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]);
        let layout = Layout::new(vec![Segment {
            message_id: corpus.articles[0].message_id.clone(),
            size: SIZE as u64,
            expect: None,
            trusted: false,
        }]);
        let mut reader = SegmentReader::new(Arc::new(client), Arc::new(layout), 0);

        // Read the first chunk via `poll_chunk`: partial bytes arrive while the rest of the
        // body is stalled, so `head.blocker` must be released until the caller polls again.
        let first = std::future::poll_fn(|cx| reader.poll_chunk(cx, 1024))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.as_ref(), &corpus.data[..1024]);
        let demand = reader
            .pending
            .front()
            .and_then(|head| head.demand.clone())
            .expect("head fetch should still be in flight");
        assert!(
            !demand.is_blocking(),
            "receiving partial bytes via poll_chunk must release head.blocker"
        );

        // Read the next slice via `poll_read_capped`: also releases `head.blocker`.
        let mut buf = [0u8; 1024];
        std::future::poll_fn(|cx| {
            let mut read_buf = ReadBuf::new(&mut buf);
            reader.poll_read_capped(cx, &mut read_buf, 1024)
        })
        .await
        .unwrap();
        assert_eq!(buf.as_ref(), &corpus.data[1024..2048]);
        assert!(
            !demand.is_blocking(),
            "receiving partial bytes via poll_read_capped must release head.blocker"
        );

        // Drain the first half already published, then poll once more for the stalled second
        // half: `Poll::Pending` must restore and retain `head.blocker`.
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        loop {
            match reader.poll_chunk(&mut cx, 4096) {
                Poll::Ready(Ok(Some(chunk))) => {
                    assert!(!chunk.is_empty());
                    assert!(!demand.is_blocking());
                }
                Poll::Pending => break,
                other @ Poll::Ready(_) => {
                    panic!("expected partial bytes or Pending, got {other:?}")
                }
            }
        }
        assert!(
            demand.is_blocking(),
            "blocking on Pending after a partial read must restore and retain head.blocker"
        );
    }

    #[tokio::test]
    async fn seeking_away_and_back_after_head_fails_under_hedge_does_not_hang() {
        use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_testkit::Corpus;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        const SIZE: usize = 64 * 1024;
        let corpus = Corpus::generate(1025, 1, SIZE);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let fail_head = Arc::new(Notify::new());
        let trigger = Arc::clone(&fail_head);
        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let head_task = tokio::spawn(async move {
                let (read, mut write) = first.into_split();
                let _ = write.write_all(b"200 ready\r\n").await;
                let mut lines = BufReader::new(read).lines();
                if let Ok(Some(_)) = lines.next_line().await {
                    trigger.notified().await;
                    let _ = write.write_all(b"430 no such article\r\n").await;
                    let _ = write.flush().await;
                }
            });
            let (second, _) = listener.accept().await.unwrap();
            let hedge_task = tokio::spawn(async move {
                let (read, mut write) = second.into_split();
                let _ = write.write_all(b"200 ready\r\n").await;
                let mut lines = BufReader::new(read).lines();
                if let Ok(Some(_)) = lines.next_line().await {
                    fail_head.notify_one();
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            });
            let _ = tokio::join!(head_task, hedge_task);
        });

        let pool = Pool::new(
            Endpoint::new(
                "127.0.0.1",
                port,
                TlsMode::Plain,
                None,
                Duration::from_secs(6),
            )
            .unwrap(),
            PoolConfig {
                max_connections: 2,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(60),
                min_connections: 0,
            },
            Downloads::new(8),
        )
        .unwrap();
        let client = Arc::new(Client::new([Provider {
            pool,
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]));
        let layout = Arc::new(Layout::new(vec![Segment {
            message_id: corpus.articles[0].message_id.clone(),
            size: SIZE as u64,
            expect: None,
            trusted: false,
        }]));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let report: Report = Arc::new(move |index, fault| {
            let _ = tx.send((index, fault));
        });
        let mut reader = SegmentReader::new(client, layout, 1)
            .with_prewarm(false)
            .with_report(report);

        // Drive `poll_read` directly until `poll_head` has observed the head's 430 and
        // deferred it into `head.failed` while the hedge is still active.
        let mut scratch = [0u8; 64];
        tokio::time::timeout(
            Duration::from_secs(4),
            std::future::poll_fn(|cx| {
                let mut read_buf = ReadBuf::new(&mut scratch);
                match Pin::new(&mut reader).poll_read(cx, &mut read_buf) {
                    Poll::Ready(res) => panic!("read completed before seek: {res:?}"),
                    Poll::Pending => {
                        if reader.hedge.is_some()
                            && reader.pending.front().is_some_and(|f| f.failed.is_some())
                        {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    }
                }
            }),
        )
        .await
        .expect("head should fail and defer error while hedge is active");

        // Seeking away drops the active hedge; seeking back must settle `head.failed`.
        reader.seek(SeekFrom::End(0)).await.unwrap();
        assert!(reader.hedge.is_none());
        assert!(reader.pending.front().is_some_and(|f| f.failed.is_some()));
        reader.seek(SeekFrom::Start(0)).await.unwrap();

        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_to_end(&mut out))
            .await
            .expect("seek-back after head failed under hedge must not hang")
            .unwrap();
        assert_eq!(out, vec![0u8; SIZE]);
        let reported = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await;
        assert_eq!(reported.unwrap(), Some((0, Fault::Missing)));
        server.abort();
    }

    #[tokio::test]
    async fn a_missing_read_ahead_segment_is_reported_when_the_reader_drops() {
        use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_testkit::{Corpus, LoopbackServer};
        use tokio::io::AsyncReadExt;

        const SIZE: usize = 16 * 1024;
        let corpus = Corpus::generate(1025, 4, SIZE);
        let mut served = corpus.articles.clone();
        served.remove(1);
        let server = LoopbackServer::start(served).await.unwrap();
        let pool = Pool::new(
            Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap(),
            PoolConfig {
                max_connections: 4,
                pipeline_depth: 4,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            },
            Downloads::new(32),
        )
        .unwrap();
        let client = Arc::new(Client::new([Provider {
            pool,
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]));
        let layout = Arc::new(Layout::new(
            corpus
                .articles
                .iter()
                .map(|a| Segment {
                    message_id: a.message_id.clone(),
                    size: SIZE as u64,
                    expect: None,
                    trusted: false,
                })
                .collect(),
        ));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let report: Report = Arc::new(move |index, fault| {
            let _ = tx.send((index, fault));
        });
        let mut reader = SegmentReader::new(client, layout, 8).with_report(report);

        // Read segment 0; read-ahead fetches segment 1, which is missing.
        let mut first = vec![0; SIZE];
        reader.read_exact(&mut first).await.unwrap();
        assert_eq!(first, corpus.data[..SIZE]);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !reader.pending.front().is_some_and(|f| f.task.is_finished()) {
            assert!(Instant::now() < deadline, "read-ahead task did not finish");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Dropping before playback reaches segment 1 must still report the missing article.
        drop(reader);
        assert_eq!(rx.try_recv(), Ok((1, Fault::Missing)));
    }

    #[tokio::test]
    async fn a_failed_head_under_a_hedge_is_reported_when_abandoned() {
        use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_testkit::Corpus;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        const SIZE: usize = 64 * 1024;
        let corpus = Corpus::generate(1025, 1, SIZE);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let fail_head = Arc::new(Notify::new());
        let trigger = Arc::clone(&fail_head);
        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let head_task = tokio::spawn(async move {
                let (read, mut write) = first.into_split();
                let _ = write.write_all(b"200 ready\r\n").await;
                let mut lines = BufReader::new(read).lines();
                if let Ok(Some(_)) = lines.next_line().await {
                    trigger.notified().await;
                    let _ = write.write_all(b"430 no such article\r\n").await;
                    let _ = write.flush().await;
                }
            });
            let (second, _) = listener.accept().await.unwrap();
            let hedge_task = tokio::spawn(async move {
                let (read, mut write) = second.into_split();
                let _ = write.write_all(b"200 ready\r\n").await;
                let mut lines = BufReader::new(read).lines();
                if let Ok(Some(_)) = lines.next_line().await {
                    fail_head.notify_one();
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            });
            let _ = tokio::join!(head_task, hedge_task);
        });

        let pool = Pool::new(
            Endpoint::new(
                "127.0.0.1",
                port,
                TlsMode::Plain,
                None,
                Duration::from_secs(6),
            )
            .unwrap(),
            PoolConfig {
                max_connections: 2,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(60),
                min_connections: 0,
            },
            Downloads::new(8),
        )
        .unwrap();
        let client = Arc::new(Client::new([Provider {
            pool,
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]));
        let layout = Arc::new(Layout::new(vec![Segment {
            message_id: corpus.articles[0].message_id.clone(),
            size: SIZE as u64,
            expect: None,
            trusted: false,
        }]));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let report: Report = Arc::new(move |index, fault| {
            let _ = tx.send((index, fault));
        });
        let mut reader = SegmentReader::new(client, layout, 1)
            .with_prewarm(false)
            .with_report(report);

        let mut scratch = [0u8; 64];
        tokio::time::timeout(
            Duration::from_secs(4),
            std::future::poll_fn(|cx| {
                let mut read_buf = ReadBuf::new(&mut scratch);
                match Pin::new(&mut reader).poll_read(cx, &mut read_buf) {
                    Poll::Ready(res) => panic!("read completed before drop: {res:?}"),
                    Poll::Pending => {
                        if reader.hedge.is_some()
                            && reader.pending.front().is_some_and(|f| f.failed.is_some())
                        {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    }
                }
            }),
        )
        .await
        .expect("head should fail and defer error while hedge is active");

        // Abandoning the reader while the hedge is still pending must report the head's 430.
        drop(reader);
        assert_eq!(rx.try_recv(), Ok((0, Fault::Missing)));
        server.abort();
    }

    #[tokio::test]
    async fn a_retry_after_switching_to_whole_articles_keeps_served_ranges() {
        let layout = Arc::new(Layout::new(vec![Segment {
            message_id: "whole@test".into(),
            size: 3,
            expect: None,
            trusted: true,
        }]));
        let reader = SegmentReader::new(Arc::new(Client::new([])), layout, 1).with_whole_articles();
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut served = Partial::new(rx, Arc::new(AtomicBool::new(false)));
        served.served.push(0..2);
        let (progress, partial) = reader.partial_fetch(true, Some(served));
        assert!(progress.is_none(), "whole articles stream nothing new");
        let partial = partial.expect("served ranges stay for the divergence check");
        assert!(partial.stopped);
        assert_eq!(partial.served.len(), 1);
        assert_eq!(partial.served[0], 0..2);
        let (_tx, rx) = mpsc::unbounded_channel();
        let unserved = Partial::new(rx, Arc::new(AtomicBool::new(false)));
        let (progress, partial) = reader.partial_fetch(true, Some(unserved));
        assert!(progress.is_none() && partial.is_none());
    }
}
