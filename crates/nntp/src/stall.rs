use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// Stalls counted towards playback demotion must fall within this window.
const WINDOW: Duration = Duration::from_secs(90);
/// Stalls closer together than this count once: concurrent stalled requests on one
/// impaired provider time out or hit drain cutoffs together.
const COALESCE: Duration = Duration::from_secs(2);
/// Coalesced playback timeouts required to soft-demote a provider within its priority level.
const DEMOTE_STALLS: u32 = 3;
/// Prompt clean deliveries needed to decay one counted stall, so isolated latency spikes
/// on a mostly fast provider never accumulate into demotion.
const PROMPT_DECAY: u32 = 4;
/// Unpaced status-line wait below which a reply counts as prompt rather than stalled.
pub(crate) const PROMPT_REPLY: Duration = Duration::from_secs(2);
/// Unpaced status-line wait at or above which a reply counts as a pre-reply stall even if
/// it finishes just before a local drain cutoff or the endpoint reply timeout.
pub(crate) const SLOW_STALL: Duration = Duration::from_secs(4);
const INITIAL_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_COOLDOWN: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StallOutcome {
    /// Body delivered with a prompt status line (`< PROMPT_REPLY`).
    PromptSuccess,
    /// Status line arrived at or above `PROMPT_REPLY` (delivered body or slow miss).
    Slow,
    /// Clean non-delivery (430 or corrupt/misplaced copy) with a prompt status line.
    PromptMiss,
    /// Pre-reply or mid-body timeout, including a local pre-reply drain cutoff.
    Timeout,
}

/// Per-provider playback-only stall tracker.
///
/// Unlike [`super::breaker::Breaker`], demotion never excludes a provider from fallback,
/// lower-priority cascades, queue imports or health checks. It only ranks a chronically
/// stalled provider behind healthy same-priority peers for playback until a single
/// post-cooldown probe confirms prompt replies again.
pub(crate) struct StallGuard {
    state: Mutex<State>,
    next_probe: AtomicU64,
    changed: Notify,
}

impl StallGuard {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State::clear(INITIAL_COOLDOWN)),
            next_probe: AtomicU64::new(1),
            changed: Notify::new(),
        }
    }

    pub(crate) fn is_demoted(&self) -> bool {
        self.lock().demoted_until.is_some()
    }

    /// Demoted, cooldown over, and no recovery probe in flight.
    pub(crate) fn probe_due(&self) -> bool {
        let state = self.lock();
        !state.probing
            && state
                .demoted_until
                .is_some_and(|until| Instant::now() >= until)
    }

    /// Snapshot of whether [`attempt`](Self::attempt) would admit a playback request right
    /// now without reserving the recovery probe slot.
    pub(crate) fn may_attempt(&self, allow_demoted: bool) -> bool {
        let state = self.lock();
        let now = Instant::now();
        match state.demoted_until {
            None => true,
            Some(until) if now >= until && !state.probing => true,
            _ => allow_demoted,
        }
    }

    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    /// `None` while demoted and not probing unless `allow_demoted` is set (sole same-priority
    /// provider, same-priority fallback drain, or active circuit-breaker probe).
    pub(crate) fn attempt(self: &Arc<Self>, allow_demoted: bool) -> Option<StallAttempt> {
        let (is_probe, probe) = {
            let mut state = self.lock();
            let is_probe = state.admit(allow_demoted, Instant::now())?;
            let probe = is_probe.then(|| {
                let token = self.next_probe.fetch_add(1, Ordering::Relaxed);
                state.probe_token = token;
                token
            });
            (is_probe, probe)
        };
        if is_probe {
            // Wake other same-priority waiters racing for the single recovery probe so they
            // defer onto healthy peers immediately.
            self.changed.notify_waiters();
        }
        Some(self.admitted(probe))
    }

    /// A speculative early duplicate never claims a recovery probe.
    pub(crate) fn speculative(self: &Arc<Self>) -> Option<StallAttempt> {
        (!self.is_demoted()).then(|| self.admitted(None))
    }

    fn admitted(self: &Arc<Self>, probe: Option<u64>) -> StallAttempt {
        StallAttempt(Arc::new(StallAttemptInner {
            guard: Arc::clone(self),
            probe,
            done: AtomicBool::new(false),
        }))
    }

    /// Clears playback demotion and restarts the cooldown ladder (e.g. on manual retry).
    pub(crate) fn reset(&self) {
        *self.lock() = State::clear(INITIAL_COOLDOWN);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn lapse(&self) {
        if let Some(until) = &mut self.lock().demoted_until {
            *until = Instant::now();
        }
    }

    #[cfg(test)]
    pub(crate) fn demote(&self) {
        {
            let mut state = self.lock();
            state.demote(Instant::now());
        }
        self.changed.notify_waiters();
    }
}

