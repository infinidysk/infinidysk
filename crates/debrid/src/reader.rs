//! Reads one hosted file through one long request at a time, with flow control and
//! read-ahead in memory.
//!
//! The caller and one task per open file share a [`State`]. The caller takes bytes, seeks
//! and says that it waits. The task sends the request the state asks for next. It takes the
//! next bytes off the connection only while the state has room for them, so the length of a
//! request does not depend on memory. That matters: one service counts requests and closes
//! its hosts for an hour, the other needs more than a second to start each one. The length
//! depends on how far the reader went in sequence: 64 MB at first, then four times what came
//! since the last jump, up to 1 GB.
//!
//! Everything the caller can see changes under the state's lock, so a seek, a suspension or
//! a drop takes effect at once and a late answer finds that its request no longer counts.
//!
//! A player that jumps gets a second [`State`] and comes back to the first one if it soon
//! returns; see [`Positions`].

mod positions;

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, SeekFrom};
use std::ops::Range;
use std::pin::{Pin, pin};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker, ready};
use std::time::Duration;

use bytes::Bytes;
use infinidysk_core::trace::{Event, HostedEnd, HostedStep, Trace};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::time::{Instant, Sleep, sleep, sleep_until, timeout};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::account::{Inner, Place};
use crate::error::{Error, Suspension};
use crate::gate::{Class, Urgency};
use crate::links::{Instead, Link};
use crate::memory::{Lease, Memory};
use crate::net::{Body, Fault, STALL};
use crate::remote::{FileRef, Proof};
pub(crate) use positions::Positions;

/// The first request of a player at a position, and the longest one later.
const REQUEST: u64 = 64_000_000;
const LONG_REQUEST: u64 = 1_000_000_000;
/// The longest request of a probe, and the most one open holds outside the read-ahead limit.
const PIECE: u64 = 1_000_000;
/// Read-ahead memory is taken in steps of this size.
const STEP: u64 = 1_000_000;
/// Room kept for the next bytes off the connection. The HTTP client never reads more than
/// 418 KB at once.
const CHUNK: u64 = 450_000;
/// The window of a fresh position. It fits into the first piece, so a scan wastes little and
/// takes no memory from others. It grows to 5 / 2 of the bytes delivered in sequence, as the
/// Usenet reader's does.
const FIRST_WINDOW: u64 = PIECE;
/// Free window at which the next request follows a complete one, and the memory that
/// read-ahead wants before it opens a request. With less it would take a little, wait for
/// room and start over. In a small window it is an eighth of it.
const AHEAD: u64 = 4_000_000;
const RAMP_NUM: u64 = 5;
const RAMP_DEN: u64 = 2;
/// Delivered bytes kept for a reader that goes back a little: a mount can see the reads of
/// one player out of order.
const BEHIND: u64 = 1_000_000;
/// How far a reader may skip forward and still read through the running request.
const SKIP: u64 = 4_000_000;
/// How long a request waits for room before it gives its connection up.
const PARKED: Duration = Duration::from_secs(20);
/// An open that nobody reads for this long gives its read-ahead memory back: when somebody
/// waits for memory, and in any case. Some players load a part and then pause for minutes.
/// With less time they would wait for the same bytes, and pay for them, after each pause.
const RESTS_FOR_OTHERS: Duration = Duration::from_secs(10);
const RESTS: Duration = Duration::from_mins(10);
/// How long a link that is only suspected waits for another one before it is used again.
const SUSPICION: Duration = Duration::from_secs(3);
/// Failures ahead of the player before read-ahead waits for the player to get there.
const TRIES_AHEAD: u32 = 2;
/// The longest one read waits, over every retry.
const DEADLINE: Duration = Duration::from_mins(1);
/// A host that sends less than [`PIECE`] in this much waiting is of no use.
const CRAWL: Duration = Duration::from_secs(30);
/// How long the end of a complete body may take.
const DRAIN: Duration = Duration::from_millis(500);
/// Failed requests in a row before a link is suspected and replaced.
const SUSPECT: u32 = 2;
const MAX_BACKOFF: Duration = Duration::from_secs(5);
/// Pause before a link that is a moment old is tried again.
const FRESH_LINK: Duration = Duration::from_secs(1);
/// Bytes given out before an event tells of them.
const EVENT: u64 = 1_000_000;
/// Bytes kept to recognize the file behind another link.
const SAMPLE: usize = 64 * 1024;

/// How a file is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadMode {
    /// A player. Reads ahead, up to [`RangeReader::set_end`].
    Playback,
    /// A check or an analysis. Requests what a read asks for, or up to 1 MB of what is left
    /// before [`RangeReader::set_end`], and nothing else.
    Probe,
}

/// How much may be read ahead, in bytes. Each open file can also hold 1 MB for the read
/// that waits, and 1 MB more where a player was in the last 10 seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadLimits {
    /// The most one open file reads ahead.
    pub window: u64,
    /// The most all of them hold together.
    pub total: u64,
}

impl ReadLimits {
    pub const BALANCED: Self = Self {
        window: 32_000_000,
        total: 256_000_000,
    };
    pub const MAX_PLAYBACK: Self = Self {
        window: 64_000_000,
        total: 512_000_000,
    };
    pub const LOW_RESOURCES: Self = Self {
        window: 16_000_000,
        total: 64_000_000,
    };
    /// The same requests, but bytes are taken only while a read waits for them. To compare
    /// against.
    pub const NO_READ_AHEAD: Self = Self {
        window: 0,
        total: 0,
    };
}

/// What happened to the bytes of an open file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadEvent {
    /// The reader got these bytes. Neighboring reads come as one event of up to about 1 MB.
    Verified {
        range: Range<u64>,
        proof: Proof,
        /// When the first of these bytes was requested, in Unix milliseconds. Read-ahead can
        /// be older than something that happened since.
        requested_at: i64,
    },
    /// A read failed. `range` is what was to come next, at most 1 MB. Everything else is
    /// untested, not bad. Never sent for read-ahead alone, nor when the account is suspended.
    Failed {
        range: Range<u64>,
        proof: Option<Proof>,
        error: Arc<Error>,
        /// Whether the account got bytes for any other open file while this read waited for a
        /// file host. If not, the trouble may be with the service or the network and not with
        /// this file.
        others_served: bool,
    },
}

/// Told every [`ReadEvent`] of one open file, in order. Called while a read is polled, so
/// it must not block.
pub type ReadEvents = Arc<dyn Fn(ReadEvent) + Send + Sync>;

/// One open file at one position, as its reader, its task and its account see it.
pub(crate) struct Open {
    state: Mutex<State>,
    /// Wakes the task.
    wake: Notify,
}

impl fmt::Debug for Open {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Open").finish_non_exhaustive()
    }
}

struct State {
    size: u64,
    mode: ReadMode,
    /// Whose request it is when a read waits.
    class: Class,
    /// The caller reads no further than this.
    stop: Option<u64>,

    /// The buffer holds the file from `start` to `end` without a hole.
    chunks: VecDeque<Chunk>,
    start: u64,
    end: u64,
    /// Where the next read starts. Past `end` only while a request that covers it runs.
    pos: u64,
    /// The end of the bytes delivered since the last jump, and how many they were.
    furthest: u64,
    run: u64,
    /// Bytes received since the last jump.
    received: u64,
    counts: Arc<Mutex<Counts>>,

    /// Read-ahead memory held for the buffer, and for what comes up to `reserved`.
    lease: Lease,
    reserved: u64,
    /// The buffer drains until the lease is this small, for somebody who holds less.
    gives: Option<u64>,
    fetch: Option<Fetch>,
    task: Option<AbortHandle>,

    /// Bytes the caller asked for, while it waits, since when and until when.
    want: Option<u64>,
    since: Instant,
    deadline: Instant,
    reader: Option<Waker>,
    /// When the caller last asked for bytes.
    read_at: Instant,
    /// Nobody read for a while, or the reader is at its other position. Nothing is read ahead
    /// before the next read here.
    resting: bool,

    /// The link the last bytes came from, and what its host said about the file's version.
    link: Option<Arc<Link>>,
    validator: Option<String>,
    /// Bytes of this file that another link has to serve too, and some from elsewhere that
    /// may become a longer sample.
    sample: Sample,
    longer: Sample,
    /// A link that may be the reason for failures.
    suspect: Option<Arc<Link>>,

