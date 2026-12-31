//! Reads one hosted file as a stream of bounded ranges, with one request at a time and
//! read-ahead in memory.
//!
//! The caller and one task per open file share a [`State`]. The caller takes bytes, seeks
//! and says that it waits. The task requests the range the state asks for next and appends
//! what passed every check. Everything the caller can see changes under the state's lock,
//! so a seek, a suspension or a drop takes effect at once and a late answer finds that its
//! request no longer counts.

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
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use tokio::sync::{Notify, OwnedSemaphorePermit};
use tokio::task::AbortHandle;
use tokio::time::{Instant, Sleep, sleep, sleep_until};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::account::Inner;
use crate::error::{Error, Suspension};
use crate::gate::{Class, Urgency};
use crate::memory::{Lease, Memory};
use crate::net::{Fault, Proof};
use crate::remote::FileRef;

/// The first range, and the most one open holds outside the read-ahead limit.
const PIECE: u64 = 1_000_000;
/// The longest range.
const MAX_RANGE: u64 = 8_000_000;
/// The window grows to 5 / 2 of the bytes delivered in sequence, as the Usenet reader's
/// does.
const RAMP_NUM: u64 = 5;
const RAMP_DEN: u64 = 2;
/// Delivered bytes kept for a reader that goes back a little, and the distance a reader may
/// skip forward without a new request: a mount can see the reads of one player out of order.
const NEAR: u64 = PIECE;
/// The longest one read waits, over every retry.
const DEADLINE: Duration = Duration::from_mins(1);
/// Failed requests in a row before a link is suspected and replaced.
const SUSPECT: u32 = 2;
const MAX_PAUSE: Duration = Duration::from_secs(5);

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
/// that waits.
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
    /// Requests a range only when a read waits for it, to compare against.
    pub const NO_READ_AHEAD: Self = Self {
        window: 0,
        total: 256_000_000,
    };
}

/// What happened to the bytes of an open file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadEvent {
    /// The reader got these bytes. Neighboring reads come as one event of up to about 1 MB.
    Verified { range: Range<u64>, proof: Proof },
    /// A read failed. `range` is the part of its request that no verified byte covers.
    /// Everything else is untested, not bad. Never sent for read-ahead alone, nor when the
    /// account is suspended.
    Failed {
        range: Range<u64>,
        proof: Option<Proof>,
        error: Arc<Error>,
    },
}

/// Told every [`ReadEvent`] of one open file, in order. Called while a read is polled, so
/// it must not block.
pub type ReadEvents = Arc<dyn Fn(ReadEvent) + Send + Sync>;

/// One open file, as its reader, its task and its account see it.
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
    chunks: VecDeque<Bytes>,
    start: u64,
    end: u64,
    /// Where the next read starts. Past `end` only while a request that covers it runs.
    pos: u64,
    /// The end of the bytes delivered since the last jump, and how many they were.
    furthest: u64,
    run: u64,
    /// Bytes received since the last jump.
    received: u64,

    /// Read-ahead memory held for the buffer and the running request.
    lease: Lease,
    fetch: Option<Fetch>,
    fetches: u64,
    task: Option<AbortHandle>,

    /// Bytes the caller asked for, while it waits.
    want: Option<u64>,
    reader: Option<Waker>,
    /// The validator of the first response. Every other one has to match.
    proof: Option<Proof>,
    /// Read-ahead failed at `end`. The range is tried again when a read gets there.
    stuck: bool,
    /// One failure episode, which ends with a delivered byte or a failed read.
    episode: Episode,
    /// The waiting read failed.
    failure: Option<Failure>,
    /// The file changed at `end`. What is buffered before it is still good.
    changed: Option<Range<u64>>,
    /// Received bytes that nobody read, not yet counted for the account.
    wasted: u64,
    life: Life,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Life {
    Open,
    /// The account was suspended. Nothing is served any more.
    Suspended(Suspension),
    Closed,
}

#[derive(Debug, Default)]
struct Episode {
    failures: u32,
    /// The one new link was used up.
    renewed: bool,
    /// The serial of a link to replace before the next request.
    suspect: Option<u64>,
    retry_at: Option<Instant>,
    last: Option<Failure>,
}

#[derive(Clone, Debug)]
struct Failure {
    error: Error,
    /// What the failed request did not deliver.
    range: Range<u64>,
}