/// One admitted playback body attempt. Clones share one probe slot and one completion: the
/// first [`finish`](Self::finish) records the outcome, and dropping the last clone unfinished
/// releases any claimed probe slot.
#[derive(Clone)]
pub(crate) struct StallAttempt(Arc<StallAttemptInner>);

struct StallAttemptInner {
    guard: Arc<StallGuard>,
    probe: Option<u64>,
    done: AtomicBool,
}

impl StallAttempt {
    pub(crate) fn is_probe(&self) -> bool {
        self.0.probe.is_some()
    }

    /// Records `outcome` once across all clones of this attempt.
    /// Returns `true` when this outcome demoted the provider.
    pub(crate) fn finish(&self, outcome: StallOutcome) -> bool {
        if self.0.done.swap(true, Ordering::AcqRel) {
            return false;
        }
        let demoted = {
            let mut state = self.0.guard.lock();
            let is_probe = match self.0.probe {
                // A manual retry reset the guard while this probe was in flight; its
                // outcome belongs to the cleared state and must not count as a stall.
                Some(token) if !(state.probing && state.probe_token == token) => return false,
                Some(_) => true,
                None => false,
            };
            state.record(outcome, is_probe, Instant::now())
        };
        if demoted {
            self.0.guard.changed.notify_waiters();
        }
        demoted
    }
}

impl Drop for StallAttemptInner {
    fn drop(&mut self) {
        if let Some(token) = self.probe
            && !self.done.load(Ordering::Acquire)
        {
            let mut state = self.guard.lock();
            if state.probing && state.probe_token == token {
                state.probing = false;
            }
        }
    }
}

#[derive(Debug)]
struct State {
    stalls: u32,
    prompt_since_stall: u32,
    window_start: Option<Instant>,
    last_stall: Option<Instant>,
    demoted_until: Option<Instant>,
    probing: bool,
    probe_token: u64,
    next_cooldown: Duration,
}

impl State {
    const fn clear(next_cooldown: Duration) -> Self {
        Self {
            stalls: 0,
            prompt_since_stall: 0,
            window_start: None,
            last_stall: None,
            demoted_until: None,
            probing: false,
            probe_token: 0,
            next_cooldown,
        }
    }

    /// `Some(is_probe)` when admitted.
    fn admit(&mut self, allow_demoted: bool, now: Instant) -> Option<bool> {
        match self.demoted_until {
            None => Some(false),
            Some(until) if now >= until && !self.probing => {
                self.probing = true;
                Some(true)
            }
            _ => allow_demoted.then_some(false),
        }
    }