    /// How often read-ahead failed at `end`. After [`TRIES_AHEAD`] it goes on when a read
    /// gets there.
    stuck: u32,
    /// The last request gave its connection up before it was complete.
    parked: bool,
    /// One failure episode. It ends with a full [`PIECE`], a complete request, a jump of the
    /// reader or a failed read. A few bytes at every try are no progress.
    episode: Episode,
    /// The waiting read failed.
    failure: Option<Failure>,
    /// Received bytes that nobody read, not yet counted for the account.
    wasted: u64,
    life: Life,
}

/// What both positions of a reader did together.
#[derive(Default)]
struct Counts {
    requests: u64,
    /// Bytes received.
    fetched: u64,
}

/// Bytes as they came off a connection.
struct Chunk {
    bytes: Bytes,
    /// When their request went out, in Unix milliseconds.
    requested_at: i64,
}

/// Up to [`SAMPLE`] bytes in a row from one place of the file.
#[derive(Clone, Default)]
struct Sample {
    at: u64,
    bytes: Vec<u8>,
}

impl Sample {
    fn is_full(&self) -> bool {
        self.bytes.len() == SAMPLE
    }

    /// Adds `bytes` from `offset` if they go on where this ends.
    fn extend(&mut self, offset: u64, bytes: &[u8]) -> bool {
        if self.bytes.is_empty() {
            self.at = offset;
        }
        let next = self.at + self.bytes.len() as u64 == offset;
        if next {
            let more = (SAMPLE - self.bytes.len()).min(bytes.len());
            self.bytes.extend_from_slice(&bytes[..more]);
        }
        next
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Life {
    Open,
    /// Another file is behind the link now. The range is what was to come next.
    Changed(Range<u64>),
    /// The account was suspended.
    Suspended(Suspension),
    Closed,
}

#[derive(Debug, Default)]
struct Episode {
    failures: u32,
    /// There was a new link, so it is no use to suspect it too.
    renewed: bool,
    /// Bytes that came, and how long reads waited for them together.
    got: u64,
    waited: Duration,
    retry_at: Option<Instant>,
    last: Option<Failure>,
}

#[derive(Clone, Debug)]
struct Failure {
    error: Error,
    /// What the failed request did not deliver.
    range: Range<u64>,
    /// It never reached a file host, as in [`Fault::NoLink`].
    unlinked: bool,
}

/// How a request ended.
#[derive(Debug)]
enum Outcome {
    Complete,
    /// It ended early, because there was no room or somebody needed its place.
    Parked,
    Failed(Fault),
}

/// The running request.
struct Fetch {
    id: u64,
    end: u64,
    link: Option<Arc<Link>>,
    urgency: Urgency,
    cancel: CancellationToken,
}

/// What the task does next.
enum Plan {
    Fetch(Job),
    /// Look again then, unless something changes before.
    At(Instant),
    /// Look again when nobody has read for so long that the memory should go back.
    Hold,
    Idle,
    /// The file is done.
    End,
}

struct Job {
    id: u64,
    range: Range<u64>,
    /// Read-ahead memory to wait for before the request goes out.
    memory: u64,
    suspect: Option<Arc<Link>>,
    urgency: Urgency,
    cancel: CancellationToken,
}

/// Whether the next bytes may come off the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Room {
    Yes,
    /// The window is full.
    Full,
    /// The memory for read-ahead is used up.
    NoMemory,
    /// The caller goes no further.
    Enough,
    /// The request does not count any more.
    Gone,
}

impl State {
    fn is_blocked(&self) -> bool {
        self.want.is_some() && self.pos >= self.end
    }

    /// How far to be ahead of the reader, out of the `full` window.
    fn window(&self, full: u64) -> u64 {
        let ramped = self.run.saturating_mul(RAMP_NUM) / RAMP_DEN;
        ramped.max(FIRST_WINDOW).min(full)
    }

    /// Chooses the next request and makes it the running one.
    fn plan(&mut self, full: u64, memory: &Arc<Memory>) -> Plan {
        if self.life != Life::Open {
            return Plan::End;
        }
        if self.failure.is_some() || self.fetch.is_some() {
            return Plan::Idle;
        }
        let now = Instant::now();
        let blocked = self.is_blocked();
        if blocked && self.pos != self.end {
            // The request that was to cover the skipped bytes is gone.
            self.jump();
        }
        let longest = (4 * self.received).clamp(REQUEST, LONG_REQUEST);
        let (limit, most) = if blocked {
            if let Some(at) = self.episode.retry_at.filter(|at| *at > now) {
                return Plan::At(at);
            }
            self.stuck = 0;
            let asked = self.pos.saturating_add(self.want.unwrap_or(1).max(1));
            let limit = match (self.stop.filter(|stop| *stop > self.pos), self.mode) {
                (Some(stop), _) => stop,
                (None, ReadMode::Playback) if self.stop.is_none() => self.size,
                (None, _) => asked,
            };
            let most = match self.mode {
                ReadMode::Playback => longest,
                ReadMode::Probe => PIECE,
            };
            (limit, most)
        } else {
            if self.is_idle(memory) {
                self.rest();
            }
            let limit = self.stop.unwrap_or(self.size);
            let (window, ahead) = (self.window(full), self.end.saturating_sub(self.pos));
            // Close behind a complete request, so that a fast player never catches up. A
            // request that found no room would only do so again.
            let soon = !self.parked && self.stuck == 0 && ahead + start_of(window) <= window;
            if self.mode == ReadMode::Probe
                // The first request had room for this much, and another one has no more.
                || window <= FIRST_WINDOW
                || self.stuck >= TRIES_AHEAD
                || self.resting
                || self.end >= limit.min(self.size)
                || self.pos > self.end
                || !(soon || ahead <= window / 2)
            {
                let holds = self.lease.bytes() > 0;
                return if holds { Plan::Hold } else { Plan::Idle };
            }
            (limit, longest)
        };
        let end = limit.min(self.size).min(self.end.saturating_add(most));
        let id = {
            let mut counts = lock(&self.counts);
            counts.requests += 1;
            counts.requests
        };
        let job = Job {
            id,
            range: self.end..end,
            memory: if blocked {
                0
            } else {
                self.set_aside(end, full, memory)
            },
            suspect: self.suspect.take(),
            urgency: if blocked {
                Urgency::read(self.class, self.deadline)
            } else {
                Urgency::read_ahead()
            },
            cancel: CancellationToken::new(),
        };
        self.fetch = Some(Fetch {
            id: job.id,
            end: job.range.end,
            link: None,
            urgency: job.urgency.clone(),
            cancel: job.cancel.clone(),
        });
        Plan::Fetch(job)
    }

    fn running(&mut self, job: &Job) -> Option<&mut Fetch> {
        self.fetch.as_mut().filter(|fetch| fetch.id == job.id)
    }

    /// Reserves memory for the first bytes of a request nobody waits for. Returns what is
    /// missing.
    fn set_aside(&mut self, end: u64, full: u64, memory: &Arc<Memory>) -> u64 {
        self.reserve(end, full);
        let missing = self.needed().saturating_sub(self.lease.bytes());
        if let Some(lease) = memory.try_take(missing) {
            self.lease.add(lease);
            return 0;
        }
        // Nothing comes before the memory does, and until then the buffer may drain.
        self.reserved = 0;
        missing
    }

    /// Keeps memory for the first bytes of a request that goes up to `end`.
    fn reserve(&mut self, end: u64, full: u64) {
        let (window, ahead) = (self.window(full), self.end.saturating_sub(self.pos));
        let more = start_of(window).min(window.saturating_sub(ahead));
        self.reserved = end.min(self.end + more);
    }

    /// The memory a request waited for is here.
    fn supply(&mut self, job: &Job, full: u64, lease: Lease) {
        if self.running(job).is_some() {
            self.reserve(job.range.end, full);
            self.lease.add(lease);
        }
    }

    /// Whether nobody has read for so long that the read-ahead memory should go back. A read
    /// that waits is not idle before its time is up.
    fn is_idle(&self, memory: &Memory) -> bool {
        let since = self.idle_since().elapsed();
        since >= RESTS || (since >= RESTS_FOR_OTHERS && memory.is_wanted())
    }

    fn idle_since(&self) -> Instant {
        match self.want {
            Some(_) => self.read_at.max(self.deadline),
            None => self.read_at,
        }
    }

