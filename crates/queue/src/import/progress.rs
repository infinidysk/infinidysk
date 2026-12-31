//! Import progress: the steps of an import, the counters a running one updates and the
//! snapshot the queue shows.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use infinidysk_core::trace::SlotTracker;

/// Time left is not guessed before this share is done and this much time has passed.
const ETA_MIN_PERCENT: u8 = 3;
const ETA_MIN_ELAPSED: Duration = Duration::from_secs(5);
const ETA_MAX: Duration = Duration::from_hours(24);

/// What an import attempt is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Starting,
    Headers,
    Par2,
    Layouts,
    Archives,
    Checking,
    Verifying,
    Saving,
}

impl Step {
    const ALL: [Self; 8] = [
        Self::Starting,
        Self::Headers,
        Self::Par2,
        Self::Layouts,
        Self::Archives,
        Self::Checking,
        Self::Verifying,
        Self::Saving,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Starting => "Starting",
            Self::Headers => "Reading file headers",
            Self::Par2 => "Reading PAR2",
            Self::Layouts => "Measuring files",
            Self::Archives => "Reading archives",
            Self::Checking => "Checking articles",
            Self::Verifying => "Verifying media",
            Self::Saving => "Saving",
        }
    }
}

/// How far one import attempt got: provider requests answered against an estimate that
/// each step revises once it knows its own work.
#[derive(Debug)]
pub struct Progress {
    started: Instant,
    waiting_for_check: AtomicBool,
    answered: AtomicU64,
    pub(super) issued: AtomicU64,
    /// Download slots held and admission waits in flight, per provider id.
    pub(super) held: Arc<SlotTracker>,
    expected: AtomicU64,
    step: AtomicU8,
    /// Highest percent reported, so the shown value never goes back.
    shown: AtomicU8,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            waiting_for_check: AtomicBool::new(false),
            answered: AtomicU64::new(0),
            issued: AtomicU64::new(0),
            held: Arc::default(),
            expected: AtomicU64::new(0),
            step: AtomicU8::new(Step::Starting as u8),
            shown: AtomicU8::new(0),
        }
    }
}

/// A point-in-time view of [`Progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    /// 0 to 99; 100 is only reached by finishing.
    pub percent: u8,
    pub step: Step,
    /// Time left, once there is enough to go on.
    pub eta: Option<Duration>,
    /// Provider requests answered so far. While it and `step` stay the same, the import stands still.
    pub answered: u64,
}

/// At most one slot acquisition is pending per import.
struct CheckWait<'a>(&'a AtomicBool);

impl Drop for CheckWait<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Progress {
    pub(super) fn wait_for_check(&self) -> impl Drop + '_ {
        self.waiting_for_check.store(true, Ordering::Release);
        CheckWait(&self.waiting_for_check)
    }

    /// A refill wait must not mask a stalled probe, including a local repair read.
    pub(crate) fn only_waiting_for_check(&self) -> bool {
        self.waiting_for_check.load(Ordering::Acquire)
            && self.issued.load(Ordering::Relaxed) == self.answered()
    }

    /// Provider requests answered so far.
    pub fn answered(&self) -> u64 {
        self.answered.load(Ordering::Relaxed)
    }

    /// Download slots held by requests in flight across every provider; a request still
    /// waiting for a slot holds none.
    pub fn held(&self) -> usize {
        self.held.total_held()
    }

    /// Download slots held across `providers` on either their per-pool admission
    /// (`shared == false`) or their shared download budget (`shared == true`).
    pub fn held_on(&self, providers: &[u16], shared: bool) -> usize {
        self.held.held_on(providers, shared)
    }

    /// Provider ids where this attempt is currently waiting for admission or holding slots.
    pub fn active_providers(&self) -> Vec<u16> {
        self.held.active_providers()
    }

    pub(crate) fn request(&self) {
        let issued = self.issued.fetch_add(1, Ordering::Relaxed) + 1;
        self.expected.fetch_max(issued, Ordering::Relaxed);
    }

    pub(crate) fn answer(&self) {
        self.answered.fetch_add(1, Ordering::Relaxed);
    }

    /// A probe expanded one file's layout check to its remaining articles.
    pub(super) fn expect_more(&self, requests: usize) {
        self.expected.fetch_add(requests as u64, Ordering::Relaxed);
    }

    /// Enters `step`, expecting `remaining` more requests after those already sent.
    pub fn plan(&self, step: Step, remaining: usize) {
        self.step.store(step as u8, Ordering::Relaxed);
        let issued = self.issued.load(Ordering::Relaxed);
        self.expected
            .store(issued + remaining as u64, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Snapshot {
        let step = Step::ALL[usize::from(self.step.load(Ordering::Relaxed))];
        let expected = self.expected.load(Ordering::Relaxed).max(1);
        let answered = self.answered();
        let now = u8::try_from(answered.min(expected) * 100 / expected).map_or(99, |p| p.min(99));
        let percent = self.shown.fetch_max(now, Ordering::Relaxed).max(now);
        let elapsed = self.started.elapsed();
        let eta = (percent >= ETA_MIN_PERCENT && elapsed >= ETA_MIN_ELAPSED).then(|| {
            elapsed
                .mul_f64(f64::from(100 - percent) / f64::from(percent))
                .min(ETA_MAX)
        });
        Snapshot {
            percent,
            step,
            eta,
            answered,
        }
    }
}