/// How a request ended.
enum Outcome {
    Done,
    /// A read waits now, so read-ahead must not wait for memory any longer.
    Replan,
    Failed {
        error: Error,
        /// Trying again within the same read is no use.
        last_word: bool,
    },
}

impl From<Fault> for Outcome {
    fn from(fault: Fault) -> Self {
        match fault {
            // The one new link of this episode did not help either.
            Fault::Link(error) => Self::Failed {
                error,
                last_word: true,
            },
            Fault::Other(error) => Self::Failed {
                last_word: !error.is_transient(),
                error,
            },
        }
    }
}

/// The running request.
struct Fetch {
    id: u64,
    end: u64,
    /// The serial of the link it uses.
    link: Option<u64>,
    urgency: Urgency,
    cancel: CancellationToken,
}

/// What the task does next.
enum Plan {
    Fetch(Job),
    /// Try again then, unless something changes before.
    At(Instant),
    Idle,
}

struct Job {
    id: u64,
    range: Range<u64>,
    /// Read-ahead memory to wait for first.
    memory: u64,
    refused: Option<u64>,
    urgency: Urgency,
    cancel: CancellationToken,
}

impl State {
    fn is_blocked(&self) -> bool {
        self.want.is_some() && self.pos >= self.end
    }

    /// Chooses the next request and makes it the running one.
    fn plan(&mut self, window: u64, memory: &Arc<Memory>) -> Plan {
        if self.life != Life::Open
            || self.changed.is_some()
            || self.failure.is_some()
            || self.fetch.is_some()
        {
            return Plan::Idle;
        }
        let blocked = self.is_blocked();
        if blocked && self.pos != self.end {
            // The request that was to cover the skipped bytes is gone.
            self.jump();
        }
        // No request waits for more memory than there can ever be.
        let range = self.run.min(memory.limit()).clamp(PIECE, MAX_RANGE);
        let mut len = if blocked {
            if let Some(at) = self.episode.retry_at.filter(|at| *at > Instant::now()) {
                return Plan::At(at);
            }
            self.stuck = false;
            let asked = self.pos + self.want.unwrap_or(1).max(1);
            let limit = match (self.stop.filter(|stop| *stop > self.pos), self.mode) {
                (Some(stop), _) => stop,
                (None, ReadMode::Playback) if self.stop.is_none() => self.size,
                (None, _) => asked,
            };
            let most = match self.mode {
                ReadMode::Playback => range,
                ReadMode::Probe => PIECE,
            };
            (limit.min(self.size) - self.pos).min(most)
        } else {
            let limit = self.stop.map_or(self.size, |stop| stop.min(self.size));
            if self.mode == ReadMode::Probe
                || window == 0
                || self.stuck
                || self.end >= limit
                || self.pos > self.end
            {
                return Plan::Idle;
            }
            let ramped = (self.run.saturating_mul(RAMP_NUM) / RAMP_DEN).max(2 * PIECE);
            let len = range.min(limit - self.end);
            if self.end - self.pos + len > ramped.min(window.max(2 * PIECE)) {
                return Plan::Idle;
            }
            len
        };
        // One piece per open is outside the limit. Only read-ahead waits for the rest.
        let held = self.end - self.start + len;
        let mut missing = held.saturating_sub(PIECE + self.lease.bytes());
        if blocked {
            let mut lease = memory.take_some(missing);
            if lease.bytes() < missing {
                // The bytes behind the reader make room first.
                self.forget_before(self.pos);
                lease.add(memory.take_some(len.saturating_sub(PIECE + lease.bytes())));
                len = len.min(PIECE + lease.bytes());
            }
            self.lease.add(lease);
            missing = 0;
        } else if let Some(lease) = memory.try_take(missing) {
            self.lease.add(lease);
            missing = 0;
        }
        self.fetches += 1;
        let job = Job {
            id: self.fetches,
            range: self.end..self.end + len,
            memory: missing,
            refused: self.episode.suspect.take(),
            urgency: Urgency::new(if blocked {
                self.class
            } else {
                Class::ReadAhead
            }),
            cancel: CancellationToken::new(),
        };
        self.fetch = Some(Fetch {
            id: job.id,
            end: job.range.end,
            link: None,
            urgency: job.urgency.clone(),
            cancel: job.cancel.clone(),
        });
        self.balance();
        Plan::Fetch(job)
    }