    /// Whether the running request may take more bytes now.
    fn room(&mut self, job: &Job, full: u64, memory: &Arc<Memory>) -> Room {
        if self.running(job).is_none() {
            return Room::Gone;
        }
        let blocked = self.is_blocked();
        if self.mode == ReadMode::Probe || blocked {
            self.make_room(memory);
            return Room::Yes;
        }
        if self.stop.is_some_and(|stop| self.end >= stop) {
            return Room::Enough;
        }
        if self.resting {
            return Room::Full;
        }
        // Skipped bytes are read through and dropped.
        let skipped = self.pos > self.end && full > 0;
        let window = self.window(full);
        if !skipped && self.end.saturating_sub(self.pos) >= window {
            return Room::Full;
        }
        // A full buffer takes back what it frees, so somebody who came later would never get
        // more than it has.
        let holds = self.lease.bytes();
        if self.gives.is_none() && memory.least().is_some_and(|least| least + STEP < holds) {
            self.gives = Some(holds - STEP);
        }
        self.gives = self.gives.filter(|to| *to < holds);
        if self.gives.is_some() {
            return Room::Full;
        }
        if !self.is_short() {
            return Room::Yes;
        }
        if window <= FIRST_WINDOW && !skipped {
            return Room::Full;
        }
        if let Some(lease) = memory.try_take(STEP) {
            self.lease.add(lease);
            return Room::Yes;
        }
        // The bytes behind the reader go first.
        self.forget_before(self.pos);
        if self.is_short() {
            Room::NoMemory
        } else {
            Room::Yes
        }
    }

    /// Whether the next bytes may not fit into the memory this open holds.
    fn is_short(&self) -> bool {
        self.end - self.start + CHUNK > PIECE + self.lease.bytes()
    }

    /// Room for a read that waits. It never fails: whatever lies behind such a read goes.
    fn make_room(&mut self, memory: &Arc<Memory>) {
        if self.is_short() && self.mode == ReadMode::Playback {
            self.lease.add(memory.take_some(STEP));
        }
        if self.is_short() {
            self.forget_before(self.pos);
        }
    }

    /// The bytes that `link` has to serve again before anything else from it counts.
    fn to_prove(&self, link: &Arc<Link>) -> Option<Sample> {
        let known = self
            .link
            .as_ref()
            .is_some_and(|known| known.url == link.url);
        (!known && !self.sample.bytes.is_empty()).then(|| self.sample.clone())
    }

    /// Notes where the next bytes come from. `false` when the host now speaks of another
    /// version of the file than the one that is known, or `proven` just now.
    fn accept(
        &mut self,
        link: &Arc<Link>,
        validator: Option<&str>,
        proven: Option<&Proven>,
    ) -> bool {
        let known = match proven {
            Some(proven) => proven.validator.as_deref(),
            None if self.sample.bytes.is_empty() => None,
            None => self.validator.as_deref(),
        };
        if let (Some(known), Some(new)) = (known, validator)
            && known != new
        {
            return false;
        }
        if validator.is_some() || proven.is_some() {
            self.validator = validator.or(known).map(str::to_owned);
        }
        self.link = Some(Arc::clone(link));
        true
    }

    /// Keeps the longest sample there has been.
    fn learn(&mut self, offset: u64, bytes: &[u8]) {
        if self.sample.is_full() || self.sample.extend(offset, bytes) {
            return;
        }
        if !self.longer.extend(offset, bytes) {
            self.longer = Sample::default();
            self.longer.extend(offset, bytes);
        }
        if self.longer.bytes.len() > self.sample.bytes.len() {
            self.sample = std::mem::take(&mut self.longer);
        }
    }

    /// Appends received bytes.
    fn push(&mut self, job: &Job, bytes: Bytes, requested_at: i64) {
        if self.running(job).is_none() {
            return;
        }
        self.learn(self.end, &bytes);
        let blocked = self.is_blocked();
        let len = bytes.len() as u64;
        self.end += len;
        self.received += len;
        self.stuck = 0;
        self.chunks.push_back(Chunk {
            bytes,
            requested_at,
        });
        // The reader may have skipped past these already.
        self.trim();
        if self.want.is_some() && self.pos < self.end {
            self.wake_reader();
        }
        // Up to now, as the player may pause before it takes them.
        if blocked && self.pos < self.end {
            self.episode.waited += self.since.elapsed();
        }
        self.episode.got += len;
        if self.episode.got >= PIECE {
            self.episode = Episode::default();
        }
    }

    /// Settles a request that ended.
    fn finish(&mut self, job: &Job, outcome: Outcome) {
        let Some(fetch) = self.fetch.take_if(|fetch| fetch.id == job.id) else {
            return;
        };
        self.reserved = 0;
        self.balance();
        let fault = match outcome {
            Outcome::Complete => {
                self.parked = false;
                self.episode = Episode::default();
                return;
            }
            Outcome::Parked => {
                self.parked = true;
                return;
            }
            Outcome::Failed(fault) => fault,
        };
        let range = self.end..job.range.end;
        let blocked = self.is_blocked();
        let renewable = !self.episode.renewed && fetch.link.is_some();
        let mut gap = None;
        let unlinked = matches!(fault, Fault::NoLink(_));
        let (error, last_word, suspicious) = match fault {
            // No time to wait for this host. Another link may lead to one that is open.
            Fault::Final(error) if renewable => (error, false, true),
            // A player rather waits than stops in the middle of a file.
            Fault::Gap(error, after) if self.mode == ReadMode::Playback => {
                gap = Some(after);
                (error, false, false)
            }
            Fault::Link(error)
            | Fault::Fresh(error)
            | Fault::Gap(error, _)
            | Fault::Final(error) => (error, true, false),
            Fault::Host(error) => (error, false, true),
            Fault::NoLink(error) | Fault::Other(error) => {
                let last_word = !error.is_transient();
                let again = blocked && self.episode.failures + 1 >= SUSPECT;
                (error, last_word, again)
            }
        };
        if error == Error::Changed {
            self.abandon();
            self.life = Life::Changed(range);
            self.wake_reader();
            return;
        }
        if suspicious && renewable {
            self.episode.renewed = true;
            self.suspect.clone_from(&fetch.link);
        }
        if !blocked {
            // Not a failure of anything a player asked for yet.
            self.stuck += 1;
            return;
        }
        self.episode.failures += 1;
        let pause = match error {
            // The host keeps everyone waiting by itself, and a new link may avoid it.
            Error::Throttled { after } if self.suspect.is_none() => after,
            _ => gap.unwrap_or_else(|| backoff(self.episode.failures)),
        };
        let now = Instant::now();
        let failure = Failure {
            error,
            range,
            unlinked,
        };
        if last_word || now + pause >= self.deadline {
            self.failure = Some(failure);
            self.wake_reader();
        } else {
            self.episode.retry_at = Some(now + pause);
            self.episode.last = Some(failure);
        }
    }

    fn wake_reader(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.wake();
        }
    }

    /// The next buffered bytes, at most `max`, as one slice of a received chunk, and when
    /// they were requested.
    fn take(&mut self, max: u64) -> Option<(Bytes, i64)> {
        if self.pos < self.start || self.pos >= self.end {
            return None;
        }
        let mut at = self.start;
        let chunk = self.chunks.iter().find(|chunk| {
            let next = at + chunk.bytes.len() as u64;
            let here = self.pos < next;
            if !here {
                at = next;
            }
            here
        })?;
        let offset = to_usize(self.pos - at);
        let len = (chunk.bytes.len() - offset).min(to_usize(max));
        let taken = (chunk.bytes.slice(offset..offset + len), chunk.requested_at);
        let from = self.furthest.max(self.pos);
        self.pos += len as u64;
        self.run += self.pos.saturating_sub(from);
        self.furthest = self.furthest.max(self.pos);
        self.want = None;
        self.episode.last = None;
        self.trim();
        Some(taken)
    }

    /// Lets go of what lies further back than a reader goes.
    fn trim(&mut self) {
        self.forget_before(self.pos.saturating_sub(BEHIND));
    }

    fn forget_before(&mut self, offset: u64) {
        while let Some(first) = self.chunks.front() {
            let next = self.start + first.bytes.len() as u64;
            if next > offset {
                break;
            }
            self.start = next;
            self.chunks.pop_front();
        }
        self.balance();
    }

    /// The read-ahead memory for the buffer and for what is about to come, in whole steps.
    fn needed(&self) -> u64 {
        let coming = match self.fetch {
            Some(_) => CHUNK.max(self.reserved.saturating_sub(self.end)),
            None => self.reserved.saturating_sub(self.end),
        };
        let needed = (self.end - self.start + coming).saturating_sub(PIECE);
        needed.next_multiple_of(STEP)
    }

    /// Gives back the read-ahead memory that is not needed.
    fn balance(&mut self) {
        self.lease.shrink(self.needed());
    }

