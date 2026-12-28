//! Always-on state of reads in progress: what each one waits on right now, so a stall
//! can be explained while it lasts. Fed by the same steps as traces.

#[cfg(all(infinidysk_loom, test))]
use loom::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
#[cfg(not(all(infinidysk_loom, test)))]
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
#[cfg(not(turmoil))]
use std::time::Instant;

use serde::Serialize;
#[cfg(turmoil)]
use tokio::time::Instant;

use crate::trace::{Outcome, Step};

#[cfg(test)]
#[cfg(infinidysk_loom)]
mod loom_models;

/// Monotonic nanoseconds since the first call; never 0, which stands for "never".
#[must_use]
pub fn now_ns() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    // loom does not model clocks: inside a model, time is the model's tick counter.
    #[cfg(all(infinidysk_loom, test))]
    {
        if let Some(tick) = loom_models::tick() {
            return tick;
        }
    }
    let epoch = *EPOCH.get_or_init(epoch);
    u64::try_from(epoch.elapsed().as_nanos())
        .unwrap_or(u64::MAX)
        .max(1)
}

#[cfg(not(turmoil))]
fn epoch() -> Instant {
    Instant::now()
}

/// Every simulated host has its own paused clock, and each starts at the real time of its
/// creation. The epoch lies an hour before the first call in real time, so no clock of the
/// process reads a time before it. The subtraction also works on a machine that booted
/// less than an hour ago: an `Instant` on Unix counts signed seconds and can lie before
/// the boot.
#[cfg(turmoil)]
fn epoch() -> Instant {
    let now = std::time::Instant::now();
    Instant::from_std(now.checked_sub(Duration::from_secs(3600)).unwrap_or(now))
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
    pub const fn is_wire(self) -> bool {
        matches!(
            self,
            Self::Connection | Self::Pipeline | Self::Reply | Self::Transfer
        )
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
///
/// The wire clock requires one writer at a time across `step`, `progressed` and `pacing`.
/// A connection can still write while draining an abandoned reply, so do not reuse
/// its `Wait` for a new attempt until the drain finishes. `view` may run at any time.
pub struct Wait {
    stage: AtomicU8,
    /// The reader checks this after fetch completion to decide whether to retry.
    /// A later provider miss can leave a prior transfer timeout in place.
    transfer_timeout: AtomicBool,
    since: AtomicU64,
    /// When its connection last made progress in this stage: a byte arrived, or the
    /// download limit let it go on. [`PACING`] while the limit holds it; 0 for never.
    progress: AtomicU64,
    /// Start of the current unpaced provider-wire interval (`Stage::is_wire`), or 0 when
    /// outside wire stages or paused on the local download-rate limiter.
    wire_since: AtomicU64,
    /// Cumulative unpaced nanoseconds spent on the current provider-wire attempt across
    /// `Connection` -> `Pipeline` -> `Reply` -> `Transfer`; reset on any non-wire stage.
    wire_ns: AtomicU64,
    /// Unpaced wire time already spent when the current body started.
    before_body_ns: AtomicU64,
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
            transfer_timeout: AtomicBool::new(false),
            since: AtomicU64::new(now_ns()),
            progress: AtomicU64::new(0),
            wire_since: AtomicU64::new(0),
            wire_ns: AtomicU64::new(0),
            before_body_ns: AtomicU64::new(0),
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
        // Capture the phase of the timeout itself before Done resets the stage.
        if let Step::Done {
            outcome: Outcome::NotRetrieved(crate::trace::Reason::Timeout),
            ..
        } = step
            && self.stage.load(Ordering::Relaxed) == Stage::Transfer as u8
        {
            self.transfer_timeout.store(true, Ordering::Relaxed);
        }
        // Progress counts within a stage only; a new stage starts quiet at `since`.
        let next = Stage::after(step);
        let now = now_ns();
        if next.is_wire() {
            // Accumulate unpaced provider-wire time across wire stage transitions, and
            // resume the clock if the previous stage ended while locally paced.
            let since = self
                .wire_since
                .compare_exchange(0, now, Ordering::AcqRel, Ordering::Relaxed)
                .err()
                .unwrap_or(now);
            if next == Stage::Transfer {
                // The sole writer publishes this starting value with the stage below.
                let prior = self.wire_ns.load(Ordering::Relaxed);
                self.before_body_ns.store(
                    prior.saturating_add(now.saturating_sub(since)),
                    Ordering::Relaxed,
                );
            }
        } else {
            // Local/non-wire stages (Budget, Permit, Disk, Shared, Done) reset the wire
            // clock so local queue waits and retries onto another provider start fresh.
            self.wire_since.store(0, Ordering::Release);
            self.wire_ns.store(0, Ordering::Release);
        }
        self.progress.store(0, Ordering::Relaxed);
        self.since.store(now, Ordering::Relaxed);
        self.stage.store(next as u8, Ordering::Release);
    }

    /// Its connection received bytes, or the download limit let it go on, at `now`, a
    /// [`now_ns`] stamp.
    pub fn progressed(&self, now: u64) {
        self.progress.store(now, Ordering::Relaxed);
        if self.wire_since.load(Ordering::Relaxed) == 0 {
            let stage = Stage::ALL
                .get(usize::from(self.stage.load(Ordering::Acquire)))
                .copied()
                .unwrap_or(Stage::Done);
            if stage.is_wire() {
                let _ =
                    self.wire_since
                        .compare_exchange(0, now, Ordering::AcqRel, Ordering::Relaxed);
            }
        }
    }

    /// The download limit holds its connection: waiting on ourselves, not the provider.
    /// Ends with the next [`progressed`](Self::progressed) or step.
    pub fn pacing(&self) {
        let now = now_ns();
        self.progress.store(PACING, Ordering::Relaxed);
        let since = self.wire_since.swap(0, Ordering::AcqRel);
        if since != 0 {
            self.wire_ns
                .fetch_add(now.saturating_sub(since), Ordering::Release);
        }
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

    /// Whether this fetch or the one it joined timed out while receiving a body.
    #[must_use]
    pub fn transfer_timed_out(&self) -> bool {
        self.follow
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref()
            .unwrap_or(self)
            .transfer_timeout
            .load(Ordering::Relaxed)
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
            .get(usize::from(from.stage.load(Ordering::Acquire)))
            .copied()
            .unwrap_or(Stage::Done);
        let progress = from.progress.load(Ordering::Relaxed);
        let pacing = progress == PACING;
        let wire_elapsed = if stage.is_wire() {
            let wire_since = from.wire_since.load(Ordering::Acquire);
            let mut wire_ns = from.wire_ns.load(Ordering::Acquire);
            if wire_since != 0 && from.wire_since.load(Ordering::Acquire) == wire_since {
                wire_ns = wire_ns.saturating_add(now_ns().saturating_sub(wire_since));
            } else {
                wire_ns = from.wire_ns.load(Ordering::Acquire);
            }
            Duration::from_nanos(wire_ns)
        } else {
            Duration::ZERO
        };
        let elapsed = age(from.since.load(Ordering::Relaxed)).unwrap_or_default();
        let body_elapsed = if stage == Stage::Transfer {
            let prior = Duration::from_nanos(from.before_body_ns.load(Ordering::Relaxed));
            wire_elapsed.saturating_sub(prior).min(elapsed)
        } else {
            Duration::ZERO
        };
        WaitView {
            stage,
            elapsed,
            body_elapsed,
            quiet: age(from.since.load(Ordering::Relaxed).max(progress)).unwrap_or_default(),
            pacing,
            wire_elapsed,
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
    /// Unpaced time spent on the current provider-wire attempt (`Connection` through
    /// `Transfer`), excluding local queue waits and local bandwidth-limiter pauses.
    pub wire_elapsed: Duration,
    /// Unpaced time in the current body transfer, excluding all earlier stages.
    pub body_elapsed: Duration,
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

        // Held by the download limit: never quiet, reports pacing, and pauses `wire_elapsed`.
        let before_pacing = wait.view().wire_elapsed;
        assert!(before_pacing >= GAP);
        wait.pacing();
        std::thread::sleep(GAP);
        let during = wait.view();
        assert_eq!(during.quiet, Duration::ZERO);
        assert!(during.pacing);
        assert!(
            during.wire_elapsed < before_pacing + GAP / 2,
            "wire_elapsed must freeze while pacing: before={before_pacing:?}, during={:?}",
            during.wire_elapsed
        );

        // Ending pacing clears `pacing` and resumes `wire_elapsed` from where it paused.
        wait.progressed(now_ns());
        let after = wait.view();
        assert!(!after.pacing);
        std::thread::sleep(GAP);
        assert!(wait.view().wire_elapsed >= during.wire_elapsed + GAP);

        // A new wire stage starts quiet at its own start while keeping `wire_elapsed`.
        wait.step(Step::Receiving { provider: 1 });
        std::thread::sleep(GAP);
        assert!(wait.view().quiet >= GAP);
        assert!(!wait.view().pacing);
        assert!(wait.view().wire_elapsed >= during.wire_elapsed + GAP * 2);
    }

    #[test]
    fn wire_elapsed_excludes_local_stages_and_resets_on_retry() {
        let wait = Wait::default();
        std::thread::sleep(GAP);
        assert_eq!(wait.view().wire_elapsed, Duration::ZERO);

        wait.step(Step::Budgeted);
        std::thread::sleep(GAP);
        assert_eq!(wait.view().stage, Stage::Permit);
        assert_eq!(wait.view().wire_elapsed, Duration::ZERO);

        // Entering wire stages starts the clock and carries it across stage transitions.
        wait.step(Step::Permitted { provider: 0 });
        std::thread::sleep(GAP);
        wait.step(Step::Connected {
            provider: 0,
            connection: 1,
            ahead: 0,
        });
        std::thread::sleep(GAP);
        assert!(wait.view().wire_elapsed >= GAP * 2);

        // Failing back to `Permit` for a retry resets the wire clock for the next provider.
        wait.step(Step::Done {
            provider: 0,
            outcome: Outcome::NotRetrieved(crate::trace::Reason::Timeout),
            bytes: 0,
            decode_ns: 0,
        });
        assert_eq!(wait.view().stage, Stage::Permit);
        assert_eq!(wait.view().wire_elapsed, Duration::ZERO);

        // A follower joining a leader that paced earlier sees only the leader's unpaced
        // wire time, so earlier pacing never subtracts from later unpaced waiting.
        let leader = Arc::new(Wait::default());
        leader.step(Step::Receiving { provider: 0 });
        leader.pacing();
        std::thread::sleep(GAP * 2);
        leader.progressed(now_ns());

        let follower = Wait::default();
        follower.follow(Arc::clone(&leader));
        std::thread::sleep(GAP);
        assert!(
            follower.view().wire_elapsed >= GAP,
            "earlier leader pacing must not eat into unpaced wire_elapsed: {:?}",
            follower.view().wire_elapsed
        );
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