    fn running(&mut self, job: &Job) -> Option<&mut Fetch> {
        self.fetch.as_mut().filter(|fetch| fetch.id == job.id)
    }

    /// Whether the running request may replace its refused link: once per episode.
    fn renew(&mut self, job: &Job) -> bool {
        self.running(job).is_some() && !std::mem::replace(&mut self.episode.renewed, true)
    }

    /// Accepts a checked response if its validator is the one of this file.
    fn accept(&mut self, job: &Job, proof: Option<&Proof>) -> Result<(), Error> {
        if self.running(job).is_none() {
            return Err(Error::Changed);
        }
        let proof = proof.ok_or(Error::Changed)?;
        if self.proof.get_or_insert_with(|| proof.clone()) == proof {
            Ok(())
        } else {
            Err(Error::Changed)
        }
    }

    /// Appends received bytes. `false` once the request no longer counts.
    fn push(&mut self, job: &Job, chunk: Bytes) -> bool {
        if self.running(job).is_none() {
            return false;
        }
        let len = chunk.len() as u64;
        self.end += len;
        self.received += len;
        self.chunks.push_back(chunk);
        // The reader may have skipped past these already.
        self.trim();
        if self.want.is_some() && self.pos < self.end {
            self.wake_reader();
        }
        true
    }

    /// Settles a request that ran to its end or failed.
    fn finish(&mut self, job: &Job, outcome: Outcome) {
        let Some(fetch) = self.fetch.take_if(|fetch| fetch.id == job.id) else {
            return;
        };
        self.balance();
        let Outcome::Failed { error, last_word } = outcome else {
            return;
        };
        let failure = Failure {
            range: self.end..job.range.end,
            error,
        };
        if failure.error == Error::Changed {
            self.changed = Some(failure.range);
            self.wake_reader();
        } else if !self.is_blocked() {
            // Not a failure of anything a player asked for yet.
            self.stuck = true;
        } else {
            self.episode.failures += 1;
            let failures = self.episode.failures;
            let pause = match failure.error {
                Error::Throttled { after } => after.max(Duration::from_secs(1)),
                _ => backoff(failures),
            };
            if !last_word && pause < DEADLINE {
                if failures >= SUSPECT && !self.episode.renewed && fetch.link.is_some() {
                    self.episode.renewed = true;
                    self.episode.suspect = fetch.link;
                }
                self.episode.retry_at = Some(Instant::now() + pause);
                self.episode.last = Some(failure);
            } else {
                self.failure = Some(failure);
                self.wake_reader();
            }
        }
    }

    fn wake_reader(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.wake();
        }
    }

    /// The next buffered bytes, at most `max`, as one slice of a received chunk.
    fn take(&mut self, max: u64) -> Option<Bytes> {
        if self.pos < self.start || self.pos >= self.end {
            return None;
        }
        let mut at = self.start;
        let chunk = self.chunks.iter().find(|chunk| {
            let next = at + chunk.len() as u64;
            let here = self.pos < next;
            if !here {
                at = next;
            }
            here
        })?;
        let offset = to_usize(self.pos - at);
        let len = (chunk.len() - offset).min(to_usize(max));
        let bytes = chunk.slice(offset..offset + len);
        let from = self.furthest.max(self.pos);
        self.pos += len as u64;
        self.run += self.pos.saturating_sub(from);
        self.furthest = self.furthest.max(self.pos);
        self.want = None;
        self.episode = Episode::default();
        self.trim();
        Some(bytes)
    }

    /// Lets go of what lies further back than a reader goes.
    fn trim(&mut self) {
        self.forget_before(self.pos.saturating_sub(NEAR));
    }

    fn forget_before(&mut self, offset: u64) {
        while let Some(first) = self.chunks.front() {
            let next = self.start + first.len() as u64;
            if next > offset {
                break;
            }
            self.start = next;
            self.chunks.pop_front();
        }
        self.balance();
    }

    /// Gives back read-ahead memory that the buffer and the running request do not need.
    fn balance(&mut self) {
        let coming = self.fetch.as_ref().map_or(0, |f| f.end - self.end);
        let held = self.end - self.start + coming;
        self.lease.shrink(held.saturating_sub(PIECE));
    }

    /// Moves to `pos`. Bytes already here or about to arrive stay useful.
    fn seek(&mut self, pos: u64) {
        self.pos = pos;
        self.want = None;
        self.failure = None;
        self.episode.last = None;
        self.episode.retry_at = None;
        let coming = self
            .fetch
            .as_ref()
            .is_some_and(|f| pos < f.end && pos - self.end.min(pos) <= NEAR);
        if pos < self.start || (pos > self.end && !coming) {
            self.jump();
        }
    }

    /// Drops the buffer and the running request, and starts over at `pos`.
    fn jump(&mut self) {
        self.abandon();
        self.start = self.pos;
        self.end = self.pos;
        self.furthest = self.pos;
        self.stuck = false;
    }

    fn abandon(&mut self) {
        if let Some(fetch) = self.fetch.take() {
            fetch.cancel.cancel();
        }
        self.chunks.clear();
        self.start = self.end;
        self.lease.shrink(0);
        self.wasted += self.received.saturating_sub(self.run);
        self.received = 0;
        self.run = 0;
    }

    /// The failure of the waiting read, once it has waited long enough.
    fn expire(&mut self) -> Failure {
        let asked = (self.pos + self.want.unwrap_or(1)).min(self.size);
        let end = self.fetch.take().map_or(asked, |fetch| {
            fetch.cancel.cancel();
            fetch.end
        });
        self.balance();
        self.episode.last.take().unwrap_or_else(|| Failure {
            error: Error::Timeout,
            range: self.pos..end.max(asked),
        })
    }

    /// The caller learns of a failure now. Nothing is tried again before its next read.
    fn failed(&mut self) {
        self.want = None;
        self.failure = None;
        self.episode = Episode::default();
        self.stuck = true;
    }
}