    /// Lets go of everything that was read ahead, except for the first piece.
    fn rest(&mut self) {
        self.resting = true;
        if let Some(fetch) = self.fetch.take() {
            fetch.cancel.cancel();
        }
        self.reserved = 0;
        self.forget_before(self.pos);
        while self.end - self.start > PIECE
            && let Some(last) = self.chunks.pop_back()
        {
            let len = last.bytes.len() as u64;
            self.end -= len;
            self.received -= len;
            self.wasted += len;
        }
        self.balance();
    }

    /// Whether bytes that are here or about to arrive lead to `pos`.
    fn reaches(&self, pos: u64) -> bool {
        let coming = self
            .fetch
            .as_ref()
            .is_some_and(|f| pos < f.end && pos.saturating_sub(self.end) <= SKIP);
        self.life == Life::Open && pos >= self.start && (pos <= self.end || coming)
    }

    /// The reader jumps elsewhere. The running request waits until it is back. Returns whether
    /// that is of use: there are bytes, and it did not wait for more in vain.
    fn leave(&mut self) -> bool {
        let waited = self.is_blocked();
        self.want = None;
        self.resting = true;
        self.life == Life::Open && self.start < self.end && !waited
    }

    /// Moves to `pos`. Bytes already here or about to arrive stay useful.
    fn seek(&mut self, pos: u64) {
        self.pos = pos;
        self.want = None;
        self.failure = None;
        self.episode.last = None;
        self.episode.retry_at = None;
        if !self.reaches(pos) {
            self.jump();
            self.episode = Episode::default();
        }
    }

    /// Drops the buffer and the running request, and starts over at `pos`.
    fn jump(&mut self) {
        self.abandon();
        self.start = self.pos;
        self.end = self.pos;
        self.furthest = self.pos;
        self.stuck = 0;
    }

    fn abandon(&mut self) {
        if let Some(fetch) = self.fetch.take() {
            fetch.cancel.cancel();
        }
        self.chunks.clear();
        self.start = self.end;
        self.reserved = 0;
        self.lease.shrink(0);
        self.wasted += self.received.saturating_sub(self.run);
        self.received = 0;
        self.run = 0;
    }

    /// The failure of a read of up to `max` bytes that has no time left.
    fn expire(&mut self, max: u64) -> Failure {
        let asked = self.pos.saturating_add(max);
        let (mut end, mut unlinked) = (self.pos, false);
        if let Some(fetch) = self.fetch.take() {
            fetch.cancel.cancel();
            (end, unlinked) = (fetch.end, fetch.link.is_none());
        }
        self.reserved = 0;
        self.balance();
        let last = self.episode.last.take();
        self.failed();
        last.unwrap_or_else(|| Failure {
            error: Error::Timeout,
            range: self.pos..end.max(asked.min(self.size)),
            unlinked,
        })
    }

    /// The caller learns of a failure now. Nothing is tried again before its next read.
    fn failed(&mut self) {
        self.want = None;
        self.failure = None;
        self.episode = Episode::default();
        self.stuck = TRIES_AHEAD;
    }
}

/// Pause before trying again after so many failures in a row. The first is tried again at
/// once, as an idle connection may just have closed.
fn backoff(failures: u32) -> Duration {
    match failures {
        0 | 1 => Duration::ZERO,
        n => (Duration::from_millis(125) * 2_u32.saturating_pow(n - 1)).min(MAX_BACKOFF),
    }
}