    /// Returns `true` when this outcome demotes (or re-demotes) the provider.
    fn record(&mut self, outcome: StallOutcome, probe: bool, now: Instant) -> bool {
        // Requests started before demotion, or run as fallback while demoted; only the
        // dedicated post-cooldown probe decides recovery so partial-stall providers do not
        // flap back on leftover fast responses.
        if self.demoted_until.is_some() && !probe {
            return false;
        }
        self.probing = false;
        match outcome {
            StallOutcome::PromptSuccess if probe => {
                *self = Self::clear(INITIAL_COOLDOWN);
            }
            StallOutcome::PromptSuccess => {
                if self.stalls > 0 {
                    self.prompt_since_stall += 1;
                    if self.prompt_since_stall >= PROMPT_DECAY {
                        self.stalls -= 1;
                        self.prompt_since_stall = 0;
                        if self.stalls == 0 {
                            self.window_start = None;
                            self.last_stall = None;
                        }
                    }
                }
            }
            StallOutcome::PromptMiss if probe => {
                // Prompt clean miss proves responsiveness while keeping the cooldown ladder.
                *self = Self::clear(self.next_cooldown);
            }
            StallOutcome::PromptMiss => {}
            StallOutcome::Slow if probe => return self.demote(now),
            StallOutcome::Slow => {}
            StallOutcome::Timeout if probe => return self.demote(now),
            StallOutcome::Timeout => {
                if self
                    .last_stall
                    .is_some_and(|last| now.duration_since(last) < COALESCE)
                {
                    return false;
                }
                if self
                    .window_start
                    .is_none_or(|start| now.duration_since(start) > WINDOW)
                {
                    self.stalls = 0;
                    self.prompt_since_stall = 0;
                    self.window_start = Some(now);
                }
                self.stalls += 1;
                self.prompt_since_stall = 0;
                self.last_stall = Some(now);
                if self.stalls >= DEMOTE_STALLS {
                    return self.demote(now);
                }
            }
        }
        false
    }

