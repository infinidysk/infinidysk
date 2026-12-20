#[cfg(all(infinidysk_loom, test))]
use loom::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::sync::{Arc, PoisonError};
#[cfg(not(all(infinidysk_loom, test)))]
use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use tokio::sync::Notify;

use crate::sim::Instant;

#[cfg(test)]
#[cfg(infinidysk_loom)]
mod loom_models;

/// Failures counted towards a trip must fall within this window. Exceeds
/// `(TRIP_FAILURES - 1) * (PROVIDER_TIMEOUT + margin)` so consecutive 30 s
/// playback or reply-timeout waves accumulate and trip on the third wave.
const WINDOW: Duration = Duration::from_secs(90);
/// Failures closer together than this count once: a dying provider fails every
/// in-flight request at the same moment.
const COALESCE: Duration = Duration::from_secs(2);
const TRIP_FAILURES: u32 = 3;
const INITIAL_COOLDOWN: Duration = Duration::from_secs(60);
const MAX_COOLDOWN: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Body delivered.
    Success,
    /// The provider answered, but without a usable article.
    Miss,
    Failure,
    /// Trips at once (cold provider unreachable, auth rejected, 502).
    Fatal,
}

/// Per-provider circuit breaker. Open providers are skipped until their cooldown
/// ends; then one probe request decides whether they close or reopen with a doubled
/// cooldown.
pub(crate) struct Breaker {
    state: Mutex<State>,
    next_probe: AtomicU64,
    changed: Notify,
}

impl Breaker {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State::closed(INITIAL_COOLDOWN)),
            next_probe: AtomicU64::new(1),
            changed: Notify::new(),
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.lock().open_until.is_some()
    }

    /// Cooldown left while open; zero once a probe is due.
    pub(crate) fn open_for(&self) -> Option<Duration> {
        self.lock()
            .open_until
            .map(|until| until.saturating_duration_since(Instant::now()))
    }

    /// Open, cooldown over, and no probe in flight.
    pub(crate) fn probe_due(&self) -> bool {
        let state = self.lock();
        !state.probing
            && state
                .open_until
                .is_some_and(|until| Instant::now() >= until)
    }

    /// Snapshot of whether [`attempt`](Self::attempt) would admit a request right now,
    /// without reserving the probe slot.
    pub(crate) fn may_attempt(&self, force: bool) -> bool {
        let state = self.lock();
        let now = Instant::now();
        match state.open_until {
            None => true,
            Some(until) if now >= until && !state.probing => true,
            _ => force,
        }
    }

    /// Open with cooldown still running (not due for or running a recovery probe).
    pub(crate) fn in_cooldown(&self) -> bool {
        let state = self.lock();
        !state.probing && state.open_until.is_some_and(|until| Instant::now() < until)
    }

    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    /// `None` while open and not probing. `force` admits regardless.
    pub(crate) fn attempt(self: &Arc<Self>, force: bool) -> Option<Attempt> {
        let mut state = self.lock();
        let is_probe = state.admit(force, Instant::now())?;
        let probe = is_probe.then(|| {
            let token = self.next_probe.fetch_add(1, Ordering::Relaxed);
            state.probe_token = token;
            token
        });
        drop(state);
        Some(self.admitted(probe))
    }

    /// A speculative duplicate cannot claim the probe after a cooldown.
    pub(crate) fn speculative(self: &Arc<Self>) -> Option<Attempt> {
        (!self.is_open()).then(|| self.admitted(None))
    }

    fn admitted(self: &Arc<Self>, probe: Option<u64>) -> Attempt {
        Attempt(Arc::new(AttemptInner {
            breaker: Arc::clone(self),
            probe,
            done: AtomicBool::new(false),
        }))
    }

    /// Closes the circuit and restarts the cooldown ladder: a connection to the
    /// provider was just opened on request.
    pub(crate) fn reset(&self) {
        *self.lock() = State::closed(INITIAL_COOLDOWN);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends the cooldown now.
    #[cfg(test)]
    pub(crate) fn lapse(&self) {
        if let Some(until) = &mut self.lock().open_until {
            *until = Instant::now();
        }
    }
}

/// One admitted request. Clones share one probe slot and one completion: the first
/// [`finish`](Self::finish) records the outcome, and dropping the last clone unfinished
/// frees the probe slot.
#[derive(Clone)]
pub(crate) struct Attempt(Arc<AttemptInner>);

struct AttemptInner {
    breaker: Arc<Breaker>,
    probe: Option<u64>,
    done: AtomicBool,
}

impl Attempt {
    pub(crate) fn is_probe(&self) -> bool {
        self.0.probe.is_some()
    }

    /// Records `outcome` once across all clones of this attempt.
    /// `true` when this outcome tripped the breaker.
    pub(crate) fn finish(&self, outcome: Outcome) -> bool {
        if self.0.done.swap(true, Ordering::AcqRel) {
            return false;
        }
        let tripped = {
            let mut state = self.0.breaker.lock();
            let is_probe = self
                .0
                .probe
                .is_some_and(|token| state.probing && state.probe_token == token);
            state.record(outcome, is_probe, Instant::now())
        };
        if tripped {
            self.0.breaker.changed.notify_waiters();
        }
        tripped
    }
}

impl Drop for AttemptInner {
    fn drop(&mut self) {
        if let Some(token) = self.probe
            && !self.done.load(Ordering::Acquire)
        {
            let mut state = self.breaker.lock();
            if state.probing && state.probe_token == token {
                state.probing = false;
            }
        }
    }
}