/// How much of `window` a request ahead of the player needs to start.
fn start_of(window: u64) -> u64 {
    AHEAD.min(window / 8).max(STEP)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A length or offset inside one buffer.
fn to_usize(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

impl Open {
    /// Reads that wait get the place of a player, except those of a probe, which keep the
    /// one of `background`.
    pub(crate) fn new(
        size: u64,
        mode: ReadMode,
        background: Class,
        memory: &Arc<Memory>,
    ) -> Arc<Self> {
        let now = Instant::now();
        let state = State {
            size,
            mode,
            class: match mode {
                ReadMode::Playback => Class::Player,
                ReadMode::Probe => background,
            },
            stop: None,
            chunks: VecDeque::new(),
            start: 0,
            end: 0,
            pos: 0,
            furthest: 0,
            run: 0,
            received: 0,
            counts: Arc::default(),
            lease: Lease::none(memory),
            reserved: 0,
            gives: None,
            fetch: None,
            task: None,
            want: None,
            since: now,
            deadline: now,
            reader: None,
            read_at: now,
            resting: false,
            link: None,
            validator: None,
            sample: Sample::default(),
            longer: Sample::default(),
            suspect: None,
            stuck: 0,
            parked: false,
            episode: Episode::default(),
            failure: None,
            wasted: 0,
            life: Life::Open,
        };
        Arc::new(Self {
            state: Mutex::new(state),
            wake: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Another position of the same file, which knows how to recognize it.
    fn beside(&self, memory: &Arc<Memory>) -> Arc<Self> {
        let known = self.lock();
        let open = Self::new(known.size, known.mode, known.class, memory);
        let mut state = open.lock();
        state.counts = Arc::clone(&known.counts);
        state.link.clone_from(&known.link);
        state.validator.clone_from(&known.validator);
        state.sample = known.sample.clone();
        drop((known, state));
        open
    }

    fn end(&self, account: &Inner, life: Life) {
        let mut state = self.lock();
        state.life = life;
        state.abandon();
        account.wasted(&mut state.wasted);
        if let Some(task) = state.task.take() {
            task.abort();
        }
        state.wake_reader();
    }
}

impl Inner {
    fn wasted(&self, bytes: &mut u64) {
        let counter = &self.counters.abandoned;
        counter.fetch_add(std::mem::take(bytes), Ordering::Relaxed);
    }

    /// Bytes that came for every open file but the one of `state`.
    fn fetched_for_others(&self, state: &State) -> u64 {
        let counts = lock(&state.counts);
        self.counters.all_fetched().saturating_sub(counts.fetched)
    }
}

/// The version of the file that served the sample again, if its host names any.
struct Proven {
    validator: Option<String>,
}

/// The task of one open file: carries out what its state asks for until the file ends.
struct Task {
    account: Arc<Inner>,
    open: Arc<Open>,
    file: Arc<FileRef>,
    trace: Option<Arc<Trace>>,
}

fn note(trace: Option<&Arc<Trace>>, step: HostedStep) {
    if let Some(trace) = trace {
        trace.record(Event::Hosted { step });
    }
}

/// Tells the trace how a question for a link or a request ends, also when it is dropped.
struct Ending<'a> {
    task: &'a Task,
    step: Option<HostedStep>,
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        if let Some(step) = self.step {
            self.task.note(step);
        }
    }
}

impl Task {
    fn note(&self, step: HostedStep) {
        note(self.trace.as_ref(), step);
    }

    fn memory(&self) -> &Arc<Memory> {
        &self.account.shared.memory
    }

    async fn run(self) {
        loop {
            let plan = {
                let full = self.account.shared.window();
                let mut state = self.open.lock();
                let plan = state.plan(full, self.memory());
                if let Plan::Fetch(job) = &plan
                    && state.is_blocked()
                {
                    let (offset, request) = (state.pos, Some(job.id));
                    self.note(HostedStep::Waiting { offset, request });
                }
                self.account.wasted(&mut state.wasted);
                drop(state);
                plan
            };
            match plan {
                Plan::End => return,
                Plan::Idle => self.open.wake.notified().await,
                Plan::At(at) => tokio::select! {
                    () = sleep_until(at) => {}
                    () = self.open.wake.notified() => {}
                },
                Plan::Hold => tokio::select! {
                    () = self.idles() => {}
                    () = self.open.wake.notified() => {}
                },
                Plan::Fetch(job) => tokio::select! {
                    biased;
                    () = job.cancel.cancelled() => {}
                    // Whatever the request waits for, nobody waits for it any more.
                    () = self.idles() => self.open.lock().rest(),
                    outcome = self.fetch(&job) => {
                        if let Outcome::Failed(fault) = &outcome {
                            let account = self.account.id();
                            debug!(%account, reason = %fault, "a hosted request failed");
                        }
                        self.open.lock().finish(&job, outcome);
                    }
                },
            }
        }
    }

    /// Completes when the read-ahead memory should go back.
    async fn idles(&self) {
        let idle = || self.open.lock().idle_since().elapsed();
        loop {
            // Never longer than this, because a read that waits now may be over at any time.
            sleep(RESTS_FOR_OTHERS.saturating_sub(idle())).await;
            if self.open.lock().is_idle(self.memory()) {
                return;
            }
            let idle = idle();
            if idle >= RESTS_FOR_OTHERS {
                tokio::select! {
                    () = sleep(RESTS.saturating_sub(idle)) => {}
                    () = self.memory().wanted() => {}
                }
            }
        }
    }

    /// Carries out one request, over another link if the first is no good.
    async fn fetch(&self, job: &Job) -> Outcome {
        if job.memory > 0 && !self.wait_for_memory(job).await {
            return Outcome::Parked;
        }
        let mut link = match self.first_link(job).await {
            Ok(link) => link,
            Err(fault) => return Outcome::Failed(fault),
        };
        let mut waited = false;
        loop {
            let request = job.id;
            let ended = |how| Some(HostedStep::Ended { request, how });
            let mut ending = Ending {
                task: self,
                step: ended(HostedEnd::Cancelled),
            };
            let result = self.request(job, &link).await;
            ending.step = ended(match &result {
                Ok(Outcome::Complete) => HostedEnd::Complete,
                Ok(_) => HostedEnd::Parked,
                Err(fault) => HostedEnd::Failed(fault.word()),
            });
            drop(ending);
            let fault = match result {
                Ok(outcome) => return outcome,
                Err(fault) => fault,
            };
            match fault {
                Fault::Fresh(_) if !waited && !link.has_worked() => {
                    waited = true;
                    sleep(FRESH_LINK).await;
                }
                Fault::Link(error) | Fault::Fresh(error) => {
                    let instead = Instead {
                        link: &link,
                        refused: true,
                    };
                    self.open.lock().episode.renewed = true;
                    link = match self.link(job, Some(instead)).await {
                        Ok(link) => link,
                        // There is no new link to try, so this failure counts.
                        Err(Fault::Gap(_, after)) => {
                            return Outcome::Failed(Fault::Gap(error, after));
                        }
                        Err(fault) => return Outcome::Failed(fault),
                    };
                    waited = false;
                }
                fault => return Outcome::Failed(fault),
            }
        }
    }

    /// The link of the file. One in place of a link that is only suspected has to come soon.
    async fn link(&self, job: &Job, instead: Option<Instead<'_>>) -> Result<Arc<Link>, Fault> {
        let (request, renewed) = (job.id, instead.is_some());
        let refused = |reason| Some(HostedStep::LinkRefused { request, reason });
        let mut ending = Ending {
            task: self,
            step: None,
        };
        let ask = || {
            self.note(HostedStep::LinkAsked { request });
            ending.step = refused("cancelled");
        };
        let link = self.account.link(&self.file, instead, &job.urgency, ask);
        let link = if instead.is_some_and(|i| !i.refused) {
            let late = |_| Err(Error::Timeout.into());
            timeout(SUSPICION, link).await.unwrap_or_else(late)
        } else {
            link.await
        };
        match &link {
            Ok(_) if ending.step.is_none() => {}
            Ok(_) => ending.step = Some(HostedStep::LinkGiven { request, renewed }),
            Err(fault) => ending.step = refused(fault.word()),
        }
        link.map_err(|fault| match fault {
            Fault::Other(error @ (Error::Unavailable(_) | Error::Timeout)) => Fault::NoLink(error),
            fault => fault,
        })
    }

    /// The link to start with. A suspected one is replaced if that works, and used again if
    /// not: the trouble may be elsewhere.
    async fn first_link(&self, job: &Job) -> Result<Arc<Link>, Fault> {
        let Some(suspect) = &job.suspect else {
            return self.link(job, None).await;
        };
        let instead = Instead {
            link: suspect,
            refused: false,
        };
        match self.link(job, Some(instead)).await {
            Err(Fault::Other(error))
                if !error.is_transient() && !matches!(error, Error::Quota { .. }) =>
            {
                Err(error.into())
            }
            Ok(link) => Ok(link),
            Err(_) => Ok(Arc::clone(suspect)),
        }
    }

    /// Waits for memory before a request that nobody waits for. `false` when the state has
    /// to be asked again.
    async fn wait_for_memory(&self, job: &Job) -> bool {
        let holds = self.open.lock().lease.holds();
        tokio::select! {
            lease = self.memory().take(job.memory, &holds) => {
                let full = self.account.shared.window();
                self.open.lock().supply(job, full, lease);
                true
            }
            () = job.urgency.raised() => false,
        }
    }

    /// Gives `lease` to the open file, unless its request does not count any more.
    fn keep(&self, job: &Job, lease: Lease) {
        let mut state = self.open.lock();
        if state.running(job).is_some() {
            state.lease.add(lease);
        }
    }

    /// One request over one link, after the link has proved to lead to the same file.
    async fn request(&self, job: &Job, link: &Arc<Link>) -> Result<Outcome, Fault> {
        let mut sample = {
            let mut state = self.open.lock();
            if let Some(fetch) = state.running(job) {
                fetch.link = Some(Arc::clone(link));
            }
            state.to_prove(link)
        };
        let mut proven = None;
        let body = loop {
            if let Some(sample) = sample.take() {
                proven = Some(self.prove(job, link, &sample).await?);
                self.note(HostedStep::Ended {
                    request: job.id,
                    how: HostedEnd::Complete,
                });
            }
            let body = self.get(job, link, &job.range).await?;
            let mut state = self.open.lock();
            if state.accept(link, body.validator.as_deref(), proven.as_ref()) {
                break body;
            }
            if proven.is_some() {
                // The bytes were right a moment ago, and these are of another version.
                return Err(Error::Changed.into());
            }
            // Another version, says the host. The bytes decide.
            sample = Some(state.sample.clone());
            drop(state);
            self.note(HostedStep::Ended {
                request: job.id,
                how: HostedEnd::Failed("other_version"),
            });
        };
        link.works();
        self.receive(job, body).await
    }

    async fn get(&self, job: &Job, link: &Link, range: &Range<u64>) -> Result<Body, Fault> {
        let account = &self.account;
        let sent = || {
            let requests = &account.counters.file_requests;
            requests.fetch_add(1, Ordering::Relaxed);
            self.note(HostedStep::Sent {
                request: job.id,
                start: range.start,
                end: range.end,
            });
        };
        let body = account
            .hosts
            .get(&link.url, range, self.file.size, &job.urgency, sent)
            .await;
        if let Err(Fault::Other(Error::Quota { until })) = &body {
            account.links.used_up(*until);
        }
        body
    }

    /// Counts bytes that came off a connection. Under the lock of the counts, so that nobody
    /// takes them for those of another file.
    fn count(&self, state: &State, len: usize) {
        let len = len as u64;
        let mut counts = lock(&state.counts);
        counts.fetched += len;
        self.account.counters.fetched(state.class, len);
        drop(counts);
    }

    /// Reads bytes this file gave before again over `link`. Other bytes there are another
    /// file.
    async fn prove(&self, job: &Job, link: &Link, sample: &Sample) -> Result<Proven, Fault> {
        let range = sample.at..sample.at + sample.bytes.len() as u64;
        let mut body = self.get(job, link, &range).await?;
        let mut left = sample.bytes.as_slice();
        while let Some(chunk) = body.chunk(STALL).await? {
            if left.len() == sample.bytes.len() {
                self.note(HostedStep::Answered { request: job.id });
            }
            {
                let mut state = self.open.lock();
                self.count(&state, chunk.len());
                state.wasted += chunk.len() as u64;
            }
            // A body never has more bytes than its range.
            let (same, rest) = left.split_at(chunk.len());
            if same != chunk {
                return Err(Error::Changed.into());
            }
            left = rest;
        }
        Ok(Proven {
            validator: body.validator.take(),
        })
    }

    /// Takes the bytes off the connection as there is room for them.
    async fn receive(&self, job: &Job, mut body: Body) -> Result<Outcome, Fault> {
        let (mut waited, mut got) = (Duration::ZERO, 0);
        let mut answered = false;
        while !body.is_complete() {
            if !self.wait_for_room(job, &mut body).await {
                return Ok(Outcome::Parked);
            }
            let begun = Instant::now();
            let patience = STALL.min(CRAWL.saturating_sub(waited));
            let Some(chunk) = body.chunk(patience).await? else {
                break;
            };
            waited += begun.elapsed();
            if !std::mem::replace(&mut answered, true) {
                self.note(HostedStep::Answered { request: job.id });
            }
            got += chunk.len() as u64;
            {
                let mut state = self.open.lock();
                self.count(&state, chunk.len());
                state.push(job, chunk, body.sent_at);
            }
            if got >= PIECE {
                (waited, got) = (Duration::ZERO, 0);
            } else if waited >= CRAWL {
                return Err(Fault::Host(Error::Timeout));
            }
        }
        // Lets the connection serve the next request. Every byte is here, so nothing that
        // happens now is a failure.
        let _ = body.chunk(DRAIN).await;
        Ok(Outcome::Complete)
    }

    /// Waits until the reader or the memory makes room. `false` when the request ends
    /// instead: it waited too long, nobody wants more, or another one needs its place.
    async fn wait_for_room(&self, job: &Job, body: &mut Body) -> bool {
        let until = Instant::now() + PARKED;
        let holds = self.open.lock().lease.holds();
        let mut lease = pin!(self.memory().take(STEP, &holds));
        loop {
            let room = {
                let full = self.account.shared.window();
                self.open.lock().room(job, full, self.memory())
            };
            match room {
                Room::Yes => return true,
                Room::Gone | Room::Enough => return false,
                // Leaves the queue for memory, or others would wait behind this one.
                Room::Full => lease.set(self.memory().take(STEP, &holds)),
                Room::NoMemory => {}
            }
            tokio::select! {
                () = self.open.wake.notified() => {}
                more = &mut lease, if room == Room::NoMemory => {
                    self.keep(job, more);
                    lease.set(self.memory().take(STEP, &holds));
                }
                () = sleep_until(until) => return false,
                () = body.wanted() => return false,
            }
        }
    }
}

/// Reads one hosted file. Any number of bytes may be read, skipped or read again.
///
/// A read ends with the bytes of the file or with an error that carries an [`Error`]; see
/// [`Error::of`]. It waits at most 60 seconds, counted from its first poll and only while
/// it is polled, or less with [`RangeReader::set_deadline`]. Reads that wait again and again
/// for a few bytes share the 60 seconds. After most errors a later read tries again.
/// [`Error::Changed`] and [`Error::Suspended`] are final.
pub struct RangeReader {
    account: Arc<Inner>,
    id: u64,
    open: Arc<Open>,
    file: Arc<FileRef>,
    events: Option<ReadEvents>,
    trace: Option<Arc<Trace>>,
    /// Bytes given out that no event has told of yet, and when the first was requested.
    verified: Range<u64>,
    requested_at: i64,
    waiting: Option<Wait>,
    /// When the caller gives up.
    until: Option<Instant>,
    _place: Place,
}

/// A read that waits.
struct Wait {
    since: Instant,
    /// Ends it.
    end: Pin<Box<Sleep>>,
    /// Bytes that had come for other open files of the account when it began.
    others: u64,
}

impl fmt::Debug for RangeReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RangeReader")
            .field("account", &self.account.id())
            .field("size", &self.file.size)
            .finish_non_exhaustive()
    }
}

impl RangeReader {
    pub(crate) fn new(
        account: Arc<Inner>,
        id: u64,
        open: Arc<Open>,
        file: FileRef,
        events: Option<ReadEvents>,
        place: Place,
    ) -> Self {
        Self {
            account,
            id,
            open,
            file: Arc::new(file),
            events,
            trace: None,
            verified: 0..0,
            requested_at: 0,
            waiting: None,
            until: None,
            _place: place,
        }
    }

    /// Records in `trace` what this reader asks for and waits for.
    #[must_use]
    pub fn with_trace(mut self, trace: Arc<Trace>) -> Self {
        self.trace = Some(trace);
        self
    }

    /// The size of the file.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.file.size
    }

    /// The caller reads no further than `end`, so nothing past it is requested before a
    /// read gets there.
    pub fn set_end(&mut self, end: u64) {
        self.open.lock().stop = Some(end);
        self.open.wake.notify_one();
    }

    /// From now on a read that waits fails at `until`, if that comes before its own 60
    /// seconds are over. The error and the event are those of any read that takes too long.
    /// `None` leaves the 60 seconds only. Bytes that are here are given out at any time.
    pub fn set_deadline(&mut self, until: Option<Instant>) {
        self.until = until;
    }

    /// Reads up to `max` bytes without copying them. `None` is the end of the file.
    pub fn poll_chunk(
        &mut self,
        cx: &mut Context<'_>,
        max: usize,
    ) -> Poll<io::Result<Option<Bytes>>> {
        if max == 0 {
            return Poll::Ready(Ok(None));
        }
        let result = ready!(self.poll_next(cx, max as u64));
        Poll::Ready(result.map_err(io::Error::from))
    }

    fn poll_next(&mut self, cx: &mut Context<'_>, max: u64) -> Poll<Result<Option<Bytes>, Error>> {
        let mut state = self.open.lock();
        match &state.life {
            Life::Suspended(why) => {
                let error = Error::Suspended(*why);
                drop(state);
                self.waited(Some(error.word()));
                self.report();
                return Poll::Ready(Err(error));
            }
            Life::Changed(range) => {
                let range = range.clone();
                drop(state);
                return Poll::Ready(Err(self.fail(Failure {
                    error: Error::Changed,
                    range,
                    unlinked: false,
                })));
            }
            Life::Open | Life::Closed => {}
        }
        if state.pos >= state.size {
            return Poll::Ready(Ok(None));
        }
        let now = Instant::now();
        state.read_at = now;
        state.resting = false;
        let from = state.pos;
        if let Some((bytes, requested_at)) = state.take(max) {
            let to = state.pos;
            let last = to == state.size || Some(to) == state.stop;
            drop(state);
            // There may be room again.
            self.open.wake.notify_one();
            self.waited(None);
            self.delivered(from..to, requested_at, last);
            return Poll::Ready(Ok(Some(bytes)));
        }
        if let Some(failure) = state.failure.take() {
            state.failed();
            drop(state);
            return Poll::Ready(Err(self.fail(failure)));
        }
        state.since = self.waiting.as_ref().map_or(now, |wait| wait.since);
        let limit = state.since + DEADLINE.saturating_sub(state.episode.waited);
        let deadline = self.until.map_or(limit, |until| until.min(limit));
        if deadline <= now {
            let failure = state.expire(max);
            drop(state);
            return Poll::Ready(Err(self.fail(failure)));
        }
        let first = self.waiting.is_none();
        let wait = self.waiting.get_or_insert_with(|| Wait {
            since: now,
            end: Box::pin(sleep_until(deadline)),
            others: self.account.fetched_for_others(&state),
        });
        state.want = Some(max);
        state.deadline = deadline;
        if wait.end.deadline() != deadline {
            wait.end.as_mut().reset(deadline);
        }
        if !state
            .reader
            .as_ref()
            .is_some_and(|w| w.will_wake(cx.waker()))
        {
            state.reader = Some(cx.waker().clone());
        }
        if let Some(fetch) = &state.fetch
            && state.class == Class::Player
        {
            fetch.urgency.raise(state.deadline);
        }
        if state.task.is_none() {
            let task = Task {
                account: Arc::clone(&self.account),
                open: Arc::clone(&self.open),
                file: Arc::clone(&self.file),
                trace: self.trace.clone(),
            };
            state.task = Some(tokio::spawn(task.run()).abort_handle());
        }
        let request = state.fetch.as_ref().map(|fetch| fetch.id);
        if first {
            let waits = &self.account.counters.waits;
            waits.fetch_add(1, Ordering::Relaxed);
            let offset = from;
            // Under the lock, so that it comes before the request it leads to.
            note(self.trace.as_ref(), HostedStep::Waiting { offset, request });
            self.open.wake.notify_one();
        }
        drop(state);
        ready!(wait.end.as_mut().poll(cx));
        // Gives out bytes that came in the last moment, or ends the read.
        self.poll_next(cx, max)
    }

    /// Ends the wait of a read, if it had to wait. `failed` says why it got nothing.
    fn waited(&mut self, failed: Option<&'static str>) {
        if let Some(Wait { since, .. }) = self.waiting.take() {
            let ns = u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let waited = &self.account.counters.waited_ns;
            waited.fetch_add(ns, Ordering::Relaxed);
            note(self.trace.as_ref(), HostedStep::Waited { ns, failed });
        }
    }

    fn delivered(&mut self, range: Range<u64>, requested_at: i64, last: bool) {
        let served = &self.account.counters.served;
        served.fetch_add(range.end - range.start, Ordering::Relaxed);
        if self.events.is_none() {
            return;
        }
        if range.start != self.verified.end {
            self.report();
            self.verified = range.start..range.start;
        }
        if self.verified.is_empty() {
            self.requested_at = requested_at;
        }
        self.verified.end = range.end;
        if last || self.verified.end - self.verified.start >= EVENT {
            self.report();
        }
    }

    /// Tells of the bytes given out since the last event.
    fn report(&mut self) {
        let end = self.verified.end;
        let range = std::mem::replace(&mut self.verified, end..end);
        if let Some(events) = &self.events
            && !range.is_empty()
        {
            let proof = self.file.proof();
            events(ReadEvent::Verified {
                range,
                proof,
                requested_at: self.requested_at,
            });
        }
    }

    fn fail(&mut self, failure: Failure) -> Error {
        let fetched = |wait: &Wait| self.account.fetched_for_others(&self.open.lock());
        let others = self.waiting.as_ref().filter(|_| !failure.unlinked);
        let others_served = others.is_some_and(|wait| fetched(wait) > wait.others);
        self.waited(Some(failure.error.word()));
        let failed = &self.account.counters.failed;
        failed.fetch_add(1, Ordering::Relaxed);
        self.report();
        if let Some(events) = &self.events {
            // A request is long to save requests. Its far end is no part of the failure.
            let Range { start, end } = failure.range;
            events(ReadEvent::Failed {
                range: start..end.min(start.saturating_add(PIECE)),
                proof: Some(self.file.proof()),
                error: Arc::new(failure.error.clone()),
                others_served,
            });
        }
        failure.error
    }
}

