//! Always-on state of reads in progress: what each one waits on right now, so a stall
//! can be explained while it lasts. Fed by the same steps as traces.

use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::trace::{Outcome, Step};

/// Monotonic nanoseconds since the first call; never 0, which stands for "never".
#[must_use]
pub fn now_ns() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = *EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_nanos())
        .unwrap_or(u64::MAX)
        .max(1)
}

/// Time since a [`now_ns`] stamp; `None` for 0.
#[must_use]
pub fn age(stamp: u64) -> Option<Duration> {
    (stamp != 0).then(|| Duration::from_nanos(now_ns().saturating_sub(stamp)))
}

/// What a segment fetch waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Decoded-bytes budget held by other reads.
    Budget,
    /// A global download permit.
    Permit,
    /// A provider connection.
    Connection,
    /// Earlier pipelined replies on its connection.
    Pipeline,
    /// The provider to answer.
    Reply,
    /// The body to arrive and decode.
    Transfer,
    /// The disk cache.
    Disk,
    /// Another reader's fetch of the same article.
    Shared,
    /// Nothing: its bytes are in.
    Done,
}

impl Stage {
    const ALL: [Self; 9] = [
        Self::Budget,
        Self::Permit,
        Self::Connection,
        Self::Pipeline,
        Self::Reply,
        Self::Transfer,
        Self::Disk,
        Self::Shared,
        Self::Done,
    ];

    /// The wait that starts with `step`.
    #[must_use]
    pub const fn after(step: Step) -> Self {
        match step {
            Step::Queued => Self::Budget,
            Step::Done {
                outcome: Outcome::Retrieved | Outcome::Cancelled,
                ..
            } => Self::Done,
            // A failed attempt is followed by the next provider's permit wait.
            Step::Budgeted | Step::Bypassed | Step::Done { .. } => Self::Permit,
            Step::Permitted { .. } => Self::Connection,
            Step::Connected { .. } => Self::Pipeline,
            Step::Reading { .. } => Self::Reply,
            Step::Receiving { .. } => Self::Transfer,
            Step::DiskRead => Self::Disk,
            Step::Joined { .. } => Self::Shared,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Budget => "budget",
            Self::Permit => "permit",
            Self::Connection => "connection",
            Self::Pipeline => "pipeline",
            Self::Reply => "reply",
            Self::Transfer => "transfer",
            Self::Disk => "disk",
            Self::Shared => "shared",
            Self::Done => "done",
        }
    }
}

const NONE16: u16 = u16::MAX;
const NONE32: u32 = u32::MAX;
/// A stamp in the future, so a fetch the download limit holds is never quiet.
const PACING: u64 = u64::MAX;

/// What one segment fetch waits on now. Hedges keep none, so they never hide it.
pub struct Wait {
    stage: AtomicU8,
    since: AtomicU64,
    /// When its connection last made progress in this stage: a byte arrived, or the
    /// download limit let it go on. [`PACING`] while the limit holds it; 0 for never.
    progress: AtomicU64,
    /// When the current local bandwidth-pacing pause began; 0 when not pacing.
    pacing_since: AtomicU64,
    /// Cumulative nanoseconds this fetch has spent waiting on the local download limit.
    paced_ns: AtomicU64,
    provider: AtomicU16,
    connection: AtomicU32,
    /// The shared fetch this one started or joined; 0 for none.
    flight: AtomicU64,
    /// The fetch this one currently joined, whose stage is the real one. Replaced if a
    /// retry joins another flight, and cleared when this fetch leads or fetches on its own.
    follow: Mutex<Option<Arc<Self>>>,
}

impl Default for Wait {
    fn default() -> Self {
        Self {
            stage: AtomicU8::new(Stage::Budget as u8),
            since: AtomicU64::new(now_ns()),
            progress: AtomicU64::new(0),
            pacing_since: AtomicU64::new(0),
            paced_ns: AtomicU64::new(0),
            provider: AtomicU16::new(NONE16),
            connection: AtomicU32::new(NONE32),
            flight: AtomicU64::new(0),
            follow: Mutex::new(None),
        }
    }
}

impl Wait {
    pub fn step(&self, step: Step) {
        match step {
            Step::Connected {
                provider,
                connection,
                ..
            } => {
                self.provider.store(provider, Ordering::Relaxed);
                self.connection.store(connection, Ordering::Relaxed);
            }
            Step::Permitted { provider } => {
                self.provider.store(provider, Ordering::Relaxed);
                self.connection.store(NONE32, Ordering::Relaxed);
            }
            Step::Reading { provider }
            | Step::Receiving { provider }
            | Step::Done { provider, .. } => self.provider.store(provider, Ordering::Relaxed),
            Step::Joined { flight } => self.flight.store(flight, Ordering::Relaxed),
            Step::Queued | Step::Budgeted | Step::Bypassed | Step::DiskRead => {}
        }
        // Progress counts within a stage only; a new stage starts quiet at `since`.
        let now = now_ns();
        self.end_pacing(now);
        self.progress.store(0, Ordering::Relaxed);
        self.since.store(now, Ordering::Relaxed);
        self.stage
            .store(Stage::after(step) as u8, Ordering::Relaxed);
    }