#[derive(Debug)]
struct State {
    failures: u32,
    window_start: Option<Instant>,
    last_failure: Option<Instant>,
    open_until: Option<Instant>,
    probing: bool,
    probe_token: u64,
    next_cooldown: Duration,
}

impl State {
    const fn closed(next_cooldown: Duration) -> Self {
        Self {
            failures: 0,
            window_start: None,
            last_failure: None,
            open_until: None,
            probing: false,
            probe_token: 0,
            next_cooldown,
        }
    }

    /// `Some(is_probe)` when admitted.
    fn admit(&mut self, force: bool, now: Instant) -> Option<bool> {
        match self.open_until {
            None => Some(false),
            Some(until) if now >= until && !self.probing => {
                self.probing = true;
                Some(true)
            }
            _ => force.then_some(false),
        }
    }

    /// `true` when this trips the breaker.
    fn record(&mut self, outcome: Outcome, probe: bool, now: Instant) -> bool {
        // Requests started before the trip, or forced through it; only the probe decides.
        if self.open_until.is_some() && !probe {
            return false;
        }
        self.probing = false;
        match outcome {
            Outcome::Success => *self = Self::closed(INITIAL_COOLDOWN),
            // A clean answer proves liveness but keeps the cooldown ladder.
            Outcome::Miss => *self = Self::closed(self.next_cooldown),
            Outcome::Fatal => return self.trip(now),
            Outcome::Failure if probe => return self.trip(now),
            Outcome::Failure => {
                if self
                    .last_failure
                    .is_some_and(|last| now.duration_since(last) < COALESCE)
                {
                    return false;
                }
                if self
                    .window_start
                    .is_none_or(|start| now.duration_since(start) > WINDOW)
                {
                    self.failures = 0;
                    self.window_start = Some(now);
                }
                self.failures += 1;
                self.last_failure = Some(now);
                if self.failures >= TRIP_FAILURES {
                    return self.trip(now);
                }
            }
        }
        false
    }

    fn trip(&mut self, now: Instant) -> bool {
        let cooldown = self.next_cooldown;
        *self = Self::closed((cooldown * 2).min(MAX_COOLDOWN));
        self.open_until = Some(now + cooldown);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_requests_leave_recovery_probes_for_normal_traffic() {
        let breaker = Arc::new(Breaker::new());
        assert!(breaker.speculative().is_some());
        breaker.lock().open_until = Some(Instant::now());
        assert!(breaker.speculative().is_none());
        assert!(breaker.probe_due());
        let _probe = breaker.attempt(false).unwrap();
        assert!(!breaker.probe_due());
        assert!(breaker.speculative().is_none());
    }

    #[test]
    fn trips_probes_and_backs_off() {
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut state = State::closed(INITIAL_COOLDOWN);

        // A burst counts once; three spaced failures trip.
        for secs in [0, 0, 1, 3] {
            state.record(Outcome::Failure, false, at(secs));
        }
        assert_eq!(state.admit(false, at(4)), Some(false));
        state.record(Outcome::Failure, false, at(6));
        assert_eq!(state.admit(false, at(7)), None);
        assert_eq!(state.admit(true, at(7)), Some(false), "forced");

        // One probe after the cooldown; its failure doubles the next cooldown.
        assert_eq!(state.admit(false, at(66)), Some(true));
        assert_eq!(state.admit(false, at(66)), None, "one probe at a time");
        state.record(Outcome::Failure, true, at(67));
        assert_eq!(state.admit(false, at(67 + 119)), None);
        assert_eq!(state.admit(false, at(67 + 120)), Some(true));

        // A miss closes but keeps the ladder; a success resets it.
        state.record(Outcome::Miss, true, at(190));
        assert_eq!(state.admit(false, at(190)), Some(false));
        state.record(Outcome::Fatal, false, at(191));
        assert_eq!(state.admit(false, at(191 + 239)), None);
        assert_eq!(state.admit(false, at(191 + 240)), Some(true));
        state.record(Outcome::Success, true, at(432));
        state.record(Outcome::Fatal, false, at(433));
        assert_eq!(state.admit(false, at(433 + 60)), Some(true));
    }

    #[test]
    fn requests_finishing_after_a_trip_leave_it_open() {
        let now = Instant::now();
        let mut state = State::closed(INITIAL_COOLDOWN);
        state.record(Outcome::Fatal, false, now);
        state.record(Outcome::Success, false, now);
        state.record(Outcome::Miss, false, now);
        assert_eq!(state.admit(false, now), None);
    }

    #[test]
    fn repeated_30s_timeouts_trip_breaker() {
        let t0 = Instant::now();
        let mut state = State::closed(INITIAL_COOLDOWN);
        assert!(!state.record(Outcome::Failure, false, t0 + Duration::from_secs(30)));
        assert!(!state.record(Outcome::Failure, false, t0 + Duration::from_millis(60_100)));
        assert!(state.record(Outcome::Failure, false, t0 + Duration::from_millis(90_200)));
        assert_eq!(state.admit(false, t0 + Duration::from_millis(90_300)), None);
    }

    #[test]
    fn interleaved_success_prevents_false_trip() {
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut state = State::closed(INITIAL_COOLDOWN);
        assert!(!state.record(Outcome::Failure, false, at(0)));
        assert!(!state.record(Outcome::Failure, false, at(25)));
        assert!(!state.record(Outcome::Success, false, at(30)));
        assert!(!state.record(Outcome::Failure, false, at(50)));
        assert!(!state.record(Outcome::Failure, false, at(80)));
        assert_eq!(state.admit(false, at(81)), Some(false));
    }
}