impl AsyncRead for RangeReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let Some(first) = ready!(this.poll_next(cx, buf.remaining() as u64))? else {
            return Poll::Ready(Ok(()));
        };
        buf.put_slice(&first);
        // Fill the rest from memory only: a wait or a failure belongs to the next read.
        while buf.remaining() > 0 && this.has_bytes() {
            let Poll::Ready(Ok(Some(more))) = this.poll_next(cx, buf.remaining() as u64) else {
                break;
            };
            buf.put_slice(&more);
        }
        Poll::Ready(Ok(()))
    }
}

impl RangeReader {
    fn has_bytes(&self) -> bool {
        let state = self.open.lock();
        state.life == Life::Open && state.pos < state.end
    }
}

impl AsyncSeek for RangeReader {
    fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        let mut state = this.open.lock();
        let pos = match position {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(delta) => state.size.checked_add_signed(delta),
            SeekFrom::Current(delta) => state.pos.checked_add_signed(delta),
        };
        let pos = pos.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek before start of file")
        })?;
        if pos != state.pos {
            let player = state.mode == ReadMode::Playback && state.life == Life::Open;
            if player && !state.reaches(pos) {
                drop(state);
                let (id, account) = (this.id, &this.account);
                let next = account.positions(id, |positions| positions.jump(pos, id, account));
                if let Some(next) = next.flatten() {
                    this.open = next;
                }
                state = this.open.lock();
            }
            state.seek(pos);
            this.account.wasted(&mut state.wasted);
            drop(state);
            this.waited(Some("cancelled"));
            this.open.wake.notify_one();
        }
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(self.open.lock().pos))
    }
}