    fn end_pacing(&self, now: u64) {
        let since = self.pacing_since.swap(0, Ordering::AcqRel);
        if since != 0 {
            self.paced_ns
                .fetch_add(now.saturating_sub(since), Ordering::Release);
        }
    }

    /// Its connection received bytes, or the download limit let it go on, at `now`, a
    /// [`now_ns`] stamp.
    pub fn progressed(&self, now: u64) {
        self.end_pacing(now);
        self.progress.store(now, Ordering::Relaxed);
    }

    /// The download limit holds its connection: waiting on ourselves, not the provider.
    /// Ends with the next [`progressed`](Self::progressed) or step.
    pub fn pacing(&self) {
        let now = now_ns();
        let _ = self
            .pacing_since
            .compare_exchange(0, now, Ordering::AcqRel, Ordering::Relaxed);
        self.progress.store(PACING, Ordering::Relaxed);
    }

    /// This fetch started the shared fetch `flight`, clearing any earlier followed leader.
    pub fn lead(&self, flight: u64) {
        self.flight.store(flight, Ordering::Relaxed);
        *self.follow.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// This fetch waits on `leader`'s instead of its own (replacing any earlier leader).
    pub fn follow(&self, leader: Arc<Self>) {
        *self.follow.lock().unwrap_or_else(PoisonError::into_inner) = Some(leader);
    }

    /// This fetch stopped waiting on the fetch it joined and fetches on its own.
    pub fn leave(&self) {
        self.flight.store(0, Ordering::Relaxed);
        *self.follow.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[must_use]
    pub fn view(&self) -> WaitView {
        let flight = self.flight.load(Ordering::Relaxed);
        let leader = self
            .follow
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (from, joined) = match leader.as_deref() {
            Some(leader) => (leader, true),
            None => (self, false),
        };
        let stage = Stage::ALL
            .get(usize::from(from.stage.load(Ordering::Relaxed)))
            .copied()
            .unwrap_or(Stage::Done);
        let progress = from.progress.load(Ordering::Relaxed);
        let pacing_since = from.pacing_since.load(Ordering::Acquire);
        let mut paced_ns = from.paced_ns.load(Ordering::Acquire);
        let pacing =
            if pacing_since != 0 && from.pacing_since.load(Ordering::Acquire) == pacing_since {
                paced_ns = paced_ns.saturating_add(now_ns().saturating_sub(pacing_since));
                true
            } else {
                paced_ns = from.paced_ns.load(Ordering::Acquire);
                progress == PACING
            };
        WaitView {
            stage,
            elapsed: age(from.since.load(Ordering::Relaxed)).unwrap_or_default(),
            quiet: age(from.since.load(Ordering::Relaxed).max(progress)).unwrap_or_default(),
            pacing,
            paced: Duration::from_nanos(paced_ns),
            provider: Some(from.provider.load(Ordering::Relaxed)).filter(|p| *p != NONE16),
            connection: Some(from.connection.load(Ordering::Relaxed)).filter(|c| *c != NONE32),
            flight: (flight != 0).then_some(flight),
            joined,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitView {
    pub stage: Stage,
    /// How long it has been in `stage`.
    pub elapsed: Duration,
    /// How long it has been in `stage` without progress: no byte from its connection,
    /// and not held by the download limit.
    pub quiet: Duration,
    /// Currently waiting on the local download-rate limiter rather than the provider.
    pub pacing: bool,
    /// Total time this fetch has spent waiting on the local download-rate limiter.
    pub paced: Duration,
    pub provider: Option<u16>,
    pub connection: Option<u32>,
    pub flight: Option<u64>,
    /// Waits on another reader's fetch; the rest describes that fetch.
    pub joined: bool,
}

/// Articles one provider delivered to a reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Supplied {
    pub provider: u16,
    pub articles: u64,
    pub bytes: u64,
}

/// Live state of one reader: the segment it is blocked on, the read-ahead budget it
/// holds and what each provider delivered to it.
#[derive(Default)]
pub struct Watch {
    head: Mutex<Option<(u32, Option<Arc<Wait>>)>>,
    budget: AtomicU64,
    supplied: Mutex<Vec<Supplied>>,
}

impl Watch {
    /// The reader is blocked on `segment`, fetched as `wait` describes; `None` once not.
    pub fn set_head(&self, head: Option<(u32, Option<Arc<Wait>>)>) {
        *self.lock() = head;
    }

    /// The segment the reader is blocked on, and its fetch's wait if it has one.
    #[must_use]
    pub fn head(&self) -> Option<(u32, Option<WaitView>)> {
        let (segment, wait) = self.lock().clone()?;
        Some((segment, wait.map(|w| w.view())))
    }

    pub fn hold(&self, bytes: u64) {
        self.budget.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn release(&self, bytes: u64) {
        self.budget.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// Read-ahead budget held, bytes.
    #[must_use]
    pub fn budget(&self) -> u64 {
        self.budget.load(Ordering::Relaxed)
    }

    /// `provider` delivered an article of `bytes` to this reader.
    pub fn supply(&self, provider: u16, bytes: u32) {
        let mut supplied = self.supplied.lock().unwrap_or_else(PoisonError::into_inner);
        match supplied.iter_mut().find(|s| s.provider == provider) {
            Some(s) => {
                s.articles += 1;
                s.bytes += u64::from(bytes);
            }
            None => supplied.push(Supplied {
                provider,
                articles: 1,
                bytes: u64::from(bytes),
            }),
        }
    }

    /// What each provider delivered so far, in the order they first did.
    #[must_use]
    pub fn supplied(&self) -> Vec<Supplied> {
        self.supplied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn lock(&self) -> MutexGuard<'_, Option<(u32, Option<Arc<Wait>>)>> {
        self.head.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fetch_that_leaves_its_flight_shows_its_own_stage() {
        let leader = Arc::new(Wait::default());
        leader.step(Step::Permitted { provider: 1 });
        let follower = Wait::default();
        follower.step(Step::Joined { flight: 9 });
        follower.follow(Arc::clone(&leader));
        let joined = follower.view();
        assert!(joined.joined);
        assert_eq!(joined.flight, Some(9));
        assert_eq!(joined.provider, Some(1));

        follower.leave();
        follower.step(Step::Connected {
            provider: 2,
            ahead: 0,
            connection: 7,
        });
        let own = follower.view();
        assert!(!own.joined);
        assert_eq!(own.flight, None);
        assert_eq!(
            own.stage,
            Stage::after(Step::Connected {
                provider: 2,
                ahead: 0,
                connection: 7,
            })
        );
        assert_eq!(own.provider, Some(2));
        assert_eq!(own.connection, Some(7));
    }

    const GAP: Duration = Duration::from_millis(30);

    #[test]
    fn quiet_counts_from_the_stage_start_or_the_last_progress() {
        let wait = Wait::default();
        wait.step(Step::Receiving { provider: 0 });
        std::thread::sleep(GAP);
        assert!(wait.view().quiet >= GAP);

        wait.progressed(now_ns());
        assert!(wait.view().quiet < GAP);

        // Held by the download limit: never quiet, however long it lasts, and reports pacing.
        wait.pacing();
        std::thread::sleep(GAP);
        let during = wait.view();
        assert_eq!(during.quiet, Duration::ZERO);
        assert!(during.pacing);
        assert!(during.paced >= GAP);

        // Ending pacing clears `pacing` while retaining the accumulated `paced` time.
        wait.progressed(now_ns());
        let after = wait.view();
        assert!(!after.pacing);
        assert!(after.paced >= GAP);

        // A new stage starts quiet at its own start, pacing or not.
        wait.step(Step::Receiving { provider: 1 });
        std::thread::sleep(GAP);
        assert!(wait.view().quiet >= GAP);
        assert!(!wait.view().pacing);
    }

    #[test]
    fn a_joined_fetch_is_as_quiet_as_the_one_it_follows() {
        let leader = Arc::new(Wait::default());
        leader.step(Step::Receiving { provider: 0 });
        let joined = Wait::default();
        joined.follow(Arc::clone(&leader));
        std::thread::sleep(GAP);
        assert!(joined.view().quiet >= GAP);
        leader.progressed(now_ns());
        assert!(joined.view().quiet < GAP);
    }

    #[test]
    fn follow_replaces_earlier_leader_and_lead_clears_it() {
        let first = Arc::new(Wait::default());
        first.step(Step::Budgeted);
        let second = Arc::new(Wait::default());
        second.step(Step::Receiving { provider: 2 });

        let follower = Wait::default();
        follower.follow(Arc::clone(&first));
        assert_eq!(follower.view().stage, Stage::Permit);
        assert!(follower.view().joined);

        // Retrying into a second shared flight switches to the second leader.
        follower.follow(Arc::clone(&second));
        let v2 = follower.view();
        assert_eq!(v2.stage, Stage::Transfer);
        assert_eq!(v2.provider, Some(2));
        assert!(v2.joined);

        // Starting its own flight clears the followed leader.
        follower.lead(42);
        follower.step(Step::Reading { provider: 3 });
        let own = follower.view();
        assert!(!own.joined);
        assert_eq!(own.stage, Stage::Reply);
        assert_eq!(own.provider, Some(3));
        assert_eq!(own.flight, Some(42));
    }
}