/// Pause before trying again after so many failures in a row. The first is tried again at
/// once, as an idle connection may just have closed.
fn backoff(failures: u32) -> Duration {
    match failures {
        0 | 1 => Duration::ZERO,
        n => (Duration::from_millis(125) * 2_u32.saturating_pow(n - 1)).min(MAX_PAUSE),
    }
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
            lease: Lease::none(memory),
            fetch: None,
            fetches: 0,
            task: None,
            want: None,
            reader: None,
            proof: None,
            stuck: false,
            episode: Episode::default(),
            failure: None,
            changed: None,
            wasted: 0,
            life: Life::Open,
        };
        Arc::new(Self {
            state: Mutex::new(state),
            wake: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends the file for a suspended account. No byte is served after this returns.
    pub(crate) fn suspend(&self, account: &Inner, why: Suspension) {
        self.end(account, Life::Suspended(why));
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
}

/// The task of one open file: carries out what its state asks for until it is aborted.
async fn run(account: Arc<Inner>, open: Arc<Open>, file: Arc<FileRef>) {
    loop {
        let mut woken = pin!(open.wake.notified());
        woken.as_mut().enable();
        let plan = open
            .lock()
            .plan(account.shared.window(), &account.shared.memory);
        match plan {
            Plan::Idle => woken.await,
            Plan::At(at) => tokio::select! {
                () = sleep_until(at) => {}
                () = woken => {}
            },
            Plan::Fetch(job) => tokio::select! {
                biased;
                () = job.cancel.cancelled() => {}
                outcome = fetch(&account, &open, &file, &job) => {
                    if let Outcome::Failed { error, .. } = &outcome {
                        debug!(account = %account.id(), reason = %error, "hosted range failed");
                    }
                    open.lock().finish(&job, outcome);
                }
            },
        }
    }
}

/// Requests one range and appends it.
async fn fetch(account: &Arc<Inner>, open: &Open, file: &Arc<FileRef>, job: &Job) -> Outcome {
    if job.memory > 0 {
        tokio::select! {
            lease = account.shared.memory.take(job.memory) => {
                let mut state = open.lock();
                if state.running(job).is_some() {
                    state.lease.add(lease);
                    // The reader may have made room itself in the meantime.
                    state.balance();
                }
            }
            () = job.urgency.raised() => return Outcome::Replan,
        }
    }
    let mut refused = job.refused;
    let mut first = None;
    loop {
        match request(account, open, file, job, refused).await {
            Ok(()) => return Outcome::Done,
            Err((Fault::Link(error), Some(serial))) if open.lock().renew(job) => {
                refused = Some(serial);
                first = Some(error);
            }
            // There is no new link to try, so the first failure is the one that counts.
            Err((Fault::Link(error), None)) => {
                return Fault::Link(first.take().unwrap_or(error)).into();
            }
            Err((fault, _)) => return fault.into(),
        }
    }
}

/// One request over one link. A failure comes with the serial of the link, if it got one.
async fn request(
    account: &Arc<Inner>,
    open: &Open,
    file: &Arc<FileRef>,
    job: &Job,
    refused: Option<u64>,
) -> Result<(), (Fault, Option<u64>)> {
    let link = account
        .link(file, refused, &job.urgency)
        .await
        .map_err(|fault| (fault, None))?;
    let failed = |fault: Fault| (fault, Some(link.serial));
    let _turn = account
        .files
        .enter(&job.urgency)
        .await
        .map_err(|after| failed(Error::Throttled { after }.into()))?;
    if let Some(fetch) = open.lock().running(job) {
        fetch.link = Some(link.serial);
    }
    let counters = &account.counters;
    counters.file_requests.fetch_add(1, Ordering::Relaxed);
    let mut body = account
        .hosts
        .get(&link.url, &job.range, file.size)
        .await
        .map_err(failed)?;
    open.lock()
        .accept(job, body.proof.as_ref())
        .map_err(|e| failed(e.into()))?;
    link.works();
    while let Some(chunk) = body.chunk().await.map_err(|e| failed(e.into()))? {
        counters
            .fetched
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
        if !open.lock().push(job, chunk) {
            break;
        }
    }
    Ok(())
}

/// Reads one hosted file. Any number of bytes may be read, skipped or read again.
///
/// A read ends with the bytes of the file or with an error that carries an [`Error`]; see
/// [`Error::of`]. It waits at most 60 seconds. After most errors a later read tries again.
/// [`Error::Changed`] and [`Error::Suspended`] are final.
pub struct RangeReader {
    account: Arc<Inner>,
    id: u64,
    open: Arc<Open>,
    file: Arc<FileRef>,
    events: Option<ReadEvents>,
    /// Bytes given out that no event has told of yet.
    verified: Range<u64>,
    /// Since when a read waits, and the timer that ends it.
    waiting: Option<(Instant, Pin<Box<Sleep>>)>,
    _place: OwnedSemaphorePermit,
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
        place: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            account,
            id,
            open,
            file: Arc::new(file),
            events,
            verified: 0..0,
            waiting: None,
            _place: place,
        }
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
        if let Life::Suspended(why) = state.life {
            drop(state);
            self.waited();
            self.report();
            return Poll::Ready(Err(Error::Suspended(why)));
        }
        if state.pos >= state.size {
            return Poll::Ready(Ok(None));
        }
        let from = state.pos;
        if let Some(bytes) = state.take(max) {
            let idle = state.fetch.is_none();
            let to = state.pos;
            let last = to == state.size || Some(to) == state.stop;
            drop(state);
            if idle {
                self.open.wake.notify_one();
            }
            self.waited();
            self.delivered(from..to, last);
            return Poll::Ready(Ok(Some(bytes)));
        }
        let changed = state.changed.clone().map(|range| Failure {
            error: Error::Changed,
            range,
        });
        if let Some(failure) = changed.or_else(|| state.failure.take()) {
            state.failed();
            drop(state);
            return Poll::Ready(Err(self.fail(failure)));
        }
        state.want = Some(max);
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
            fetch.urgency.raise();
        }
        if state.task.is_none() {
            let task = run(
                Arc::clone(&self.account),
                Arc::clone(&self.open),
                Arc::clone(&self.file),
            );
            state.task = Some(tokio::spawn(task).abort_handle());
        }
        drop(state);
        let (_, deadline) = self.waiting.get_or_insert_with(|| {
            self.open.wake.notify_one();
            let waits = &self.account.counters.waits;
            waits.fetch_add(1, Ordering::Relaxed);
            (Instant::now(), Box::pin(sleep(DEADLINE)))
        });
        ready!(deadline.as_mut().poll(cx));
        let mut state = self.open.lock();
        if state.pos < state.end {
            // Bytes came in the last moment.
            drop(state);
            return self.poll_next(cx, max);
        }
        let failure = state.expire();
        state.failed();
        drop(state);
        Poll::Ready(Err(self.fail(failure)))
    }

    /// Ends the wait of a read, if it had to wait.
    fn waited(&mut self) {
        if let Some((since, _)) = self.waiting.take() {
            let ms = u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX);
            let waited = &self.account.counters.waited_ms;
            waited.fetch_add(ms, Ordering::Relaxed);
        }
    }

    fn delivered(&mut self, range: Range<u64>, last: bool) {
        let served = &self.account.counters.served;
        served.fetch_add(range.end - range.start, Ordering::Relaxed);
        if self.events.is_none() {
            return;
        }
        if range.start != self.verified.end {
            self.report();
            self.verified = range.start..range.start;
        }
        self.verified.end = range.end;
        if last || self.verified.end - self.verified.start >= PIECE {
            self.report();
        }
    }

    /// Tells of the bytes given out since the last event.
    fn report(&mut self) {
        let end = self.verified.end;
        let range = std::mem::replace(&mut self.verified, end..end);
        if let Some(events) = &self.events
            && !range.is_empty()
            && let Some(proof) = self.open.lock().proof.clone()
        {
            events(ReadEvent::Verified { range, proof });
        }
    }

    fn fail(&mut self, failure: Failure) -> Error {
        self.waited();
        self.report();
        if let Some(events) = &self.events {
            let proof = self.open.lock().proof.clone();
            events(ReadEvent::Failed {
                range: failure.range,
                proof,
                error: Arc::new(failure.error.clone()),
            });
        }
        failure.error
    }
}