impl Drop for RangeReader {
    fn drop(&mut self) {
        self.waited(Some("cancelled"));
        self.open.end(&self.account, Life::Closed);
        self.account.closed(self.id);
        // Last, as the callback is not ours and may panic.
        self.report();
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;

    const TOTAL: u64 = 256_000_000;
    const WINDOW: u64 = 32_000_000;
    const READ: u64 = 100_000;
    /// What comes off the connection at once.
    const ARRIVES: u64 = 400_000;
    /// Where to go, and whether the running request covers it.
    type Step = (fn(&State) -> u64, bool);

    /// An open file driven by hand, with a host that is as fast as the state lets it be.
    struct Rig {
        open: Arc<Open>,
        memory: Arc<Memory>,
        full: u64,
        job: Option<Job>,
        requests: Vec<Range<u64>>,
    }

    impl Rig {
        fn new(mode: ReadMode, full: u64, total: u64) -> Self {
            let memory = Memory::new(total);
            Self {
                open: Open::new(1_000_000_000, mode, Class::Health, &memory),
                memory,
                full,
                job: None,
                requests: Vec::new(),
            }
        }

        fn state(&self) -> MutexGuard<'_, State> {
            self.open.lock()
        }

        fn ahead(&self) -> u64 {
            let state = self.state();
            state.end.saturating_sub(state.pos)
        }

        /// Sends requests and takes bytes until there is no room. Returns why it stopped.
        #[allow(clippy::significant_drop_tightening)] // One lock for each step is the point.
        fn fill(&mut self) -> Option<Room> {
            loop {
                let mut state = self.open.lock();
                if self
                    .job
                    .as_ref()
                    .is_none_or(|job| state.running(job).is_none())
                {
                    match state.plan(self.full, &self.memory) {
                        Plan::Fetch(job) => self.job = Some(job),
                        _ => return None,
                    }
                }
                let job = self.job.as_mut().unwrap();
                if job.memory > 0 {
                    if state.is_blocked() {
                        // It waited for memory, and now a read waits for it.
                        state.finish(job, Outcome::Parked);
                        continue;
                    }
                    let Some(lease) = self.memory.try_take(job.memory) else {
                        return Some(Room::NoMemory);
                    };
                    state.supply(job, self.full, lease);
                    job.memory = 0;
                }
                let left = job.range.end - state.end;
                if left == 0 {
                    state.finish(job, Outcome::Complete);
                    continue;
                }
                let room = state.room(job, self.full, &self.memory);
                if room != Room::Yes {
                    return Some(room);
                }
                if self.requests.last() != Some(&job.range) {
                    self.requests.push(job.range.clone());
                }
                let len = to_usize(left.min(ARRIVES));
                state.push(job, Bytes::from(vec![0; len]), 0);
                let held = state.end - state.start;
                assert!(held <= PIECE + state.lease.bytes(), "{held} bytes held");
                assert!(self.memory.held() >= state.lease.bytes());
            }
        }

        /// The request that runs gives its connection up.
        fn park(&mut self) {
            let job = self.job.as_ref().unwrap();
            self.open.lock().finish(job, Outcome::Parked);
        }

        /// Reads up to `end` as a player does.
        fn play(&mut self, end: u64) {
            while self.state().pos < end {
                let bytes = self.state().take(READ);
                if bytes.is_none() {
                    let mut state = self.state();
                    state.want = Some(READ);
                    state.deadline = Instant::now() + DEADLINE;
                    if let Some(fetch) = &state.fetch {
                        fetch.urgency.raise(state.deadline);
                    }
                }
                self.fill();
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn without_memory_a_read_still_gets_its_piece() {
        for (full, total) in [(WINDOW, 0), (WINDOW, STEP), (0, TOTAL)] {
            let mut rig = Rig::new(ReadMode::Playback, full, total);
            rig.play(100_000_000);
            assert_eq!(rig.requests.len(), 2, "the length depends on nothing");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn requests_get_longer_while_the_reader_goes_on_in_sequence() {
        let mut rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
        rig.play(290_000_000);
        assert_eq!(rig.requests, [0..REQUEST, REQUEST..5 * REQUEST]);
        rig.play(400_000_000);
        assert_eq!(rig.requests[2], 5 * REQUEST..1_000_000_000);
        // It gives its connection up, and the next one goes on at the next byte.
        rig.park();
        let next = rig.state().end;
        rig.play(450_000_000);
        assert_eq!(rig.requests[3], next..1_000_000_000);
        rig.state().seek(700_000_000);
        rig.play(700_000_000 + READ);
        assert_eq!(rig.requests[4], 700_000_000..700_000_000 + REQUEST);
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_that_was_only_looked_at_sends_one_request() {
        let mut rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
        // Half of the first piece is left.
        rig.play(3 * READ);
        rig.park();
        assert_eq!(rig.fill(), None, "there is no room for another one");
        // A player that goes on is read ahead for.
        rig.play(8 * READ);
        assert_eq!((rig.requests.len(), rig.fill()), (2, Some(Room::Full)));
    }

    #[tokio::test(start_paused = true)]
    async fn read_ahead_shares_its_memory_and_opens_no_request_without_enough() {
        let mut rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
        rig.play(READ);
        assert_eq!(rig.memory.held(), 0, "a scan takes nothing from others");
        rig.play(50_000_000);
        assert!(rig.memory.held() > 30_000_000);
        rig.park();
        let others = rig.memory.take_some(u64::MAX);
        // The buffer runs down to half, and the next request would start.
        while rig.ahead() > WINDOW / 2 {
            let _ = rig.state().take(READ);
        }
        // What the reader gave back is not enough for a start with 4 MB.
        let more = rig.memory.take_some(u64::MAX);
        let requests = rig.requests.len();
        assert_eq!(rig.fill(), Some(Room::NoMemory));
        assert_eq!(rig.requests.len(), requests);
        drop((others, more));
        assert_eq!(rig.fill(), Some(Room::Full));
        assert_eq!(rig.requests.len(), requests + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_buffer_gives_back_until_the_shares_are_equal() {
        let mut rig = Rig::new(ReadMode::Playback, WINDOW, WINDOW);
        rig.play(40_000_000);
        let mut poor = Lease::none(&rig.memory);
        let (memory, holds) = (Arc::clone(&rig.memory), poor.holds());
        let mut more = Box::pin(memory.take(STEP, &holds));
        for n in 1..=400 {
            while let Some(lease) = more.as_mut().now_or_never() {
                poor.add(lease);
                more.set(memory.take(STEP, &holds));
            }
            rig.play(40_000_000 + n * READ);
        }
        let shares = (rig.state().lease.bytes(), poor.bytes());
        assert_eq!(shares, (WINDOW / 2, WINDOW / 2));
        assert!(rig.ahead() > WINDOW / 2 - 2 * STEP);
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_request_follows_a_complete_one_closely_and_a_parked_one_late() {
        // It starts when 4 MB are free, or half of the window after there was no room.
        for (parked, starts_at) in [(false, 28_000_000), (true, 16_000_000)] {
            let mut rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
            rig.play(20_000_000);
            let mut state = rig.state();
            // The request ends here, one way or the other.
            let outcome = if parked {
                Outcome::Parked
            } else {
                Outcome::Complete
            };
            state.finish(rig.job.as_ref().unwrap(), outcome);
            let mut ahead = state.end - state.pos;
            while matches!(state.plan(WINDOW, &rig.memory), Plan::Hold) {
                assert!(state.take(READ).is_some());
                ahead = state.end - state.pos;
            }
            drop(state);
            assert!(
                (starts_at - READ..=starts_at).contains(&ahead),
                "{parked}: {ahead}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_ahead_is_tried_once_more_before_the_player_gets_there() {
        let mut rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
        rig.play(40_000_000);
        let fail = |rig: &mut Rig| {
            let mut state = rig.open.lock();
            let broke = Fault::Other(Error::unavailable("placeholder"));
            state.finish(rig.job.as_ref().unwrap(), Outcome::Failed(broke));
        };
        fail(&mut rig);
        let mut state = rig.state();
        while matches!(state.plan(WINDOW, &rig.memory), Plan::Hold) {
            assert!(state.take(READ).is_some());
        }
        assert!(state.end - state.pos > 15_000_000, "half of the window");
        let again = state.fetch.as_ref().unwrap().id;
        drop(state);
        rig.job.as_mut().unwrap().id = again;
        fail(&mut rig);
        let mut state = rig.state();
        while state.take(READ).is_some() {
            let plan = state.plan(WINDOW, &rig.memory);
            assert!(!matches!(plan, Plan::Fetch(_)), "it waits for the player");
        }
        state.want = Some(READ);
        assert!(matches!(state.plan(WINDOW, &rig.memory), Plan::Fetch(_)));
        drop(state);
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_skip_reads_through_the_running_request() {
        let mut rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
        rig.play(READ);
        let steps: [Step; 6] = [
            (|_| 0, true),
            (|s| s.end, true),
            (|s| s.pos - PIECE / 2, true),
            (|s| s.end + SKIP, true),
            (|s| s.end + SKIP + 1, false),
            (|s| s.start - 1, false),
        ];
        for (n, (to, same)) in steps.into_iter().enumerate() {
            let before = lock(&rig.state().counts).requests;
            let pos = to(&rig.state());
            rig.state().seek(pos);
            rig.play(pos + READ);
            let after = lock(&rig.state().counts).requests;
            assert_eq!(after == before, same, "step {n} to {pos}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_that_nobody_reads_gives_its_memory_back() {
        let wanted = async |rig: &Rig| {
            let memory = Arc::clone(&rig.memory);
            tokio::spawn(async move { memory.take(TOTAL, &Arc::default()).await });
            rig.memory.wanted().await;
        };
        for others_wait in [false, true] {
            let mut rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
            rig.play(50_000_000);
            rig.park();
            tokio::time::advance(RESTS_FOR_OTHERS).await;
            if others_wait {
                assert!(!rig.state().is_idle(&rig.memory));
                wanted(&rig).await;
            } else {
                assert!(matches!(rig.state().plan(WINDOW, &rig.memory), Plan::Hold));
                tokio::time::advance(RESTS).await;
            }
            assert!(matches!(rig.state().plan(WINDOW, &rig.memory), Plan::Idle));
            assert_eq!(rig.state().lease.bytes(), 0);
            assert!((1..=PIECE).contains(&rig.ahead()));
        }
        // A read that waits is not idle, however long ago it was polled.
        let mut rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
        rig.play(READ);
        {
            let mut state = rig.state();
            state.want = Some(READ);
            state.deadline = Instant::now() + DEADLINE;
        }
        tokio::time::advance(DEADLINE).await;
        assert!(!rig.state().is_idle(&rig.memory));
    }

    #[tokio::test(start_paused = true)]
    async fn an_episode_adds_up_waits_but_no_pauses_until_a_piece_came() {
        let rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
        let step = |state: &mut State, job: &Job, len| {
            state.push(job, Bytes::from(vec![0; len]), 0);
            state.episode.waited.as_secs()
        };
        let wait = |state: &mut State| (state.want, state.since) = (Some(READ), Instant::now());
        let job = {
            let mut state = rig.state();
            wait(&mut state);
            let Plan::Fetch(job) = state.plan(WINDOW, &rig.memory) else {
                panic!("a read waits")
            };
            state.episode.failures = 1;
            job
        };
        for waited in [20, 40] {
            tokio::time::advance(Duration::from_secs(20)).await;
            assert_eq!(step(&mut rig.state(), &job, 1000), waited);
            // The player takes its time, and more comes meanwhile.
            tokio::time::advance(Duration::from_secs(100)).await;
            assert_eq!(step(&mut rig.state(), &job, 1000), waited);
            while rig.state().take(READ).is_some() {}
            assert_eq!(rig.state().episode.failures, 1);
            wait(&mut rig.state());
        }
        assert_eq!(step(&mut rig.state(), &job, to_usize(PIECE)), 0);
        assert_eq!(rig.state().episode.failures, 0);
    }

    #[test]
    fn the_longest_sample_is_kept() {
        let mut rig = Rig::new(ReadMode::Playback, WINDOW, TOTAL);
        let mut state = rig.open.lock();
        state.learn(500, &[1; 100]);
        state.learn(600, &[2; 100]);
        assert_eq!((state.sample.at, state.sample.bytes.len()), (500, 200));
        // Shorter ones from elsewhere do not count, until one of them is longer.
        state.learn(9_000, &[3; 150]);
        assert_eq!(state.sample.at, 500);
        state.learn(9_150, &[3; 150]);
        assert_eq!((state.sample.at, state.sample.bytes.len()), (9_000, 300));
        state.learn(9_300, &vec![3; 2 * SAMPLE]);
        assert!(state.sample.is_full());
        state.learn(0, &vec![4; 2 * SAMPLE]);
        assert_eq!(state.sample.at, 9_000);
        drop(state);
        rig.job = None;
    }

    #[tokio::test(start_paused = true)]
    async fn a_probe_asks_for_what_is_read_and_waits_behind_players() {
        for (mode, class) in [
            (ReadMode::Playback, Class::Player),
            (ReadMode::Probe, Class::Health),
        ] {
            let mut rig = Rig::new(mode, WINDOW, TOTAL);
            rig.state().want = Some(10);
            rig.fill();
            assert_eq!(rig.job.as_ref().unwrap().urgency.class(), class);
            if mode == ReadMode::Probe {
                assert_eq!(rig.requests, vec![0..10]);
                rig.state().stop = Some(5_000_000);
                rig.play(5_000_000);
                assert!(rig.requests[1..].iter().all(|r| r.end - r.start <= PIECE));
                assert_eq!((rig.requests.len(), rig.memory.held()), (6, 0));
            }
        }
    }

    #[test]
    fn a_reader_can_move_between_threads() {
        fn check<T: Send + Sync>() {}
        check::<RangeReader>();
    }
}