    fn demote(&mut self, now: Instant) -> bool {
        let cooldown = self.next_cooldown;
        *self = Self::clear((cooldown * 2).min(MAX_COOLDOWN));
        self.demoted_until = Some(now + cooldown);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_coalesces_and_three_spaced_timeouts_demote() {
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut state = State::clear(INITIAL_COOLDOWN);

        // Concurrent burst within COALESCE counts once.
        for secs in [0, 0, 1, 1] {
            assert!(!state.record(StallOutcome::Timeout, false, at(secs)));
        }
        assert_eq!(state.stalls, 1);
        assert_eq!(state.admit(false, at(2)), Some(false));

        // Second spaced stall does not demote yet.
        assert!(!state.record(StallOutcome::Timeout, false, at(3)));
        assert_eq!(state.stalls, 2);
        assert_eq!(state.admit(false, at(4)), Some(false));

        // Third spaced stall demotes, while fallback (`allow_demoted = true`) stays admitted.
        assert!(state.record(StallOutcome::Timeout, false, at(5)));
        assert_eq!(state.admit(false, at(6)), None);
        assert_eq!(state.admit(true, at(6)), Some(false));
    }

    #[test]
    fn prompt_successes_decay_isolated_stalls() {
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut state = State::clear(INITIAL_COOLDOWN);

        // Repeated 1-in-5 (20%) stalls decay back to 0 and never demote.
        for round in 0..10 {
            let base = round * 10;
            assert!(!state.record(StallOutcome::Timeout, false, at(base)));
            for step in 1..=PROMPT_DECAY {
                assert!(!state.record(
                    StallOutcome::PromptSuccess,
                    false,
                    at(base + u64::from(step))
                ));
            }
            assert_eq!(state.stalls, 0);
        }
        assert_eq!(state.admit(false, at(100)), Some(false));
    }

    #[test]
    fn slow_success_does_not_decay_stalls_and_extends_probe_cooldown() {
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut state = State::clear(INITIAL_COOLDOWN);

        assert!(!state.record(StallOutcome::Timeout, false, at(0)));
        assert!(!state.record(StallOutcome::Timeout, false, at(3)));
        for secs in 4..10 {
            assert!(!state.record(StallOutcome::Slow, false, at(secs)));
        }
        assert_eq!(state.stalls, 2, "slow replies do not decay prior stalls");
        assert!(state.record(StallOutcome::Timeout, false, at(11)));

        // After 30 s cooldown, a slow probe extends cooldown to 60 s.
        assert_eq!(state.admit(false, at(40)), None);
        assert_eq!(state.admit(false, at(41)), Some(true));
        assert!(state.record(StallOutcome::Slow, true, at(44)));
        assert_eq!(state.admit(false, at(44 + 59)), None);
        assert_eq!(state.admit(false, at(44 + 60)), Some(true));
    }

    #[test]
    fn probe_ladder_and_recovery() {
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut state = State::clear(INITIAL_COOLDOWN);

        for secs in [0, 3, 6] {
            state.record(StallOutcome::Timeout, false, at(secs));
        }
        // First cooldown: 30 s.
        assert_eq!(state.admit(false, at(35)), None);
        assert_eq!(state.admit(false, at(36)), Some(true));
        assert_eq!(state.admit(false, at(36)), None, "one probe at a time");

        // Failed probe doubles to 60 s.
        assert!(state.record(StallOutcome::Timeout, true, at(38)));
        assert_eq!(state.admit(false, at(38 + 59)), None);
        assert_eq!(state.admit(false, at(38 + 60)), Some(true));

        // Second failed probe doubles to 120 s (cap).
        assert!(state.record(StallOutcome::Timeout, true, at(100)));
        assert_eq!(state.admit(false, at(100 + 119)), None);
        assert_eq!(state.admit(false, at(100 + 120)), Some(true));

        // Prompt miss clears demotion but preserves the 120 s cooldown ladder.
        assert!(!state.record(StallOutcome::PromptMiss, true, at(221)));
        assert_eq!(state.admit(false, at(221)), Some(false));
        for secs in [222, 225, 228] {
            state.record(StallOutcome::Timeout, false, at(secs));
        }
        assert_eq!(state.admit(false, at(228 + 119)), None);
        assert_eq!(state.admit(false, at(228 + 120)), Some(true));

        // Prompt success clears demotion and resets cooldown to 30 s.
        assert!(!state.record(StallOutcome::PromptSuccess, true, at(350)));
        assert_eq!(state.admit(false, at(350)), Some(false));
        for secs in [351, 354, 357] {
            state.record(StallOutcome::Timeout, false, at(secs));
        }
        assert_eq!(state.admit(false, at(357 + 29)), None);
        assert_eq!(state.admit(false, at(357 + 30)), Some(true));
    }

    #[test]
    fn completions_while_demoted_leave_demotion_intact_until_probe() {
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut state = State::clear(INITIAL_COOLDOWN);

        for secs in [0, 3, 6] {
            state.record(StallOutcome::Timeout, false, at(secs));
        }
        // Leftover in-flight fast replies or fallback completions do not clear demotion.
        assert!(!state.record(StallOutcome::PromptSuccess, false, at(7)));
        assert!(!state.record(StallOutcome::PromptMiss, false, at(8)));
        assert!(!state.record(StallOutcome::Timeout, false, at(10)));
        assert_eq!(state.admit(false, at(11)), None);
        assert_eq!(state.admit(false, at(36)), Some(true));
    }

    #[test]
    fn unfinished_probe_drop_releases_slot_and_speculative_never_claims_probe() {
        let guard = Arc::new(StallGuard::new());
        assert!(guard.speculative().is_some());
        guard.lock().demoted_until = Some(Instant::now());
        assert!(guard.speculative().is_none());
        assert!(guard.probe_due());

        let probe = guard.attempt(false).unwrap();
        assert!(probe.is_probe());
        assert!(!guard.probe_due());
        assert!(guard.attempt(false).is_none());
        assert!(guard.speculative().is_none());

        drop(probe);
        assert!(guard.probe_due());
        assert!(guard.attempt(false).is_some());
    }

    #[test]
    fn probe_invalidated_by_reset_records_nothing() {
        let guard = Arc::new(StallGuard::new());
        guard.lock().demoted_until = Some(Instant::now());
        let probe = guard.attempt(false).unwrap();
        assert!(probe.is_probe());

        // Manual retry clears demotion while the probe is in flight.
        guard.reset();
        assert!(!probe.finish(StallOutcome::Timeout));
        assert_eq!(guard.lock().stalls, 0, "stale probe timeout must not count");

        // An ordinary attempt after the reset still records.
        let ordinary = guard.attempt(false).unwrap();
        assert!(!ordinary.is_probe());
        assert!(!ordinary.finish(StallOutcome::Timeout));
        assert_eq!(guard.lock().stalls, 1);
    }
}