#[allow(clippy::significant_drop_tightening)] // False positive: `this` borrows, it drops nothing.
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

#[allow(clippy::significant_drop_tightening)] // False positive: `this` borrows, it drops nothing.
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
            state.seek(pos);
            this.account.wasted(&mut state.wasted);
            drop(state);
            this.waited();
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
        self.waited();
        self.report();
        self.open.end(&self.account, Life::Closed);
        self.account.closed(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOTAL: u64 = 64_000_000;

    fn open(mode: ReadMode) -> (Arc<Open>, Arc<Memory>) {
        let memory = Memory::new(TOTAL);
        let open = Open::new(1_000_000_000, mode, Class::Health, &memory);
        (open, memory)
    }

    /// Plays on without a pause and returns the requested ranges and the largest amount
    /// that was ever held ahead of the reader.
    fn play(state: &mut State, memory: &Arc<Memory>, window: u64, until: u64) -> (Vec<u64>, u64) {
        let (mut lengths, mut ahead) = (Vec::new(), 0);
        while state.pos < until {
            state.want = Some(100_000);
            while let Plan::Fetch(job) = state.plan(window, memory) {
                let len = job.range.end - job.range.start;
                assert!(state.push(&job, Bytes::from(vec![0; to_usize(len)])));
                state.finish(&job, Outcome::Done);
                lengths.push(len);
                ahead = ahead.max(state.end - state.pos);
                let kept = state.end - state.start;
                assert!(kept <= state.lease.bytes() + PIECE, "{kept} bytes held");
                assert_eq!(memory.held(), state.lease.bytes());
            }
            assert!(state.take(100_000).is_some());
        }
        (lengths, ahead)
    }

    #[test]
    fn ranges_and_window_grow_only_with_bytes_read_in_sequence() {
        let (open, memory) = open(ReadMode::Playback);
        let mut state = open.lock();
        let (lengths, ahead) = play(&mut state, &memory, 32_000_000, 100_000_000);
        assert_eq!(lengths[..2], [PIECE, PIECE]);
        assert!(lengths.is_sorted(), "{lengths:?}");
        assert_eq!(lengths.last(), Some(&MAX_RANGE));
        assert!(ahead > 24_000_000 && ahead <= 32_000_000, "{ahead}");

        state.seek(500_000_000);
        assert_eq!((memory.held(), state.chunks.len()), (0, 0));
        let (lengths, ahead) = play(&mut state, &memory, 32_000_000, 500_500_000);
        assert_eq!((lengths, ahead), (vec![PIECE, PIECE], 2 * PIECE));
        drop(state);
    }

    #[test]
    fn a_probe_waits_behind_players() {
        for (mode, class) in [
            (ReadMode::Playback, Class::Player),
            (ReadMode::Probe, Class::Health),
        ] {
            let (open, memory) = open(mode);
            let mut state = open.lock();
            state.want = Some(1);
            let Plan::Fetch(job) = state.plan(32_000_000, &memory) else {
                panic!("nothing to fetch");
            };
            assert_eq!(job.urgency.class(), class);
            drop(state);
        }
    }

    #[test]
    fn a_reader_can_move_between_threads() {
        fn check<T: Send + Sync>() {}
        check::<RangeReader>();
    }
}
