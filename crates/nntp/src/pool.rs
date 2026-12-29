use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use infinidysk_core::trace::{Outcome, Probe, Reason, SlotTracker, Step};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::article::{Body, Expect};
use crate::breaker::{Attempt, Breaker, Outcome as BreakerOutcome};
use crate::client::{BodySink, HedgeHint};
use crate::connection::{ConnectionStats, Link, Phase, validate_message_id};
use crate::downloads::{self, Demand, Downloads, Lane, Permit};
use crate::io_runtime::{IoRuntime, ShardContext, ShardLease};
use crate::sim::Instant;
use crate::stall::{PROMPT_REPLY, SLOW_STALL, StallAttempt, StallGuard, StallOutcome};
use crate::stats::{PauseKind, Paused, Stats, Workload, outcome};
use crate::{Connection, Endpoint, Error, Progress, RunBudget, Usage};

/// Retries after this request's own read failed at the connection level (stale idle
/// socket, stall) before giving up.
const MAX_RETRIES: usize = 2;
/// Re-dispatches of requests lost unanswered when their connection died under another
/// request; bounds a provider that drops every connection.
const MAX_UNANSWERED: usize = 16;
/// After a connect fails with no other connection live or connecting, requests fail
/// fast for this long instead of each waiting out its own connect.
const CONNECT_BACKOFF: Duration = Duration::from_secs(1);
/// A connect that never reached the provider while others are open holds back new
/// connects for [`CONNECT_BACKOFF`], doubling up to this while they keep failing.
const MAX_CONNECT_BACKOFF: Duration = Duration::from_secs(30);
/// A refused connect shrinks the limit to the connections we have; it then regrows by
/// one per step.
const THROTTLE_STEP: Duration = Duration::from_secs(5);
/// First pause after the provider refuses a login; it doubles up to
/// [`MAX_LOGIN_PAUSE`] while logins keep failing.
const LOGIN_PAUSE: Duration = Duration::from_secs(60);
const MAX_LOGIN_PAUSE: Duration = Duration::from_secs(600);
/// First pause after the provider has no free connection while none of ours is open.
const LIMIT_PAUSE: Duration = Duration::from_secs(5);
const MAX_LIMIT_PAUSE: Duration = Duration::from_secs(60);
/// Playback gives up waiting for a download slot and connection after this long.
const STREAM_WAIT: Duration = Duration::from_secs(30);
/// How long a blocking playback read waits for a download slot on a saturated pool before
/// deferring to an untried, non-demoted same-priority peer.
const PEER_PERMIT_WAIT: Duration = Duration::from_millis(400);
/// How often a background request parked behind retired sockets rechecks whether a busy
/// same-priority peer has freed capacity.
const BG_PEER_RECHECK: Duration = Duration::from_millis(50);
/// Playback waits at most this long (or half the endpoint timeout) for a new connection
/// while another is live, then pipelines on that one.
const STREAM_CONNECT_WAIT: Duration = Duration::from_secs(3);
/// Playback waits at most this long (or half the endpoint timeout) for another task's
/// in-flight connect when live connections exist, then pipelines on live sockets.
const PEER_CONNECT_PATIENCE: Duration = Duration::from_millis(200);
/// Silence duration in `Reply`, `Transfer` or `Draining` before a connection is
/// deprioritized in worker selection.
const STALL_SUSPECT_AGE: Duration = Duration::from_millis(500);
/// How long a hedge avoiding a known stalled connection waits (without holding a
/// download permit) for an idle or spare socket before falling back to the least-loaded
/// healthy socket.
const FRESH_FALLBACK_WAIT: Duration = Duration::from_millis(80);
/// How long a direct hedge without a specific avoided connection waits for an idle or
/// spare socket before falling back to pipelining.
const FRESH_IDLE_WAIT: Duration = Duration::from_millis(250);
/// How long a manual [`Pool::retry`] waits for retired connections to finish closing
/// before returning so it does not hold the diagnostic gate indefinitely.
const RETRY_SLOT_WAIT: Duration = Duration::from_secs(5);
/// From this effective limit up, background work leaves one connection slot for playback.
const STREAM_HEADROOM_MIN_CONNECTIONS: usize = 4;

#[derive(Debug, Clone, Copy)]
pub struct PoolConfig {
    /// Provider connection limit; never exceeded.
    pub max_connections: usize,
    /// BODY requests in flight per connection.
    pub pipeline_depth: usize,
    /// Connections with nothing to do for this long are closed with QUIT, down to
    /// `min_connections`; those stay open and silent until the provider drops them.
    pub idle_timeout: Duration,
    /// Warm floor: idle connections are not closed below this many while the quota
    /// lasts. [`Client::warm`](crate::Client::warm) reopens the ones that die.
    pub min_connections: usize,
}

/// Connections to one provider. Each connection is owned by its own task, which
/// pipelines requests and reads every reply to completion, so a caller that stops
/// waiting never desynchronises the connection.
pub struct Pool {
    endpoint: Endpoint,
    config: PoolConfig,
    /// Per-pool weighted admission (capped by `limit * pipeline_depth`, with headroom reserve).
    admission: Arc<Downloads>,
    /// Caller-supplied budget (may be shared across pools, or the same `Arc` as `admission`).
    downloads: Arc<Downloads>,
    /// Set when `state.throttle` is active so admission limits sync as throttle regrows.
    throttled: Arc<AtomicBool>,
    /// Requests holding a ticket.
    busy: Arc<AtomicUsize>,
    /// Playback requests connecting or holding a ticket.
    stream_busy: Arc<AtomicUsize>,
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
    /// Cancelled by [`retire`](Self::retire): connects still on their way to the
    /// provider stop, so a retired route opens no socket after the cutover.
    retired: CancellationToken,
    /// Cancelled by [`stop_warming`](Self::stop_warming) when [`Client::replace`] displaces
    /// this pool: in-flight cascades may still run, but background warm-up stops at once.
    stop_warm: CancellationToken,
    /// Counts every failed connect, background ones included.
    stats: Arc<Stats>,
    stream_wait: Duration,
    /// `weight-large` experiment: articles of [`LARGE_ARTICLE`] or more weigh a full depth.
    weight_large: bool,
    /// Dedicated single-thread / adaptively core-sharded NNTP I/O runtime when enabled.
    io_runtime: Option<Arc<IoRuntime>>,
}

const fn effective_admission(limit: usize, pipeline_depth: usize) -> (usize, usize) {
    let connections = if limit == 0 { 1 } else { limit };
    let cap = connections.saturating_mul(pipeline_depth);
    let reserve = if limit >= STREAM_HEADROOM_MIN_CONNECTIONS {
        pipeline_depth
    } else {
        0
    };
    (cap, reserve)
}

/// Articles this large are never pipelined under `weight-large`.
const LARGE_ARTICLE: u32 = 2_097_152;

/// Counts sockets still open on retired generations of one provider, waking active
/// generations' `changed` notifiers as each retired socket drops.
#[derive(Default)]
pub(crate) struct ProviderSlots {
    occupied: AtomicUsize,
    waiters: Mutex<Vec<Weak<Notify>>>,
}

impl ProviderSlots {
    pub(crate) fn occupied(&self) -> usize {
        self.occupied.load(Ordering::Acquire)
    }

    fn add(&self, count: usize) {
        self.occupied.fetch_add(count, Ordering::AcqRel);
    }

    fn release(&self, count: usize) {
        self.occupied.fetch_sub(count, Ordering::AcqRel);
        let siblings = {
            let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
            let mut live = Vec::new();
            waiters.retain(|weak| match weak.upgrade() {
                Some(notify) => {
                    live.push(notify);
                    true
                }
                None => false,
            });
            live
        };
        for notify in siblings {
            notify.notify_waiters();
        }
    }

    pub(crate) fn register(&self, changed: &Arc<Notify>) {
        let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        let mut present = false;
        waiters.retain(|weak| match weak.upgrade() {
            Some(notify) => {
                if Arc::ptr_eq(&notify, changed) {
                    present = true;
                }
                true
            }
            None => false,
        });
        if !present {
            waiters.push(Arc::downgrade(changed));
        }
    }
}

/// Weak handle to a pool displaced by [`Client::replace`] so a later [`Client::retire`]
/// can retire it and move its remaining sockets into the shared [`ProviderSlots`], and
/// [`Client::close`] / [`Client::exclusive`] can wait for its open sockets to drain.
pub(crate) struct DisplacedHandle {
    state: Weak<Mutex<State>>,
    changed: Weak<Notify>,
    retired: CancellationToken,
    own_slots: Weak<AtomicUsize>,
}

impl DisplacedHandle {
    pub(crate) fn is_alive(&self) -> bool {
        self.own_slots.strong_count() > 0
    }

    pub(crate) fn occupied(&self) -> usize {
        self.own_slots
            .upgrade()
            .map_or(0, |count| count.load(Ordering::Acquire))
    }

    pub(crate) fn retire(&self) {
        if let Some(state_lock) = self.state.upgrade() {
            let mut state = state_lock.lock().unwrap_or_else(PoisonError::into_inner);
            retire_state(&mut state);
        }
        if let Some(changed) = self.changed.upgrade() {
            changed.notify_waiters();
        }
        self.retired.cancel();
    }
}

fn retire_state(state: &mut State) {
    state.closing = true;
    state.workers.clear();
    if let RetiredTracking::Observing(slots) = std::mem::take(&mut state.retired_tracking) {
        if state.slots > 0 {
            slots.add(state.slots);
        }
        state.retired_tracking = RetiredTracking::Retired(slots);
    }
}

/// How a pool's sockets relate to its provider's shared [`ProviderSlots`].
#[derive(Default)]
enum RetiredTracking {
    #[default]
    None,
    /// Active pool observing a provider's shared retired-socket counter.
    Observing(Arc<ProviderSlots>),
    /// Retired pool whose open/connecting `slots` were moved into the shared counter.
    Retired(Arc<ProviderSlots>),
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // Independent flags, each read under the pool lock.
struct State {
    workers: Vec<Worker>,
    /// Reserved from before the handshake until the socket closes, including QUIT. Each
    /// slot has one owner, a [`Slot`], in exactly one [`Role`]: `connecting`,
    /// `closing`, or serving (the rest).
    slots: usize,
    /// Mirror of `slots` for tracking `replace`-displaced pools in `close`/`exclusive`.
    own_slots: Arc<AtomicUsize>,
    /// Relation to the provider's shared counter of draining retired sockets.
    retired_tracking: RetiredTracking,
    connecting: usize,
    /// Sockets out of dispatch that are still open: saying QUIT or draining to close.
    closing_sockets: usize,
    closing: bool,
    /// `(limit, since)` after the provider turned a connect away while others were up.
    throttle: Option<(usize, Instant)>,
    /// Set when a connect could not reach the provider while others were up.
    backoff: Option<Backoff>,
    /// Last connect failure on a pool with nothing else live.
    failed_at: Option<Instant>,
    /// Why that connect failed; cleared once one succeeds.
    connect_error: Option<Arc<str>>,
    /// That connect failed at the SOCKS5 proxy, not at the provider.
    route_failed: bool,
    connected: bool,
    /// New connects wait: the provider refused the login, or had no free connection,
    /// while none of ours was open. Cleared when a connect succeeds.
    pause: Option<Pause>,
    /// Numbers probes, so only the probe that holds a pause's flag can release it.
    probes: u64,
    /// [`Pool::retry`] logins in flight; another retry waits for them.
    retrying: usize,
    /// Rotating tie-breaker for equal-load worker selection.
    next_pick: usize,
    /// Fresh hedges waiting for an idle socket, each with the connection it avoids.
    fresh_waiters: Vec<Option<u32>>,
    /// Set under the pool lock, released by the worker after completion or drain.
    early: Arc<AtomicUsize>,
    /// Workers a diagnostic lease owns: out of production dispatch, same tasks.
    lent: Vec<Worker>,
    /// New production connects wait while a diagnostic coordinates this account.
    dial_hold: bool,
    /// A pool built for a diagnostic alone: its workers are never published.
    detached: bool,
    /// Slots a diagnostic just closed, which the provider may still count.
    recovery: Option<Recovery>,
}

/// After a diagnostic closes sockets, the provider may still count them for a while.
/// A replacement connect it turns away with an explicit connection limit then neither
/// pauses nor throttles the pool: one recovery connect at a time is paced instead, until
/// the slots are replaced or the grace period ends.
#[derive(Clone, Copy, Debug)]
struct Recovery {
    /// Fixed when the sockets closed; never extended.
    until: Instant,
    /// Closed slots not yet replaced.
    slots: usize,
    /// A replacement connect was refused: connects go one at a time from `next_at`.
    refused: bool,
    /// When the last refusal set `next_at`; connects started before it were refused in
    /// the same burst and take no further step.
    refused_at: Instant,
    next_at: Instant,
    attempts: u32,
    /// The one recovery connect in flight, by probe id; only it lets the next one go.
    probing: Option<u64>,
}

/// Grace after a diagnostic closes sockets, while the provider may still count them.
pub(crate) const RECOVERY_GRACE: Duration = Duration::from_secs(5);
/// Longest time an enabled production worker drains abandoned diagnostic replies after
/// handover before closing its socket so permits and background work stay bounded.
const HANDOVER_DRAIN: Duration = Duration::from_secs(5);
/// Delays between recovery connects after a refusal; the last repeats.
const RECOVERY_STEPS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];

impl Recovery {
    /// Whether new connects wait for the pacing of a refused replacement.
    fn blocks(&self, now: Instant) -> bool {
        self.refused && (self.probing.is_some() || now < self.next_at)
    }

    /// A replacement connect that `started` was refused; `probe` is its slot's probe id.
    /// One step per burst: refusals of connects already running at the last step are
    /// the same answer, so they never skip a delay.
    fn refuse(&mut self, started: Instant, now: Instant, probe: Option<u64>) {
        if probe.is_some() && self.probing == probe {
            self.probing = None;
        }
        if self.refused && started < self.refused_at {
            return;
        }
        let step = usize::try_from(self.attempts)
            .unwrap_or(usize::MAX)
            .min(RECOVERY_STEPS.len() - 1);
        self.refused = true;
        self.refused_at = now;
        self.next_at = now + RECOVERY_STEPS[step];
        self.attempts = self.attempts.saturating_add(1);
    }
}

struct Pause {
    kind: PauseKind,
    set_at: Instant,
    until: Instant,
    delay: Duration,
    reason: Arc<str>,
    /// The one connect allowed after the pause ended, while it runs.
    probing: Option<u64>,
}

impl PauseKind {
    const fn ladder(self) -> (Duration, Duration) {
        match self {
            Self::Login => (LOGIN_PAUSE, MAX_LOGIN_PAUSE),
            Self::Limit => (LIMIT_PAUSE, MAX_LIMIT_PAUSE),
        }
    }
}

#[derive(Clone, Copy)]
struct Backoff {
    until: Instant,
    delay: Duration,
    failures: u32,
    /// Whether any failure in this retry sequence reached the provider (post-accept).
    reached: bool,
}

/// One dial slot reserved for a manual [`Pool::retry`] login.
struct RetryReservation {
    probe: Option<u64>,
}

impl State {
    /// A detached test pool never serves playback. Keep its whole budget available
    /// to the test, including when a connection refusal lowers the limit.
    fn update_admission(&self, admission: &Downloads, limit: usize, depth: usize) -> bool {
        let (cap, reserve) = effective_admission(limit, depth);
        admission.update_limits(cap, if self.detached { 0 } else { reserve })
    }

    fn reserve(&mut self, slots: usize) {
        self.slots += slots;
        self.connecting += slots;
        self.own_slots.fetch_add(slots, Ordering::AcqRel);
    }

    fn retired_occupied(&self) -> usize {
        match &self.retired_tracking {
            RetiredTracking::None => 0,
            RetiredTracking::Observing(slots) | RetiredTracking::Retired(slots) => slots.occupied(),
        }
    }

    /// Sockets held by this pool plus any draining on retired generations of the same
    /// provider (without double-counting once this pool itself is retired).
    fn total_occupied(&self) -> usize {
        match &self.retired_tracking {
            RetiredTracking::None => self.slots,
            RetiredTracking::Observing(slots) => self.slots + slots.occupied(),
            RetiredTracking::Retired(slots) => slots.occupied(),
        }
    }

    /// Whether background work must leave the final idle or unopened slot for playback.
    const fn hold_background_headroom(limit: usize, idle_count: usize, room: usize) -> bool {
        limit >= STREAM_HEADROOM_MIN_CONNECTIONS && idle_count + room <= 1
    }

    /// Reserves up to `want` dial slots bounded by pause state and `total_occupied <= cap`,
    /// returning `(reserved, probe, limited_by_retired)` computed from one occupancy read.
    /// Leaves local counters and `pause.probing` untouched when zero slots are granted.
    fn reserve_dials_checked(
        &mut self,
        want: usize,
        cap: usize,
        now: Instant,
    ) -> (usize, Option<u64>, bool) {
        let retired = self.retired_occupied();
        let occupied = match &self.retired_tracking {
            RetiredTracking::Retired(_) => retired,
            RetiredTracking::None | RetiredTracking::Observing(_) => self.slots + retired,
        };
        let room = cap.saturating_sub(occupied);
        let (reserved, probe) = self.take_dials(want.min(room), now);
        self.reserve(reserved);
        let limited_by_retired = reserved < want && room < want && retired > 0;
        (reserved, probe, limited_by_retired)
    }

    /// Reserves up to `want` dial slots bounded by pause state and `total_occupied <= cap`.
    /// Leaves local counters and `pause.probing` untouched when zero slots are granted.
    fn reserve_dials(&mut self, want: usize, cap: usize, now: Instant) -> (usize, Option<u64>) {
        let (reserved, probe, _) = self.reserve_dials_checked(want, cap, now);
        (reserved, probe)
    }

    /// Reserves one slot for a manual [`Pool::retry`] login, forcing any active pause due
    /// only when retired generations leave room under `cap` and recovery permits a dial.
    fn reserve_retry(&mut self, cap: usize, now: Instant) -> Option<RetryReservation> {
        if self.total_occupied() >= cap {
            return None;
        }
        if let Some(pause) = &mut self.pause {
            pause.until = pause.until.min(now);
        }
        let (reserved, probe) = self.take_dials(1, now);
        if reserved == 0 {
            return None;
        }
        self.reserve(reserved);
        self.retrying += 1;
        Some(RetryReservation { probe })
    }

    /// Until when new connects wait; never while nothing is open, so an outage still
    /// gets noticed.
    fn held(&self, open: usize) -> Option<Instant> {
        self.backoff
            .map(|backoff| backoff.until)
            .filter(|&until| open > 0 && Instant::now() < until)
    }

    /// Whether a connect may start now: nothing paused, or a pause that ended with its
    /// probe not yet sent.
    fn may_dial(&self, now: Instant) -> bool {
        (self.pause.is_none() || self.probe_due(now))
            && !self.dial_hold
            && !self.recovery_blocks(now)
    }

    /// The active recovery, cleared once its grace has ended.
    fn recovery(&mut self, now: Instant) -> Option<&mut Recovery> {
        if self
            .recovery
            .is_some_and(|r| now >= r.until || r.slots == 0)
        {
            self.recovery = None;
        }
        self.recovery.as_mut()
    }

    fn recovery_blocks(&self, now: Instant) -> bool {
        self.recovery
            .is_some_and(|r| now < r.until && r.slots > 0 && r.blocks(now))
    }

    fn begin_recovery(&mut self, slots: usize, now: Instant) {
        if slots == 0 {
            return;
        }
        if let Some(recovery) = self.recovery(now) {
            recovery.until = recovery.until.max(now + RECOVERY_GRACE);
            recovery.slots = recovery.slots.saturating_add(slots);
        } else {
            self.recovery = Some(Recovery {
                until: now + RECOVERY_GRACE,
                slots,
                refused: false,
                refused_at: now,
                next_at: now,
                attempts: 0,
                probing: None,
            });
        }
    }

    /// A pause ended and its probe is not yet sent.
    fn probe_due(&self, now: Instant) -> bool {
        self.pause
            .as_ref()
            .is_some_and(|pause| now >= pause.until && pause.probing.is_none())
    }

    /// Takes up to `want` connects, and the probe id when the first is the probe: after
    /// a pause ends, or a recovery connect was refused, one connect goes alone and
    /// decides.
    fn take_dials(&mut self, want: usize, now: Instant) -> (usize, Option<u64>) {
        let id = self.probes + 1;
        // An ordinary pause set in the same burst also holds recovery connects; once
        // both allow one, the pause's probe goes alone and decides.
        let paused = self.pause.is_some();
        if want > 0
            && let Some(recovery) = self.recovery(now)
            && recovery.refused
        {
            if recovery.blocks(now) {
                return (0, None);
            }
            if !paused {
                recovery.probing = Some(id);
                self.probes = id;
                return (1, Some(id));
            }
        }
        match &mut self.pause {
            _ if want == 0 => (0, None),
            None => (want, None),
            Some(pause) if now >= pause.until && pause.probing.is_none() => {
                self.probes = id;
                pause.probing = Some(id);
                (1, Some(id))
            }
            Some(_) => (0, None),
        }
    }

    /// Pauses new connects after a refusal by a connect that `started`. Returns whether
    /// this starts a run of refusals, and the pause left.
    fn pause(
        &mut self,
        kind: PauseKind,
        reason: &str,
        started: Instant,
        now: Instant,
    ) -> (bool, Duration) {
        let (first, max) = kind.ladder();
        let (new_run, delay) = match &self.pause {
            // Started before the pause, so refused in the same burst: no extra step.
            Some(pause) if pause.kind == kind && started < pause.set_at => {
                return (false, pause.until.saturating_duration_since(now));
            }
            Some(pause) if pause.kind == kind => (false, (pause.delay * 2).min(max)),
            _ => (true, first),
        };
        self.pause = Some(Pause {
            kind,
            set_at: now,
            until: now + delay,
            delay,
            reason: reason.into(),
            probing: None,
        });
        (new_run, delay)
    }

    /// Probe `id` ended; if it failed, the pause was already set again. A newer probe
    /// keeps its flag.
    fn end_probe(&mut self, id: u64) {
        if let Some(pause) = &mut self.pause
            && pause.probing == Some(id)
        {
            pause.probing = None;
        }
        if let Some(recovery) = &mut self.recovery
            && recovery.probing == Some(id)
        {
            recovery.probing = None;
        }
    }

    /// Whether `probe` is the connect the current pause waits on.
    fn pause_probe(&self, probe: Option<u64>) -> bool {
        probe.is_some() && self.pause.as_ref().is_some_and(|p| p.probing == probe)
    }

    fn live(&self) -> usize {
        self.workers.iter().filter(|w| !w.tx.is_closed()).count()
    }

    /// Failed writers still hold slots until their earlier replies drain.
    fn writable(&self) -> impl Iterator<Item = &Worker> {
        self.workers.iter().filter(|w| w.is_writable())
    }

    /// Workers available for dispatch and how many of those are idle.
    fn writable_counts(&self) -> (usize, usize) {
        let mut live = 0;
        let mut idle = 0;
        for worker in self.writable() {
            live += 1;
            if worker.load.load(Ordering::Relaxed) == 0 {
                idle += 1;
            }
        }
        (live, idle)
    }

    /// Sockets that hold a slot and finished their handshake, closing ones included.
    const fn open_sockets(&self) -> usize {
        self.slots - self.connecting
    }

    /// Workers taking requests, production and diagnostic alike.
    fn serving(&self) -> usize {
        self.live() + self.lent.iter().filter(|w| !w.tx.is_closed()).count()
    }

    /// Effective connection limit, regrowing one per [`THROTTLE_STEP`] after a throttle.
    fn limit(&self, max: usize) -> usize {
        self.throttle.map_or(max, |(limit, since)| {
            let steps = since.elapsed().as_secs() / THROTTLE_STEP.as_secs();
            limit
                .saturating_add(usize::try_from(steps).unwrap_or(usize::MAX))
                .min(max)
        })
    }

    /// Holds back new connects after one that `started` failed to reach the provider;
    /// `true` when this starts a new run of failures. `reached` records whether the
    /// failure happened after the provider accepted the socket.
    fn back_off(&mut self, started: Instant, now: Instant, reached: bool) -> bool {
        match &mut self.backoff {
            // Judged by start time: a slow failure is still a retry, not a new run.
            Some(backoff) if started < backoff.until + backoff.delay => {
                backoff.failures += 1;
                backoff.reached |= reached;
                // A burst started before the hold fails within it; only a retry after it lengthens it.
                if started >= backoff.until {
                    backoff.delay = (backoff.delay * 2).min(MAX_CONNECT_BACKOFF);
                    backoff.until = now + backoff.delay;
                }
                false
            }
            _ => {
                self.backoff = Some(Backoff {
                    until: now + CONNECT_BACKOFF,
                    delay: CONNECT_BACKOFF,
                    failures: 1,
                    reached,
                });
                true
            }
        }
    }
}

/// Why [`Pool::fetch`] failed.
pub(crate) enum Failure {
    /// No connection could be opened and none was live: the provider is unreachable.
    Connect(Error),
    /// No connection could be opened and none was live because the SOCKS5 proxy failed.
    /// Says nothing about the provider.
    Route(Error),
    /// New connects wait after a refused login or a full connection limit, and none is
    /// open. Requests move on to the next provider; the circuit breaker is not told.
    Paused(Error),
    Request(Error),
}

struct Worker {
    tx: mpsc::Sender<Request>,
    load: Arc<AtomicUsize>,
    task: tokio::task::AbortHandle,
    link: Arc<Link>,
    /// The diagnostic lease that owns it while in [`State::lent`]; 0 in production.
    lease: u64,
    /// Told how the socket closed, for an owner waiting for that.
    farewell: Farewell,
    /// Who its bytes count for between replies: its lease's meter while lent (or
    /// closing for the lease), else the endpoint's usage.
    placed: watch::Sender<Attribution>,
}

/// The meter a worker's idle and closing bytes count into, and whether it reads
/// uncapped: a diagnostic lease's while the lease owns it, `None` in production.
pub(crate) type Attribution = Option<(Arc<Usage>, bool)>;

fn attribution_owner(placement: &Attribution) -> Owner {
    placement
        .as_ref()
        .map(|(meter, uncapped)| (Arc::as_ptr(meter).addr(), *uncapped))
}

impl Worker {
    fn is_writable(&self) -> bool {
        !self.tx.is_closed() && !self.link.write_broken.load(Ordering::Relaxed)
    }

    /// Lends it to a lease, or with `None` gives it back to production.
    fn place(&mut self, lease: u64, placement: Attribution) {
        self.lease = lease;
        self.placed.send_replace(placement);
    }
}

/// How a worker's socket ended, for an owner that asked to hear it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Goodbye {
    /// QUIT got its 205 and the socket closed cleanly.
    Verified,
    /// QUIT was sent at a clean boundary but the goodbye was not confirmed.
    Unverified(String),
    /// The socket ended without a QUIT: the provider hung up, a read failed, or the
    /// task was aborted.
    Lost,
}

type Farewell = Arc<Mutex<Option<oneshot::Sender<Goodbye>>>>;

/// Why a diagnostic connect failed, safe to show: no raw replies beyond the provider's
/// own refusal wording and never a password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialFailure {
    /// Where it failed: `resolve`, `tcp`, `proxy`, `tunnel`, `tls`, `greeting` or `auth`.
    pub stage: &'static str,
    pub problem: DialProblem,
    /// Worded for the person who set the provider up.
    pub reason: String,
}

/// The kind of a [`DialFailure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialProblem {
    /// The provider said it has no free connection for this account.
    Limit,
    /// The provider refused the login.
    Auth,
    /// The SOCKS5 proxy failed; says nothing about the provider.
    Proxy,
    /// The proxy could not reach the provider.
    Tunnel,
    Tls,
    Timeout,
    /// The provider closed the connection without saying why.
    Closed,
    /// Another status line, such as a bare 502.
    Status(u16),
    Protocol,
    /// DNS or TCP.
    Network,
    /// The dial was stopped: the lease ended or the route was retired.
    Cancelled,
}

impl DialFailure {
    fn new(stage: crate::connection::Stage, error: &Error) -> Self {
        let problem = match error {
            Error::ConnectionLimit { .. } => DialProblem::Limit,
            Error::AuthRejected { .. } => DialProblem::Auth,
            Error::Proxy(_) => DialProblem::Proxy,
            Error::Tunnel(_) => DialProblem::Tunnel,
            Error::Tls(_) => DialProblem::Tls,
            Error::Timeout => DialProblem::Timeout,
            Error::Closed if !stage.reached() => DialProblem::Cancelled,
            Error::Closed => DialProblem::Closed,
            Error::Status { code, .. } => DialProblem::Status(*code),
            Error::Protocol => DialProblem::Protocol,
            _ => DialProblem::Network,
        };
        Self {
            stage: stage.label(),
            problem,
            reason: error.connect_problem(),
        }
    }

    /// An explicit refusal that names the connection limit.
    #[must_use]
    pub const fn is_explicit_limit(&self) -> bool {
        matches!(self.problem, DialProblem::Limit)
    }

    /// Could be a connection limit the provider did not name: a bare 502, or a close
    /// or silence after the provider accepted the socket.
    #[must_use]
    pub fn is_suspected_limit(&self) -> bool {
        matches!(
            self.problem,
            DialProblem::Status(502) | DialProblem::Closed | DialProblem::Timeout
        ) && matches!(self.stage, "greeting" | "auth")
    }

    /// A transient setup failure worth one paced retry.
    #[must_use]
    pub const fn is_ambiguous(&self) -> bool {
        matches!(
            self.problem,
            DialProblem::Timeout | DialProblem::Closed | DialProblem::Network | DialProblem::Tls
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Body,
    Stat,
}

/// Which results a request can add to the shared caches.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CachePolicy {
    Normal,
    /// Cache successful bodies, but leave misses retryable.
    SkipMiss,
    /// Remember misses, but keep scan bodies out of the playback cache.
    SkipBody,
}

/// Who a request is for, so its completion lands in the right counters and trace.
#[derive(Clone)]
pub(crate) struct Tag {
    pub(crate) workload: Workload,
    pub(crate) provider: u16,
    pub(crate) stats: Option<Arc<Stats>>,
    /// Breaker attempt for this request, settled from the drain outcome if the caller leaves.
    pub(crate) attempt: Option<Attempt>,
    /// Playback stall attempt for this request, settled on terminal BODY outcomes.
    pub(crate) stall: Option<StallAttempt>,
    pub(crate) probe: Option<Probe>,
    pub(crate) progress: Option<Progress>,
    /// Where the article must be posted; see [`Connection::read_body_with`].
    pub(crate) expect: Option<Expect>,
    /// An article without `=ybegin size=` counts as a corrupt copy.
    pub(crate) needs_size: bool,
    /// Gets bodies whose caller left before they arrived.
    pub(crate) sink: Option<Arc<OnceLock<BodySink>>>,
    /// A hedge waits for a fresh connection and avoids the stalled socket.
    pub(crate) hedge: Option<HedgeHint>,
    pub(crate) cache: CachePolicy,
    /// A provider skipped for its quota leaves a miss inconclusive, unless a backbone
    /// sibling answered for it.
    pub(crate) strict_quota: bool,
    /// Blocking vs read-ahead priority for playback stream requests; `None` treats a
    /// stream request as blocking.
    pub(crate) demand: Option<Demand>,
    /// Open-ended read-ahead still in its initial ramp; caps per-connection pipeline
    /// depth on this pool's admission budget until promoted to blocking.
    pub(crate) ramping: bool,
    /// Charged for every transfer of this request, retries included.
    pub(crate) run: Option<Arc<RunBudget>>,
}

impl Tag {
    pub(crate) const UNTRACKED: Self = Self {
        workload: Workload::Stream,
        provider: 0,
        stats: None,
        attempt: None,
        stall: None,
        probe: None,
        progress: None,
        expect: None,
        needs_size: false,
        sink: None,
        hedge: None,
        cache: CachePolicy::Normal,
        strict_quota: false,
        demand: None,
        ramping: false,
        run: None,
    };

    fn step(&self, step: Step) {
        if let Some(probe) = &self.probe {
            probe.step(step);
        }
    }
}

type Reply = Result<Option<Body>, Error>;
/// Reply owner on a connection: production (`None`), or a diagnostic meter and
/// whether it is uncapped.
type Owner = Option<(usize, bool)>;

/// One attempt on one connection. Records its outcome exactly once: when answered,
/// before the caller sees the reply, or else when dropped. The ticket then releases
/// the permit and connection load.
struct Request {
    command: Command,
    message_id: String,
    /// `None` answers a STAT. Taken by [`answer`](Self::answer).
    reply: Option<oneshot::Sender<Reply>>,
    tag: Tag,
    started: Instant,
    recorded: bool,
    /// Released before a diagnostic completion is sent, so its owner can refill at once.
    ticket: Option<Ticket>,
    /// A diagnostic request pinned to one worker; its completion goes to the lease.
    diag: Option<Box<Diag>>,
    /// When its command was handed to the connection.
    sent: Option<Instant>,
}

/// One diagnostic BODY or STAT: its completion, meter and timing travel with the request.
pub(crate) struct Diag {
    pub(crate) worker: usize,
    pub(crate) sequence: u64,
    pub(crate) connection: u32,
    pub(crate) meter: Arc<Usage>,
    pub(crate) uncapped: bool,
    pub(crate) done: mpsc::UnboundedSender<Completion>,
    /// Cancelled when the lease ends: the reply is then drained like an abandoned one.
    pub(crate) left: CancellationToken,
    /// Enabled pools on this account to place in recovery if this worker cuts its socket.
    pub(crate) recovery: Arc<[RecoveryHandle]>,
    /// Set once a detached lease's end path has armed recovery for its open sockets.
    pub(crate) detached_armed: Arc<AtomicBool>,
    /// Metered wire bytes consumed for this reply so far.
    pub(crate) progress: Arc<AtomicU64>,
    /// The command reached the connection's write buffer.
    sent: bool,
    head: Option<Instant>,
    status_wait: Option<Duration>,
    body_wait: Duration,
    wire_bytes: u64,
    after_handover: bool,
}

impl Diag {
    #[allow(clippy::too_many_arguments)] // Diagnostic context, constructed in one place.
    pub(crate) fn new(
        worker: usize,
        sequence: u64,
        connection: u32,
        meter: Arc<Usage>,
        uncapped: bool,
        done: mpsc::UnboundedSender<Completion>,
        left: CancellationToken,
        recovery: Arc<[RecoveryHandle]>,
        detached_armed: Arc<AtomicBool>,
        progress: Arc<AtomicU64>,
    ) -> Self {
        Self {
            worker,
            sequence,
            connection,
            meter,
            uncapped,
            done,
            left,
            recovery,
            detached_armed,
            progress,
            sent: false,
            head: None,
            status_wait: None,
            body_wait: Duration::ZERO,
            wire_bytes: 0,
            after_handover: false,
        }
    }

    fn finish(self, started: Instant, result: Option<Result<usize, Error>>) {
        let now = Instant::now();
        let completion = Completion {
            at: now,
            worker: self.worker,
            sequence: self.sequence,
            connection: self.connection,
            sent: self.sent,
            result: result.unwrap_or(Err(Error::Closed)),
            wire_bytes: self.wire_bytes,
            queued: self.head.unwrap_or(now).saturating_duration_since(started),
            status_wait: self.status_wait,
            body_time: self.status_wait.map(|_| self.body_wait),
            after_handover: self.after_handover || self.left.is_cancelled(),
        };
        let _ = self.done.send(completion);
    }
}

/// One diagnostic request's end. Every [`Diagnostic::send`](crate::Diagnostic::send) or
/// [`Diagnostic::stat`](crate::Diagnostic::stat) that was accepted produces exactly
/// one, also when the request was discarded unsent or its connection was lost.
#[derive(Debug)]
pub struct Completion {
    /// When it ended on its worker, read or discarded: the measurement time, also when
    /// the caller takes it later.
    pub at: Instant,
    /// Index of the cohort worker it was pinned to.
    pub worker: usize,
    /// The number [`send`](crate::Diagnostic::send) returned.
    pub sequence: u64,
    /// Connection id, as in [`ConnectionStats::id`].
    pub connection: u32,
    /// The command reached the connection. `false` means it was discarded unsent and
    /// cost nothing.
    pub sent: bool,
    /// Decoded (CRC-checked) bytes, or why there are none: 0 for a STAT the provider
    /// has, [`Error::NotFound`] for one it lacks. [`Error::Closed`] when the
    /// connection was lost or the request was discarded.
    pub result: Result<usize, Error>,
    /// NNTP bytes of this reply on the wire: status line, body and terminator.
    pub wire_bytes: u64,
    /// From the send to the head of its connection's reply queue.
    pub queued: Duration,
    /// Socket wait for the status line once the request reached the head of its
    /// connection's queue, without local bandwidth pacing. Zero when the status line
    /// was already buffered (usual when pipelined replies arrive back to back), so it
    /// is a round trip only when nothing was in flight ahead of it and no download-limit
    /// wait overlapped it. `None` for a STAT: its round trip is `at` less the head of
    /// the queue.
    pub status_wait: Option<Duration>,
    /// Socket wait for the rest of the reply after the status line: local bandwidth
    /// pacing and yEnc decode excluded, bytes already buffered free.
    pub body_time: Option<Duration>,
    /// It ended after the lease ended, drained by the production worker.
    pub after_handover: bool,
}

impl Request {
    /// A reader waits for it now, or it is a recovery probe: its provider is not tested
    /// again before the answer.
    fn is_awaited(&self) -> bool {
        let tag = &self.tag;
        self.diag.is_none()
            && tag.workload == Workload::Stream
            && (tag.demand.as_ref().is_none_or(Demand::is_blocking)
                || tag.attempt.as_ref().is_some_and(Attempt::is_probe)
                || tag.stall.as_ref().is_some_and(StallAttempt::is_probe))
    }

    /// Its decoded size, a few percent less than the reply on the wire. `None` when the
    /// caller did not state it, as for an import.
    fn reply_size(&self) -> Option<u64> {
        match self.command {
            Command::Stat => Some(0),
            Command::Body => {
                let size = self.tag.probe.as_ref().map_or(0, |probe| probe.size);
                (size > 0).then_some(u64::from(size))
            }
        }
    }

    /// The caller stopped waiting: the reply is drained, or skipped if not yet sent.
    fn left(&self) -> bool {
        match &self.diag {
            Some(diag) => diag.left.is_cancelled() || diag.done.is_closed(),
            None => self.reply.as_ref().is_none_or(oneshot::Sender::is_closed),
        }
    }

    /// Who the bytes of its reply count for, and whether they pay the download limit.
    /// Replies of different owners never share a flush.
    fn owner(&self) -> Owner {
        self.diag
            .as_ref()
            .map(|diag| (Arc::as_ptr(&diag.meter).addr(), diag.uncapped))
    }

    fn answer(
        mut self,
        result: Reply,
        decode: Duration,
        reply_wait: Option<Duration>,
        drain_cut: bool,
    ) {
        if let Some(mut diag) = self.diag.take() {
            self.recorded = true;
            drop(self.ticket.take());
            diag.status_wait = reply_wait;
            let decoded = result.map(|body| body.map_or(0, |body| body.data.len()));
            diag.finish(self.started, Some(decoded));
            return;
        }
        let reply = self.reply.take();
        let replied = reply_wait.is_some();
        let bytes = match &result {
            Ok(Some(body)) => u32::try_from(body.data.len()).unwrap_or(u32::MAX),
            _ => 0,
        };
        let left = reply.as_ref().is_none_or(oneshot::Sender::is_closed);
        let local_cutoff = left && matches!(result, Err(Error::Timeout)) && drain_cut && !replied;
        let ended = match &result {
            // Local pre-reply cleanup cutoff on an abandoned request: close the socket
            // without counting it as a provider failure.
            _ if local_cutoff => Outcome::Cancelled,
            // The caller stopped waiting, and the drain lost the connection.
            Err(error) if left && !error.is_connection_reusable() => outcome(error),
            // The caller stopped waiting; the reply was drained anyway.
            _ if left => Outcome::Cancelled,
            Ok(_) => Outcome::Retrieved,
            Err(error) => outcome(error),
        };
        self.record(ended, bytes, decode);
        let abandoned_outcome = match &result {
            Ok(Some(_)) => Some(BreakerOutcome::Success),
            Ok(None) | Err(Error::NotFound) => Some(BreakerOutcome::Miss),
            Err(error) if error.is_bad_copy() => Some(BreakerOutcome::Miss),
            Err(Error::Timeout) if drain_cut && !replied => None,
            Err(Error::Timeout) => Some(BreakerOutcome::Failure),
            _ => None,
        };
        let stall_outcome =
            if self.command == Command::Body && self.tag.workload == Workload::Stream {
                let stalled = reply_wait.is_some_and(|w| w >= SLOW_STALL);
                let slow = reply_wait.is_some_and(|w| w >= PROMPT_REPLY);
                match &result {
                    Ok(Some(_)) => Some(if stalled {
                        StallOutcome::Timeout
                    } else if slow {
                        StallOutcome::Slow
                    } else {
                        StallOutcome::PromptSuccess
                    }),
                    Ok(None) | Err(Error::NotFound) => Some(if stalled {
                        StallOutcome::Timeout
                    } else if slow {
                        StallOutcome::Slow
                    } else {
                        StallOutcome::PromptMiss
                    }),
                    Err(error) if error.is_bad_copy() => Some(if stalled {
                        StallOutcome::Timeout
                    } else if slow {
                        StallOutcome::Slow
                    } else {
                        StallOutcome::PromptMiss
                    }),
                    Err(Error::Timeout) => Some(StallOutcome::Timeout),
                    // A status line slower than the stall threshold counts even when the
                    // reply then fails (e.g. a late 400 that the transport retries).
                    _ if stalled => Some(StallOutcome::Timeout),
                    _ => None,
                }
            } else {
                None
            };
        // Settle the stall attempt before the caller sees the reply, so a failover read
        // that starts right after a demoting timeout already ranks this provider behind.
        if let Some(outcome) = stall_outcome
            && let Some(stall) = &self.tag.stall
            && stall.finish(outcome)
        {
            tracing::debug!(
                provider = self.tag.provider,
                "demoting stalled playback provider"
            );
        }
        let delivered = if let Some(reply) = reply.filter(|r| !r.is_closed()) {
            reply.send(result).is_ok()
        } else {
            if let (Ok(Some(body)), Some(sink)) =
                (&result, self.tag.sink.as_ref().and_then(|s| s.get()))
                && !self.tag.expect.is_some_and(|e| e.conflicts(body.part))
            {
                sink(&self.message_id, self.tag.workload, body, true);
            }
            false
        };
        // Settle the original breaker attempt (preserving probe identity) when the caller
        // left before receiving the reply. A local pre-reply cleanup cutoff is dropped
        // unrecorded so a healthy slow provider is not penalized by ordinary seeks.
        if !delivered
            && let Some(outcome) = abandoned_outcome
            && let Some(attempt) = &self.tag.attempt
            && attempt.finish(outcome)
            && let Some(stats) = &self.tag.stats
        {
            stats.tripped();
        }
    }

    fn record(&mut self, outcome: Outcome, bytes: u32, decode: Duration) {
        self.recorded = true;
        if let Some(stats) = &self.tag.stats {
            stats.record(self.tag.workload, outcome, bytes, self.started.elapsed());
        }
        self.tag.step(Step::Done {
            provider: self.tag.provider,
            outcome,
            bytes,
            decode_ns: u32::try_from(decode.as_nanos()).unwrap_or(u32::MAX),
        });
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if let Some(diag) = self.diag.take() {
            drop(self.ticket.take());
            diag.finish(self.started, None);
            return;
        }
        if self.recorded {
            return;
        }
        // Unanswered: the connection died, or the caller left before it was sent.
        if self.reply.as_ref().is_none_or(oneshot::Sender::is_closed) {
            self.record(Outcome::Cancelled, 0, Duration::ZERO);
        } else {
            // Re-dispatched, so not a provider failure; the error that ended the
            // connection is counted on the request it hit.
            self.tag.stats = None;
            self.record(Outcome::NotRetrieved(Reason::Network), 0, Duration::ZERO);
        }
    }
}

/// Held for exactly the life of one request; dropping it is the completion.
struct Ticket {
    // Before `_download`, so the count drops before the slots go to the next waiter.
    _held: Option<Held>,
    _stream_busy: Option<Load>,
    _shared_download: Option<Permit>,
    _download: Permit,
    _load: Load,
    _busy: Load,
    _early: Option<Load>,
}

/// An admission wait counted in its requester's [`Probe::held`] until a permit is
/// granted or the wait ends, so the queue watchdog can match waits to the provider pool.
struct Waiting(Arc<SlotTracker>, u16);

impl Waiting {
    fn enter(probe: Option<&Probe>, provider: u16) -> Option<Self> {
        let tracker = probe?.held.as_ref()?;
        tracker.enter_wait(provider);
        Some(Self(Arc::clone(tracker), provider))
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.leave_wait(self.1);
    }
}

/// A permit's slots counted in its requester's [`Probe::held`] for as long as it holds
/// them, so the count cannot drift from the permits.
struct Held {
    tracker: Arc<SlotTracker>,
    provider: u16,
    pool_slots: usize,
    shared_slots: usize,
}

impl Held {
    fn count(
        probe: Option<&Probe>,
        provider: u16,
        download: &Permit,
        shared_download: Option<&Permit>,
    ) -> Option<Self> {
        let tracker = probe?.held.as_ref()?;
        let pool_slots = download.slots();
        let shared_slots = shared_download.map_or(pool_slots, Permit::slots);
        tracker.add_held(provider, pool_slots, shared_slots);
        Some(Self {
            tracker: Arc::clone(tracker),
            provider,
            pool_slots,
            shared_slots,
        })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.tracker
            .sub_held(self.provider, self.pool_slots, self.shared_slots);
    }
}

pub(crate) struct Load(Arc<AtomicUsize>, Option<Arc<Notify>>);

impl Load {
    pub(crate) fn acquire(load: &Arc<AtomicUsize>) -> Self {
        load.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(load), None)
    }

    /// A connection's load; its release wakes requests waiting for an idle one.
    fn watched(load: &Arc<AtomicUsize>, changed: &Arc<Notify>) -> Self {
        load.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(load), Some(Arc::clone(changed)))
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
        if let Some(changed) = &self.1 {
            changed.notify_waiters();
        }
    }
}

/// Coordination passed into [`Pool::fetch_guarded`].
pub(crate) type BgPeerReady<'a> = &'a (dyn Fn(Option<(&Arc<Downloads>, usize)>) -> bool + Sync);

#[derive(Clone, Copy)]
pub(crate) struct FetchGuard<'a> {
    pub(crate) breaker: &'a Arc<Breaker>,
    pub(crate) force: bool,
    /// Playback stall guard paired with `defer_if_demoted` (only set when an eligible
    /// non-demoted same-priority peer can be tried before falling back here).
    pub(crate) stall: Option<(&'a Arc<StallGuard>, bool)>,
    /// Live readiness probe for deferring a blocking permit wait onto an untried,
    /// non-demoted same-priority peer that can admit the read right now.
    pub(crate) peer_ready: Option<&'a (dyn Fn() -> bool + Sync)>,
    /// Live readiness probe for deferring a background worker wait behind retired sockets
    /// onto an untried same-priority peer that can admit the read right now.
    pub(crate) bg_peer_ready: Option<BgPeerReady<'a>>,
}

enum WorkerStep {
    Worker((mpsc::Sender<Request>, Load, usize, u32)),
    Exhausted,
    Deferred,
}

/// Outcome of [`Pool::fetch_guarded`] when coordinated with a circuit [`Breaker`] and
/// playback [`StallGuard`].
pub(crate) enum Guarded {
    /// The breaker rejected the request after a download permit arrived (another probe
    /// started or the circuit tripped while waiting); the permit was released at once.
    Skipped,
    /// The provider was playback-demoted while a non-demoted same-priority peer remained
    /// untried; the caller tries those peers first and falls back here within the same
    /// priority level if they miss or fail.
    Deferred,
    /// The provider's download quota ran out while waiting for a permit or worker.
    Exhausted,
    /// Failed before acquiring a permit (admission timeout or retired pool).
    Unattempted(Failure),
    /// Acquired a breaker attempt and ran against the pool.
    Finished {
        result: Result<Option<Body>, Failure>,
        attempt: Attempt,
    },
}

enum FetchOutcome {
    Skipped,
    Deferred,
    Exhausted,
    Unattempted(Failure),
    Finished(Result<Option<Body>, Failure>, Option<Attempt>),
}

enum Acquire {
    Retired,
    Skipped,
    Deferred,
    Permits(Permit, Option<Permit>),
}

/// Tracks a stream request's remaining admission wait budget across permit and worker
/// waits. For speculative read-ahead (`demand` not yet blocking), the deadline does not
/// start until `demand` becomes blocking, and a new blocking interval after an
/// intervening demotion starts a fresh deadline.
struct AdmissionBudget<'a> {
    stream: bool,
    demand: Option<&'a Demand>,
    /// A transport retry holding a recovery probe: blocking whatever `demand` says.
    probing: bool,
    remaining: Duration,
    /// Earliest instant the current provider/retry attempt may be billed from, so a
    /// promotion that happened while this attempt was already waiting uses its recorded
    /// promotion time while a genuinely new provider attempt or retry starts fresh.
    floor: tokio::time::Instant,
    /// When the active blocking admission interval started, paired with its epoch.
    started: Option<(tokio::time::Instant, u64)>,
}

impl<'a> AdmissionBudget<'a> {
    fn new(stream: bool, demand: Option<&'a Demand>, remaining: Duration) -> Self {
        Self {
            stream,
            demand,
            probing: false,
            remaining,
            floor: tokio::time::Instant::now(),
            started: None,
        }
    }

    /// Marks the start of a new admission attempt (initial or post-transfer retry) so
    /// time spent before this attempt began is never billed against its budget.
    fn start_attempt(&mut self) {
        self.floor = tokio::time::Instant::now();
    }

    /// Current deadline for a blocking stream wait, or `None` for background / unpromoted
    /// read-ahead waits. Starts a fresh interval if `demand` was demoted and promoted
    /// again, while preserving the existing deadline when readers join without demotion.
    fn sync(&mut self) -> Option<tokio::time::Instant> {
        if !self.stream {
            return None;
        }
        // Demand epochs start at 1, so 0 marks an interval that is always blocking.
        let (epoch, since) = match self.demand.filter(|_| !self.probing) {
            Some(demand) => {
                let Some((epoch, since)) = demand.blocking_since() else {
                    self.started = None;
                    return None;
                };
                (epoch, Some(since))
            }
            None => (0, None),
        };
        let started = match self.started {
            Some((started, active)) if active == epoch => started,
            // A newer blocking interval began while this attempt waited on the old
            // deadline: its deadline runs from the promotion, not from this check.
            Some((previous, _)) => {
                since.map_or_else(tokio::time::Instant::now, |since| since.max(previous))
            }
            // If promoted while this attempt was already waiting, start from the recorded
            // promotion instant; if already blocking before this attempt began, start at
            // `self.floor` so a new provider or post-transfer retry gets a fresh budget.
            None => since.map_or_else(tokio::time::Instant::now, |since| since.max(self.floor)),
        };
        self.started = Some((started, epoch));
        Some(started + self.remaining)
    }

    /// Earlier deadline for deferring a blocking wait onto an eligible same-priority peer.
    fn peer_deadline(&self, wait: Duration) -> Option<tokio::time::Instant> {
        self.started.map(|(started, _)| started + wait)
    }

    /// The demand to watch for promotion when no deadline is active yet.
    fn watch(&self) -> Option<&'a Demand> {
        (self.stream && self.started.is_none())
            .then_some(self.demand)
            .flatten()
    }

    /// Commits elapsed time from the current admission attempt before a transfer starts.
    fn finish_attempt(&mut self) {
        // Refresh against the demand's current blocking interval before charging:
        // if demoted to read-ahead, charge nothing; if a new reader took over,
        // charge only the new blocking interval's elapsed time.
        let _ = self.sync();
        if let Some((started, _)) = self.started.take() {
            self.remaining = self.remaining.saturating_sub(started.elapsed());
        }
    }
}

impl Pool {
    /// `downloads` caps in-flight requests across every provider sharing it, while this
    /// pool also enforces its own weighted capacity and playback headroom reserve.
    pub fn new(
        endpoint: Endpoint,
        config: PoolConfig,
        downloads: Arc<Downloads>,
    ) -> Result<Self, Error> {
        if config.max_connections == 0 || config.pipeline_depth == 0 {
            return Err(Error::InvalidArgument("pool config"));
        }
        let (cap, reserve) = effective_admission(config.max_connections, config.pipeline_depth);
        let admission = Downloads::with_reserve(cap, reserve);
        let retired = endpoint.route.retired.child_token();
        let stop_warm = retired.child_token();
        Ok(Self {
            endpoint,
            config,
            admission,
            downloads,
            throttled: Arc::new(AtomicBool::new(false)),
            busy: Arc::default(),
            stream_busy: Arc::default(),
            state: Arc::default(),
            changed: Arc::default(),
            retired,
            stop_warm,
            stats: Arc::default(),
            stream_wait: STREAM_WAIT,
            weight_large: false,
            io_runtime: None,
        })
    }

    /// Creates a pool whose download budget is scoped exclusively to this pool's
    /// weighted capacity (`max_connections * pipeline_depth`) and playback headroom reserve.
    pub fn with_own_downloads(endpoint: Endpoint, config: PoolConfig) -> Result<Self, Error> {
        if config.max_connections == 0 || config.pipeline_depth == 0 {
            return Err(Error::InvalidArgument("pool config"));
        }
        let (cap, reserve) = effective_admission(config.max_connections, config.pipeline_depth);
        let admission = Downloads::with_reserve(cap, reserve);
        let downloads = Arc::clone(&admission);
        let retired = endpoint.route.retired.child_token();
        let stop_warm = retired.child_token();
        Ok(Self {
            endpoint,
            config,
            admission,
            downloads,
            throttled: Arc::new(AtomicBool::new(false)),
            busy: Arc::default(),
            stream_busy: Arc::default(),
            state: Arc::default(),
            changed: Arc::default(),
            retired,
            stop_warm,
            stats: Arc::default(),
            stream_wait: STREAM_WAIT,
            weight_large: false,
            io_runtime: None,
        })
    }

    #[allow(clippy::significant_drop_tightening)] // Hold `state` across `update_limits` and `throttled` to serialize with concurrent refusals.
    fn sync_admission(&self) {
        if !self.throttled.load(Ordering::Acquire) {
            return;
        }
        let grew = {
            let mut state = self.lock();
            let limit = self.limit(&state);
            let grew = state.update_admission(&self.admission, limit, self.config.pipeline_depth);
            if limit >= self.config.max_connections {
                state.throttle = None;
                self.throttled.store(false, Ordering::Release);
            }
            grew
        };
        if grew {
            self.admission.wake_waiters();
        }
    }

    pub(crate) fn host(&self) -> &str {
        self.endpoint.host()
    }

    pub(crate) const fn port(&self) -> u16 {
        self.endpoint.port()
    }

    pub(crate) fn set_stats(&mut self, stats: Arc<Stats>) {
        self.stats = stats;
    }

    pub(crate) fn set_slots(&mut self, slots: Arc<ProviderSlots>) {
        slots.register(&self.changed);
        self.lock().retired_tracking = RetiredTracking::Observing(slots);
    }

    pub(crate) fn displaced_handle(&self) -> DisplacedHandle {
        let own_slots = Arc::downgrade(&self.lock().own_slots);
        DisplacedHandle {
            state: Arc::downgrade(&self.state),
            changed: Arc::downgrade(&self.changed),
            retired: self.retired.clone(),
            own_slots,
        }
    }

    #[cfg(test)]
    pub(crate) const fn with_stream_wait(mut self, wait: Duration) -> Self {
        self.stream_wait = wait;
        self
    }

    /// The `weight-large` experiment: articles of 2,097,152 bytes or more take a whole
    /// connection's permits whatever the depth.
    #[must_use]
    pub const fn with_weight_large(mut self, on: bool) -> Self {
        self.weight_large = on;
        self
    }

    /// Runs this pool's NNTP connection dials and socket workers on `runtime`.
    #[must_use]
    pub fn with_io_runtime(mut self, runtime: Arc<IoRuntime>) -> Self {
        self.io_runtime = Some(runtime);
        self
    }

    pub(crate) fn set_io_runtime(&mut self, runtime: Arc<IoRuntime>) {
        if self.io_runtime.is_none() {
            self.io_runtime = Some(runtime);
        }
    }

    /// Fetches and decodes one body (message-id without angle brackets).
    pub async fn body(&self, message_id: &str) -> Result<Body, Error> {
        validate_message_id(message_id)?;
        match self.fetch(Command::Body, message_id, &Tag::UNTRACKED).await {
            Ok(body) => body.ok_or(Error::Protocol),
            Err(
                Failure::Connect(error)
                | Failure::Route(error)
                | Failure::Paused(error)
                | Failure::Request(error),
            ) => Err(error),
        }
    }

    /// Whether the provider has the article: `Ok` if so, [`Error::NotFound`] if not.
    pub async fn stat(&self, message_id: &str) -> Result<(), Error> {
        validate_message_id(message_id)?;
        match self.fetch(Command::Stat, message_id, &Tag::UNTRACKED).await {
            Ok(_) => Ok(()),
            Err(
                Failure::Connect(error)
                | Failure::Route(error)
                | Failure::Paused(error)
                | Failure::Request(error),
            ) => Err(error),
        }
    }

    /// Opens connections concurrently until `connections` (capped at the limit) are open
    /// or connecting. Best effort: failures are left to the next request.
    pub async fn prewarm(&self, connections: usize) {
        let _ = self.prewarm_inner(connections).await;
    }

    /// Like [`prewarm`](Self::prewarm), returning `true` when retired generations' sockets
    /// prevented reserving all requested warm connections.
    pub(crate) async fn prewarm_inner(&self, connections: usize) -> bool {
        let (slots, limited_by_retired) = {
            let mut state = self.lock();
            if state.closing
                || state.dial_hold
                || self.retired.is_cancelled()
                || self.stop_warm.is_cancelled()
            {
                return false;
            }
            state.workers.retain(|w| !w.tx.is_closed());
            let open = state.slots;
            let backoff = open == 0
                && state
                    .failed_at
                    .is_some_and(|at| at.elapsed() < CONNECT_BACKOFF);
            let (reserved, probe, limited_by_retired) = if backoff || state.held(open).is_some() {
                (0, None, false)
            } else {
                let cap = self.limit(&state);
                let want = connections.min(cap).saturating_sub(open);
                state.reserve_dials_checked(want, cap, Instant::now())
            };
            drop(state);
            // Wrap every reservation in a `Slot` guard synchronously before any `.await`.
            let slots: Vec<Slot> = (0..reserved)
                .map(|i| self.slot(probe.filter(|_| i == 0)))
                .collect();
            (slots, limited_by_retired)
        };
        // Dropping a new connection's load leaves it idle in the pool.
        let futures: Vec<_> = slots
            .into_iter()
            .map(|slot| self.open_with_cancel(slot, None, self.stop_warm.clone()))
            .collect();
        let mut dials = Box::pin(join_all(futures));
        tokio::select! {
            biased;
            () = &mut dials => {}
            () = self.stop_warm.cancelled() => {
                // Pre-TCP dials stop via `stop_warm`; any dial that already reached the
                // provider keeps its `Slot` alive through bounded handshake + QUIT in the
                // background while returning at once so the diagnostic gate is released.
                tokio::spawn(dials);
            }
        }
        limited_by_retired
    }

    /// Prevents further warm-up dials on a pool displaced by [`Client::replace`] and wakes
    /// any waiting warm-up task, while leaving in-flight request cascades intact.
    pub(crate) fn stop_warming(&self) {
        let _state = self.lock();
        self.stop_warm.cancel();
    }

    /// Waits for a retired generation to release a slot after [`prewarm_inner`](Self::prewarm_inner)
    /// reported that retired sockets limited warm-up. Returns `true` when another warm pass
    /// should run (including when the last retired socket already closed before this check),
    /// or `false` when already warm, closing/retired/displaced, backed off, or paused.
    pub(crate) async fn wait_for_warm_room(&self) -> bool {
        let mut changed = pin!(self.changed.notified());
        changed.as_mut().enable();
        let should_wait = {
            let mut state = self.lock();
            if state.closing || self.retired.is_cancelled() || self.stop_warm.is_cancelled() {
                return false;
            }
            state.workers.retain(|w| !w.tx.is_closed());
            let open = state.slots;
            let cap = self.limit(&state);
            let target = self.config.min_connections.min(cap);
            let backoff = open == 0
                && state
                    .failed_at
                    .is_some_and(|at| at.elapsed() < CONNECT_BACKOFF);
            if open >= target
                || backoff
                || state.held(open).is_some()
                || !state.may_dial(Instant::now())
            {
                return false;
            }
            let retired = state.retired_occupied();
            drop(state);
            open + retired >= cap
        };
        if !should_wait {
            return true;
        }
        tokio::select! {
            () = changed => !self.is_closing() && !self.stop_warm.is_cancelled(),
            () = self.retired.cancelled() => false,
            () = self.stop_warm.cancelled() => false,
        }
    }

    /// Ends every connection now, abandoning the requests on them.
    pub fn abort(&self) {
        let mut state = self.lock();
        let mut workers = std::mem::take(&mut state.workers);
        workers.append(&mut state.lent);
        drop(state);
        for worker in workers {
            worker.task.abort();
        }
    }

    /// Lets go of every connection: each says QUIT once its requests are answered.
    pub(crate) fn close(&self) {
        let mut state = self.lock();
        state.closing = true;
        state.workers.clear();
        state.lent.clear();
        drop(state);
        self.changed.notify_waiters();
    }

    /// [`close`](Self::close), stops connects still resolving, connecting or negotiating
    /// with a proxy, and moves any open/connecting slots into the provider's shared
    /// retired counter so replacement pools respect the connection limit until QUIT ends.
    pub(crate) fn retire(&self) {
        retire_state(&mut self.lock());
        self.changed.notify_waiters();
        self.retired.cancel();
    }

    /// Closed: it takes no new requests.
    pub(crate) fn is_closing(&self) -> bool {
        self.retired.is_cancelled() || self.lock().closing
    }

    /// Why the last connect failed while none was open; `None` once one opens.
    #[must_use]
    pub fn connect_error(&self) -> Option<Arc<str>> {
        self.lock().connect_error.clone()
    }

    /// Why new connects wait, while they do.
    #[must_use]
    pub fn paused(&self) -> Option<Paused> {
        self.lock().pause.as_ref().map(|pause| Paused {
            kind: pause.kind,
            retry_in: pause.until.saturating_duration_since(Instant::now()),
            reason: Arc::clone(&pause.reason),
        })
    }

    /// A pause ended and its probe is not yet sent. The probe goes first on its level,
    /// or a peer serving every request keeps it from ever being sent.
    pub(crate) fn probe_due(&self) -> bool {
        self.lock().probe_due(Instant::now())
    }

    /// Whether background work cannot dispatch on this pool because retired generations
    /// occupy its slots (including when the last remaining slot is reserved for playback
    /// headroom).
    pub(crate) fn waiting_on_retired(&self) -> bool {
        let state = self.lock();
        if state.retired_occupied() == 0 {
            return false;
        }
        let limit = self.limit(&state);
        let room = limit.saturating_sub(state.total_occupied());
        let (live, idle) = state.writable_counts();
        drop(state);
        let hold_headroom = State::hold_background_headroom(limit, idle, room);
        let usable_live = if hold_headroom { live - idle } else { live };
        let can_dial = room > 0 && !hold_headroom;
        usable_live == 0 && !can_dial
    }

    /// Whether a background request of `size` bytes can acquire a permit right now on
    /// both budgets and is not blocked behind retired generations' sockets.
    pub(crate) fn background_ready(&self, size: Option<u32>) -> bool {
        self.background_ready_for(size, None)
    }

    /// Like [`background_ready`](Self::background_ready), counting a caller's own held
    /// permit on `held_shared` as available when this pool shares that same budget.
    pub(crate) fn background_ready_for(
        &self,
        size: Option<u32>,
        held_shared: Option<(&Arc<Downloads>, usize)>,
    ) -> bool {
        self.sync_admission();
        let weight = self.weight(size);
        if !self.admission.can_acquire(Lane::Background, weight) {
            return false;
        }
        if !Arc::ptr_eq(&self.admission, &self.downloads) {
            let released = held_shared
                .filter(|(budget, _)| Arc::ptr_eq(&self.downloads, budget))
                .map_or(0, |(_, slots)| slots);
            if !self
                .downloads
                .can_acquire_with_held(Lane::Background, weight, released)
            {
                return false;
            }
        }
        !self.waiting_on_retired()
    }

    /// Whether requests skip this provider: new connects wait and none is open.
    pub(crate) fn blocked(&self) -> bool {
        let state = self.lock();
        !state.may_dial(Instant::now()) && state.writable().next().is_none()
    }

    /// Tries a login now, as the next probe of a paused provider would, and ends the
    /// pause when it works. Joins a probe or retry already running rather than send
    /// another. `Ok` once a connection is open; else why none could be.
    pub async fn retry(&self) -> Result<(), Arc<str>> {
        enum Action {
            Dial(Slot),
            Wait,
            WaitRecovery(tokio::time::Instant),
            WaitRetiredSlot,
        }
        let mut joined = false;
        let mut slot_deadline: Option<tokio::time::Instant> = None;
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let action = {
                let mut state = self.lock();
                if state.closing || self.retired.is_cancelled() {
                    return Err("The provider settings changed; try again.".into());
                }
                state.workers.retain(|w| !w.tx.is_closed());
                if state.writable().next().is_some() {
                    return Ok(());
                }
                let now = Instant::now();
                let recovery = state.recovery(now).copied();
                let probing = state.pause.as_ref().is_some_and(|p| p.probing.is_some())
                    || recovery.is_some_and(|r| r.probing.is_some());
                let full = state.slots >= self.config.max_connections;
                // Join an ordinary login when full. Keep waiting for it even
                // if an unrelated draining socket frees a slot first.
                let joining =
                    probing || state.retrying > 0 || (state.connecting > 0 && (full || joined));
                if joined && !joining {
                    // The login this joined ended without opening a connection.
                    return Err(state.connect_error.clone().unwrap_or_else(|| {
                        if recovery.is_some_and(|r| r.refused) {
                            "The provider is still releasing a closed connection; try again shortly."
                                .into()
                        } else {
                            "The provider could not be reached.".into()
                        }
                    }));
                }
                if joining {
                    joined = true;
                    Action::Wait
                } else if full || state.dial_hold {
                    Action::Wait
                } else if let Some(wait_until) = recovery
                    .filter(|r| r.refused && now < r.next_at)
                    .map(|r| r.next_at.min(r.until))
                {
                    let left = wait_until.saturating_duration_since(now);
                    Action::WaitRecovery(tokio::time::Instant::now() + left)
                } else {
                    let reservation = state.reserve_retry(self.config.max_connections, now);
                    let retired_full = state.total_occupied() >= self.config.max_connections;
                    drop(state);
                    match reservation {
                        Some(reservation) => Action::Dial(self.slot(reservation.probe)),
                        None if retired_full => Action::WaitRetiredSlot,
                        None => Action::Wait,
                    }
                }
            };
            let slot = match action {
                Action::Dial(slot) => slot,
                Action::WaitRecovery(until) => {
                    tokio::select! {
                        () = changed => {},
                        () = self.retired.cancelled() => {},
                        () = tokio::time::sleep_until(until) => {},
                    }
                    continue;
                }
                Action::Wait => {
                    tokio::select! {
                        () = changed => {},
                        () = self.retired.cancelled() => {},
                    }
                    continue;
                }
                Action::WaitRetiredSlot => {
                    let wait = async {
                        tokio::select! {
                            () = changed => {},
                            () = self.retired.cancelled() => {},
                        }
                    };
                    let until = *slot_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + RETRY_SLOT_WAIT.min(self.endpoint.timeout())
                    });
                    if tokio::time::timeout_at(until, wait).await.is_err() {
                        return Err(
                            "The provider's previous connections are still closing; try again."
                                .into(),
                        );
                    }
                    continue;
                }
            };
            let _retrying = Retrying(self);
            return match self.open(slot, None).await {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err(self
                    .connect_error()
                    .unwrap_or_else(|| "The provider refused the connection.".into())),
                Err(
                    Failure::Connect(error)
                    | Failure::Route(error)
                    | Failure::Paused(error)
                    | Failure::Request(error),
                ) => Err(error.connect_problem().into()),
            };
        }
    }

    /// Ends a pause now, so the next connect is its probe.
    #[cfg(test)]
    pub(crate) fn lapse_pause(&self) {
        if let Some(pause) = &mut self.lock().pause {
            pause.until = Instant::now();
        }
    }

    pub(crate) fn occupied(&self) -> usize {
        self.lock().slots
    }

    pub(crate) const fn max_connections(&self) -> usize {
        self.config.max_connections
    }

    pub(crate) const fn min_connections(&self) -> usize {
        self.config.min_connections
    }

    /// Whether the endpoint's [`Usage`](crate::Usage) reached its cap.
    #[must_use]
    pub fn exhausted(&self) -> bool {
        self.endpoint.usage().is_some_and(|u| u.exhausted())
    }

    pub(crate) const fn pipeline_depth(&self) -> usize {
        self.config.pipeline_depth
    }

    /// Download slots one request holds: one per started MB of article, up to the pipeline
    /// depth, so large articles keep about one connection's worth of bytes in flight each
    /// (a seek then waits behind less) while small ones still pipeline.
    fn weight(&self, size: Option<u32>) -> usize {
        const UNIT: u32 = 1_000_000;
        size.map_or(1, |size| {
            if self.weight_large && size >= LARGE_ARTICLE {
                return self.config.pipeline_depth;
            }
            (size.div_ceil(UNIT) as usize).clamp(1, self.config.pipeline_depth)
        })
    }

    /// Admission weight for read-ahead requests. While a reader is still in its initial
    /// open-ended ramp, hold wire depth to 1 per connection on pools with >8 connections
    /// (and depth 2 on smaller pools) so aborted short seeks drain at most one body per
    /// socket instead of a full pipeline.
    fn readahead_weight(&self, size: Option<u32>, ramping: bool) -> usize {
        const RAMP_DEPTH_ONE_MIN_CONNS: usize = 9;
        let base = self.weight(size);
        if !ramping {
            return base;
        }
        let target_depth = if self.config.max_connections >= RAMP_DEPTH_ONE_MIN_CONNS {
            1
        } else {
            2.min(self.config.pipeline_depth).max(1)
        };
        let depth_weight = self.config.pipeline_depth.div_ceil(target_depth);
        base.max(depth_weight)
    }

    /// Whether a playback request of `size` bytes on `lane` would get a permit and an
    /// idle or new connection other than `avoid`. A snapshot, not a reservation.
    pub(crate) fn stream_ready(
        &self,
        lane: Lane,
        size: Option<u32>,
        avoid: Option<u32>,
        ramping: bool,
    ) -> bool {
        self.sync_admission();
        let base_weight = self.weight(size);
        let admission_weight = if lane == Lane::ReadAhead {
            self.readahead_weight(size, ramping)
        } else {
            base_weight
        };
        if !self.admission.can_acquire(lane, admission_weight) {
            return false;
        }
        if !Arc::ptr_eq(&self.admission, &self.downloads)
            && !self.downloads.can_acquire(lane, base_weight)
        {
            return false;
        }
        let state = self.lock();
        if state.closing {
            return false;
        }
        let idle = state.workers.iter().any(|w| {
            w.is_writable() && avoid != Some(w.link.id) && w.load.load(Ordering::Relaxed) == 0
        });
        let spare = !idle && {
            let open = state.slots;
            let backed_off = open == 0
                && state
                    .failed_at
                    .is_some_and(|at| at.elapsed() < CONNECT_BACKOFF);
            state.total_occupied() < self.limit(&state)
                && !backed_off
                && state.held(open).is_none()
                && state.may_dial(Instant::now())
        };
        drop(state);
        idle || spare
    }

    /// Dispatch a single speculative BODY. No connects, reservations for a
    /// future worker, pipeline fallback, retry or waiting for permits.
    pub(crate) fn try_early_body(
        &self,
        message_id: &str,
        tag: Tag,
        silence: Duration,
        shared_headroom: usize,
    ) -> Option<tokio::sync::oneshot::Receiver<Reply>> {
        let avoided = tag.hedge?.connection?;
        let probe = tag.probe.as_ref()?;
        let weight = self.weight(Some(probe.size));
        self.sync_admission();
        let state = self.lock();
        if self.retired.is_cancelled()
            || state.closing
            || state.pause.is_some()
            || state.early.load(Ordering::Relaxed) != 0
            || !state.fresh_waiters.is_empty()
            || self.limit(&state) < 3
            || self.exhausted()
            || !state.workers.iter().any(|w| {
                w.link.id == avoided
                    && w.load.load(Ordering::Relaxed) != 0
                    && w.link.is_suspected_stalled(silence)
            })
        {
            return None;
        }
        let mut idle = state.workers.iter().filter(|w| {
            w.link.id != avoided && w.is_writable() && w.load.load(Ordering::Relaxed) == 0
        });
        let worker = idle.next()?;
        // Leave one idle worker for a head, including one arriving just after us.
        idle.next()?;
        let slot = worker.tx.try_reserve().ok()?;
        let download = self
            .admission
            .try_spare(weight, self.config.pipeline_depth)?;
        let shared = if Arc::ptr_eq(&self.admission, &self.downloads) {
            None
        } else {
            Some(self.downloads.try_spare(weight, shared_headroom)?)
        };
        let connection = worker.link.id;
        let ticket = Ticket {
            _held: Held::count(Some(probe), tag.provider, &download, shared.as_ref()),
            _stream_busy: Some(Load::acquire(&self.stream_busy)),
            _shared_download: shared,
            _download: download,
            _load: Load::watched(&worker.load, &self.changed),
            _busy: Load::acquire(&self.busy),
            _early: Some(Load::acquire(&state.early)),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        probe.record(infinidysk_core::trace::Event::Hedge {
            segment: probe.segment,
        });
        tag.step(Step::Permitted {
            provider: tag.provider,
        });
        tag.step(Step::Connected {
            provider: tag.provider,
            ahead: 0,
            connection,
        });
        slot.send(Request {
            command: Command::Body,
            message_id: message_id.to_owned(),
            reply: Some(tx),
            tag,
            started: Instant::now(),
            recorded: false,
            ticket: Some(ticket),
            diag: None,
            sent: None,
        });
        drop(state);
        Some(rx)
    }

    /// Download permits not in use on this pool (bounded by both per-pool admission and
    /// shared budget).
    pub(crate) fn free_permits(&self) -> usize {
        self.sync_admission();
        if Arc::ptr_eq(&self.admission, &self.downloads) {
            self.admission.available_permits()
        } else {
            self.admission
                .available_permits()
                .min(self.downloads.available_permits())
        }
    }

    /// Download permits in all on this pool (bounded by both per-pool admission and
    /// shared budget).
    pub(crate) fn total_permits(&self) -> usize {
        self.sync_admission();
        if Arc::ptr_eq(&self.admission, &self.downloads) {
            self.admission.total_permits()
        } else {
            self.admission
                .total_permits()
                .min(self.downloads.total_permits())
        }
    }

    /// Per-pool admission budget.
    pub(crate) const fn admission(&self) -> &Arc<Downloads> {
        &self.admission
    }

    /// The budget this pool shares with the others.
    pub(crate) const fn downloads(&self) -> &Arc<Downloads> {
        &self.downloads
    }

    /// `(background_free, can_admit_background_1, background_total)` on this pool's own
    /// admission budget, after syncing any elapsed throttle regrowth.
    pub(crate) fn own_background_snapshot(&self) -> (usize, bool, usize) {
        self.sync_admission();
        self.admission.background_snapshot()
    }

    /// Slots free for background work on this pool (bounded by both per-pool reserve and
    /// shared budget).
    pub(crate) fn background_free_permits(&self) -> usize {
        self.sync_admission();
        if Arc::ptr_eq(&self.admission, &self.downloads) {
            self.admission.background_available_permits()
        } else {
            self.admission
                .background_available_permits()
                .min(self.downloads.background_available_permits())
        }
    }

    /// Total slots usable by background work on this pool.
    pub(crate) fn background_total_permits(&self) -> usize {
        self.sync_admission();
        if Arc::ptr_eq(&self.admission, &self.downloads) {
            self.admission.background_total_permits()
        } else {
            self.admission
                .background_total_permits()
                .min(self.downloads.background_total_permits())
        }
    }

    /// In-flight requests per mille of capacity.
    pub(crate) fn busy_permille(&self) -> usize {
        let capacity = self.config.max_connections * self.config.pipeline_depth;
        self.busy().saturating_mul(1000) / capacity
    }

    /// Playback requests connecting or in flight per mille of capacity.
    pub(crate) fn stream_busy_permille(&self) -> usize {
        let capacity = self.config.max_connections * self.config.pipeline_depth;
        self.stream_busy().saturating_mul(1000) / capacity
    }

    /// Requests in flight or queued on a connection.
    pub(crate) fn busy(&self) -> usize {
        self.busy.load(Ordering::Relaxed)
    }

    /// Playback requests connecting, queued, or in flight on this pool.
    pub(crate) fn stream_busy(&self) -> usize {
        self.stream_busy.load(Ordering::Relaxed)
    }

    /// Open connections, closing ones included.
    pub(crate) fn live(&self) -> usize {
        self.lock().open_sockets()
    }

    /// Open connections out of dispatch that are saying QUIT or closing.
    #[cfg(test)]
    pub(crate) fn closing_sockets(&self) -> usize {
        self.lock().closing_sockets
    }

    /// Who owns this pool's slots, for a caller that must see them close after the
    /// pool itself is gone (a retired route generation).
    pub(crate) fn ownership(&self) -> Ownership {
        Ownership(Arc::downgrade(&self.state))
    }

    /// Connection tasks taking requests, and how many of them have none.
    pub(crate) fn connections(&self) -> (usize, usize) {
        let state = self.lock();
        let open = state.workers.iter().filter(|w| !w.tx.is_closed());
        let idle = open
            .clone()
            .filter(|w| w.load.load(Ordering::Relaxed) == 0)
            .count();
        let open = open.count();
        drop(state);
        (open, idle)
    }

    /// Whether a connection ever opened, and why the last connect failed while none was
    /// open (cleared when one opens).
    pub(crate) fn connect_status(&self) -> (bool, Option<Arc<str>>) {
        let state = self.lock();
        (state.connected, state.connect_error.clone())
    }

    /// Open connections, and connects in progress.
    pub(crate) fn links(&self) -> (Vec<ConnectionStats>, usize) {
        let state = self.lock();
        let links = state
            .workers
            .iter()
            .filter(|w| !w.tx.is_closed())
            .map(|w| w.link.view(w.load.load(Ordering::Relaxed)))
            .collect();
        let connecting = state.connecting;
        drop(state);
        (links, connecting)
    }

    /// [`body`](Self::body) or [`stat`](Self::stat) for a validated message-id.
    pub(crate) async fn fetch(
        &self,
        command: Command,
        message_id: &str,
        tag: &Tag,
    ) -> Result<Option<Body>, Failure> {
        match self.fetch_inner(command, message_id, tag, None).await {
            FetchOutcome::Unattempted(failure) => Err(failure),
            FetchOutcome::Skipped | FetchOutcome::Deferred => {
                Err(Failure::Request(Error::Unavailable))
            }
            FetchOutcome::Exhausted => Err(Failure::Request(Error::QuotaExhausted)),
            FetchOutcome::Finished(result, _) => result,
        }
    }

    /// Like [`fetch`](Self::fetch), reserving the circuit-breaker [`Attempt`] and any
    /// playback [`StallAttempt`] only after a download permit is acquired so queued
    /// read-ahead never holds a recovery probe.
    pub(crate) async fn fetch_guarded(
        &self,
        command: Command,
        message_id: &str,
        tag: &Tag,
        guard: FetchGuard<'_>,
    ) -> Guarded {
        match self
            .fetch_inner(command, message_id, tag, Some(guard))
            .await
        {
            FetchOutcome::Skipped => Guarded::Skipped,
            FetchOutcome::Deferred => Guarded::Deferred,
            FetchOutcome::Exhausted => Guarded::Exhausted,
            FetchOutcome::Unattempted(failure) => Guarded::Unattempted(failure),
            FetchOutcome::Finished(result, attempt) => Guarded::Finished {
                result,
                attempt: attempt.expect("breaker was passed so attempt was reserved"),
            },
        }
    }

    #[allow(clippy::significant_drop_tightening)] // False positive: the permit moves into the ticket.
    async fn fetch_inner(
        &self,
        command: Command,
        message_id: &str,
        tag: &Tag,
        guard: Option<FetchGuard<'_>>,
    ) -> FetchOutcome {
        let (mut failed, mut unanswered) = (0, 0);
        let provider = tag.provider;
        let stream = tag.workload == Workload::Stream;
        // Shared by retries; only blocking admission waits spend it, not transfers.
        let mut budget = AdmissionBudget::new(stream, tag.demand.as_ref(), self.stream_wait);
        // Reserved once after the first permit and kept across transport retries.
        let mut attempt = None;
        let mut stall_attempt: Option<StallAttempt> = None;
        loop {
            // Reserved before admission, so a spent run takes no permit or connection.
            let mut charge = None;
            if let Some(run) = &tag.run {
                let Some(reserved) = run.reserve().await else {
                    let spent = Failure::Request(Error::BudgetSpent);
                    return match attempt {
                        Some(attempt) => FetchOutcome::Finished(Err(spent), Some(attempt)),
                        None => FetchOutcome::Unattempted(spent),
                    };
                };
                charge = Some(reserved);
            }
            budget.start_attempt();
            let size = tag.probe.as_ref().map(|probe| probe.size);
            let weight = self.weight(size);
            let readahead_weight = self.readahead_weight(size, tag.ramping);
            // A transport retry holding an active recovery probe runs in the blocking
            // lane so it finishes promptly instead of holding the probe in read-ahead.
            let probing_retry = attempt.as_ref().is_some_and(Attempt::is_probe)
                || stall_attempt.as_ref().is_some_and(StallAttempt::is_probe);
            // Its playback deadline covers the permit and worker waits as one interval;
            // a background probe keeps waiting in its own lane.
            budget.probing = probing_retry;
            let fresh = tag.hedge.map(|hedge| {
                let wait_limit = if hedge.connection.is_some() {
                    FRESH_FALLBACK_WAIT
                } else {
                    FRESH_IDLE_WAIT
                }
                .min(self.endpoint.timeout() / 2);
                Fresh {
                    avoid: hedge.connection,
                    fallback_at: tokio::time::Instant::now() + wait_limit,
                }
            });
            let permit_request = if !stream {
                downloads::Request::Background
            } else if fresh.is_some() || probing_retry {
                downloads::Request::Blocking
            } else if let Some(demand) = &tag.demand {
                downloads::Request::Stream(demand)
            } else {
                downloads::Request::Blocking
            };
            // Keep the reservation alive across pre-wait, permit acquisition and worker
            // selection so regular requests yield the last idle socket to this hedge.
            let fresh_guard = fresh.map(|fresh| FreshWaiter::enter(self, fresh.avoid));
            // Fresh hedges wait for an idle/spare socket (or their short fallback
            // window) before taking a global download permit, so they never starve
            // active streams while waiting.
            if let Some(fresh) = fresh
                && let Err(failure) = self.wait_fresh_ready(fresh, budget.sync()).await
            {
                return match attempt {
                    Some(attempt) => FetchOutcome::Finished(Err(failure), Some(attempt)),
                    None => FetchOutcome::Unattempted(failure),
                };
            }
            self.sync_admission();
            let watch_breaker = guard
                .filter(|g| !g.force && !attempt.as_ref().is_some_and(Attempt::is_probe))
                .map(|g| g.breaker);
            let not_probing = !attempt.as_ref().is_some_and(Attempt::is_probe)
                && !stall_attempt.as_ref().is_some_and(StallAttempt::is_probe);
            let watch_stall = guard
                .and_then(|g| g.stall)
                .filter(|&(_, defer)| defer && not_probing)
                .map(|(s, _)| s);
            let peer_ready = guard.and_then(|g| g.peer_ready).filter(|_| not_probing);
            // A route change, circuit trip, or playback demotion wakes waiters parked in
            // admission so they move immediately onto healthy peers without holding permits.
            let waiting = Waiting::enter(tag.probe.as_ref(), provider);
            let acquire = async {
                tokio::select! {
                    biased;
                    () = self.retired.cancelled() => Acquire::Retired,
                    () = async {
                        match watch_breaker {
                            Some(breaker) => wait_until_skipped(breaker).await,
                            None => std::future::pending().await,
                        }
                    } => Acquire::Skipped,
                    () = async {
                        match watch_stall {
                            Some(stall) => wait_until_deferred(stall).await,
                            None => std::future::pending().await,
                        }
                    } => Acquire::Deferred,
                    permits = async {
                        let pool_permit = self
                            .admission
                            .acquire_weighted(permit_request, weight, readahead_weight)
                            .await?;
                        let shared_permit = if Arc::ptr_eq(&self.admission, &self.downloads) {
                            None
                        } else {
                            Some(self.downloads.acquire(permit_request, weight).await?)
                        };
                        Some((pool_permit, shared_permit))
                    } => match permits {
                        Some((pool_permit, shared_permit)) => {
                            Acquire::Permits(pool_permit, shared_permit)
                        }
                        None => Acquire::Retired,
                    },
                }
            };
            tokio::pin!(acquire);
            let mut peer_check: Option<tokio::time::Instant> = None;
            let (download, shared_download) = loop {
                let got = if let Some(deadline) = budget.sync() {
                    let peer_deadline = peer_ready
                        .and_then(|_| budget.peer_deadline(PEER_PERMIT_WAIT))
                        .map(|base| peer_check.map_or(base, |next| next.max(base)))
                        .filter(|&peer| peer < deadline);
                    let until = peer_deadline.unwrap_or(deadline);
                    if let Ok(outcome) = tokio::time::timeout_at(until, &mut acquire).await {
                        outcome
                    } else {
                        let Some(current) = budget.sync() else {
                            // Demoted to read-ahead while waiting.
                            peer_check = None;
                            continue;
                        };
                        let now = tokio::time::Instant::now();
                        if now >= current {
                            return match attempt {
                                Some(attempt) => FetchOutcome::Finished(
                                    Err(Failure::Request(Error::Unavailable)),
                                    Some(attempt),
                                ),
                                None => {
                                    FetchOutcome::Unattempted(Failure::Request(Error::Unavailable))
                                }
                            };
                        }
                        if let Some(check_ready) = peer_ready
                            && let Some(base) = budget.peer_deadline(PEER_PERMIT_WAIT)
                            && now >= peer_check.map_or(base, |next| next.max(base))
                        {
                            if check_ready() {
                                return FetchOutcome::Deferred;
                            }
                            peer_check = Some(now + PEER_PERMIT_WAIT);
                        }
                        // Re-promoted into a newer blocking interval, or every peer is also full.
                        continue;
                    }
                } else if let Some(demand) = budget.watch() {
                    peer_check = None;
                    tokio::select! {
                        biased;
                        outcome = &mut acquire => outcome,
                        () = demand.wait_blocking() => continue,
                    }
                } else {
                    acquire.await
                };
                match got {
                    Acquire::Permits(download, shared_download) => {
                        break (download, shared_download);
                    }
                    Acquire::Skipped => return FetchOutcome::Skipped,
                    Acquire::Deferred => return FetchOutcome::Deferred,
                    Acquire::Retired => {
                        return match attempt {
                            Some(attempt) => FetchOutcome::Finished(
                                Err(Failure::Request(Error::Closed)),
                                Some(attempt),
                            ),
                            None => FetchOutcome::Unattempted(Failure::Request(Error::Closed)),
                        };
                    }
                }
            };
            if self.exhausted() {
                return FetchOutcome::Exhausted;
            }
            if let (None, Some(guard)) = (&attempt, guard) {
                let Some(reserved) = guard.breaker.attempt(guard.force) else {
                    return FetchOutcome::Skipped;
                };
                attempt = Some(reserved);
            }
            if let (None, Some((stall, defer))) = (&stall_attempt, guard.and_then(|g| g.stall)) {
                let allow_demoted = !defer || attempt.as_ref().is_some_and(Attempt::is_probe);
                let Some(reserved) = stall.attempt(allow_demoted) else {
                    return FetchOutcome::Deferred;
                };
                stall_attempt = Some(reserved);
            }
            let held = Held::count(
                tag.probe.as_ref(),
                provider,
                &download,
                shared_download.as_ref(),
            );
            drop(waiting);
            tag.step(Step::Permitted { provider });
            let stream_busy = stream.then(|| Load::acquire(&self.stream_busy));
            let bg_peer_ready = guard.and_then(|g| g.bg_peer_ready);
            let held_shared = shared_download
                .as_ref()
                .unwrap_or(&download)
                .budget_and_slots();
            let (tx, load, ahead, connection) = match self
                .worker_with_budget(
                    stream,
                    fresh,
                    &mut budget,
                    attempt.as_ref(),
                    tag.stats.as_ref(),
                    bg_peer_ready,
                    held_shared,
                )
                .await
            {
                Ok(WorkerStep::Worker(worker)) => worker,
                Ok(WorkerStep::Exhausted) => return FetchOutcome::Exhausted,
                Ok(WorkerStep::Deferred) => return FetchOutcome::Deferred,
                Err(failure) => return FetchOutcome::Finished(Err(failure), attempt),
            };
            drop(fresh_guard);
            budget.finish_attempt();
            tag.step(Step::Connected {
                provider,
                ahead: u16::try_from(ahead).unwrap_or(u16::MAX),
                connection,
            });
            let ticket = Ticket {
                _early: None,
                _held: held,
                _stream_busy: stream_busy,
                _shared_download: shared_download,
                _download: download,
                _load: load,
                _busy: Load::acquire(&self.busy),
            };
            let request = Request {
                command,
                message_id: message_id.to_owned(),
                reply: None,
                tag: Tag {
                    attempt: attempt.clone().or_else(|| tag.attempt.clone()),
                    stall: stall_attempt.clone().or_else(|| tag.stall.clone()),
                    ..tag.clone()
                },
                started: Instant::now(),
                recorded: false,
                ticket: Some(ticket),
                diag: None,
                sent: None,
            };
            if let Some(charge) = &mut charge {
                charge.send();
            }
            let reply = dispatch(&tx, request).await;
            if let Some(charge) = charge {
                charge.settle(reply.as_ref());
            }
            let final_result = match reply {
                // Playback fails over to the next provider rather than wait out another stall.
                Some(Err(Error::Timeout)) if stream => Err(Failure::Request(Error::Timeout)),
                // A 400 ends the session (RFC 3977 §3.2.1); the server closes after it. A
                // wrong article retires a connection out of step; another one answers.
                Some(Err(
                    Error::Closed
                    | Error::Io(_)
                    | Error::Timeout
                    | Error::WrongArticle
                    | Error::Status { code: 400, .. },
                )) if failed < MAX_RETRIES => {
                    failed += 1;
                    continue;
                }
                Some(result) => result.map_err(Failure::Request),
                None if unanswered < MAX_UNANSWERED => {
                    unanswered += 1;
                    continue;
                }
                None => Err(Failure::Request(Error::Closed)),
            };
            return FetchOutcome::Finished(final_result, attempt);
        }
    }

    /// Waits (without holding a download permit) until an idle or spare non-avoided
    /// socket is available for a `fresh` hedge, or until `fresh.fallback_at` elapses so
    /// the hedge can pipeline on a healthy fallback socket. If no healthy fallback exists
    /// (including when a peer handshake hangs past `PEER_CONNECT_PATIENCE`), fails as
    /// [`Error::Unavailable`] so the client can try the next provider.
    async fn wait_fresh_ready(
        &self,
        fresh: Fresh,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), Failure> {
        let mut peer_wait_since: Option<tokio::time::Instant> = None;
        let peer_patience = PEER_CONNECT_PATIENCE.min(self.endpoint.timeout() / 2);
        let stall_age = STALL_SUSPECT_AGE
            .min(self.endpoint.timeout() / 2)
            .max(Duration::from_millis(1));
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let now = tokio::time::Instant::now();
            let peer_expired = peer_wait_since.is_some_and(|since| now >= since + peer_patience);
            let (held, peer_wake) = {
                let mut state = self.lock();
                if state.closing || self.retired.is_cancelled() {
                    return Err(Failure::Request(Error::Closed));
                }
                state.workers.retain(|w| !w.tx.is_closed());
                let open = state.slots;
                let limit = self.limit(&state);
                let held = state.held(open);
                let dial = state.may_dial(Instant::now());
                let spare = state.total_occupied() < limit && held.is_none() && dial;
                let idle = state
                    .writable()
                    .any(|w| w.load.load(Ordering::Relaxed) == 0 && fresh.avoid != Some(w.link.id));
                if idle || spare {
                    return Ok(());
                }
                if deadline.is_some_and(|d| now >= d) {
                    return Err(Failure::Request(Error::Unavailable));
                }
                let n = state.writable().count();
                if !dial && n == 0 {
                    return Err(Failure::Paused(Error::Unavailable));
                }
                if open == 0
                    && state
                        .failed_at
                        .is_some_and(|at| at.elapsed() < CONNECT_BACKOFF)
                {
                    return Err(if state.route_failed {
                        Failure::Route(Error::Unavailable)
                    } else {
                        Failure::Connect(Error::Unavailable)
                    });
                }
                let has_fallback = state
                    .workers
                    .iter()
                    .any(|w| fresh_fallback_candidate(w, n, fresh.avoid, stall_age));
                if now >= fresh.fallback_at && has_fallback {
                    return Ok(());
                }
                // Tired of a hanging peer connect with no healthy socket to fall back
                // on: fail over now, even before the fallback timer.
                if !has_fallback
                    && (peer_expired || (now >= fresh.fallback_at && state.connecting == 0))
                {
                    return Err(Failure::Request(Error::Unavailable));
                }
                let peer_wake = if state.connecting > 0 && !peer_expired {
                    let since = *peer_wait_since.get_or_insert(now);
                    Some(since + peer_patience)
                } else {
                    None
                };
                drop(state);
                (held, peer_wake)
            };
            let wake = [
                (now < fresh.fallback_at).then_some(fresh.fallback_at),
                peer_wake,
                held.map(crate::sim::deadline),
                deadline,
            ]
            .into_iter()
            .flatten()
            .min();
            let changed = async {
                tokio::select! {
                    () = changed => {},
                    () = self.retired.cancelled() => {},
                }
            };
            if let Some(until) = wake {
                let _ = tokio::time::timeout_at(until, changed).await;
            } else {
                changed.await;
            }
        }
    }

    /// An idle connection, else a new one while the limit allows, else the least loaded;
    /// with the requests already on it and its id. A `stream` request that tires of a
    /// connect (its own or a peer's) pipelines on a live connection instead. A `fresh`
    /// request prefers an idle non-avoided connection and falls back to the least-loaded
    /// healthy non-avoided socket once `fresh.fallback_at` elapses, never pipelining onto
    /// a suspected-stalled socket or onto the sole busy socket when `avoid` is unknown;
    /// with no such socket, it fails over once it tires of a connect.
    /// For limits of four or more, background work leaves one idle or unopened slot for
    /// playback and waits for pending connections before pipelining.
    /// Past the admission `deadline` it fails as [`Error::Unavailable`], except that a
    /// cold connect it started itself runs on, so a hung provider is blamed for it.
    #[cfg(test)]
    async fn worker(
        &self,
        stream: bool,
        fresh: Option<Fresh>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(mpsc::Sender<Request>, Load, usize, u32), Failure> {
        let mut budget = match deadline {
            Some(deadline) => {
                let now = tokio::time::Instant::now();
                AdmissionBudget {
                    stream: true,
                    demand: None,
                    probing: false,
                    remaining: deadline.saturating_duration_since(now),
                    floor: now,
                    started: Some((now, 0)),
                }
            }
            None => AdmissionBudget::new(false, None, Duration::ZERO),
        };
        match self
            .worker_with_budget(stream, fresh, &mut budget, None, None, None, None)
            .await?
        {
            WorkerStep::Worker(worker) => Ok(worker),
            WorkerStep::Exhausted | WorkerStep::Deferred => {
                Err(Failure::Request(Error::Unavailable))
            }
        }
    }

    #[allow(clippy::too_many_arguments)] // Private helper threading per-attempt state without allocating a wrapper struct.
    async fn worker_with_budget(
        &self,
        stream: bool,
        fresh: Option<Fresh>,
        budget: &mut AdmissionBudget<'_>,
        attempt: Option<&Attempt>,
        stats: Option<&Arc<Stats>>,
        bg_peer_ready: Option<BgPeerReady<'_>>,
        held_shared: Option<(&Arc<Downloads>, usize)>,
    ) -> Result<WorkerStep, Failure> {
        let (mut impatient, mut first) = (false, true);
        let mut peer_wait_since: Option<tokio::time::Instant> = None;
        let peer_patience = PEER_CONNECT_PATIENCE.min(self.endpoint.timeout() / 2);
        let stall_age = STALL_SUSPECT_AGE
            .min(self.endpoint.timeout() / 2)
            .max(Duration::from_millis(1));
        let is_fresh = fresh.is_some();
        let avoid_connection = fresh.and_then(|f| f.avoid);
        loop {
            if self.exhausted() {
                return Ok(WorkerStep::Exhausted);
            }
            let deadline = budget.sync();
            let now = tokio::time::Instant::now();
            // A spent budget still takes a connection that is free right away.
            if !std::mem::take(&mut first) && deadline.is_some_and(|deadline| now >= deadline) {
                return Err(Failure::Request(Error::Unavailable));
            }
            if peer_wait_since.is_some_and(|since| now >= since + peer_patience) {
                impatient = true;
            }
            let fallback_armed = fresh.is_some_and(|f| now >= f.fallback_at);
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let (reserved, live, usable_live, rerun, defer_bg, held, peer_wake) = {
                let mut state = self.lock();
                if state.closing || self.retired.is_cancelled() {
                    return Err(Failure::Request(Error::Closed));
                }
                state.workers.retain(|w| !w.tx.is_closed());
                let open = state.slots;
                let limit = self.limit(&state);
                let room = limit.saturating_sub(state.total_occupied());
                let held = state.held(open);
                let now_std = Instant::now();
                let dial = state.may_dial(now_std);
                let (writable, idle_count) = state.writable_counts();
                let hold_headroom =
                    !stream && State::hold_background_headroom(limit, idle_count, room);
                let spare = room > 0 && !hold_headroom && held.is_none() && dial;
                let live = writable > 0;
                // Tie breaking uses indices into the full worker list.
                let n = state.workers.len();
                let usable_live = if is_fresh {
                    state
                        .workers
                        .iter()
                        .any(|w| fresh_fallback_candidate(w, writable, avoid_connection, stall_age))
                } else {
                    live
                };
                // Only for a waiting hedge that can use the last idle socket: one that
                // avoids it leaves it to ordinary requests.
                let reserve_for_fresh = !is_fresh
                    && idle_count == 1
                    && writable > 1
                    && state
                        .writable()
                        .find(|w| w.load.load(Ordering::Relaxed) == 0)
                        .is_some_and(|idle| {
                            state
                                .fresh_waiters
                                .iter()
                                .any(|&avoid| avoid != Some(idle.link.id))
                        });
                let start = state.next_pick;
                let pick_now = infinidysk_core::wait::now_ns();
                // Fresh hedges and download-limited playback never pick an indebted socket
                // ahead of a clean one: promoting an indebted socket under a cap would
                // spend shared download bandwidth draining abandoned diagnostic replies.
                let avoid_indebted = is_fresh || self.endpoint.is_bandwidth_limited();
                // A reader waits for this fetch. Sockets that owe test replies hold it back
                // until those are read, so their backlog says too little: count load then.
                let soonest = stream
                    && !is_fresh
                    && deadline.is_some()
                    && !state.workers.iter().any(owes_diagnostic);
                let best = state
                    .workers
                    .iter()
                    .enumerate()
                    .filter(|(_, worker)| worker.is_writable())
                    .filter(|(_, worker)| !hold_headroom || worker.load.load(Ordering::Relaxed) > 0)
                    .min_by_key(|&(i, w)| {
                        let load = w.load.load(Ordering::Relaxed);
                        let avoided = avoid_connection == Some(w.link.id);
                        let stalled = w.link.is_suspected_stalled_at(pick_now, stall_age);
                        // Still reading replies of an ended diagnostic: production work
                        // would wait unsent behind those replies until the owner switch
                        // flushes. Uncapped ordinary requests add one extra queued reply
                        // for that barrier and break ties against indebted sockets so
                        // work spreads once reserved sockets fill up.
                        let indebted = owes_diagnostic(w);
                        let effective_load = load.saturating_add(usize::from(indebted));
                        let yield_idle = reserve_for_fresh && load == 0;
                        // Pipeline behind the replies that end soonest, not the fewest.
                        // A worker that has not reported its backlog yet comes last.
                        let backlog = match w.link.backlog() {
                            _ if !soonest || load == 0 => 0,
                            0 => u64::MAX,
                            backlog => backlog,
                        };
                        // Prefer the lowest-index healthy idle socket (matching v2.1.0) so
                        // low-concurrency bursts reuse warm TCP congestion windows under
                        // Linux tcp_slow_start_after_idle without favoring slow finishers;
                        // rotate only when pipelining onto busy sockets (load > 0).
                        let tie = if load == 0 {
                            i
                        } else {
                            (i + n - (start % n)) % n
                        };
                        (
                            avoided,
                            stalled,
                            avoid_indebted && indebted,
                            yield_idle,
                            backlog,
                            effective_load,
                            indebted,
                            tie,
                        )
                    });
                let reserved = match best {
                    // Spread before pipelining: providers cap bandwidth per connection,
                    // and a slot still connecting is idle soon (a cold start's prewarm).
                    Some((index, w))
                        if (!hold_headroom
                            && w.load.load(Ordering::Relaxed) == 0
                            && avoid_connection != Some(w.link.id))
                            || (!is_fresh && (impatient || (!spare && state.connecting == 0)))
                            || (is_fresh
                                && fallback_armed
                                && fresh_fallback_candidate(
                                    w,
                                    writable,
                                    avoid_connection,
                                    stall_age,
                                )
                                && (impatient || !spare)) =>
                    {
                        let ahead = w.load.load(Ordering::Relaxed);
                        if owes_diagnostic(w) {
                            w.link.want();
                        }
                        let chosen = (
                            w.tx.clone(),
                            Load::watched(&w.load, &self.changed),
                            ahead,
                            w.link.id,
                        );
                        if soonest && ahead > 0 {
                            // Its worker has not counted this fetch yet. Until it does,
                            // the next one goes elsewhere.
                            w.link.set_backlog(Duration::ZERO);
                        }
                        if ahead > 0 {
                            state.next_pick = index.wrapping_add(1);
                        }
                        drop(state);
                        if let Some(demand) = budget.demand {
                            demand.mark_connected();
                        }
                        return Ok(WorkerStep::Worker(chosen));
                    }
                    _ if deadline.is_some_and(|deadline| now >= deadline) => {
                        return Err(Failure::Request(Error::Unavailable));
                    }
                    // Paused with nothing open: the next provider, not a wait.
                    _ if !dial && !live => return Err(Failure::Paused(Error::Unavailable)),
                    _ if open == 0
                        && state
                            .failed_at
                            .is_some_and(|at| at.elapsed() < CONNECT_BACKOFF) =>
                    {
                        return Err(if state.route_failed {
                            Failure::Route(Error::Unavailable)
                        } else {
                            Failure::Connect(Error::Unavailable)
                        });
                    }
                    _ if spare => {
                        let (reserved, probe) = state.reserve_dials(1, limit, now_std);
                        (reserved == 1).then_some(probe)
                    }
                    // A fresh hedge with no healthy fallback socket fails over to the
                    // next provider instead of holding a permit here: once its fallback
                    // is armed with nothing connecting, or as soon as it tires of a
                    // hanging peer connect, even before the fallback timer.
                    _ if is_fresh
                        && !usable_live
                        && (impatient || (fallback_armed && state.connecting == 0)) =>
                    {
                        return Err(Failure::Request(Error::Unavailable));
                    }
                    // Every slot is still connecting, or a fresh hedge is waiting.
                    _ => None,
                };
                let peer_wake = if reserved.is_none()
                    && stream
                    && !spare
                    && state.connecting > 0
                    && !impatient
                    && ((!is_fresh && live) || (is_fresh && !usable_live))
                {
                    let since = *peer_wait_since.get_or_insert(now);
                    Some(since + peer_patience)
                } else {
                    None
                };
                // Re-evaluate immediately if another generation took the last shared slot
                // mid-reserve (so a live worker can pipeline instead of waiting) or if the
                // pick crossed the stall threshold between scan and selection.
                let rerun = (spare && reserved.is_none())
                    || (reserved.is_none()
                        && is_fresh
                        && fallback_armed
                        && usable_live
                        && !hold_headroom);
                let defer_bg =
                    !stream && reserved.is_none() && !rerun && state.retired_occupied() > 0;
                drop(state);
                let reserved = reserved.map(|probe| self.slot(probe));
                (
                    reserved,
                    live,
                    usable_live,
                    rerun,
                    defer_bg,
                    held,
                    peer_wake,
                )
            };
            if rerun {
                continue;
            }
            if defer_bg && bg_peer_ready.is_some_and(|ready| ready(held_shared)) {
                return Ok(WorkerStep::Deferred);
            }
            if let Some(slot) = reserved {
                if let Some(demand) = budget.demand {
                    demand.mark_connected();
                }
                let now = tokio::time::Instant::now();
                // A fresh hedge whose live sockets are all avoided or stalled does not
                // hold its place through a hung handshake of its own. A cold pool still
                // waits, so a hung provider is blamed for it.
                let rescue = is_fresh && live && !usable_live;
                let patient = stream && (usable_live || rescue);
                // Always keep the endpoint's own timeout on the handshake itself so a
                // superseded reader deadline can never expire a healthy cold connect and
                // trip the provider's circuit breaker.
                let mut open = Box::pin(self.open(slot, None));
                let opened = if patient {
                    let patience = now + STREAM_CONNECT_WAIT.min(self.endpoint.timeout() / 2);
                    // Each timer re-reads the deadline of the current blocking interval,
                    // so a demotion and re-promotion during the handshake does not end
                    // it at a superseded deadline.
                    let result = loop {
                        let until = budget
                            .sync()
                            .map_or(patience, |deadline| patience.min(deadline));
                        let timed = if let Some(demand) = budget.watch() {
                            tokio::select! {
                                biased;
                                opened = tokio::time::timeout_at(until, &mut open) => opened,
                                () = demand.wait_blocking() => continue,
                            }
                        } else {
                            tokio::time::timeout_at(until, &mut open).await
                        };
                        if let Ok(opened) = timed {
                            break Some(opened);
                        }
                        let now = tokio::time::Instant::now();
                        if now >= patience || budget.sync().is_some_and(|deadline| now >= deadline)
                        {
                            break None;
                        }
                    };
                    if let Some(opened) = result {
                        opened
                    } else {
                        // Joins the pool idle if it ever connects.
                        tokio::spawn(open);
                        // A rescue fails over unless a live socket recovered during the
                        // wait; then it selects again and takes that socket.
                        if rescue && !self.has_fresh_fallback(avoid_connection, stall_age) {
                            return Err(Failure::Request(Error::Unavailable));
                        }
                        impatient = true;
                        continue;
                    }
                } else if stream {
                    let min_connect = now + STREAM_CONNECT_WAIT;
                    loop {
                        if let Some(deadline) = budget.sync() {
                            let until = deadline.max(min_connect);
                            if let Ok(opened) = tokio::time::timeout_at(until, &mut open).await {
                                break opened;
                            }
                            let now = tokio::time::Instant::now();
                            if budget
                                .sync()
                                .is_some_and(|deadline| now >= deadline.max(min_connect))
                            {
                                // The current reader's deadline expired before the endpoint
                                // timeout: detach the handshake so the reader fails over
                                // now without blaming a healthy slow provider, while still
                                // reporting a real connect failure or post-accept timeout
                                // to the breaker if the handshake later fails at
                                // `endpoint.timeout()`.
                                let detached_attempt = attempt.cloned();
                                let detached_stats = stats.cloned();
                                tokio::spawn(async move {
                                    let outcome = match open.await {
                                        Err(Failure::Connect(_)) => Some(BreakerOutcome::Fatal),
                                        Err(Failure::Request(Error::Timeout)) => {
                                            Some(BreakerOutcome::Failure)
                                        }
                                        _ => None,
                                    };
                                    if let Some(outcome) = outcome
                                        && let Some(attempt) = detached_attempt
                                        && attempt.finish(outcome)
                                        && let Some(stats) = detached_stats
                                    {
                                        stats.tripped();
                                    }
                                });
                                return Err(Failure::Request(Error::Unavailable));
                            }
                        } else if let Some(demand) = budget.watch() {
                            tokio::select! {
                                biased;
                                opened = &mut open => break opened,
                                () = demand.wait_blocking() => {}
                            }
                        } else {
                            break open.await;
                        }
                    }
                } else {
                    open.await
                };
                if let Some((tx, load, id)) = opened? {
                    return Ok(WorkerStep::Worker((tx, load, 0, id)));
                }
                continue;
            }
            let fallback_wake = fresh.map(|f| f.fallback_at).filter(|&at| now < at);
            let bg_peer_wake = (defer_bg && bg_peer_ready.is_some()).then(|| now + BG_PEER_RECHECK);
            let wake = [
                held.map(crate::sim::deadline),
                deadline,
                peer_wake,
                fallback_wake,
                bg_peer_wake,
            ]
            .into_iter()
            .flatten()
            .min();
            let watch = budget.watch();
            let changed = async {
                match watch {
                    Some(demand) => {
                        tokio::select! {
                            () = changed => {},
                            () = self.retired.cancelled() => {},
                            () = demand.wait_blocking() => {},
                        }
                    }
                    None => {
                        tokio::select! {
                            () = changed => {},
                            () = self.retired.cancelled() => {},
                        }
                    }
                }
            };
            match wake {
                Some(until) => {
                    let _ = tokio::time::timeout_at(until, changed).await;
                }
                None => changed.await,
            }
        }
    }

    /// Whether a live socket could take a fresh hedge that avoids `avoid`: any
    /// non-avoided idle socket, or a healthy busy fallback socket.
    fn has_fresh_fallback(&self, avoid: Option<u32>, stall_age: Duration) -> bool {
        let mut state = self.lock();
        state.workers.retain(|w| !w.tx.is_closed());
        let n = state.writable().count();
        state.workers.iter().any(|w| {
            (w.is_writable() && w.load.load(Ordering::Relaxed) == 0 && avoid != Some(w.link.id))
                || fresh_fallback_candidate(w, n, avoid, stall_age)
        })
    }

    fn limit(&self, state: &State) -> usize {
        state.limit(self.config.max_connections)
    }

    /// `None` when the connect was refused but other connections can take the request.
    /// The connect ends by `until` or the endpoint timeout, whichever comes first.
    fn open(
        &self,
        slot: Slot,
        until: Option<tokio::time::Instant>,
    ) -> impl Future<Output = Result<Option<(mpsc::Sender<Request>, Load, u32)>, Failure>> + Send + 'static
    {
        self.open_with_cancel(slot, until, self.retired.clone())
    }

    fn open_with_cancel(
        &self,
        slot: Slot,
        until: Option<tokio::time::Instant>,
        cancel: CancellationToken,
    ) -> impl Future<Output = Result<Option<(mpsc::Sender<Request>, Load, u32)>, Failure>> + Send + 'static
    {
        let (endpoint, config) = (self.endpoint.clone(), self.config);
        let usage = endpoint.usage().cloned();
        let stats = Arc::clone(&self.stats);
        let io_runtime = self.io_runtime.clone();
        async move {
            let mut slot = slot;
            // A diagnostic's connect also stops when its lease ends.
            let cancel = slot
                .lease
                .as_ref()
                .map_or(cancel, |(_, ended)| ended.clone());
            let started = Instant::now();
            // Capture whether this dial is a retry within the same failure sequence after
            // a prior post-accept failure (not an unrelated TCP failure or stale backoff).
            let retry_after_reached_backoff = {
                let state = slot.lock();
                if state.closing || cancel.is_cancelled() {
                    return Err(Failure::Request(Error::Closed));
                }
                state
                    .backoff
                    .is_some_and(|b| b.reached && started >= b.until && started < b.until + b.delay)
            };
            let limit = tokio::time::Instant::now() + endpoint.timeout();
            let until = until.map_or(limit, |until| until.min(limit));
            // A diagnostic's connect counts for its meter, failed or not.
            let (shard_ctx, dialed) = if let Some(io) = io_runtime {
                let (shard, lease) = io.pick_shard();
                let on_shard_runtime = shard.is_primary()
                    && tokio::runtime::Handle::try_current()
                        .is_ok_and(|h| h.id() == shard.handle().id());
                if on_shard_runtime {
                    let setup = slot
                        .meter
                        .as_ref()
                        .map(|(meter, uncapped)| (meter, *uncapped));
                    let result =
                        Connection::connect_staged_until(&endpoint, until, &cancel, setup).await;
                    (Some(ShardContext::new(&io, shard, lease)), result)
                } else {
                    let owned = OwnedDial {
                        ctx: ShardContext::new(&io, Arc::clone(&shard), lease),
                        slot,
                    };
                    let dial_endpoint = endpoint.clone();
                    let dial_cancel = cancel.clone();
                    let task = AbortOnDrop(shard.handle().spawn(async move {
                        let setup = owned
                            .slot
                            .meter
                            .as_ref()
                            .map(|(meter, uncapped)| (meter, *uncapped));
                        let result = Connection::connect_staged_until(
                            &dial_endpoint,
                            until,
                            &dial_cancel,
                            setup,
                        )
                        .await;
                        // Tuple fields drop left-to-right and `OwnedDial` drops `ctx` before
                        // `slot`, so an abandoned JoinHandle or unpolled task always tears
                        // down `Connection` and `ShardLease` before releasing `Slot`.
                        (result, owned)
                    }));
                    match task.await {
                        Ok((result, owned)) => {
                            slot = owned.slot;
                            (Some(owned.ctx), result)
                        }
                        Err(_) => return Err(Failure::Request(Error::Closed)),
                    }
                }
            } else {
                let setup = slot
                    .meter
                    .as_ref()
                    .map(|(meter, uncapped)| (meter, *uncapped));
                let result =
                    Connection::connect_staged_until(&endpoint, until, &cancel, setup).await;
                (None, result)
            };
            let conn = match dialed {
                Ok(conn) => conn,
                Err((stage, error)) => {
                    if let Some(report) = slot.report.take() {
                        let _ = report.send(DialFailure::new(stage, &error));
                    }
                    let mut state = slot.lock();
                    if state.closing || cancel.is_cancelled() {
                        return Err(Failure::Request(Error::Closed));
                    }
                    // Diagnostic workers are live connections too.
                    let live = state.serving();
                    // Excludes this handshake's reservation.
                    let others = live + state.connecting - 1;
                    let now = Instant::now();
                    if matches!(error, Error::ConnectionLimit { .. })
                        && state.pause.is_none()
                        && let Some(recovery) = state.recovery(now)
                    {
                        // A slot a diagnostic just closed may still count at the
                        // provider: pace one replacement connect at a time instead of
                        // pausing or throttling. Requests fall back meanwhile.
                        recovery.refuse(started, now, slot.probe);
                        tracing::debug!(
                            host = endpoint.host(),
                            port = endpoint.port(),
                            stage = stage.label(),
                            "provider still counts a just-closed connection; retrying shortly"
                        );
                        drop(state);
                        return if others == 0 {
                            Err(Failure::Paused(error))
                        } else {
                            Ok(None)
                        };
                    }
                    let (host, port) = (endpoint.host(), endpoint.port());
                    let reason = error.connect_problem();
                    let stage_label = stage.label();
                    // The shared proxy failed: it reports the outage once, for every
                    // provider, and the provider is not blamed.
                    let route = match (&error, endpoint.proxy()) {
                        (Error::Proxy(_), Some(proxy)) => {
                            proxy.failed(host, &reason);
                            true
                        }
                        _ => false,
                    };
                    // A proxy outage is not the provider's connect failure.
                    if !route {
                        stats.connect_failed();
                    }
                    // A refused login or a full connection limit with none of ours open
                    // pauses new connects.
                    let refusal = match &error {
                        Error::AuthRejected { .. } => Some(PauseKind::Login),
                        Error::ConnectionLimit { .. } => Some(PauseKind::Limit),
                        _ => None,
                    };
                    // A probe that failed for another reason, such as an unreachable
                    // server, ends the pause: that failure is reported and paced as any
                    // other connect failure, not as another refusal.
                    if refusal.is_none() && state.pause_probe(slot.probe) && !route {
                        state.pause = None;
                    }
                    // Not while another connect is in flight: it may still get in, so
                    // the last of a burst decides.
                    if let Some(kind) = refusal.filter(|_| others == 0 && !route) {
                        let (new_run, wait) = state.pause(kind, &reason, started, now);
                        state.connect_error = Some(reason.as_str().into());
                        let retry_in_s = wait.as_secs();
                        match kind {
                            PauseKind::Login if new_run => tracing::warn!(
                                host,
                                port,
                                stage = stage_label,
                                reason,
                                retry_in_s,
                                "provider refused the login; new connections wait"
                            ),
                            PauseKind::Limit if new_run => tracing::warn!(
                                host,
                                port,
                                stage = stage_label,
                                reason,
                                retry_in_s,
                                "provider has no free connection; new connections wait"
                            ),
                            _ => tracing::debug!(
                                host,
                                port,
                                stage = stage_label,
                                reason,
                                retry_in_s,
                                "provider still refuses new connections"
                            ),
                        }
                        drop(state);
                        return Err(Failure::Paused(error));
                    }
                    let mut grew = false;
                    let result = if others == 0 {
                        // The first provider failure after a proxy outage starts its own.
                        let first = state.failed_at.replace(now).is_none() || state.route_failed;
                        state.route_failed = route;
                        if route {
                            tracing::debug!(
                                host,
                                port,
                                stage = stage_label,
                                reason,
                                "provider connect failed at the SOCKS5 proxy"
                            );
                        } else if first {
                            // Warn once per outage; retries while it lasts are debug.
                            tracing::warn!(
                                host,
                                port,
                                stage = stage_label,
                                reason,
                                "cannot connect to provider"
                            );
                        } else {
                            tracing::debug!(
                                host,
                                port,
                                stage = stage_label,
                                reason,
                                "provider connect retry failed"
                            );
                        }
                        state.connect_error = Some(reason.into());
                        Err(if route {
                            Failure::Route(error)
                        } else {
                            Failure::Connect(error)
                        })
                    } else {
                        let refusal = is_refusal(&error);
                        // A retry within the same backoff sequence after a recent
                        // post-accept failure behaves like a silent connection limit
                        // (accept-then-EOF or silent greeting), whereas a single transient
                        // blip or an old/TCP-only backoff only backs off.
                        let repeated_after_accept = stage.reached()
                            && retry_after_reached_backoff
                            && state.backoff.is_some();
                        if stage.reached() && (refusal || repeated_after_accept) {
                            // Explicitly turned away after accepting, or repeatedly dropped
                            // after backoff while other connections are live. Pace retries
                            // except on an explicit connection-limit reply (throttle governs).
                            if !matches!(error, Error::ConnectionLimit { .. }) {
                                state.back_off(started, now, true);
                            }
                            let limit = live.max(1);
                            slot.throttled.store(true, Ordering::Release);
                            grew = state.update_admission(
                                &slot.admission,
                                limit,
                                config.pipeline_depth,
                            );
                            if state
                                .throttle
                                .replace((limit, now))
                                .is_none_or(|(old, _)| old != limit)
                            {
                                tracing::warn!(
                                    host,
                                    port,
                                    connections = limit,
                                    stage = stage_label,
                                    reason,
                                    "provider refused more connections; limiting pool"
                                );
                            } else {
                                tracing::debug!(
                                    host,
                                    port,
                                    connections = limit,
                                    stage = stage_label,
                                    reason,
                                    "provider still refuses more connections"
                                );
                            }
                        } else if state.back_off(started, now, stage.reached()) && !route {
                            // All failed dials need pacing. The proxy reports its own outage.
                            tracing::warn!(
                                host,
                                port,
                                connections = live,
                                stage = stage_label,
                                reason,
                                "cannot open more connections to provider; retrying later"
                            );
                        } else {
                            tracing::debug!(
                                host,
                                port,
                                connections = live,
                                stage = stage_label,
                                reason,
                                "provider connect retry failed"
                            );
                        }
                        // A hung handshake is a provider fault the breaker must hear of.
                        match error {
                            Error::Timeout if stage.reached() => Err(Failure::Request(error)),
                            _ => Ok(None),
                        }
                    };
                    drop(state);
                    if grew {
                        slot.admission.wake_waiters();
                    }
                    return result;
                }
            };
            {
                // A separate handle, so the guard outlives the move of `slot` into `start`.
                let shared = Arc::clone(&slot.state);
                let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
                if !state.closing && !cancel.is_cancelled() {
                    state.route_failed = false;
                    if let Some(backoff) = state.backoff.take() {
                        tracing::info!(
                            host = endpoint.host(),
                            port = endpoint.port(),
                            failures = backoff.failures,
                            "provider connects work again"
                        );
                    }
                    if state.pause.take().is_some() {
                        tracing::info!(
                            host = endpoint.host(),
                            port = endpoint.port(),
                            "provider accepts new connections again"
                        );
                    }
                    return slot
                        .start(
                            state,
                            conn,
                            config,
                            usage,
                            endpoint.host().to_owned(),
                            shard_ctx,
                        )
                        .map(Some);
                }
            }
            // Shutdown won the race with the handshake. Never publish its sender.
            if let Some(ctx) = shard_ctx {
                let on_shard_runtime = ctx.shard.is_primary()
                    && tokio::runtime::Handle::try_current()
                        .is_ok_and(|h| h.id() == ctx.shard.handle().id());
                if on_shard_runtime {
                    conn.quit().await;
                    drop(ctx);
                    drop(slot);
                } else {
                    let shard_handle = ctx.shard.handle().clone();
                    let mut owned = OwnedQuit {
                        conn: Some(conn),
                        ctx: Some(ctx),
                        _slot: slot,
                    };
                    let handle = AbortOnDrop(shard_handle.spawn(async move {
                        if let Some(conn) = owned.conn.take() {
                            conn.quit().await;
                        }
                        owned.ctx.take();
                        drop(owned);
                    }));
                    let _ = handle.await;
                }
            } else {
                conn.quit().await;
                drop(slot);
            }
            Err(Failure::Request(Error::Closed))
        }
    }

    /// Reserves nothing itself: callers must reserve through [`State::reserve`],
    /// [`State::reserve_dials`], [`State::reserve_dials_checked`] or [`State::reserve_retry`]
    /// and drop the state lock before constructing the guard.
    fn slot(&self, probe: Option<u64>) -> Slot {
        Slot {
            state: Arc::clone(&self.state),
            changed: Arc::clone(&self.changed),
            admission: Arc::clone(&self.admission),
            throttled: Arc::clone(&self.throttled),
            role: Role::Connecting,
            probe,
            lease: None,
            meter: None,
            id: 0,
            report: None,
            farewell: Farewell::default(),
        }
    }

    /// A pool for a diagnostic alone, such as a disabled provider's: bounded by
    /// `max_connections`, with its own download budget, and its workers are never
    /// published for other requests.
    pub(crate) fn detached(
        endpoint: Endpoint,
        max_connections: usize,
        pipeline_depth: usize,
    ) -> Result<Self, Error> {
        let config = PoolConfig {
            max_connections,
            pipeline_depth,
            // The lease decides when its sockets close.
            idle_timeout: Duration::from_secs(3600),
            min_connections: 0,
        };
        let pool = Self::with_own_downloads(endpoint, config)?;
        {
            let mut state = pool.lock();
            state.detached = true;
            state.update_admission(&pool.admission, max_connections, pipeline_depth);
        }
        Ok(pool)
    }

    /// What a diagnostic lease needs to end its use of this pool from any thread.
    pub(crate) fn handle(&self) -> PoolHandle {
        PoolHandle {
            state: Arc::clone(&self.state),
            changed: Arc::clone(&self.changed),
            retired: self.retired.clone(),
            dials: self.retired.child_token(),
        }
    }

    /// Holds or releases new production connects.
    pub(crate) fn hold_dials(&self, on: bool) {
        self.lock().dial_hold = on;
        if !on {
            self.changed.notify_waiters();
        }
    }

    /// No request in flight, no connect running and no socket closing.
    pub(crate) fn quiescent(&self) -> bool {
        let state = self.lock();
        self.busy() == 0 && state.connecting == 0 && state.closing_sockets == 0
    }

    /// Production workers taking requests, and how many of them have none.
    pub(crate) fn production(&self) -> (usize, usize) {
        self.connections()
    }

    /// Hand them over under the same lock that returns them when playback starts.
    /// From now on their idle and closing bytes count for `meter`.
    pub(crate) fn lend_idle(
        &self,
        lease: u64,
        ended: &CancellationToken,
        meter: &Arc<Usage>,
        uncapped: bool,
    ) -> usize {
        let mut state = self.lock();
        if ended.is_cancelled() || state.closing {
            return 0;
        }
        state.workers.retain(|w| !w.tx.is_closed());
        let mut moved = 0;
        let mut index = 0;
        while index < state.workers.len() {
            if state.workers[index].load.load(Ordering::Relaxed) != 0 {
                index += 1;
                continue;
            }
            let mut worker = state.workers.remove(index);
            worker.place(lease, Some((Arc::clone(meter), uncapped)));
            state.lent.push(worker);
            moved += 1;
        }
        drop(state);
        moved
    }

    /// Starts one connect whose worker joins `lease`, bounded by the configured
    /// connection limit and never past a pause. `Ok(None)` when every slot is taken.
    /// Every byte of the connect, failed or not, counts for `meter`.
    pub(crate) fn dial_lent(
        &self,
        lease: u64,
        dials: &CancellationToken,
        meter: &Arc<Usage>,
        uncapped: bool,
    ) -> Result<Option<impl Future<Output = Result<u32, DialFailure>> + Send + 'static>, DialFailure>
    {
        let mut slot = {
            let mut state = self.lock();
            if state.closing || dials.is_cancelled() {
                return Err(DialFailure {
                    stage: "resolve",
                    problem: DialProblem::Cancelled,
                    reason: "The provider settings changed.".to_owned(),
                });
            }
            if let Some(pause) = &state.pause
                && Instant::now() < pause.until
            {
                return Err(DialFailure {
                    stage: "resolve",
                    problem: match pause.kind {
                        PauseKind::Login => DialProblem::Auth,
                        PauseKind::Limit => DialProblem::Limit,
                    },
                    reason: pause.reason.to_string(),
                });
            }
            if state.total_occupied() >= self.config.max_connections {
                return Ok(None);
            }
            state.reserve(1);
            drop(state);
            self.slot(None)
        };
        let (report, failed) = oneshot::channel();
        slot.lease = Some((lease, dials.clone()));
        slot.meter = Some((Arc::clone(meter), uncapped));
        slot.report = Some(report);
        let open = self.open(slot, None);
        Ok(Some(async move {
            match open.await {
                Ok(Some((_, _, id))) => Ok(id),
                _ => Err(failed.await.unwrap_or_else(|_| DialFailure {
                    stage: "resolve",
                    problem: DialProblem::Cancelled,
                    reason: "The connect was stopped.".to_owned(),
                })),
            }
        }))
    }

    /// Returns `lease` workers to production until `protect` production workers are
    /// idle. Never for a detached pool.
    pub(crate) fn rebalance(&self, lease: u64, protect: usize) {
        let mut state = self.lock();
        if state.detached {
            return;
        }
        state.lent.retain(|w| !w.tx.is_closed());
        loop {
            let idle = state
                .workers
                .iter()
                .filter(|w| !w.tx.is_closed() && w.load.load(Ordering::Relaxed) == 0)
                .count();
            if idle >= protect {
                break;
            }
            let Some(index) = state
                .lent
                .iter()
                .position(|w| w.lease == lease && w.load.load(Ordering::Relaxed) == 0)
            else {
                break;
            };
            let mut worker = state.lent.remove(index);
            worker.place(0, None);
            state.workers.push(worker);
        }
        drop(state);
        self.changed.notify_waiters();
    }

    /// The workers `lease` owns, oldest first.
    pub(crate) fn cohort(&self, lease: u64) -> Vec<Member> {
        self.lock()
            .lent
            .iter()
            .filter(|w| w.lease == lease)
            .map(|w| Member {
                tx: w.tx.clone(),
                load: Arc::clone(&w.load),
                id: w.link.id,
                link: Arc::clone(&w.link),
            })
            .collect()
    }

    /// Ends `lease`'s ownership of its workers: up to `keep` idle ones go back to
    /// production (never on a detached, closing or retired pool) and the rest say QUIT
    /// once their replies are read. Receivers hear how each closing socket ended.
    pub(crate) fn release_lent(
        &self,
        lease: u64,
        keep: usize,
    ) -> (usize, Vec<oneshot::Receiver<Goodbye>>) {
        let mut state = self.lock();
        let publish = !state.detached && !state.closing && !self.retired.is_cancelled();
        let (mut ours, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut state.lent)
            .into_iter()
            .partition(|w| w.lease == lease);
        state.lent = rest;
        ours.retain(|w| !w.tx.is_closed());
        let mut farewells = Vec::new();
        let mut kept = 0;
        for mut worker in ours {
            if publish && kept < keep && worker.load.load(Ordering::Relaxed) == 0 {
                kept += 1;
                worker.place(0, None);
                state.workers.push(worker);
            } else {
                // Its QUIT still counts for the lease.
                farewells.push(farewell(&worker));
            }
        }
        drop(state);
        self.changed.notify_waiters();
        (kept, farewells)
    }

    /// Closes idle production workers beyond the first `keep`, each with QUIT.
    pub(crate) fn close_idle_beyond(&self, keep: usize) -> Vec<oneshot::Receiver<Goodbye>> {
        let mut state = self.lock();
        state.workers.retain(|w| !w.tx.is_closed());
        let mut kept = 0;
        let mut farewells = Vec::new();
        state.workers.retain(|w| {
            if w.load.load(Ordering::Relaxed) != 0 {
                return true;
            }
            if kept < keep {
                kept += 1;
                return true;
            }
            farewells.push(farewell(w));
            false
        });
        farewells
    }

    /// The provider may still count `slots` sockets just closed for a diagnostic; see
    /// [`Recovery`].
    pub(crate) fn begin_recovery(&self, slots: usize) {
        self.lock().begin_recovery(slots, Instant::now());
    }

    /// A lightweight handle for arming [`Recovery`] on this pool from a diagnostic lease.
    pub(crate) fn recovery_handle(&self) -> RecoveryHandle {
        RecoveryHandle {
            state: Arc::clone(&self.state),
            retired: self.retired.clone(),
        }
    }

    /// Permits for one diagnostic request of `size`, never queueing behind or
    /// overtaking a waiter and leaving `headroom` slots free on both budgets.
    pub(crate) fn diag_permits(
        &self,
        size: Option<u32>,
        headroom: usize,
    ) -> Option<(Permit, Option<Permit>)> {
        self.sync_admission();
        let weight = self.weight(size);
        let own = self.admission.try_reserve(weight, headroom)?;
        let shared = if Arc::ptr_eq(&self.admission, &self.downloads) {
            None
        } else {
            Some(self.downloads.try_reserve(weight, headroom)?)
        };
        Some((own, shared))
    }

    /// How many diagnostic requests of weight one both budgets admit beyond `headroom`.
    pub(crate) fn diag_capacity(&self, headroom: usize) -> usize {
        self.sync_admission();
        let free = |d: &Downloads| {
            d.background_available_permits()
                .min(d.available_permits().saturating_sub(headroom))
        };
        if Arc::ptr_eq(&self.admission, &self.downloads) {
            free(&self.admission)
        } else {
            free(&self.admission).min(free(&self.downloads))
        }
    }

    /// Queues a diagnostic BODY or STAT on `member` with its permits. Never waits:
    /// `Err` hands the permits back when the worker's queue is full or gone.
    pub(crate) fn send_diag(
        &self,
        member: &Member,
        command: Command,
        message_id: &str,
        permits: (Permit, Option<Permit>),
        diag: Diag,
    ) -> Result<(), bool> {
        let (download, shared_download) = permits;
        let ticket = Ticket {
            _held: None,
            _stream_busy: None,
            _shared_download: shared_download,
            _download: download,
            _load: Load::watched(&member.load, &self.changed),
            _busy: Load::acquire(&self.busy),
            _early: None,
        };
        let request = Request {
            command,
            message_id: message_id.to_owned(),
            reply: None,
            tag: Tag {
                workload: Workload::Queue,
                cache: CachePolicy::SkipMiss,
                ..Tag::UNTRACKED
            },
            started: Instant::now(),
            recorded: false,
            ticket: Some(ticket),
            diag: Some(Box::new(diag)),
            sent: None,
        };
        member.tx.try_send(request).map_err(|error| {
            let closed = matches!(error, mpsc::error::TrySendError::Closed(_));
            // Not accepted, so it must not complete.
            let mut request = error.into_inner();
            request.diag = None;
            request.recorded = true;
            closed
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One worker a diagnostic lease owns.
#[derive(Clone)]
pub(crate) struct Member {
    tx: mpsc::Sender<Request>,
    load: Arc<AtomicUsize>,
    pub(crate) id: u32,
    pub(crate) link: Arc<Link>,
}

impl Member {
    /// Requests holding a ticket on it: queued, in flight or draining.
    pub(crate) fn owed(&self) -> usize {
        self.load.load(Ordering::Relaxed)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed() || self.link.write_broken.load(Ordering::Relaxed)
    }
}

/// Asks a worker to report how its socket ends, and lets go of it: it says QUIT once
/// its replies are read.
fn farewell(worker: &Worker) -> oneshot::Receiver<Goodbye> {
    let (tx, rx) = oneshot::channel();
    *worker
        .farewell
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(tx);
    rx
}

/// A diagnostic lease's view of one pool, usable without the pool itself.
pub(crate) struct PoolHandle {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
    retired: CancellationToken,
    /// Stops this lease's connects on this pool.
    pub(crate) dials: CancellationToken,
}

impl PoolHandle {
    /// Ends `lease` here at once: connects resume, its unfinished connects stop and its
    /// workers return to production with whatever replies they still owe. On a detached
    /// pool they stay lent, so the owner can still close them with QUIT; on a closing
    /// or retired pool they close after their replies.
    pub(crate) fn end(&self, lease: u64) {
        self.dials.cancel();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.dial_hold = false;
        let publish = !state.detached && !state.closing && !self.retired.is_cancelled();
        let mut index = 0;
        while index < state.lent.len() {
            if state.lent[index].lease != lease {
                index += 1;
                continue;
            }
            if state.detached {
                index += 1;
                continue;
            }
            let mut worker = state.lent.remove(index);
            if publish && !worker.tx.is_closed() {
                worker.place(0, None);
                state.workers.push(worker);
            }
        }
        drop(state);
        self.changed.notify_waiters();
    }
}

/// Arms [`Recovery`] grace on one enabled pool when a diagnostic closes sockets on
/// its account.
#[derive(Clone)]
pub(crate) struct RecoveryHandle {
    state: Arc<Mutex<State>>,
    retired: CancellationToken,
}

impl RecoveryHandle {
    pub(crate) fn begin(&self, slots: usize) {
        if slots == 0 || self.retired.is_cancelled() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.closing {
            state.begin_recovery(slots, Instant::now());
        }
    }
}

/// Arms [`Recovery`] grace on every enabled pool in `handles`.
pub(crate) fn begin_recovery_all(handles: &[RecoveryHandle], slots: usize) {
    if slots == 0 {
        return;
    }
    for handle in handles {
        handle.begin(slots);
    }
}

/// The slots of one pool, seen after the pool is dropped. Every handshake and worker
/// task holds the pool's state, so it lives exactly as long as some socket does.
#[derive(Clone)]
pub(crate) struct Ownership(std::sync::Weak<Mutex<State>>);

impl Ownership {
    /// A registered pool can still start its first dial while it has zero slots.
    pub(crate) fn alive(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// `(slots, connecting, closing)`: all zero once every socket is gone.
    pub(crate) fn sockets(&self) -> (usize, usize, usize) {
        self.0.upgrade().map_or((0, 0, 0), |state| {
            let state = state.lock().unwrap_or_else(PoisonError::into_inner);
            (state.slots, state.connecting, state.closing_sockets)
        })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // Workers hold their slot's state, so explicitly release the senders.
        self.close();
    }
}

/// Drives every future to completion concurrently, discarding outputs.
pub(crate) async fn join_all<F: Future>(futures: impl IntoIterator<Item = F>) {
    let mut pending: Vec<Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    poll_fn(|cx| {
        pending.retain_mut(|future| future.as_mut().poll(cx).is_pending());
        if pending.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// Aborts the spawned task if dropped before completion (e.g. a cancelled connect).
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

/// Single ordered teardown owner for a cross-shard dial task.
///
/// Capturing one struct (instead of separate variables) guarantees `ctx` drops before
/// `slot` even if the task is dropped before its first poll.
struct OwnedDial {
    ctx: ShardContext,
    slot: Slot,
}

/// Single ordered teardown owner for a cross-shard shutdown `QUIT` task.
///
/// Field declaration order guarantees `conn` and `ctx` drop before `_slot` both before
/// the first poll and if cancelled mid-`quit`.
struct OwnedQuit {
    conn: Option<Connection>,
    ctx: Option<ShardContext>,
    _slot: Slot,
}

impl<T> Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `None` when the connection went away before this request was answered.
async fn dispatch(tx: &mpsc::Sender<Request>, mut request: Request) -> Option<Reply> {
    let (reply, response) = oneshot::channel();
    request.reply = Some(reply);
    tx.send(request).await.ok()?;
    response.await.ok()
}

/// What the one owner of a [`Slot`] is doing with it. Each role has its own count in
/// [`State`], so held capacity, open sockets and closing sockets never drift apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    /// Resolving, connecting or logging in.
    Connecting,
    /// Logged in and owned by its worker task.
    Serving,
    /// Out of dispatch: saying QUIT or closing.
    Closing,
}

/// One provider slot, owned first by the handshake and then by the worker.
struct Slot {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
    admission: Arc<Downloads>,
    throttled: Arc<AtomicBool>,
    role: Role,
    /// The one connect after a pause, by id; ending it in any way lets the next one go.
    probe: Option<u64>,
    /// The diagnostic lease this connect is for; its worker joins [`State::lent`]
    /// unless the lease ended first.
    lease: Option<(u64, CancellationToken)>,
    /// The diagnostic meter this connect's bytes count for, and whether uncapped.
    meter: Attribution,
    /// Connection id once started.
    id: u32,
    /// Hears why a diagnostic's connect failed, with the stage it failed in.
    report: Option<oneshot::Sender<DialFailure>>,
    /// Told how the socket ended.
    farewell: Farewell,
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers the new connection's worker under `state` and hands this slot to it.
    /// [`Error::Closed`] when the runtime is shutting down and the worker cannot run.
    #[allow(clippy::too_many_arguments)] // Worker handoff state, assembled in one place.
    fn start(
        mut self,
        mut state: MutexGuard<'_, State>,
        conn: Connection,
        config: PoolConfig,
        usage: Option<Arc<Usage>>,
        host: String,
        shard: Option<ShardContext>,
    ) -> Result<(mpsc::Sender<Request>, Load, u32), Failure> {
        self.set_role(&mut state, Role::Serving);
        if let Some(id) = self.probe.take() {
            state.end_probe(id);
        }
        if let Some(recovery) = state.recovery(Instant::now()) {
            // One closed slot is replaced; connects go at the usual pace again.
            recovery.slots -= 1;
            recovery.refused = false;
            recovery.probing = None;
            recovery.attempts = 0;
            if recovery.slots == 0 {
                state.recovery = None;
            }
        }
        let (tx, rx) = mpsc::channel(config.pipeline_depth);
        let load = Arc::new(AtomicUsize::new(0));
        let acquired = Load::watched(&load, &self.changed);
        let link = Arc::clone(conn.link());
        let id = link.id;
        self.id = id;
        let farewell = Arc::clone(&self.farewell);
        let lease = self
            .lease
            .take()
            .filter(|(_, ended)| !ended.is_cancelled())
            .map(|(lease, _)| lease);
        // The connection counts for the meter it was opened for until production gets
        // it; a detached pool's never does.
        let setup = self.meter.take();
        let owner = attribution_owner(&setup);
        let placement = if lease.is_some() || state.detached {
            setup
        } else {
            None
        };
        let (placed, placement) = watch::channel(placement);
        let detached = state.detached;
        // A runtime that is shutting down drops the new task inside `spawn`, while
        // `state` is still locked. The task holds no slot yet, so that drop never locks.
        // The slot follows through `give` once the lock is released.
        let (give, take) = oneshot::channel::<Self>();
        let spawn_handle = shard.as_ref().map(|ctx| ctx.shard.handle().clone());
        let worker_fut = async move {
            if let Ok(slot) = take.await {
                run(
                    slot, conn, rx, config, usage, host, owner, placement, detached, shard,
                )
                .await;
            }
        };
        let task = match spawn_handle {
            Some(handle) => crate::spawn_named_on("nntp-connection", &handle, worker_fut),
            None => crate::spawn_named("nntp-connection", worker_fut),
        };
        state.failed_at = None;
        state.connect_error = None;
        state.connected = true;
        let worker = Worker {
            tx: tx.clone(),
            load,
            task: task.abort_handle(),
            link,
            lease: lease.unwrap_or(0),
            farewell,
            placed,
        };
        match lease {
            Some(_) => state.lent.push(worker),
            // Never published: the dropped sender lets the worker say QUIT at once.
            None if state.detached => drop(worker),
            None => state.workers.push(worker),
        }
        // A throttle set while these connects were pending must not hold below them, and
        // any elapsed regrowth step widens admission for already-parked waiters.
        let mut grew = false;
        if state.throttle.is_some() {
            let regrown = state.limit(config.max_connections);
            let open = state.serving();
            let limit = open.max(regrown).min(config.max_connections);
            grew = state.update_admission(&self.admission, limit, config.pipeline_depth);
            if limit >= config.max_connections {
                state.throttle = None;
                self.throttled.store(false, Ordering::Release);
            } else if open > regrown {
                state.throttle = Some((limit, Instant::now()));
            }
        }
        let (admission, changed) = (Arc::clone(&self.admission), Arc::clone(&self.changed));
        // Unlock before the handoff: a slot that comes back, or one the task drops, takes
        // the lock again to release itself.
        drop(state);
        let handed = give.send(self);
        if grew {
            admission.wake_waiters();
        }
        changed.notify_waiters();
        // A refused slot and the load drop here, unlocked; the closed sender is pruned.
        handed
            .map(|()| (tx, acquired, id))
            .map_err(|_| Failure::Request(Error::Closed))
    }

    /// Moves this slot to `role`, under the caller's lock.
    fn set_role(&mut self, state: &mut State, role: Role) {
        match self.role {
            Role::Connecting => state.connecting -= 1,
            Role::Closing => state.closing_sockets -= 1,
            Role::Serving => {}
        }
        match role {
            Role::Connecting => state.connecting += 1,
            Role::Closing => state.closing_sockets += 1,
            Role::Serving => {}
        }
        self.role = role;
    }

    /// The worker left dispatch and closes its socket now.
    fn closing(&mut self) {
        if self.role != Role::Closing {
            let state = Arc::clone(&self.state);
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            self.set_role(&mut state, Role::Closing);
        }
    }

    /// Reports how the socket ended to an owner that asked; at most once.
    fn goodbye(self, quit: Result<(), Error>) {
        let sender = self
            .farewell
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // A confirmed goodbye means the slot is already free.
        drop(self);
        if let Some(sender) = sender {
            let _ = sender.send(match quit {
                Ok(()) => Goodbye::Verified,
                Err(error) => Goodbye::Unverified(error.to_string()),
            });
        }
    }

    fn retire(&self, rx: &mut mpsc::Receiver<Request>, floor: usize) -> bool {
        let state = self.lock();
        // A diagnostic's worker waits for its owner, however long it is idle.
        if state.lent.iter().any(|w| w.link.id == self.id) || state.writable().count() <= floor {
            return false;
        }
        // Remove it from dispatch under the same lock that protects the warm floor.
        rx.close();
        drop(state);
        true
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let retired_slots = {
            let mut state = self.lock();
            state.slots -= 1;
            state.own_slots.fetch_sub(1, Ordering::AcqRel);
            match self.role {
                Role::Connecting => state.connecting -= 1,
                Role::Closing => state.closing_sockets -= 1,
                Role::Serving => {}
            }
            // A probe that ended without a verdict lets the next connect go; any other
            // connect, such as an earlier one of a refused burst, leaves the probe be.
            if let Some(id) = self.probe {
                state.end_probe(id);
            }
            match &state.retired_tracking {
                RetiredTracking::Retired(slots) => Some(Arc::clone(slots)),
                RetiredTracking::None | RetiredTracking::Observing(_) => None,
            }
        };
        if let Some(retired_slots) = retired_slots {
            retired_slots.release(1);
        }
        let sender = self
            .farewell
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(sender) = sender {
            let _ = sender.send(Goodbye::Lost);
        }
        self.changed.notify_waiters();
    }
}

/// Counts a [`Pool::retry`] login while it runs, and wakes retries that joined it.
struct Retrying<'a>(&'a Pool);

impl Drop for Retrying<'_> {
    fn drop(&mut self) {
        self.0.lock().retrying -= 1;
        self.0.changed.notify_waiters();
    }
}

/// Whether `worker` is a valid pipelining fallback for a `fresh` hedge once
/// `fallback_at` elapses: never the avoided socket, never a socket already suspected
/// stalled, never one still owing diagnostic replies, and never the sole live socket
/// when the caller did not identify which socket it is racing.
fn fresh_fallback_candidate(
    worker: &Worker,
    writable_count: usize,
    avoid: Option<u32>,
    stall_age: Duration,
) -> bool {
    worker.is_writable()
        && avoid != Some(worker.link.id)
        && !worker.link.is_suspected_stalled(stall_age)
        && !owes_diagnostic(worker)
        && (avoid.is_some() || writable_count > 1)
}

/// Whether a production worker still owes replies to a diagnostic lease: a request
/// sent to it now is not flushed until they are read. Idle, it takes one at once.
fn owes_diagnostic(worker: &Worker) -> bool {
    worker.link.is_diagnostic() && worker.load.load(Ordering::Relaxed) > 0
}

/// Parameters for a `fresh` hedge request: an optional connection to avoid and the
/// instant after which pipelining onto a healthy non-avoided socket is allowed.
#[derive(Clone, Copy)]
struct Fresh {
    avoid: Option<u32>,
    fallback_at: tokio::time::Instant,
}

/// Registers a `fresh` hedge, with the connection it avoids, as waiting for an idle
/// socket; dropping removes it and wakes.
struct FreshWaiter<'a> {
    pool: &'a Pool,
    avoid: Option<u32>,
}

impl<'a> FreshWaiter<'a> {
    fn enter(pool: &'a Pool, avoid: Option<u32>) -> Self {
        pool.lock().fresh_waiters.push(avoid);
        Self { pool, avoid }
    }
}

impl Drop for FreshWaiter<'_> {
    fn drop(&mut self) {
        let mut state = self.pool.lock();
        if let Some(index) = state.fresh_waiters.iter().position(|&a| a == self.avoid) {
            state.fresh_waiters.swap_remove(index);
        }
        drop(state);
        self.pool.changed.notify_waiters();
    }
}

/// Explicit provider refusal errors that immediately clamp the pool's connection limit.
const fn is_refusal(error: &Error) -> bool {
    matches!(
        error,
        Error::ConnectionLimit { .. } | Error::AuthRejected { .. }
    )
}

/// What ended an idle wait.
enum Idle {
    /// The request channel yielded; `None` means the pool let go of the connection.
    Received,
    HungUp,
    TimedOut,
    /// The worker was lent to a lease or given back to production.
    Placed,
}

/// Between replies: counts the connection's next bytes for where the worker is placed.
async fn settle(
    conn: &mut Connection,
    owner: &mut Owner,
    placed: &mut watch::Receiver<Attribution>,
) {
    let placement = placed.borrow_and_update().clone();
    let next = attribution_owner(&placement);
    if next != *owner {
        conn.attribute(
            placement.as_ref().map(|(meter, _)| meter),
            placement.as_ref().is_some_and(|(_, uncapped)| *uncapped),
        )
        .await;
        *owner = next;
    }
}

/// Live state of one connection worker, bundled so it can migrate cleanly across
/// NNTP I/O shards between replies without dropping the socket or TLS state.
///
/// Field order is load-bearing: Rust drops fields in declaration order, so `conn`
/// and `shard` must precede `slot` so the socket, TLS buffer accounting, and shard
/// lease finish tearing down before `Slot::drop` frees occupancy and sends `Goodbye::Lost`.
struct WorkerRun {
    conn: Connection,
    config: PoolConfig,
    usage: Option<Arc<Usage>>,
    pipeline: Pipeline,
    placed: watch::Receiver<Attribution>,
    detached: bool,
    placing: bool,
    handover_deadline: Option<tokio::time::Instant>,
    shard: Option<ShardContext>,
    slot: Slot,
}

/// Owns one connection: keeps up to `pipeline_depth` requests in flight and answers
/// them in order. On idle timeout above the warm floor or when the pool lets go of it,
/// it says QUIT and exits; it also exits when the provider hangs up or on a
/// connection-level error. Any requests still queued are dropped, which callers see
/// as unanswered and retry.
///
/// Requests of different owners (production, or one diagnostic meter) never share a
/// flush: a request of another owner waits, parked, until every reply in flight is
/// read, so a reply's bytes always count for its own owner. Between replies, and when
/// it closes, the connection counts for where the worker is placed (`placed`): a
/// lease's meter while lent, the endpoint's usage in production. `owner` is what the
/// connection counts for at the start.
#[allow(clippy::too_many_arguments)] // One worker's whole context, passed once at spawn.
async fn run(
    slot: Slot,
    conn: Connection,
    rx: mpsc::Receiver<Request>,
    config: PoolConfig,
    usage: Option<Arc<Usage>>,
    host: String,
    owner: Owner,
    placed: watch::Receiver<Attribution>,
    detached: bool,
    shard: Option<ShardContext>,
) {
    let in_flight = VecDeque::with_capacity(config.pipeline_depth);
    run_loop(WorkerRun {
        conn,
        config,
        usage,
        pipeline: Pipeline {
            rx,
            in_flight,
            unsent: VecDeque::new(),
            parked: None,
            owner,
            overtaken: 0,
            depth: config.pipeline_depth,
            host,
            changed: Arc::clone(&slot.changed),
            reading: Reading::default(),
            pace: Pace::default(),
        },
        slot,
        placed,
        detached,
        placing: true,
        handover_deadline: None,
        shard,
    })
    .await;
}

/// Moves a live worker's TCP socket to `target` shard while keeping `Pool::abort` and
/// `Slot` release invariants intact. Returns `Some(state)` to stay on the current shard,
/// or `None` if migration succeeded or the socket failed to detach/re-attach.
fn try_migrate(
    mut state: WorkerRun,
    target: Arc<crate::io_runtime::Shard>,
    target_lease: ShardLease,
) -> Option<WorkerRun> {
    let listed = {
        let pool = state.slot.lock();
        !pool.closing
            && (pool.workers.iter().any(|w| w.link.id == state.slot.id)
                || pool.lent.iter().any(|w| w.link.id == state.slot.id))
    };
    if !listed {
        return Some(state);
    }
    if state.conn.detach_tcp().is_err() {
        return None;
    }
    let (give, take) = oneshot::channel::<WorkerRun>();
    let pool_lock = Arc::clone(&state.slot.state);
    let mut pool = pool_lock.lock().unwrap_or_else(PoisonError::into_inner);
    let inner = &mut *pool;
    if inner.closing {
        drop(pool);
        return state.conn.attach_tcp().ok().map(|()| state);
    }
    let worker = inner
        .workers
        .iter_mut()
        .chain(inner.lent.iter_mut())
        .find(|w| w.link.id == state.slot.id);
    let Some(worker) = worker else {
        drop(pool);
        return state.conn.attach_tcp().ok().map(|()| state);
    };
    let task = crate::spawn_named_on("nntp-connection", target.handle(), async move {
        if let Ok(mut migrated) = take.await
            && migrated.conn.attach_tcp().is_ok()
        {
            run_loop(migrated).await;
        }
    });
    worker.task = task.abort_handle();
    drop(pool);
    let runtime = state.shard.as_ref().and_then(|ctx| ctx.runtime.upgrade());
    if let Some(ctx) = state.shard.as_mut() {
        ctx.swap(target, target_lease);
    }
    if give.send(state).is_ok()
        && let Some(runtime) = runtime
    {
        runtime.record_migration();
    }
    None
}

async fn run_loop(mut state: WorkerRun) {
    loop {
        // Nothing was sent ahead of the next reply: its status wait is a full latency.
        let mut idle_wire = false;
        let pipeline = &mut state.pipeline;
        if pipeline.in_flight.is_empty() {
            idle_wire = true;
            state.conn.link().set_backlog(Duration::ZERO);
            let request = if let Some(request) = pipeline.next_waiting() {
                request
            } else {
                settle(&mut state.conn, &mut pipeline.owner, &mut state.placed).await;
                if pipeline.owner.is_none() {
                    state.handover_deadline = None;
                }
                state.conn.link().set(Phase::Idle);
                let mut received = None;
                let idle = tokio::select! {
                    biased;
                    request = pipeline.rx.recv() => {
                        received = request;
                        Idle::Received
                    }
                    changed = state.placed.changed(), if state.placing => {
                        state.placing = changed.is_ok();
                        Idle::Placed
                    }
                    () = state.conn.hung_up() => Idle::HungUp,
                    () = tokio::time::sleep(state.config.idle_timeout) => Idle::TimedOut,
                };
                match idle {
                    Idle::Placed => continue,
                    Idle::Received => {
                        let Some(request) = received else {
                            state.slot.closing();
                            settle(&mut state.conn, &mut pipeline.owner, &mut state.placed).await;
                            let quit = state.conn.quit_verified().await;
                            drop(state.shard);
                            state.slot.goodbye(quit);
                            return;
                        };
                        request
                    }
                    Idle::HungUp => {
                        let host = std::mem::take(&mut pipeline.host);
                        drop(state.pipeline);
                        state.slot.changed.notify_waiters();
                        let reason = state.conn.hang_up_reason().await;
                        tracing::debug!(
                            host = host.as_str(),
                            %reason,
                            "provider closed an idle connection"
                        );
                        return;
                    }
                    Idle::TimedOut => {
                        let floor = if state.usage.as_ref().is_some_and(|u| u.exhausted()) {
                            0
                        } else {
                            state.config.min_connections
                        };
                        if state.slot.retire(&mut pipeline.rx, floor) {
                            // A request racing retirement can retry before QUIT.
                            let mut owner = pipeline.owner;
                            drop(state.pipeline);
                            state.slot.closing();
                            settle(&mut state.conn, &mut owner, &mut state.placed).await;
                            let quit = state.conn.quit_verified().await;
                            drop(state.shard);
                            state.slot.goodbye(quit);
                            return;
                        }
                        // A warm connection waits on, silent like a downloader's.
                        if let Some(ctx) = state.shard.as_mut()
                            && let Some((target, target_lease)) = ctx.maybe_rebalance()
                        {
                            match try_migrate(state, target, target_lease) {
                                Some(stayed) => state = stayed,
                                None => return,
                            }
                        }
                        continue;
                    }
                }
            };
            let next = request.owner();
            if next != pipeline.owner {
                if request.left() {
                    continue;
                }
                // Nothing is in flight: the switch falls between two owners' replies.
                state
                    .conn
                    .attribute(
                        request.diag.as_ref().map(|d| &d.meter),
                        next.is_some_and(|(_, uncapped)| uncapped),
                    )
                    .await;
                pipeline.owner = next;
                state.handover_deadline = None;
            }
            pipeline.enqueue(&mut state.conn, request, false);
        }
        if let Err(error) = state.conn.flush().await {
            pipeline.rx.close();
            let head = pipeline.in_flight.pop_front();
            dropped(&pipeline.host, &error, pipeline.queued());
            if let Some(request) = head {
                request.answer(Err(error), Duration::ZERO, None, false);
            }
            return;
        }
        let Some(mut request) = pipeline.in_flight.pop_front() else {
            continue;
        };
        let provider = request.tag.provider;
        request.tag.step(Step::Reading { provider });
        let abandoned = request.left();
        let link = Arc::clone(state.conn.link());
        link.set(if abandoned {
            Phase::Draining
        } else {
            Phase::Reply
        });
        let wait = request.tag.probe.as_ref().and_then(|p| p.wait.clone());
        let diag = request.diag.is_some();
        let progress = request.diag.as_ref().map(|d| Arc::clone(&d.progress));
        state.conn.serve(wait, abandoned, diag, progress);
        let before = state.conn.consumed();
        pipeline.reading = Reading {
            size: request.reply_size(),
            from: before,
        };
        let head = diag.then(Instant::now);
        let mut reply_wait = None;
        let mut body_from = None;
        let (result, cut) = {
            let (command, tag) = (&request.command, &request.tag);
            let read = async {
                if pipeline.in_flight.is_empty() {
                    state.conn.finish_follower().await?;
                }
                // Even a fully buffered reply should refill the window.
                poll_fn(|cx| {
                    pipeline.drive(&mut state.conn, cx);
                    Poll::Ready(())
                })
                .await;
                match command {
                    Command::Body => state
                        .conn
                        .read_body_pipelined(
                            tag.workload,
                            tag.progress.as_ref(),
                            tag.expect,
                            tag.needs_size,
                            Some(&mut *pipeline),
                            |wait| {
                                reply_wait = Some(wait);
                                body_from = Some(Instant::now());
                                tag.step(Step::Receiving { provider });
                            },
                        )
                        .await
                        .map(Some),
                    Command::Stat => state
                        .conn
                        .read_stat_pipelined(Some(&mut *pipeline))
                        .await
                        .map(|()| None),
                }
            };
            let mut read = pin!(read);
            // A caller that leaves mid-read shortens the wait for a silent provider.
            // Abandoned diagnostic replies on a detached pool close immediately so they
            // never hold account slots or bandwidth; on an enabled pool they drain up to
            // `HANDOVER_DRAIN` before closing so permits and background work stay bounded.
            match (request.reply.as_mut(), request.diag.as_ref()) {
                (_, Some(_)) if abandoned && state.detached => (Err(Error::Closed), true),
                (_, Some(_)) if abandoned => {
                    let deadline = *state
                        .handover_deadline
                        .get_or_insert_with(|| tokio::time::Instant::now() + HANDOVER_DRAIN);
                    match tokio::time::timeout_at(deadline, &mut read).await {
                        Ok(result) => (result, false),
                        Err(_) => (Err(Error::Closed), true),
                    }
                }
                _ if abandoned => (read.await, false),
                (Some(reply), _) => (
                    tokio::select! {
                        biased;
                        result = &mut read => result,
                        () = reply.closed() => {
                            link.leave();
                            read.await
                        }
                    },
                    false,
                ),
                (None, Some(diag)) => {
                    let left = tokio::select! {
                        biased;
                        result = &mut read => Ok(result),
                        () = diag.left.cancelled() => Err(()),
                        () = diag.done.closed() => Err(()),
                    };
                    match left {
                        Ok(result) => (result, false),
                        Err(()) if state.detached => (Err(Error::Closed), true),
                        Err(()) => {
                            link.leave();
                            let deadline = *state.handover_deadline.get_or_insert_with(|| {
                                tokio::time::Instant::now() + HANDOVER_DRAIN
                            });
                            match tokio::time::timeout_at(deadline, &mut read).await {
                                Ok(result) => (result, false),
                                Err(_) => (Err(Error::Closed), true),
                            }
                        }
                    }
                }
                (None, None) => (read.await, false),
            }
        };
        let (drain_cut, timing) = state.conn.served();
        if let (Some(wait), Some(from)) = (reply_wait, body_from) {
            if idle_wire {
                pipeline.pace.answered(wait);
            } else if let Some(sent) = request.sent {
                pipeline
                    .pace
                    .followed(wait, from.saturating_duration_since(sent));
            }
            // A missing article says nothing about the size of the others.
            if !matches!(result, Err(Error::NotFound | Error::Status { .. })) {
                pipeline
                    .pace
                    .delivered(state.conn.consumed() - before, from.elapsed());
            }
        } else if idle_wire {
            // A STAT is not measured, and must not hold back the next one either.
            pipeline.pace.doubtful = false;
        }
        if let Some(diag) = request.diag.as_mut() {
            diag.head = head;
            diag.body_wait = timing.body_wait;
            diag.wire_bytes = state.conn.consumed() - before;
        }
        if cut {
            pipeline.rx.close();
            if let Some(diag) = request.diag.as_ref()
                && (!state.detached || !diag.detached_armed.load(Ordering::Acquire))
            {
                begin_recovery_all(&diag.recovery, 1);
            }
            // Close the socket, finish TLS buffer accounting and free the slot before
            // delivering completions so the meter and occupied counts are settled.
            drop(state.conn);
            drop(state.shard);
            drop(state.slot);
            request.answer(Err(Error::Closed), timing.decode, reply_wait, false);
            return;
        }
        let reusable = result
            .as_ref()
            .map_or_else(Error::is_connection_reusable, |_| true);
        if let Err(error) = &result
            && !reusable
        {
            pipeline.rx.close();
            dropped(&pipeline.host, error, pipeline.queued());
        }
        // A dropped receiver means the caller was cancelled; the reply is drained anyway.
        request.answer(result, timing.decode, reply_wait, drain_cut);
        if !reusable {
            return;
        }
        if link.write_broken.load(Ordering::Relaxed) {
            if pipeline.in_flight.is_empty() {
                return;
            }
            continue;
        }
        if let Some(ctx) = state.shard.as_mut()
            && let Some((target, target_lease)) = ctx.maybe_rebalance()
        {
            match try_migrate(state, target, target_lease) {
                Some(stayed) => state = stayed,
                None => return,
            }
        }
    }
}

/// Expected now and then (provider resets, stalls); the requests are re-dispatched.
fn dropped(host: &str, error: &Error, requeued: usize) {
    tracing::debug!(host, reason = %error, requeued, "provider connection dropped");
}

/// The current reply is outside the queue. Its worker alone drives both
/// directions, including across cancellation and diagnostic handover.
pub(crate) struct Pipeline {
    in_flight: VecDeque<Request>,
    /// Taken from `unsent` as the next to send, but it has to wait for an empty wire.
    parked: Option<Request>,
    /// Received but not sent, so a caller that leaves costs nothing here.
    unsent: VecDeque<Request>,
    rx: mpsc::Receiver<Request>,
    owner: Owner,
    /// How many requests went out ahead of the oldest unsent one.
    overtaken: u8,
    depth: usize,
    host: String,
    changed: Arc<Notify>,
    reading: Reading,
    pace: Pace,
}

/// The reply being read: its stated size and the connection's byte count before it.
#[derive(Default)]
struct Reading {
    size: Option<u64>,
    from: u64,
}

/// How one connection answers and delivers. A command cannot be taken back once sent:
/// when its caller leaves, the whole reply is still drained, in front of the next seek.
/// So a command nobody waits for goes out only when the wire is about to run dry.
#[derive(Debug, Default)]
struct Pace {
    /// From a BODY sent on an idle connection to its status line.
    latency: Option<Duration>,
    /// What 1 KiB of a reply takes, with decoding and local bandwidth pacing.
    kib: Option<Duration>,
    /// What a BODY reply brought lately, for requests that do not state their size.
    size: u64,
    /// How long the wire usually waits for a reply that was asked for ahead. Not zero
    /// when the provider looks each article up only after the previous reply.
    gap: Duration,
    /// A reply came later than `latency` and `gap` explain. Nothing is sent ahead until
    /// the wire was idle once and the latency is measured again.
    doubtful: bool,
}

impl Pace {
    /// A reply shorter than this says little about the transfer rate.
    const MIN_SAMPLE: u64 = 64 * 1024;
    /// About 10 MB/s, to compare connections before their first reply.
    const ASSUMED_KIB: Duration = Duration::from_micros(100);
    /// The usual article, until the first reply shows what this connection reads.
    const ASSUMED_SIZE: u64 = 750_000;

    /// The status line of a BODY sent on an idle connection came after `wait`.
    fn answered(&mut self, wait: Duration) {
        let doubted = std::mem::take(&mut self.doubtful);
        self.latency = Some(match self.latency {
            // The second late reply in a row: the latency did go up.
            Some(known) if doubted && wait > known => wait,
            known => Self::smooth(known, wait),
        });
    }

    /// The status line of a BODY sent behind other replies came `wait` after the last of
    /// them. A busy connection is never idle, so only this shows that latency went up.
    fn followed(&mut self, wait: Duration, since_sent: Duration) {
        if let Some(known) = self.latency {
            // A command that had to go out late also waits, but not longer than `known`.
            self.doubtful |= wait > self.gap + known / 2 && since_sent > known + known / 2;
            self.gap = Self::smooth(Some(self.gap), wait);
        }
    }

    fn delivered(&mut self, bytes: u64, took: Duration) {
        self.size = if self.size == 0 {
            bytes
        } else {
            (self.size * 3 + bytes) / 4
        };
        if bytes >= Self::MIN_SAMPLE {
            let kib = u32::try_from(bytes / 1024).unwrap_or(u32::MAX);
            self.kib = Some(Self::smooth(self.kib, took / kib));
        }
    }

    fn smooth(old: Option<Duration>, sample: Duration) -> Duration {
        old.map_or(sample, |old| (old * 3 + sample) / 4)
    }

    /// Expected time until `bytes` of replies have arrived.
    fn time_for(&self, bytes: u64) -> Duration {
        let kib = u32::try_from(bytes / 1024).unwrap_or(u32::MAX);
        self.kib.unwrap_or(Self::ASSUMED_KIB).saturating_mul(kib)
    }

    /// Whether the next command must go out now, with `owed` reply bytes still to come,
    /// for its reply to follow without a gap. Half a latency of margin covers replies
    /// that take longer than usual. An unmeasured connection does not hold back.
    ///
    /// Until the current reply has `started`, the wire is not running low yet. Its first
    /// bytes are early enough to send the next command if the rest takes a latency.
    fn is_due(&self, owed: u64, started: bool) -> bool {
        match (self.latency, self.kib) {
            (Some(latency), Some(_)) => {
                let margin = if started { latency / 2 } else { Duration::ZERO };
                !self.doubtful && self.time_for(owed) <= latency + margin
            }
            _ => true,
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // Stop dispatch before any ticket wakes a waiter. Fields then drop
        // in the order their requests would have been answered.
        self.rx.close();
    }
}

impl Pipeline {
    const MAX_OVERTAKEN: u8 = 2;

    /// Sends what is due while the current reply arrives. A blocked write registers
    /// this task alongside the socket read. Keep exactly one unfinished command at the
    /// tail, even on a partial TLS write.
    ///
    /// Every read of the socket calls this, so a request whose caller leaves is noticed
    /// with the next bytes. One that a reader catches up with wakes this task itself,
    /// since the wire can be silent just then.
    pub(crate) fn drive(&mut self, conn: &mut Connection, cx: &mut Context<'_>) {
        while !conn.link().write_broken.load(Ordering::Relaxed) {
            match conn.poll_follower(cx) {
                Poll::Pending => break,
                Poll::Ready(Err(error)) => {
                    tracing::debug!(
                        host = self.host.as_str(),
                        reason = %error,
                        "provider pipeline write failed"
                    );
                    // Keep rx alive until earlier replies finish. Closing it now would
                    // also hide this worker from abort and release.
                    conn.link().write_broken.store(true, Ordering::Relaxed);
                    // The failed command is the tail, in front of the unsent requests.
                    let tail = [self.parked.take(), self.in_flight.pop_back()];
                    for request in tail.into_iter().flatten() {
                        self.unsent.push_front(request);
                    }
                    self.changed.notify_waiters();
                    break;
                }
                Poll::Ready(Ok(())) => {}
            }
            if self.parked.is_some() {
                break;
            }
            while let Poll::Ready(Some(request)) = self.rx.poll_recv(cx) {
                self.unsent.push_back(request);
            }
            // Before `next_due` looks, so a reader that arrives in between is not missed.
            for request in &self.unsent {
                if let Some(demand) = &request.tag.demand {
                    let _ = demand.poll_blocking(cx);
                }
            }
            let Some(request) = self.next_due(conn.consumed()) else {
                break;
            };
            self.enqueue(conn, request, true);
        }
        if conn.link().write_broken.load(Ordering::Relaxed) {
            self.release_unsent(cx);
        }
        conn.link().set_backlog(self.backlog(conn.consumed()));
    }

    /// Nothing more can be sent here, so what was not sent is tried elsewhere now and
    /// not after the replies to come. A diagnostic must report its end in order, when
    /// the connection closes.
    fn release_unsent(&mut self, cx: &mut Context<'_>) {
        while let Poll::Ready(Some(request)) = self.rx.poll_recv(cx) {
            self.unsent.push_back(request);
        }
        self.unsent.retain(|request| request.diag.is_some());
    }

    /// When a fetch a reader waits for could be answered here: after the replies to
    /// come and the fetches other readers wait for. Never zero, which means unknown.
    fn backlog(&self, consumed: u64) -> Duration {
        let awaited = self.unsent.iter().filter(|r| r.is_awaited());
        let awaited: u64 = awaited.map(|r| self.size_of(r.reply_size())).sum();
        let time = self.pace.time_for(self.owed(consumed) + awaited);
        time.max(Duration::from_nanos(1))
    }

    fn size_of(&self, stated: Option<u64>) -> u64 {
        stated.unwrap_or(match self.pace.size {
            0 => Pace::ASSUMED_SIZE,
            usual => usual,
        })
    }

    /// Reply bytes still to come for the commands already sent.
    fn owed(&self, consumed: u64) -> u64 {
        let read = consumed.saturating_sub(self.reading.from);
        let queued = self.in_flight.iter().map(|r| self.size_of(r.reply_size()));
        self.size_of(self.reading.size).saturating_sub(read) + queued.sum::<u64>()
    }

    /// The next request to send behind the replies still to come, if one is due.
    fn next_due(&mut self, consumed: u64) -> Option<Request> {
        let gone = |r: &Request| r.diag.is_none() && r.left();
        if self.unsent.front().is_some_and(gone) {
            self.overtaken = 0;
        }
        // Unsent, so dropping it frees its permits now. A diagnostic must still
        // report its end in order.
        self.unsent.retain(|r| !gone(r));
        // The current reply counts towards the depth.
        if self.in_flight.len() + 1 >= self.depth {
            return None;
        }
        let next = self.next_index();
        let request = self.unsent.get(next)?;
        let held_back =
            request.diag.is_none() && !request.is_awaited() && self.overtaken < Self::MAX_OVERTAKEN;
        let started = consumed > self.reading.from;
        if held_back && !self.pace.is_due(self.owed(consumed), started) {
            return None;
        }
        self.take_unsent(next)
    }

    /// Requests that are lost with the connection, behind the current one.
    fn queued(&self) -> usize {
        self.in_flight.len()
            + self.unsent.len()
            + usize::from(self.parked.is_some())
            + self.rx.len()
    }

    /// The first request of an idle connection, received earlier or parked.
    fn next_waiting(&mut self) -> Option<Request> {
        self.reading = Reading::default();
        self.parked
            .take()
            .or_else(|| self.take_unsent(self.next_index()))
    }

    /// Where the next request to send is in `unsent`: what a reader waits for goes
    /// first, the rest in order. A diagnostic keeps its place, and readers cannot hold
    /// up an older request forever.
    fn next_index(&self) -> usize {
        if self.overtaken >= Self::MAX_OVERTAKEN {
            return 0;
        }
        self.unsent
            .iter()
            .take_while(|r| r.diag.is_none())
            .position(Request::is_awaited)
            .unwrap_or(0)
    }

    fn take_unsent(&mut self, index: usize) -> Option<Request> {
        self.overtaken = if index == 0 { 0 } else { self.overtaken + 1 };
        self.unsent.remove(index)
    }

    fn enqueue(&mut self, conn: &mut Connection, mut request: Request, following: bool) {
        if request.left() {
            // Unsent production requests can release their permits immediately.
            // A cancelled diagnostic must publish its completion behind earlier
            // replies on this worker. Drop it when it reaches the head.
            if following && request.diag.is_some() {
                self.parked = Some(request);
            }
            return;
        }
        if request.owner() != self.owner {
            self.parked = Some(request);
            return;
        }
        let sent = match request.command {
            Command::Body => conn.send_body(&request.message_id),
            Command::Stat => conn.send_stat(&request.message_id),
        };
        match sent {
            Ok(()) => {
                if let Some(diag) = request.diag.as_mut() {
                    diag.sent = true;
                }
                request.sent = Some(Instant::now());
                self.in_flight.push_back(request);
            }
            Err(error) => request.answer(Err(error), Duration::ZERO, None, false),
        }
    }
}

async fn wait_until_skipped(breaker: &Breaker) {
    loop {
        let mut notified = pin!(breaker.notified());
        notified.as_mut().enable();
        if breaker.in_cooldown() {
            return;
        }
        notified.await;
    }
}

async fn wait_until_deferred(stall: &StallGuard) {
    loop {
        let mut notified = pin!(stall.notified());
        notified.as_mut().enable();
        if !stall.may_attempt(false) {
            return;
        }
        notified.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn admission_deadline_runs_from_the_promotion_a_wait_notices_late() {
        let wait = Duration::from_secs(10);
        let demand = Demand::read_ahead();
        let mut budget = AdmissionBudget::new(true, Some(&demand), wait);
        let reader_a = demand.block();
        assert!(budget.sync().is_some());
        drop(reader_a);
        let promoted = tokio::time::Instant::now();
        let _reader_b = demand.block();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let deadline = budget.sync().unwrap();
        assert!(
            deadline >= promoted + wait,
            "never before the new interval's budget"
        );
        assert!(
            deadline + Duration::from_millis(20) <= tokio::time::Instant::now() + wait,
            "the new interval started at the promotion, not when the wait noticed it"
        );
    }

    #[tokio::test]
    async fn probing_retry_spends_one_playback_interval_and_never_times_out_background() {
        let wait = Duration::from_secs(10);
        let demand = Demand::read_ahead();
        let mut background = AdmissionBudget::new(false, Some(&demand), wait);
        background.probing = true;
        assert_eq!(
            background.sync(),
            None,
            "background probe waits in its lane"
        );

        let mut playback = AdmissionBudget::new(true, Some(&demand), wait);
        playback.probing = true;
        let permit_wait = playback.sync().unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            playback.sync(),
            Some(permit_wait),
            "worker selection shares the permit wait's deadline"
        );
        assert!(playback.watch().is_none());
    }

    #[tokio::test]
    async fn expired_admission_reuses_an_idle_connection_but_never_opens_one() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(4)).unwrap();
        let deadline = Some(tokio::time::Instant::now());
        assert!(matches!(
            pool.worker(true, None, deadline).await,
            Err(Failure::Request(Error::Unavailable))
        ));
        assert_eq!(server.peak_connections(), 0);
        assert_eq!(pool.lock().connecting, 0);

        let Ok((_, load, _, connection)) = pool.worker(true, None, None).await else {
            panic!("a connection opens before admission expires");
        };
        drop(load);
        let Ok((_, load, _, reused)) = pool.worker(true, None, deadline).await else {
            panic!("an idle connection is reusable after admission expires");
        };
        assert_eq!(reused, connection);
        assert_eq!(server.peak_connections(), 1);
        drop(load);
        pool.abort();
    }

    fn login_pool(port: u16, max_connections: usize) -> Pool {
        let credentials = crate::Credentials {
            username: "user".into(),
            password: "secret".into(),
        };
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            Some(credentials),
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        Pool::new(endpoint, config, Downloads::new(max_connections)).unwrap()
    }

    #[test]
    fn a_refused_burst_counts_once_and_each_failed_probe_doubles_the_pause() {
        let start = Instant::now();
        let mut state = State::default();
        let at = |secs| start + Duration::from_secs(secs);
        assert_eq!(
            state.pause(PauseKind::Login, "no", start, at(1)),
            (true, LOGIN_PAUSE)
        );
        // Connects started with the first are refused in the same burst.
        let (new_run, _) = state.pause(PauseKind::Login, "no", start, at(2));
        assert!(!new_run);
        assert_eq!(state.pause.as_ref().map(|p| p.delay), Some(LOGIN_PAUSE));
        assert!(!state.may_dial(at(30)));
        assert_eq!(state.take_dials(4, at(30)), (0, None));

        // One probe once the pause ends; the rest wait for it.
        assert_eq!(state.take_dials(4, at(61)), (1, Some(1)));
        assert_eq!(state.take_dials(4, at(61)), (0, None));
        let mut probe = at(61);
        for expected in [120, 240, 480, 600, 600] {
            state.end_probe(state.probes);
            let (new_run, wait) = state.pause(PauseKind::Login, "no", probe, probe);
            assert!(!new_run);
            assert_eq!(wait, Duration::from_secs(expected));
            probe += wait;
        }
        // A different refusal starts its own ladder and warning.
        assert_eq!(
            state.pause(PauseKind::Limit, "full", probe, probe),
            (true, LIMIT_PAUSE)
        );
    }

    #[test]
    fn a_finished_probe_never_releases_a_newer_one() {
        let now = Instant::now();
        let mut state = State::default();
        state.pause(PauseKind::Login, "no", now, now);
        state.pause.as_mut().unwrap().until = now;
        let (_, old) = state.take_dials(1, now);
        // The old probe is refused: a new pause, and a retry takes the next probe
        // before the old slot is dropped.
        state.pause(PauseKind::Login, "no", now, now);
        state.pause.as_mut().unwrap().until = now;
        let (_, new) = state.take_dials(1, now);
        assert_ne!(old, new);
        state.end_probe(old.unwrap());
        assert!(!state.may_dial(now), "the newer probe still runs");
        assert_eq!(state.take_dials(1, now), (0, None));
        state.end_probe(new.unwrap());
        assert!(state.may_dial(now));
    }

    /// Accepts two connects: the first logs in after `slow`, the second is refused at once.
    async fn one_slow_login_one_refused(slow: Duration) -> u16 {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for accepted in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    write.write_all(b"200 ready\r\n").await.unwrap();
                    let mut lines = tokio::io::BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let reply: &[u8] = if !line.contains("PASS") {
                            b"381 more\r\n"
                        } else if accepted == 0 {
                            tokio::time::sleep(slow).await;
                            b"281 ok\r\n"
                        } else {
                            b"481 Authentication failed\r\n"
                        };
                        if write.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn a_login_finishing_after_a_refusal_ends_the_pause() {
        let port = one_slow_login_one_refused(Duration::from_millis(300)).await;
        let pool = login_pool(port, 2);
        pool.prewarm(2).await;
        let state = pool.lock();
        assert!(state.pause.is_none(), "a working login outranks a refusal");
        assert_eq!(state.live(), 1);
        drop(state);
        assert!(!pool.blocked());
        pool.abort();
    }

    #[tokio::test]
    async fn a_refused_login_with_a_live_connection_throttles_and_paces() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let pool = login_pool(server.addr().port(), 4);
        pool.prewarm(1).await;
        assert_eq!(server.logins(), 1);
        server.refuse_logins(Some("481 Authentication failed"));
        pool.prewarm(2).await;
        assert_eq!(server.logins(), 2);
        {
            let state = pool.lock();
            assert!(
                state.pause.is_none(),
                "the live connection proves the login"
            );
            assert!(state.throttle.is_some() && state.backoff.is_some());
            assert_eq!(state.live(), 1);
        }
        // Held by the backoff: no login until it ends.
        pool.prewarm(4).await;
        assert_eq!(server.logins(), 2);
        assert!(!pool.blocked());
        pool.abort();
    }

    #[tokio::test]
    async fn a_cancelled_probe_lets_the_next_one_go() {
        let server = infinidysk_testkit::LoopbackServer::start_impaired(
            Vec::new(),
            infinidysk_testkit::Impairment {
                handshake_delay: Duration::from_millis(500),
                ..infinidysk_testkit::Impairment::default()
            },
        )
        .await
        .unwrap();
        let pool = login_pool(server.addr().port(), 2);
        let now = Instant::now();
        pool.lock().pause(PauseKind::Login, "refused", now, now);
        pool.lapse_pause();
        let cancelled = tokio::time::timeout(Duration::from_millis(50), pool.retry()).await;
        assert!(cancelled.is_err());
        assert!(
            pool.lock()
                .pause
                .as_ref()
                .is_some_and(|p| p.probing.is_none())
        );
        assert!(!pool.blocked(), "the next connect may still probe");
        assert_eq!(pool.retry().await, Ok(()));
        assert!(pool.paused().is_none());
        pool.abort();
    }

    #[tokio::test]
    async fn a_probe_that_cannot_reach_the_server_ends_the_pause() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let pool = login_pool(port, 2);
        let now = Instant::now();
        pool.lock().pause(PauseKind::Login, "refused", now, now);
        let reason = pool.retry().await.expect_err("unreachable");
        assert!(reason.contains("Could not reach"), "{reason}");
        assert!(pool.paused().is_none(), "not another refused login");
        assert_eq!(pool.connect_error().as_deref(), Some(&*reason));
    }

    #[tokio::test]
    async fn concurrent_retries_share_one_login() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let pool = login_pool(server.addr().port(), 2);
        let (first, second) = tokio::join!(pool.retry(), pool.retry());
        assert_eq!((first, second), (Ok(()), Ok(())));
        assert_eq!(server.logins(), 1);
        pool.abort();
    }

    /// A STAT pool on `listener`'s port: one connection, four requests deep.
    fn stat_pool(listener: &tokio::net::TcpListener) -> Arc<Pool> {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            listener.local_addr().unwrap().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        Arc::new(Pool::new(endpoint, config, Downloads::new(8)).unwrap())
    }

    /// A tag whose steps land in `trace` under `segment` and whose permit is counted.
    fn traced(trace: &Arc<infinidysk_core::trace::Trace>, segment: u32) -> Tag {
        Tag {
            workload: Workload::Health,
            probe: Some(Probe {
                trace: Some(Arc::clone(trace)),
                wait: None,
                watch: None,
                segment,
                hedge: false,
                size: 0,
                held: Some(Arc::new(SlotTracker::default())),
            }),
            ..Tag::UNTRACKED
        }
    }

    #[tokio::test]
    async fn early_admission_rolls_back_and_holds_the_pool_cap_through_drain() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 1, 64_000);
        let id = corpus.articles[0].message_id.clone();
        let server = infinidysk_testkit::LoopbackServer::start(corpus.articles)
            .await
            .unwrap();
        let limit = Duration::from_secs(5);
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            limit,
        )
        .unwrap();
        let downloads = Downloads::new(4);
        let pool = Arc::new(
            Pool::new(
                endpoint,
                PoolConfig {
                    max_connections: 4,
                    pipeline_depth: 1,
                    idle_timeout: Duration::from_secs(60),
                    min_connections: 0,
                },
                Arc::clone(&downloads),
            )
            .unwrap(),
        );
        pool.prewarm(4).await;
        let (seen, primary) = server.hold_article(&id);
        let read = tokio::spawn({
            let pool = Arc::clone(&pool);
            let id = id.clone();
            async move { pool.body(&id).await }
        });
        tokio::time::timeout(limit, seen).await.unwrap().unwrap();
        let trace = Arc::new(infinidysk_core::trace::Trace::new(100));
        let mut tag = traced(&trace, 1);
        tag.workload = Workload::Stream;
        tag.probe.as_mut().unwrap().hedge = true;
        tag.hedge = Some(HedgeHint {
            provider: Some(tag.provider),
            connection: pool
                .lock()
                .workers
                .iter()
                .find(|w| w.load.load(Ordering::Relaxed) != 0)
                .map(|w| w.link.id),
        });
        let attempt = |reserve| pool.try_early_body(&id, tag.clone(), Duration::ZERO, reserve);
        // Local admission succeeds, but shared admission would leave no headroom.
        assert!(attempt(3).is_none());
        assert_eq!(pool.admission.available_permits(), 3);
        assert_eq!(downloads.available_permits(), 3);
        assert_eq!(pool.stream_busy(), 1);
        assert_eq!(pool.lock().early.load(Ordering::Relaxed), 0);
        let (seen, duplicate) = server.hold_article(&id);
        let rx = attempt(1).unwrap();
        tokio::time::timeout(limit, seen).await.unwrap().unwrap();
        drop(rx);
        tokio::task::yield_now().await;
        assert!(attempt(1).is_none());
        assert_eq!(pool.lock().early.load(Ordering::Relaxed), 1);
        assert_eq!(pool.stream_busy(), 2);
        assert_eq!(downloads.available_permits(), 2);
        assert_eq!(server.body_commands(), 2);
        duplicate.send(()).unwrap();
        primary.send(()).unwrap();
        read.await.unwrap().unwrap();
        released(&pool, &[&tag]).await;
        assert_eq!(downloads.available_permits(), 4);
        assert_eq!(pool.stream_busy(), 0);
        assert_eq!(pool.lock().early.load(Ordering::Relaxed), 0);
        let (grants, outcomes) = attempts(&trace, 1);
        assert_eq!((grants, outcomes.len()), (1, 1));
    }

    /// Each attempt of `segment`: its permit grant and how it ended, exactly once each.
    fn attempts(trace: &infinidysk_core::trace::Trace, segment: u32) -> (usize, Vec<Outcome>) {
        let (records, dropped) = trace.records();
        assert_eq!(dropped, 0);
        let (mut permitted, mut done) = (0, Vec::new());
        for record in records {
            match record.event {
                infinidysk_core::trace::Event::Segment {
                    segment: s,
                    step: Step::Permitted { .. },
                    ..
                } if s == segment => permitted += 1,
                infinidysk_core::trace::Event::Segment {
                    segment: s,
                    step: Step::Done { outcome, .. },
                    ..
                } if s == segment => done.push(outcome),
                _ => {}
            }
        }
        (permitted, done)
    }

    /// Every permit is back and no request still counts one as held.
    async fn released(pool: &Pool, tags: &[&Tag]) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while pool.free_permits() != pool.total_permits() || pool.busy() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("every permit is released");
        for tag in tags {
            let held = tag.probe.as_ref().and_then(|p| p.held.as_ref()).unwrap();
            assert_eq!(held.total_held(), 0);
        }
    }

    #[test]
    fn a_measured_connection_asks_for_more_one_and_a_half_latencies_early() {
        let mut pace = Pace::default();
        assert!(
            pace.is_due(u64::MAX, true),
            "unmeasured: as before, up to the depth"
        );
        pace.answered(Duration::from_millis(40));
        pace.delivered(1024, Duration::from_secs(1));
        assert!(pace.is_due(u64::MAX, true), "a short reply is no measure");
        // 10 MB/s: 60 ms are 600 KiB.
        pace.delivered(1_000 * 1024, Duration::from_millis(100));
        assert!(pace.is_due(600 * 1024, true));
        assert!(!pace.is_due(601 * 1024, true));
        // The current reply has not started: its first bytes come early enough.
        assert!(pace.is_due(400 * 1024, false));
        assert!(!pace.is_due(401 * 1024, false));
        assert_eq!(pace.time_for(1_000 * 1024), Duration::from_millis(100));
        // One slow reply moves both a quarter of the way.
        pace.answered(Duration::from_millis(80));
        pace.delivered(1_000 * 1024, Duration::from_millis(500));
        assert_eq!(pace.latency, Some(Duration::from_millis(50)));
        assert_eq!(pace.time_for(1_000 * 1024), Duration::from_millis(200));
    }

    #[test]
    fn a_late_reply_has_the_latency_measured_again() {
        let ms = Duration::from_millis;
        let mut pace = Pace::default();
        pace.answered(ms(20));
        pace.delivered(1_000 * 1024, ms(100));
        // Its command went out late, or the usual wait of this provider.
        pace.followed(ms(20), ms(25));
        assert!(pace.is_due(0, true));
        // 100 ms after it was sent: the latency went up. Nothing more is sent ahead.
        pace.followed(ms(70), ms(100));
        assert!(!pace.is_due(0, true));
        pace.answered(ms(100));
        assert_eq!(pace.latency, Some(ms(100)));
        assert!(pace.is_due(0, true));
        // A provider that always makes the wire wait is not measured again each time.
        for _ in 0..20 {
            pace.followed(ms(60), ms(200));
        }
        pace.answered(ms(100));
        pace.followed(ms(80), ms(200));
        assert!(pace.is_due(0, true));
    }

    /// A connection reading a reply of `size` from byte 1,000 on, with requests that
    /// have this demand unsent. 40 ms latency, 10 MB/s.
    fn reading(
        size: Option<u64>,
        unsent: Vec<Demand>,
    ) -> (Pipeline, Vec<oneshot::Receiver<Reply>>) {
        let mut callers = Vec::new();
        let unsent = unsent.into_iter().map(|demand| {
            let (reply, caller) = oneshot::channel();
            callers.push(caller);
            Request {
                command: Command::Body,
                message_id: "unsent@test".into(),
                reply: Some(reply),
                tag: Tag {
                    workload: Workload::Stream,
                    demand: Some(demand),
                    ..Tag::UNTRACKED
                },
                started: Instant::now(),
                recorded: false,
                ticket: None,
                diag: None,
                sent: None,
            }
        });
        let mut pipeline = Pipeline {
            in_flight: VecDeque::new(),
            parked: None,
            unsent: unsent.collect(),
            rx: mpsc::channel(1).1,
            owner: None,
            overtaken: 0,
            depth: 4,
            host: String::new(),
            changed: Arc::default(),
            reading: Reading { size, from: 1_000 },
            pace: Pace::default(),
        };
        pipeline.pace.answered(Duration::from_millis(40));
        (pipeline, callers)
    }

    #[test]
    fn a_burst_on_an_idle_connection_waits_for_the_first_reply_to_start() {
        const SIZE: u64 = 500 * 1024;
        let (mut pipeline, _callers) = reading(Some(SIZE), vec![Demand::read_ahead()]);
        // The reply takes 50 ms: longer than one latency, shorter than one and a half.
        pipeline.pace.delivered(SIZE, Duration::from_millis(50));
        assert!(pipeline.next_due(1_000).is_none(), "nothing arrived yet");
        assert!(pipeline.next_due(1_001).is_some(), "the reply started");
    }

    /// An import does not state sizes. Guessing too much would leave the wire dry
    /// between small articles.
    #[test]
    fn an_unstated_size_counts_as_the_usual_reply_of_this_connection() {
        let (mut pipeline, _callers) = reading(None, vec![Demand::read_ahead()]);
        // 10 MB/s and 200 KiB each: 20 ms are less than a latency, 80 ms are not.
        pipeline
            .pace
            .delivered(200 * 1024, Duration::from_millis(20));
        assert_eq!(pipeline.owed(1_000), 200 * 1024);
        assert!(pipeline.next_due(1_000).is_some());
        let (mut pipeline, _callers) = reading(None, vec![Demand::read_ahead()]);
        pipeline
            .pace
            .delivered(800 * 1024, Duration::from_millis(80));
        assert!(pipeline.next_due(1_001).is_none());
    }

    #[test]
    fn readers_overtake_an_older_request_only_so_often() {
        const SIZE: u64 = 800 * 1024;
        let overtakes = usize::from(Pipeline::MAX_OVERTAKEN);
        let mut unsent = vec![Demand::read_ahead()];
        unsent.extend((0..=overtakes).map(|_| Demand::blocking()));
        let (mut pipeline, _callers) = reading(Some(SIZE), unsent);
        pipeline.pace.delivered(SIZE, Duration::from_millis(80));
        pipeline.depth = 1;
        assert!(pipeline.next_due(1_001).is_none(), "the pipeline is full");
        pipeline.depth = 2;
        for _ in 0..overtakes {
            assert!(pipeline.next_due(1_001).unwrap().is_awaited());
        }
        assert!(!pipeline.next_due(1_001).unwrap().is_awaited());
        assert!(pipeline.next_due(1_001).unwrap().is_awaited());
    }

    /// Its completion ends the lease, so playback must not keep it waiting.
    #[test]
    fn a_reader_does_not_overtake_a_diagnostic() {
        let unsent = vec![Demand::read_ahead(), Demand::blocking()];
        let (mut pipeline, _callers) = reading(Some(1), unsent);
        let (done, _completions) = mpsc::unbounded_channel();
        pipeline.unsent[0].diag = Some(Box::new(Diag::new(
            0,
            0,
            0,
            Arc::default(),
            false,
            done,
            CancellationToken::new(),
            Arc::from([]),
            Arc::default(),
            Arc::default(),
        )));
        assert!(pipeline.next_due(1_001).unwrap().diag.is_some());
        assert!(pipeline.next_due(1_001).unwrap().is_awaited());
    }

    /// Until it is answered, nothing else tests whether the provider recovered.
    #[test]
    fn a_recovery_probe_is_not_held_back_as_read_ahead() {
        const SIZE: u64 = 800 * 1024;
        let breaker = Arc::new(Breaker::new());
        let ordinary = breaker.attempt(false).unwrap();
        breaker
            .attempt(false)
            .unwrap()
            .finish(BreakerOutcome::Fatal);
        breaker.lapse();
        let stall = Arc::new(StallGuard::new());
        stall.demote();
        stall.lapse();
        let probes = [(breaker.attempt(false), None), (None, stall.attempt(false))];
        for (attempt, stall) in probes {
            assert!(attempt.is_some() || stall.is_some());
            let unsent = vec![Demand::read_ahead(), Demand::read_ahead()];
            let (mut pipeline, _callers) = reading(Some(SIZE), unsent);
            pipeline.pace.delivered(SIZE, Duration::from_millis(80));
            pipeline.unsent[0].tag.attempt = Some(ordinary.clone());
            assert!(pipeline.next_due(1_001).is_none(), "both are read-ahead");
            let probe = &mut pipeline.unsent[1];
            probe.message_id = "probe@test".into();
            (probe.tag.attempt, probe.tag.stall) = (attempt, stall);
            assert_eq!(pipeline.next_due(1_001).unwrap().message_id, "probe@test");
            assert!(pipeline.next_due(1_001).is_none(), "the other still waits");
        }
    }

    #[test]
    fn the_backlog_counts_waiting_fetches_and_is_never_zero_while_reading() {
        const SIZE: u64 = 200 * 1024;
        let wait = |unsent| {
            let (mut pipeline, _callers) = reading(Some(SIZE), unsent);
            pipeline.pace.delivered(SIZE, Duration::from_millis(20));
            (pipeline.backlog(1_000), pipeline.backlog(1_000 + SIZE * 2))
        };
        let last_bytes = Duration::from_nanos(1);
        assert_eq!(wait(vec![]), (Duration::from_millis(20), last_bytes));
        assert_eq!(
            wait(vec![Demand::read_ahead()]).0,
            Duration::from_millis(20)
        );
        assert_eq!(wait(vec![Demand::blocking()]).0, Duration::from_millis(40));
    }

    #[tokio::test]
    async fn read_ahead_stays_unsent_until_the_wire_runs_low() {
        let both = async {
            tokio::join!(
                a_reader_overtakes_unsent_read_ahead(false),
                a_reader_overtakes_unsent_read_ahead(true),
            )
        };
        tokio::time::timeout(Duration::from_secs(20), both)
            .await
            .expect("no step waits forever");
    }

    /// A reader's fetch overtakes read-ahead that is still unsent, an abandoned one is
    /// never sent, and the rest goes out before the wire runs dry. The reader's fetch is
    /// new, or with `promoted` unsent read-ahead itself until its reader gets there. The
    /// wire is silent then, so only the promotion can wake the worker.
    async fn a_reader_overtakes_unsent_read_ahead(promoted: bool) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        const SIZE: usize = 256 * 1024;
        let corpus = infinidysk_testkit::Corpus::generate(1025, 5, SIZE);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            listener.local_addr().unwrap().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Arc::new(Pool::with_own_downloads(endpoint, config).unwrap());
        let [measured, head, ahead, left, seek] = [0, 1, 2, 3, 4].map(|i| {
            let article = &corpus.articles[i];
            (article.message_id.clone(), article.wire.clone())
        });
        let (mid_head, reached) = oneshot::channel();
        let (nothing_sent, quiet) = oneshot::channel();
        let server = {
            let (measured, head) = (measured.clone(), head.clone());
            let (ahead, seek) = (ahead.clone(), seek.clone());
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(read).lines();
                write.write_all(b"200 ready\r\n").await.unwrap();
                let asks = |(id, _): &(String, Vec<u8>)| format!("BODY <{id}>");
                let status = |(id, _): &(String, Vec<u8>)| format!("222 0 <{id}>\r\n");

                // Answered after about 20 ms, delivered in about 400 ms.
                assert_eq!(lines.next_line().await.unwrap().unwrap(), asks(&measured));
                tokio::time::sleep(Duration::from_millis(20)).await;
                write.write_all(status(&measured).as_bytes()).await.unwrap();
                for chunk in measured.1.chunks(measured.1.len() / 8 + 1) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    write.write_all(chunk).await.unwrap();
                }

                // A quarter of the head: about 300 ms are still to come.
                assert_eq!(lines.next_line().await.unwrap().unwrap(), asks(&head));
                write.write_all(status(&head).as_bytes()).await.unwrap();
                let (first, rest) = head.1.split_at(SIZE / 4);
                write.write_all(first).await.unwrap();
                mid_head.send(()).unwrap();
                let early = tokio::time::timeout(Duration::from_millis(150), lines.next_line());
                assert!(early.await.is_err(), "read-ahead was sent too early");
                nothing_sent.send(()).unwrap();
                assert_eq!(lines.next_line().await.unwrap().unwrap(), asks(&seek));
                write.write_all(rest).await.unwrap();

                // The last bytes of the seek's reply make the read-ahead due.
                write.write_all(status(&seek).as_bytes()).await.unwrap();
                let (most, last) = seek.1.split_at(seek.1.len() - 1024);
                write.write_all(most).await.unwrap();
                assert_eq!(lines.next_line().await.unwrap().unwrap(), asks(&ahead));
                write.write_all(last).await.unwrap();
                write.write_all(status(&ahead).as_bytes()).await.unwrap();
                write.write_all(&ahead.1).await.unwrap();
                assert!(lines.next_line().await.unwrap().is_none(), "nothing else");
            })
        };

        let trace = Arc::new(infinidysk_core::trace::Trace::new(1024));
        let tag = |segment, demand: Demand| {
            let mut tag = traced(&trace, segment);
            tag.probe.as_mut().unwrap().size = u32::try_from(SIZE).unwrap();
            tag.workload = Workload::Stream;
            tag.demand = Some(demand);
            tag
        };
        let fetch = |(id, _): &(String, Vec<u8>), tag: &Tag| {
            let (pool, id, tag) = (Arc::clone(&pool), id.clone(), tag.clone());
            tokio::spawn(async move { pool.fetch(Command::Body, &id, &tag).await })
        };
        let tags = [0, 1].map(|segment| tag(segment, Demand::blocking()));
        let demand = if promoted {
            Demand::read_ahead()
        } else {
            Demand::blocking()
        };
        let seek_tag = tag(4, demand.clone());
        let [ahead_tag, left_tag] = [2, 3].map(|segment| tag(segment, Demand::read_ahead()));
        assert!(fetch(&measured, &tags[0]).await.unwrap().is_ok());
        let head = fetch(&head, &tags[1]);
        reached.await.unwrap();
        let ahead = fetch(&ahead, &ahead_tag);
        let left = fetch(&left, &left_tag);
        let early = promoted.then(|| fetch(&seek, &seek_tag));
        while pool.busy() < 3 + usize::from(promoted) {
            tokio::task::yield_now().await;
        }
        left.abort();
        let _ = left.await;
        quiet.await.unwrap();
        let _reader = demand.block();
        let seek = early.unwrap_or_else(|| fetch(&seek, &seek_tag));
        for (fetch, index) in [(head, 1), (seek, 4), (ahead, 2)] {
            let body = fetch.await.unwrap().ok().unwrap().unwrap();
            assert_eq!(body.data[..], corpus.data[index * SIZE..][..SIZE]);
        }
        released(&pool, &[&ahead_tag, &left_tag]).await;
        pool.abort();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_connection_that_cannot_write_lets_go_of_unsent_requests() {
        tokio::time::timeout(Duration::from_secs(20), unsent_requests_move_on())
            .await
            .expect("no step waits forever");
    }

    /// What was not sent is tried elsewhere at once, not after the replies to come.
    async fn unsent_requests_move_on() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 3, 64 * 1024);
        let server = infinidysk_testkit::LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let pool = Arc::new(plain_pool(server.addr().port(), 2));
        let fetch = |index: usize| {
            let (pool, id) = (Arc::clone(&pool), corpus.articles[index].message_id.clone());
            let tag = Tag {
                workload: Workload::Stream,
                demand: Some(Demand::blocking()),
                ..Tag::UNTRACKED
            };
            tokio::spawn(async move { pool.fetch(Command::Body, &id, &tag).await })
        };
        // Both connections are in the middle of a reply.
        let mut heads = Vec::new();
        for (index, article) in corpus.articles.iter().enumerate().take(2) {
            let (seen, release) = server.hold_trailer(&article.message_id);
            heads.push((fetch(index), release));
            seen.await.unwrap();
        }
        let links: Vec<_> = {
            let state = pool.lock();
            state.workers.iter().map(|w| Arc::clone(&w.link)).collect()
        };
        assert_eq!(links.len(), 2);
        for link in &links {
            link.fail_followers.store(true, Ordering::Relaxed);
        }
        let next = fetch(2);
        let within = Duration::from_secs(2);
        tokio::time::timeout(within, async {
            while !links.iter().all(|l| l.write_broken.load(Ordering::Relaxed)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the request moves on to the other connection");
        // The first connection to finish its reply makes room for a new one.
        let (slow, last) = heads.pop().unwrap();
        let (head, release) = heads.pop().unwrap();
        release.send(()).unwrap();
        for (fetch, index) in [(head, 0), (next, 2)] {
            let reply = tokio::time::timeout(within, fetch).await;
            let body = reply.expect("in time").unwrap().ok().unwrap().unwrap();
            assert_eq!(body.data[..], corpus.data[index * 64 * 1024..][..64 * 1024]);
        }
        assert!(!slow.is_finished());
        last.send(()).unwrap();
        assert!(slow.await.unwrap().is_ok(), "its reply still arrived");
        assert_eq!(server.body_commands(), 3, "nothing was sent twice");
    }

    #[tokio::test]
    async fn a_failed_write_keeps_only_sent_requests_and_diagnostics() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut conn = Connection::connect(&endpoint).await.unwrap();
        conn.link().fail_followers.store(true, Ordering::Relaxed);
        let unsent = [(); 6].map(|()| Demand::read_ahead());
        let (mut pipeline, mut callers) = reading(Some(1), unsent.into());
        let (tx, rx) = mpsc::channel(1);
        pipeline.rx = rx;
        let mut take = || pipeline.unsent.pop_front().unwrap();
        let (sent, failed, parked, received) = (take(), take(), take(), take());
        conn.send_body(&failed.message_id).unwrap();
        pipeline.in_flight.extend([sent, failed]);
        pipeline.parked = Some(parked);
        assert!(tx.try_send(received).is_ok());
        // Left in `unsent`: an ordinary request and a diagnostic.
        let (done, mut completions) = mpsc::unbounded_channel();
        pipeline.unsent[1].diag = Some(Box::new(Diag::new(
            0,
            0,
            0,
            Arc::default(),
            false,
            done,
            CancellationToken::new(),
            Arc::from([]),
            Arc::default(),
            Arc::default(),
        )));
        poll_fn(|cx| {
            pipeline.drive(&mut conn, cx);
            Poll::Ready(())
        })
        .await;
        let let_go: Vec<_> = callers
            .iter_mut()
            .map(|c| matches!(c.try_recv(), Err(oneshot::error::TryRecvError::Closed)))
            .collect();
        assert_eq!(let_go, [false, true, true, true, true, false]);
        assert_eq!(pipeline.in_flight.len(), 1);
        assert!(completions.try_recv().is_err());
        drop(pipeline);
        assert!(
            completions.try_recv().is_ok(),
            "it ends with the connection"
        );
    }

    #[tokio::test]
    async fn a_waiting_reader_gets_the_connection_that_clears_first() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let pool = plain_pool(server.addr().port(), 2);
        pool.prewarm(2).await;
        // The first connection owes one long reply, the second two short ones.
        let mut held = Vec::new();
        for _ in 0..2 {
            let Ok((_, load, ..)) = pool.worker(true, None, None).await else {
                panic!("a warm worker");
            };
            held.push(load);
        }
        let workers: Vec<_> = pool
            .lock()
            .workers
            .iter()
            .map(|w| (Arc::clone(&w.link), Arc::clone(&w.load)))
            .collect();
        let [(long, _), (short, short_load)] = &workers[..] else {
            panic!("two workers");
        };
        long.set_backlog(Duration::from_millis(300));
        short.set_backlog(Duration::from_millis(30));
        held.push(Load::watched(short_load, &pool.changed));
        let choose = async |demand: Demand| {
            let mut budget = AdmissionBudget::new(true, Some(&demand), STREAM_WAIT);
            let step = pool.worker_with_budget(true, None, &mut budget, None, None, None, None);
            match step.await {
                Ok(WorkerStep::Worker((_, _, ahead, id))) => (ahead, id),
                _ => panic!("no worker"),
            }
        };
        assert_eq!(choose(Demand::blocking()).await, (2, short.id));
        assert_eq!(
            choose(Demand::read_ahead()).await,
            (1, long.id),
            "least load"
        );
        // The first pick is not counted there yet, so a second reader goes elsewhere.
        assert_eq!(choose(Demand::blocking()).await, (1, long.id));
        drop(held);
        pool.abort();
    }

    /// Greets, then answers each STAT with `223 0 <answer(id)>` until the socket closes.
    async fn answer_stats(
        stream: tokio::net::TcpStream,
        answer: impl Fn(&str) -> String,
    ) -> Vec<String> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (read, mut write) = stream.into_split();
        write.write_all(b"200 ready\r\n").await.unwrap();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let mut seen = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let id = line
                .strip_prefix("STAT <")
                .and_then(|l| l.strip_suffix('>'));
            let id = id.expect("only STAT is sent").to_owned();
            let reply = format!("223 0 <{}>\r\n", answer(&id));
            if write.write_all(reply.as_bytes()).await.is_err() {
                break;
            }
            seen.push(id);
        }
        seen
    }

    #[tokio::test]
    async fn a_swapped_reply_retires_the_socket_and_each_request_completes_once() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pool = stat_pool(&listener);
        let server = {
            let pool = Arc::clone(&pool);
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                let mut lines = tokio::io::BufReader::new(read).lines();
                assert_eq!(lines.next_line().await.unwrap().unwrap(), "STAT <h@test>");
                // `h` holds the connection until `x` and `y` are queued behind it, so the
                // worker sends both before it reads a reply to either.
                while pool.busy() < 3 {
                    tokio::task::yield_now().await;
                }
                write.write_all(b"223 0 <h@test>\r\n").await.unwrap();
                assert_eq!(lines.next_line().await.unwrap().unwrap(), "STAT <x@test>");
                assert_eq!(lines.next_line().await.unwrap().unwrap(), "STAT <y@test>");
                // `y`'s reply first: `x` must not take it as its own.
                write.write_all(b"223 0 <y@test>\r\n").await.unwrap();
                // The client drops this socket rather than read on.
                assert!(lines.next_line().await.unwrap().is_none());
                let (fresh, _) = listener.accept().await.unwrap();
                let mut seen = answer_stats(fresh, str::to_owned).await;
                seen.sort();
                assert_eq!(seen, ["x@test", "y@test"]);
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), listener.accept())
                        .await
                        .is_err()
                );
            })
        };
        pool.prewarm(1).await;

        let trace = Arc::new(infinidysk_core::trace::Trace::new(1024));
        let (h, x, y) = (traced(&trace, 0), traced(&trace, 1), traced(&trace, 2));
        let (rh, rx, ry) = tokio::join!(
            pool.fetch(Command::Stat, "h@test", &h),
            pool.fetch(Command::Stat, "x@test", &x),
            pool.fetch(Command::Stat, "y@test", &y),
        );
        assert!(matches!((rh, rx, ry), (Ok(None), Ok(None), Ok(None))));
        released(&pool, &[&h, &x, &y]).await;
        pool.abort();
        server.await.unwrap();

        assert_eq!(attempts(&trace, 0), (1, vec![Outcome::Retrieved]));
        // `x` got the wrong article; `y`, queued behind it, was lost with the socket.
        let wrong = Outcome::NotRetrieved(Reason::Protocol);
        assert_eq!(attempts(&trace, 1), (2, vec![wrong, Outcome::Retrieved]));
        let lost = Outcome::NotRetrieved(Reason::Network);
        assert_eq!(attempts(&trace, 2), (2, vec![lost, Outcome::Retrieved]));
    }

    #[tokio::test]
    async fn a_provider_that_keeps_answering_another_article_stops_at_the_retry_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pool = stat_pool(&listener);
        let accepts = Arc::new(AtomicUsize::new(0));
        let server = {
            let accepts = Arc::clone(&accepts);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    accepts.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(answer_stats(stream, |_| "other@test".to_owned()));
                }
            })
        };

        let trace = Arc::new(infinidysk_core::trace::Trace::new(1024));
        let tag = traced(&trace, 0);
        // Bounded, so retries that never stop fail the test instead of hanging it.
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            pool.fetch(Command::Stat, "x@test", &tag),
        )
        .await
        .expect("retries stop at the limit");
        assert!(matches!(result, Err(Failure::Request(Error::WrongArticle))));
        released(&pool, &[&tag]).await;
        pool.abort();
        server.abort();

        assert_eq!(accepts.load(Ordering::SeqCst), MAX_RETRIES + 1);
        let wrong = Outcome::NotRetrieved(Reason::Protocol);
        assert_eq!(
            attempts(&trace, 0),
            (MAX_RETRIES + 1, vec![wrong; MAX_RETRIES + 1])
        );
    }

    #[test]
    fn slow_failing_retries_keep_doubling_the_backoff() {
        let start = Instant::now();
        let mut state = State::default();
        assert!(state.back_off(start, start, false));
        // Each retry starts as the hold ends and takes 6 s to fail.
        let mut retry = start + CONNECT_BACKOFF;
        for _ in 0..6 {
            assert!(!state.back_off(retry, retry + Duration::from_secs(6), false));
            retry = state.backoff.map_or(retry, |b| b.until);
        }
        let backoff = state.backoff.map(|b| (b.delay, b.failures));
        assert_eq!(backoff, Some((MAX_CONNECT_BACKOFF, 7)));
    }

    #[tokio::test]
    async fn transient_eof_after_accept_does_not_throttle_pool_limit() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            // Connection 1 stays open and healthy.
            let (mut first, _) = listener.accept().await.unwrap();
            first.write_all(b"200 ready\r\n").await.unwrap();
            first.flush().await.unwrap();
            // Connection 2 accepts TCP then closes immediately (EOF at Stage::Greeting).
            let (second, _) = listener.accept().await.unwrap();
            drop(second);
            // Keep connection 1 alive until the test ends.
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(first);
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(8)).unwrap();
        pool.prewarm(1).await;
        assert_eq!(pool.live(), 1);

        // Second connect hits transient EOF after accept: must back off, NOT clamp throttle.
        let (reserved, probe) = {
            let mut state = pool.lock();
            let result = state.reserve_dials(1, config.max_connections, Instant::now());
            drop(state);
            result
        };
        assert_eq!(reserved, 1);
        let opened = pool.open(pool.slot(probe), None).await;
        assert!(
            matches!(opened, Ok(None)),
            "connection limit refusal returns Ok(None)"
        );
        {
            let state = pool.lock();
            assert!(
                state.throttle.is_none(),
                "transient EOF must not clamp pool limit: {:?}",
                state.throttle
            );
            assert!(
                state.backoff.is_some(),
                "transient failure still paces retries"
            );
            assert_eq!(state.limit(config.max_connections), 4);
        }

        pool.abort();
        server.abort();
    }

    #[tokio::test]
    async fn explicit_connection_limit_still_throttles_pool_limit() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            first.write_all(b"200 ready\r\n").await.unwrap();
            first.flush().await.unwrap();
            let (mut second, _) = listener.accept().await.unwrap();
            second
                .write_all(b"502 too many connections\r\n")
                .await
                .unwrap();
            second.flush().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(first);
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(8)).unwrap();
        pool.prewarm(1).await;
        assert_eq!(pool.live(), 1);

        let (reserved, probe) = {
            let mut state = pool.lock();
            let result = state.reserve_dials(1, config.max_connections, Instant::now());
            drop(state);
            result
        };
        assert_eq!(reserved, 1);
        let opened = pool.open(pool.slot(probe), None).await;
        assert!(
            matches!(opened, Ok(None)),
            "connection limit refusal returns Ok(None)"
        );
        {
            let state = pool.lock();
            assert_eq!(
                state.throttle.map(|(limit, _)| limit),
                Some(1),
                "502 connection limit must clamp throttle to live connections"
            );
            assert_eq!(state.limit(config.max_connections), 1);
        }

        pool.abort();
        server.abort();
    }

    #[tokio::test]
    async fn greeting_timeout_and_non_refusal_status_do_not_throttle_pool_limit() {
        use tokio::io::AsyncWriteExt;

        // 1. Handshake timeout at Stage::Greeting: backs off, does not throttle, and
        //    still surfaces Error::Timeout to the breaker.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            first.write_all(b"200 ready\r\n").await.unwrap();
            first.flush().await.unwrap();
            // Connection 2 accepts TCP and never greets (Timeout at Stage::Greeting).
            let (second, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop((first, second));
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_millis(250),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(8)).unwrap();
        pool.prewarm(1).await;
        let (reserved, probe) = {
            let mut state = pool.lock();
            let result = state.reserve_dials(1, config.max_connections, Instant::now());
            drop(state);
            result
        };
        assert_eq!(reserved, 1);
        let opened = pool.open(pool.slot(probe), None).await;
        assert!(matches!(opened, Err(Failure::Request(Error::Timeout))));
        {
            let state = pool.lock();
            let (throttled, backed_off) = (state.throttle.is_some(), state.backoff.is_some());
            drop(state);
            assert!(!throttled);
            assert!(backed_off);
        }
        pool.abort();
        server.abort();

        // 2. Pure unit check on `is_refusal`: only explicit ConnectionLimit / AuthRejected
        //    clamp immediately; raw unexplained 502/503 status, EOF and timeout do not.
        assert!(is_refusal(&Error::ConnectionLimit {
            code: 502,
            reply: "too many connections".into(),
        }));
        assert!(is_refusal(&Error::AuthRejected {
            code: 481,
            reply: "authentication failed".into(),
        }));
        assert!(!is_refusal(&Error::Status {
            code: 502,
            reply: "service unavailable".into(),
        }));
        assert!(!is_refusal(&Error::Status {
            code: 503,
            reply: "temporary error".into(),
        }));
        assert!(!is_refusal(&Error::Closed));
        assert!(!is_refusal(&Error::Timeout));
    }

    #[tokio::test]
    async fn repeated_silent_eof_after_backoff_throttles_pool_limit() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            first.write_all(b"200 ready\r\n").await.unwrap();
            first.flush().await.unwrap();
            // Connections 2 and 3 are accepted and silently closed (silent limit).
            for _ in 0..2 {
                let (dropped, _) = listener.accept().await.unwrap();
                drop(dropped);
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(first);
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(8)).unwrap();
        pool.prewarm(1).await;

        let dial_one = || {
            let mut state = pool.lock();
            let (r, p) = state.reserve_dials(1, config.max_connections, Instant::now());
            drop(state);
            assert_eq!(r, 1);
            p
        };

        // First silent EOF: backs off without clamping the pool limit.
        let p1 = dial_one();
        assert!(matches!(pool.open(pool.slot(p1), None).await, Ok(None)));
        {
            let mut state = pool.lock();
            assert!(state.throttle.is_none());
            // Expire the backoff window so the second connect starts as a post-backoff retry.
            let backoff = state.backoff.as_mut().expect("backoff set");
            backoff.until = Instant::now();
            drop(state);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;

        // Second silent EOF after backoff: clamps pool limit to live connections (1).
        let p2 = dial_one();
        assert!(matches!(pool.open(pool.slot(p2), None).await, Ok(None)));
        {
            let state = pool.lock();
            let throttled = state.throttle.map(|(limit, _)| limit);
            let limit = state.limit(config.max_connections);
            drop(state);
            assert_eq!(throttled, Some(1));
            assert_eq!(limit, 1);
        }

        pool.abort();
        server.abort();
    }

    #[tokio::test]
    async fn concurrent_post_backoff_eof_still_throttles_pool_limit() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = oneshot::channel::<()>();
        let (drop_tx, drop_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            first.write_all(b"200 ready\r\n").await.unwrap();
            first.flush().await.unwrap();
            // Connection 2 accepts TCP, waits for a sibling dial to extend backoff, then
            // closes silently (EOF at Stage::Greeting).
            let (second, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            let _ = drop_rx.await;
            drop(second);
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(first);
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(8)).unwrap();
        pool.prewarm(1).await;

        // Seed an already-elapsed post-accept backoff within the same retry window
        // (`started < b.until + b.delay`).
        {
            let mut state = pool.lock();
            let now = Instant::now();
            state.back_off(now, now, true);
            state.backoff.as_mut().expect("backoff set").until = now;
            drop(state);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;

        let probe = {
            let mut state = pool.lock();
            let (r, p) = state.reserve_dials(1, config.max_connections, Instant::now());
            drop(state);
            assert_eq!(r, 1);
            p
        };
        let dial = tokio::spawn(pool.open(pool.slot(probe), None));
        accepted_rx.await.unwrap();

        // Simulate a concurrent sibling dial failing at Tcp first and extending backoff.until
        // past `dial`'s start time before `dial` observes its post-accept EOF.
        {
            let mut state = pool.lock();
            let now = Instant::now();
            state.back_off(now, now, false);
            drop(state);
        }
        let _ = drop_tx.send(());
        assert!(matches!(dial.await.unwrap(), Ok(None)));
        {
            let state = pool.lock();
            let throttled = state.throttle.map(|(limit, _)| limit);
            drop(state);
            assert_eq!(throttled, Some(1));
        }

        pool.abort();
        server.abort();
    }

    #[tokio::test]
    async fn old_or_tcp_backoff_does_not_clamp_single_post_accept_eof() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            first.write_all(b"200 ready\r\n").await.unwrap();
            first.flush().await.unwrap();
            for _ in 0..2 {
                let (dropped, _) = listener.accept().await.unwrap();
                drop(dropped);
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(first);
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(8)).unwrap();
        pool.prewarm(1).await;

        let dial_one = || {
            let mut state = pool.lock();
            let (r, p) = state.reserve_dials(1, config.max_connections, Instant::now());
            drop(state);
            assert_eq!(r, 1);
            p
        };

        // 1. A recent TCP-only backoff (`reached == false`) must NOT cause a single
        //    post-accept greeting EOF to clamp the pool.
        {
            let mut state = pool.lock();
            let now = Instant::now();
            state.back_off(now, now, false);
            state.backoff.as_mut().expect("backoff set").until = now;
            drop(state);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        let p1 = dial_one();
        assert!(matches!(pool.open(pool.slot(p1), None).await, Ok(None)));
        {
            let state = pool.lock();
            let throttled = state.throttle.is_some();
            drop(state);
            assert!(
                !throttled,
                "TCP-only backoff must not cause post-accept clamp"
            );
        }

        // 2. A stale post-accept backoff (`started >= b.until + b.delay`) must NOT cause
        //    a later single greeting EOF to clamp the pool.
        {
            let mut state = pool.lock();
            let now = Instant::now();
            let backoff = state.backoff.as_mut().expect("backoff set");
            backoff.reached = true;
            backoff.delay = Duration::from_millis(1);
            backoff.until = now;
            drop(state);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        let p2 = dial_one();
        assert!(matches!(pool.open(pool.slot(p2), None).await, Ok(None)));
        {
            let state = pool.lock();
            let throttled = state.throttle.is_some();
            drop(state);
            assert!(!throttled, "stale backoff must not cause post-accept clamp");
        }

        pool.abort();
        server.abort();
    }

    #[tokio::test]
    async fn equal_load_worker_selection_rotates_across_connections() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 3,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(6)).unwrap();
        pool.prewarm(3).await;

        // Idle picks prefer the lowest-index healthy socket rather than rotating
        // onto cold-CWND sockets.
        let mut idle_picks = Vec::new();
        for _ in 0..3 {
            let Ok((_, load, _, id)) = pool.worker(true, None, None).await else {
                panic!("worker should be selected");
            };
            idle_picks.push(id);
            drop(load);
        }
        assert_eq!(idle_picks[0], idle_picks[1]);
        assert_eq!(idle_picks[1], idle_picks[2]);

        // Hold one request on every socket so all three are equally busy (load == 1), then
        // verify pipelined picks rotate across all three sockets.
        let mut held = Vec::new();
        for _ in 0..3 {
            let Ok((_, load, _, _)) = pool.worker(true, None, None).await else {
                panic!("worker should be selected");
            };
            held.push(load);
        }
        let mut picked = Vec::new();
        for _ in 0..6 {
            let Ok((_, load, _, id)) = pool.worker(true, None, None).await else {
                panic!("worker should be selected");
            };
            picked.push(id);
            drop(load);
        }
        drop(held);
        assert_ne!(picked[0], picked[1]);
        assert_ne!(picked[1], picked[2]);
        assert_ne!(picked[0], picked[2]);
        assert_eq!(&picked[..3], &picked[3..]);
        pool.abort();
    }

    #[tokio::test]
    async fn worker_selection_deprioritizes_stalled_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            // Accept two connections and stall any command sent to either so the real
            // worker task enters and remains in Phase::Reply.
            let mut tasks = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                tasks.push(tokio::spawn(async move {
                    stream.write_all(b"200 ready\r\n").await.unwrap();
                    let mut buf = [0u8; 256];
                    let _ = stream.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }));
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(tasks);
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(3),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Arc::new(Pool::new(endpoint, config, Downloads::new(8)).unwrap());
        pool.prewarm(2).await;

        // Dispatch a real STAT so one worker enters Phase::Reply and stalls past
        // STALL_SUSPECT_AGE (500 ms) while still inside reply_timeout (3 s).
        let stalled_req = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move {
                pool.fetch(Command::Stat, "stall@test", &Tag::UNTRACKED)
                    .await
            }
        });
        let stalled_id = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let found = {
                    let state = pool.lock();
                    state
                        .workers
                        .iter()
                        .find(|w| w.link.is_suspected_stalled(STALL_SUSPECT_AGE))
                        .map(|w| w.link.id)
                };
                if let Some(id) = found {
                    return id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("one worker should become suspected stalled in Reply");

        // Hold one load on the healthy worker so both workers have equal load == 1.
        let Ok((_, healthy_load, _, healthy_id)) = pool.worker(true, None, None).await else {
            panic!("healthy worker should be chosen");
        };
        assert_ne!(healthy_id, stalled_id);

        // Even with equal load, new requests pipeline onto the healthy socket.
        for _ in 0..3 {
            let Ok((_, load, _, picked)) = pool.worker(true, None, None).await else {
                panic!("healthy worker should be chosen");
            };
            assert_eq!(
                picked, healthy_id,
                "healthy socket must beat suspected-stalled one"
            );
            drop(load);
        }

        drop(healthy_load);
        stalled_req.abort();
        pool.abort();
        server.abort();
    }

    #[tokio::test]
    async fn stream_pipelines_on_live_connection_after_peer_connect_patience() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            // First connection greets right away; second hangs before greeting.
            let (mut first, _) = listener.accept().await.unwrap();
            first.write_all(b"200 ready\r\n").await.unwrap();
            let (_second, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(first);
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Arc::new(Pool::new(endpoint, config, Downloads::new(8)).unwrap());

        // Open and hold the first connection busy.
        let Ok((_, load1, _, id1)) = pool.worker(true, None, None).await else {
            panic!("first worker should open");
        };

        // Start a peer task that claims the second slot and hangs during handshake.
        let peer = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move { pool.worker(false, None, None).await }
        });
        // Wait until the peer connect is in flight.
        tokio::time::timeout(Duration::from_secs(1), async {
            while pool.lock().connecting == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("peer connect should start");

        // Another stream request waits roughly PEER_CONNECT_PATIENCE (200 ms) rather
        // than the full 2 s connect timeout, then pipelines onto id1.
        let started = Instant::now();
        let Ok((_, load2, ahead, picked)) = pool.worker(true, None, None).await else {
            panic!("stream should pipeline on live worker");
        };
        let waited = started.elapsed();
        assert_eq!(picked, id1);
        assert_eq!(ahead, 1);
        assert!(
            waited >= Duration::from_millis(150) && waited < Duration::from_millis(900),
            "stream waited {waited:?}, expected near PEER_CONNECT_PATIENCE"
        );

        drop(load2);
        drop(load1);
        peer.abort();
        pool.abort();
        server.abort();
    }

    #[tokio::test]
    async fn fresh_hedge_fails_over_on_peer_connect_patience_before_fallback_timer() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            // First connection greets right away; second hangs before greeting.
            let (mut first, _) = listener.accept().await.unwrap();
            first.write_all(b"200 ready\r\n").await.unwrap();
            let (_second, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(first);
        });

        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Arc::new(Pool::new(endpoint, config, Downloads::new(8)).unwrap());

        // Hold the sole live connection busy; an unidentified hedge cannot pipeline on it.
        let Ok((_, load1, _, _)) = pool.worker(true, None, None).await else {
            panic!("first worker should open");
        };
        let peer = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move { pool.worker(false, None, None).await }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while pool.lock().connecting == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("peer connect should start");

        // The fallback timer is far away, so only peer patience can end these waits.
        let fresh = Fresh {
            avoid: None,
            fallback_at: tokio::time::Instant::now() + Duration::from_secs(5),
        };
        let started = Instant::now();
        assert!(
            matches!(
                pool.wait_fresh_ready(fresh, None).await,
                Err(Failure::Request(Error::Unavailable))
            ),
            "pre-wait fails over once peer patience expires with no fallback socket"
        );
        assert!(
            matches!(
                pool.worker(true, Some(fresh), None).await,
                Err(Failure::Request(Error::Unavailable))
            ),
            "worker() also fails over once peer patience expires with no fallback socket"
        );
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_secs(1),
            "hedge waited {waited:?}, expected about two peer connect patience windows"
        );

        drop(load1);
        peer.abort();
        pool.abort();
        server.abort();
    }

    #[tokio::test]
    async fn fresh_hedge_waits_without_permit_and_falls_back_to_non_avoided_socket() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let downloads = Downloads::new(4);
        let pool = Arc::new(Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap());
        pool.prewarm(2).await;

        let Ok((_, load1, _, id1)) = pool.worker(true, None, None).await else {
            panic!("first worker should open");
        };
        let Ok((_, load2, _, id2)) = pool.worker(true, None, None).await else {
            panic!("second worker should open");
        };
        assert_ne!(id1, id2);

        // Fresh hedge avoiding id1 waits until fallback_at without holding a download
        // permit, then falls back onto id2. Use a 200 ms window for generous CI margin.
        let fallback_at = tokio::time::Instant::now() + Duration::from_millis(200);
        let fresh = Fresh {
            avoid: Some(id1),
            fallback_at,
        };
        let wait_task = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move { pool.wait_fresh_ready(fresh, None).await }
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            !wait_task.is_finished(),
            "hedge should still be waiting for an idle socket"
        );
        assert_eq!(
            downloads.available_permits(),
            4,
            "pre-wait must not hold a download permit"
        );
        assert!(
            wait_task.await.unwrap().is_ok(),
            "fallback arms once fallback_at elapses"
        );

        let Ok((_, hedge_load, _, picked)) = pool.worker(true, Some(fresh), None).await else {
            panic!("hedge should fall back to id2");
        };
        assert_eq!(picked, id2, "hedge must avoid id1 and pipeline onto id2");

        // Waking early when a non-avoided worker becomes idle before fallback_at.
        let long_fresh = Fresh {
            avoid: Some(id1),
            fallback_at: tokio::time::Instant::now() + Duration::from_secs(5),
        };
        let early_wait = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move { pool.wait_fresh_ready(long_fresh, None).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!early_wait.is_finished());
        drop(hedge_load);
        drop(load2);
        let woken = tokio::time::timeout(Duration::from_millis(500), early_wait)
            .await
            .expect("pre-wait should wake as soon as id2 becomes idle")
            .unwrap();
        assert!(
            woken.is_ok(),
            "idle non-avoided socket satisfies wait_fresh_ready"
        );

        drop(load1);
        pool.abort();
    }

    #[tokio::test]
    async fn fresh_hedge_returns_unavailable_when_only_avoided_socket_exists() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(4)).unwrap();
        let Ok((_, load1, _, id1)) = pool.worker(true, None, None).await else {
            panic!("sole worker should open");
        };

        let fresh = Fresh {
            avoid: Some(id1),
            fallback_at: tokio::time::Instant::now() + FRESH_FALLBACK_WAIT,
        };
        assert!(
            matches!(
                pool.wait_fresh_ready(fresh, None).await,
                Err(Failure::Request(Error::Unavailable))
            ),
            "a single-socket pool whose only worker is avoided cannot rescue it"
        );
        assert!(
            matches!(
                pool.worker(true, Some(fresh), None).await,
                Err(Failure::Request(Error::Unavailable))
            ),
            "worker() also rejects pipelining onto the sole avoided socket"
        );

        drop(load1);
        pool.abort();
    }

    #[tokio::test]
    async fn fresh_hedge_fails_fast_during_connect_backoff_when_only_avoided_socket_is_live() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(4)).unwrap();
        let Ok((_, load1, _, id1)) = pool.worker(true, None, None).await else {
            panic!("first worker should open");
        };

        // Hold spare dials in a long connect backoff while only the avoided socket is live.
        {
            let mut state = pool.lock();
            let now = Instant::now();
            state.back_off(now, now, false);
            state.backoff.as_mut().expect("backoff set").until = now + Duration::from_secs(10);
        }

        let fresh = Fresh {
            avoid: Some(id1),
            fallback_at: tokio::time::Instant::now() + Duration::from_millis(50),
        };
        let started = Instant::now();
        assert!(
            matches!(
                pool.wait_fresh_ready(fresh, None).await,
                Err(Failure::Request(Error::Unavailable))
            ),
            "pre-wait must fail fast at fallback_at instead of sitting through connect backoff"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "wait_fresh_ready waited {:?}",
            started.elapsed()
        );
        assert!(
            matches!(
                pool.worker(true, Some(fresh), None).await,
                Err(Failure::Request(Error::Unavailable))
            ),
            "worker() must also fail fast instead of holding a permit across connect backoff"
        );

        drop(load1);
        pool.abort();
    }

    #[tokio::test]
    async fn non_fresh_request_yields_last_idle_connection_to_waiting_fresh_hedge() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(8)).unwrap();
        pool.prewarm(2).await;

        // Hold one worker busy; leave the other idle.
        let Ok((_, busy_load, _, busy_id)) = pool.worker(true, None, None).await else {
            panic!("first worker should be chosen");
        };
        let waiting_hedge = FreshWaiter::enter(&pool, None);

        // Regular stream request should pipeline onto the busy healthy socket instead of
        // taking the last idle socket reserved for the waiting hedge.
        let Ok((_, regular_load, ahead, picked)) = pool.worker(true, None, None).await else {
            panic!("regular stream should pipeline onto busy worker");
        };
        assert_eq!(picked, busy_id);
        assert_eq!(ahead, 1);
        drop(regular_load);
        drop(waiting_hedge);

        // A hedge that avoids the last idle socket cannot use it, so it is not reserved.
        let idle_id = pool
            .lock()
            .workers
            .iter()
            .find(|w| w.load.load(Ordering::Relaxed) == 0)
            .map(|w| w.link.id)
            .expect("one worker should be idle");
        let _avoiding_hedge = FreshWaiter::enter(&pool, Some(idle_id));
        let Ok((_, regular_load, ahead, picked)) = pool.worker(true, None, None).await else {
            panic!("regular stream should take the idle worker");
        };
        assert_eq!(picked, idle_id);
        assert_eq!(ahead, 0);

        drop(regular_load);
        drop(busy_load);
        pool.abort();
    }

    #[tokio::test]
    async fn has_fresh_fallback_accepts_sole_idle_socket_but_rejects_sole_busy_socket() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(4)).unwrap();

        let Ok((_, load, _, id)) = pool.worker(true, None, None).await else {
            panic!("sole worker should open");
        };
        assert!(
            !pool.has_fresh_fallback(None, STALL_SUSPECT_AGE),
            "sole busy socket must be rejected when avoided id is unknown"
        );
        assert!(
            !pool.has_fresh_fallback(Some(id), STALL_SUSPECT_AGE),
            "avoided busy socket must be rejected"
        );

        drop(load);
        assert!(pool.stream_ready(Lane::Blocking, Some(1024), None, false));
        assert!(!pool.stream_ready(Lane::Blocking, Some(1024), Some(id), false));
        assert!(
            pool.has_fresh_fallback(None, STALL_SUSPECT_AGE),
            "sole recovered idle socket must be accepted when avoided id is unknown"
        );
        assert!(
            !pool.has_fresh_fallback(Some(id), STALL_SUSPECT_AGE),
            "avoided socket must still be rejected even when idle"
        );

        pool.abort();
    }

    #[tokio::test]
    async fn hedge_capacity_requires_the_article_weight_on_both_budgets() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pool = stat_pool(&listener);
        for budget in [pool.admission(), pool.downloads()] {
            let held = tokio::time::timeout(
                Duration::from_secs(1),
                budget.acquire(downloads::Request::Blocking, budget.available_permits() - 1),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(pool.stream_ready(Lane::Blocking, Some(1_000_000), None, false));
            assert!(!pool.stream_ready(Lane::Blocking, Some(1_000_001), None, false));
            drop(held);
            assert!(pool.stream_ready(Lane::Blocking, Some(1_000_001), None, false));
        }
    }

    #[tokio::test]
    async fn finish_attempt_charges_only_current_blocking_interval_and_nothing_when_demoted() {
        let demand = Demand::read_ahead();

        // Scenario 1: promoted, then demoted to read-ahead and waited past the full budget
        // before `finish_attempt` runs. Nothing is charged because the wait is speculative.
        let mut budget = AdmissionBudget::new(true, Some(&demand), Duration::from_millis(120));
        budget.start_attempt();
        let blocker_a = demand.block();
        assert!(budget.sync().is_some());
        tokio::time::sleep(Duration::from_millis(40)).await;
        drop(blocker_a);
        tokio::time::sleep(Duration::from_millis(150)).await;
        budget.finish_attempt();
        assert_eq!(
            budget.remaining,
            Duration::from_millis(120),
            "demoted read-ahead time must not exhaust the admission budget"
        );

        // Scenario 2: promoted (epoch 1), demoted while waiting, then re-promoted by a new
        // reader (epoch 2). `finish_attempt` must charge only epoch 2's elapsed time.
        let mut budget = AdmissionBudget::new(true, Some(&demand), Duration::from_millis(200));
        budget.start_attempt();
        let blocker_1 = demand.block();
        assert!(budget.sync().is_some());
        tokio::time::sleep(Duration::from_millis(60)).await;
        drop(blocker_1);
        tokio::time::sleep(Duration::from_millis(180)).await;
        let _blocker_2 = demand.block();
        tokio::time::sleep(Duration::from_millis(20)).await;
        budget.finish_attempt();
        assert!(
            budget.remaining >= Duration::from_millis(100)
                && budget.remaining < Duration::from_millis(200),
            "only the active blocking interval (~20 ms) should be charged on reader handoff, remaining = {:?}",
            budget.remaining
        );
    }

    #[tokio::test]
    async fn sync_admission_clamps_and_regrows_under_state_lock() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::with_own_downloads(endpoint, config).unwrap();
        assert_eq!(pool.total_permits(), 8);
        assert_eq!(pool.background_total_permits(), 6);

        // Simulate a throttle down to 1 connection (cap 2, reserve 0).
        {
            let mut state = pool.lock();
            pool.throttled.store(true, Ordering::Release);
            let (cap, reserve) = effective_admission(1, config.pipeline_depth);
            pool.admission.update_limits(cap, reserve);
            state.throttle = Some((1, Instant::now()));
        }
        assert_eq!(pool.total_permits(), 2);
        assert_eq!(pool.background_total_permits(), 2);
        assert!(pool.throttled.load(Ordering::Acquire));

        // Fill the throttled budget and park a waiter to prove regrowth wakes it.
        let held = pool
            .admission
            .acquire(downloads::Request::Background, 2)
            .await
            .unwrap();
        let waiter = tokio::spawn({
            let admission = Arc::clone(&pool.admission);
            async move { admission.acquire(downloads::Request::Background, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "waiter stays parked while throttled");

        // After enough throttle steps to reach max_connections, sync_admission regrows
        // both admission limits, wakes parked waiters, and clears throttle state.
        {
            let mut state = pool.lock();
            let past = Instant::now()
                .checked_sub(THROTTLE_STEP * 4)
                .expect("monotonic clock elapsed past 4 throttle steps");
            state.throttle = Some((1, past));
        }
        assert_eq!(pool.total_permits(), 8);
        assert_eq!(pool.background_total_permits(), 6);
        assert!(!pool.throttled.load(Ordering::Acquire));
        assert!(pool.lock().throttle.is_none());
        let woke = tokio::time::timeout(Duration::from_millis(200), waiter)
            .await
            .expect("sync_admission regrowth wakes parked waiters")
            .unwrap();
        assert!(woke.is_some());
        drop(woke);
        drop(held);
    }

    #[tokio::test]
    async fn slot_start_syncs_elapsed_throttle_regrowth_and_wakes_waiters() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        };
        let pool = Pool::with_own_downloads(endpoint, config).unwrap();

        // Open one connection, then simulate a throttle clamped at 1 connection whose
        // first THROTTLE_STEP has elapsed (regrown limit = 2) before sync_admission ran.
        assert_eq!(
            pool.lock()
                .reserve_dials(1, config.max_connections, Instant::now())
                .0,
            1
        );
        assert!(
            pool.open(pool.slot(None), None)
                .await
                .ok()
                .flatten()
                .is_some()
        );

        let past = Instant::now()
            .checked_sub(THROTTLE_STEP)
            .expect("monotonic clock elapsed past 1 throttle step");
        {
            let mut state = pool.lock();
            pool.throttled.store(true, Ordering::Release);
            let (cap, reserve) = effective_admission(1, config.pipeline_depth);
            pool.admission.update_limits(cap, reserve);
            state.throttle = Some((1, past));
        }
        let held = pool
            .admission
            .acquire(downloads::Request::Background, 2)
            .await
            .unwrap();
        let waiter = tokio::spawn({
            let admission = Arc::clone(&pool.admission);
            async move { admission.acquire(downloads::Request::Background, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "waiter stays parked at throttled cap"
        );

        // Opening the second connection brings `open == regrown` (2 == 2): Slot::start
        // must still widen admission to 4, wake the waiter, and keep the throttle clock.
        assert_eq!(
            pool.lock()
                .reserve_dials(1, config.max_connections, Instant::now())
                .0,
            1
        );
        assert!(
            pool.open(pool.slot(None), None)
                .await
                .ok()
                .flatten()
                .is_some()
        );

        assert_eq!(pool.admission.total_permits(), 4);
        assert_eq!(pool.lock().throttle, Some((1, past)));
        let woke = tokio::time::timeout(Duration::from_millis(200), waiter)
            .await
            .expect("Slot::start wakes waiters when throttle has regrown")
            .unwrap();
        assert!(woke.is_some());
        drop(woke);
        drop(held);
    }

    /// A provider that greets and logs in but never answers anything after that.
    async fn mute_server() -> u16 {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    write.write_all(b"200 ready\r\n").await.unwrap();
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(_)) = lines.next_line().await {}
                    drop(write);
                });
            }
        });
        port
    }

    fn plain_pool(port: u16, max_connections: usize) -> Pool {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(30),
            min_connections: 0,
        };
        Pool::with_own_downloads(endpoint, config).unwrap()
    }

    async fn settled(pool: &Pool) {
        for _ in 0..400 {
            if pool.occupied() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let state = pool.lock();
        assert_eq!(
            (state.slots, state.connecting, state.closing_sockets),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn every_slot_has_one_owner_through_failed_dials_close_and_quit() {
        // Failed dials release their slot and their connecting count.
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        let pool = plain_pool(dead_port, 3);
        pool.prewarm(3).await;
        settled(&pool).await;

        // A closing socket keeps its slot, counted apart from serving and connecting
        // ones, until its QUIT ends.
        let pool = plain_pool(mute_server().await, 2);
        pool.prewarm(2).await;
        assert_eq!(pool.live(), 2);
        assert_eq!(pool.closing_sockets(), 0);
        let owner = pool.ownership();
        pool.close();
        for _ in 0..100 {
            if pool.closing_sockets() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(pool.closing_sockets(), 2, "unanswered QUIT keeps the slot");
        assert_eq!(pool.live(), 2);
        assert_eq!(pool.lock().connecting, 0);
        drop(pool);
        assert_eq!(
            owner.sockets(),
            (2, 0, 2),
            "the dropped pool's sockets stay visible"
        );
        for _ in 0..400 {
            if owner.sockets().0 == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(owner.sockets(), (0, 0, 0));

        // A retired route stops connects; every reservation is returned.
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let pool = plain_pool(server.addr().port(), 2);
        pool.prewarm(1).await;
        pool.retire();
        pool.prewarm(2).await;
        settled(&pool).await;
        assert_eq!(server.quit_commands(), 1);
    }

    #[tokio::test]
    async fn verified_quit_reports_the_goodbye_and_its_absence() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let conn = Connection::connect(&endpoint).await.unwrap();
        conn.quit_verified().await.unwrap();

        let endpoint = Endpoint::new(
            "127.0.0.1",
            mute_server().await,
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let conn = Connection::connect(&endpoint).await.unwrap();
        assert!(matches!(conn.quit_verified().await, Err(Error::Timeout)));

        let mut conn = Connection::connect(&endpoint).await.unwrap();
        conn.send_stat("owed@test").unwrap();
        assert!(matches!(
            conn.quit_verified().await,
            Err(Error::InvalidArgument(_))
        ));
    }

    #[tokio::test]
    async fn a_refused_replacement_after_a_diagnostic_close_paces_without_pausing() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 1, 4096);
        let id = corpus.articles[0].message_id.clone();
        let server = infinidysk_testkit::LoopbackServer::start_limited(corpus.articles, 1)
            .await
            .unwrap();
        // Another client still holds the account's one slot, as a provider that has
        // not yet released a just-closed socket would.
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let lingering = Connection::connect(&endpoint).await.unwrap();
        let pool = plain_pool(server.addr().port(), 2);
        pool.begin_recovery(1);

        let refused = pool.body(&id).await;
        assert!(
            matches!(refused, Err(Error::ConnectionLimit { .. })),
            "{refused:?}"
        );
        assert!(pool.paused().is_none(), "no limit pause during the grace");
        assert_eq!(pool.lock().throttle, None);
        assert!(
            pool.blocked(),
            "requests fall back while the next connect waits"
        );
        let logins = || server.peak_connections();
        let before = logins();
        assert!(matches!(pool.body(&id).await, Err(Error::Unavailable)));
        assert_eq!(logins(), before, "no second connect inside the pacing step");

        lingering.quit_verified().await.unwrap();
        tokio::time::sleep(RECOVERY_STEPS[0]).await;
        assert!(!pool.blocked());
        pool.body(&id).await.unwrap();
        assert!(
            pool.lock().recovery(Instant::now()).is_none(),
            "one slot replaced"
        );
        assert!(pool.paused().is_none());
    }

    #[tokio::test]
    async fn a_burst_of_refused_replacements_takes_one_recovery_step() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 1, 4096);
        let server = infinidysk_testkit::LoopbackServer::start_limited(corpus.articles, 1)
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        // The provider still counts the account's one slot.
        let _lingering = Connection::connect(&endpoint).await.unwrap();
        let pool = plain_pool(server.addr().port(), 4);
        pool.begin_recovery(3);

        // Three replacements start together and are all refused.
        pool.prewarm(3).await;
        settled(&pool).await;
        let mut state = pool.lock();
        assert!(state.pause.is_none());
        let recovery = *state.recovery(Instant::now()).unwrap();
        drop(state);
        assert!(recovery.refused);
        assert_eq!(recovery.attempts, 1, "one burst, one step");
        assert_eq!(
            recovery.next_at - recovery.refused_at,
            RECOVERY_STEPS[0],
            "the first delay, not the last"
        );
    }

    #[tokio::test]
    async fn only_the_recovery_probe_lets_the_next_recovery_connect_go() {
        let pool = plain_pool(9, 4);
        pool.begin_recovery(2);
        let start = Instant::now();
        // Two connects of a burst are still running when the first refusal lands.
        pool.lock().reserve(2);
        let (first, second) = (pool.slot(None), pool.slot(None));
        let refused = start + Duration::from_millis(10);
        {
            let mut state = pool.lock();
            let recovery = state.recovery(refused).unwrap();
            recovery.refuse(start, refused, None);
            recovery.refuse(start, refused + Duration::from_millis(5), None);
            let recovery = *recovery;
            drop(state);
            assert_eq!(recovery.attempts, 1);
            assert_eq!(recovery.next_at, refused + RECOVERY_STEPS[0]);
        }
        drop(first);

        let due = refused + RECOVERY_STEPS[0];
        let probe = {
            let mut state = pool.lock();
            let (reserved, probe) = state.take_dials(4, due);
            assert_eq!(reserved, 1, "one recovery connect at a time");
            state.reserve(reserved);
            probe
        };
        assert!(probe.is_some());
        let probing = pool.slot(probe);
        // The burst's other connect ends without a verdict: the probe still decides.
        drop(second);
        assert!(!pool.lock().may_dial(due));

        // The probe is refused too: the next step, and only now another connect.
        let again = due + Duration::from_millis(1);
        {
            let mut state = pool.lock();
            let recovery = state.recovery(again).unwrap();
            recovery.refuse(due, again, probe);
            let recovery = *recovery;
            drop(state);
            assert_eq!(recovery.attempts, 2);
            assert_eq!(recovery.next_at, again + RECOVERY_STEPS[1]);
        }
        drop(probing);
        let state = pool.lock();
        assert!(!state.may_dial(again));
        assert!(state.may_dial(again + RECOVERY_STEPS[1]));
        assert_eq!((state.slots, state.connecting), (0, 0));
    }

    #[test]
    fn recovery_ends_with_its_grace_and_never_extends_it() {
        let now = Instant::now();
        let mut state = State {
            recovery: Some(Recovery {
                until: now + RECOVERY_GRACE,
                slots: 2,
                refused: true,
                refused_at: now,
                next_at: now + RECOVERY_STEPS[0],
                attempts: 1,
                probing: None,
            }),
            ..State::default()
        };
        assert!(!state.may_dial(now));
        assert_eq!(state.take_dials(4, now), (0, None));
        let later = now + RECOVERY_STEPS[0];
        assert!(state.may_dial(later));
        assert_eq!(
            state.take_dials(4, later),
            (1, Some(1)),
            "one recovery connect at a time"
        );
        assert!(!state.may_dial(later));
        let expired = now + RECOVERY_GRACE;
        assert!(state.may_dial(expired));
        assert_eq!(state.take_dials(4, expired), (4, None));
        assert!(state.recovery.is_none());
    }

    #[test]
    fn a_recovery_connect_waits_for_a_login_pause_of_the_same_burst() {
        let now = Instant::now();
        let mut state = State {
            recovery: Some(Recovery {
                until: now + RECOVERY_GRACE,
                slots: 2,
                refused: true,
                refused_at: now,
                next_at: now + RECOVERY_STEPS[0],
                attempts: 1,
                probing: None,
            }),
            ..State::default()
        };
        // The last connect of the burst was refused its login.
        state.pause(PauseKind::Login, "no", now, now);
        let later = now + RECOVERY_STEPS[0];
        assert!(!state.may_dial(later));
        assert_eq!(
            state.take_dials(4, later),
            (0, None),
            "the login pause holds"
        );

        // Once the pause ends, its probe goes alone.
        let due = now + LOGIN_PAUSE;
        assert_eq!(state.take_dials(4, due), (1, Some(1)));
        assert!(state.pause.as_ref().is_some_and(|p| p.probing == Some(1)));
        assert_eq!(state.take_dials(4, due), (0, None));
    }

    #[tokio::test]
    async fn retry_during_recovery_backoff_handles_refusal_cancellation_and_success() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 1, 4096);
        let id = corpus.articles[0].message_id.clone();
        let server = infinidysk_testkit::LoopbackServer::start_limited(corpus.articles, 1)
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let lingering = Connection::connect(&endpoint).await.unwrap();
        let pool = plain_pool(server.addr().port(), 2);
        pool.begin_recovery(1);

        // First replacement hits the lingering slot and enters recovery backoff.
        assert!(matches!(
            pool.body(&id).await,
            Err(Error::ConnectionLimit { .. })
        ));
        assert!(pool.paused().is_none());
        assert!(pool.blocked());

        // 1. Refusal during backoff: respects recovery deadline, never underflows counters.
        let started = Instant::now();
        let refused = tokio::time::timeout(Duration::from_secs(2), pool.retry())
            .await
            .expect("retry completes after the recovery delay");
        assert!(refused.is_err(), "{refused:?}");
        assert!(
            started.elapsed() >= RECOVERY_STEPS[0].saturating_sub(Duration::from_millis(25)),
            "respected the recovery backoff: {:?}",
            started.elapsed()
        );
        {
            let state = pool.lock();
            let counts = (state.slots, state.connecting, state.retrying);
            let probing = state.recovery.and_then(|r| r.probing);
            drop(state);
            assert_eq!(counts, (0, 0, 0));
            assert!(probing.is_none());
        }

        // 2. Cancellation during backoff leaves counters intact and unblocks the next login.
        let cancelled = tokio::time::timeout(Duration::from_millis(50), pool.retry()).await;
        assert!(cancelled.is_err(), "still waiting on the second step");
        {
            let state = pool.lock();
            let counts = (state.slots, state.connecting, state.retrying);
            let probing = state.recovery.and_then(|r| r.probing);
            drop(state);
            assert_eq!(counts, (0, 0, 0));
            assert!(probing.is_none());
        }

        // 3. Success once the lingering slot is released before the backoff expires.
        lingering.quit_verified().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), pool.retry())
            .await
            .expect("retry succeeds once the slot frees")
            .unwrap();
        {
            let state = pool.lock();
            let counts = (state.slots, state.connecting, state.retrying);
            let live = state.live();
            let recovery = state.recovery;
            drop(state);
            assert_eq!(counts, (1, 0, 0));
            assert_eq!(live, 1);
            assert!(recovery.is_none(), "recovery cleared on replacement");
        }
        pool.body(&id).await.unwrap();
        pool.abort();
    }

    #[tokio::test]
    async fn retry_joins_an_in_flight_recovery_probe_and_cancels_cleanly_mid_dial() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 1, 4096);
        let id = corpus.articles[0].message_id.clone();
        let server = infinidysk_testkit::LoopbackServer::start_limited(corpus.articles, 1)
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Plain,
            Some(crate::Credentials {
                username: "user".into(),
                password: "secret".into(),
            }),
            Duration::from_secs(5),
        )
        .unwrap();
        let lingering = Connection::connect(&endpoint).await.unwrap();
        let pool = Arc::new(login_pool(server.addr().port(), 2));
        pool.begin_recovery(1);
        assert!(matches!(
            pool.body(&id).await,
            Err(Error::ConnectionLimit { .. })
        ));
        lingering.quit_verified().await.unwrap();

        // Hold the recovery probe mid-login, then cancel it; counters and probe flag clear.
        let (arrived, release) = server.hold_login();
        let probe_pool = Arc::clone(&pool);
        let mut probe_task = tokio::spawn(async move { probe_pool.retry().await });
        tokio::time::timeout(Duration::from_secs(2), arrived)
            .await
            .unwrap()
            .unwrap();
        // A second retry joins the in-flight probe instead of dialing another slot.
        let join_pool = Arc::clone(&pool);
        let mut joiner = tokio::spawn(async move { join_pool.retry().await });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut joiner)
                .await
                .is_err(),
            "joiner waits for the in-flight recovery probe"
        );
        {
            let state = pool.lock();
            let counts = (state.slots, state.connecting, state.retrying);
            let probing = state.recovery.and_then(|r| r.probing);
            drop(state);
            assert_eq!(counts, (1, 1, 1));
            assert!(probing.is_some());
        }
        // Cancel the first retry while the login is held; joiner sees it end and takes over
        // or returns once the slot drops. Drop the held server login so the next try works.
        probe_task.abort();
        let _ = (&mut probe_task).await;
        drop(release);
        let joined = tokio::time::timeout(Duration::from_secs(2), joiner)
            .await
            .unwrap()
            .unwrap();
        assert!(joined.is_err(), "the aborted probe opened no connection");
        {
            let state = pool.lock();
            let counts = (state.slots, state.connecting, state.retrying);
            let probing = state.recovery.and_then(|r| r.probing);
            drop(state);
            assert_eq!(counts, (0, 0, 0));
            assert!(probing.is_none());
        }

        // Next permitted login succeeds cleanly.
        tokio::time::timeout(Duration::from_secs(2), pool.retry())
            .await
            .unwrap()
            .unwrap();
        pool.body(&id).await.unwrap();
        pool.abort();
    }

    /// Every count a connecting slot holds is released, and its worker is closed.
    fn assert_released(pool: &Pool) {
        let state = pool.lock();
        assert_eq!(state.slots, 0);
        assert_eq!(state.own_slots.load(Ordering::Acquire), 0);
        assert_eq!(state.connecting, 0);
        assert_eq!(state.retired_occupied(), 0);
        assert!(state.workers.iter().all(|w| w.tx.is_closed()));
        assert!(
            state
                .workers
                .iter()
                .all(|w| w.load.load(Ordering::Relaxed) == 0)
        );
        drop(state);
    }

    /// Starts a worker on a runtime that already shut down, which drops the new task
    /// inside `spawn`, while the pool state is still locked.
    fn start_on_a_closed_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_server, pool, conn) = runtime.block_on(async {
            let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
                .await
                .unwrap();
            let pool = login_pool(server.addr().port(), 2);
            let conn = Connection::connect(&pool.endpoint).await.unwrap();
            (server, pool, conn)
        });
        let now = Instant::now();
        pool.lock().pause(PauseKind::Login, "refused", now, now);
        pool.lapse_pause();
        let (reserved, probe) = pool.lock().reserve_dials(1, 2, Instant::now());
        assert_eq!(reserved, 1);
        assert!(probe.is_some(), "the slot is the probe after the pause");
        let slot = pool.slot(probe);

        let handle = runtime.handle().clone();
        drop(runtime);
        let _entered = handle.enter();
        let started = slot.start(
            pool.lock(),
            conn,
            pool.config,
            None,
            "127.0.0.1".into(),
            None,
        );
        assert!(matches!(started, Err(Failure::Request(Error::Closed))));
        assert_released(&pool);
        assert_eq!(pool.live(), 0);
        assert!(
            pool.lock()
                .pause
                .as_ref()
                .is_some_and(|p| p.probing.is_none()),
            "the next connect may probe"
        );
    }

    #[test]
    fn a_worker_started_during_runtime_shutdown_releases_its_slot() {
        let (done, finished) = std::sync::mpsc::channel();
        let helper = std::thread::spawn(move || {
            start_on_a_closed_runtime();
            let _ = done.send(());
        });
        match finished.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => helper.join().unwrap(),
            // The helper panicked: its sender dropped while unwinding.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if let Err(panic) = helper.join() {
                    std::panic::resume_unwind(panic);
                }
            }
            // Never join a deadlocked thread.
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("starting a worker on a closed runtime deadlocked on the pool state")
            }
        }
    }

    #[tokio::test]
    async fn a_worker_aborted_before_it_runs_releases_its_retired_slot() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let mut pool = login_pool(server.addr().port(), 2);
        let retired = Arc::new(ProviderSlots::default());
        pool.set_slots(Arc::clone(&retired));
        let conn = Connection::connect(&pool.endpoint).await.unwrap();
        let (reserved, probe) = pool.lock().reserve_dials(1, 2, Instant::now());
        assert_eq!(reserved, 1);
        let slot = pool.slot(probe);
        let Ok((_tx, load, _)) = slot.start(
            pool.lock(),
            conn,
            pool.config,
            None,
            "127.0.0.1".into(),
            None,
        ) else {
            panic!("a live runtime runs the worker");
        };

        // The worker task has not run yet, so the slot still waits in its channel.
        pool.abort();
        pool.retire();
        assert_eq!(
            retired.occupied(),
            1,
            "retire moved the slot to the provider"
        );
        let released = pool.changed.notified();
        let mut released = pin!(released);
        released.as_mut().enable();
        tokio::time::timeout(Duration::from_secs(10), released)
            .await
            .expect("the cancelled worker drops its slot");
        drop(load);
        assert_released(&pool);
        assert_eq!(retired.occupied(), 0);
    }

    #[tokio::test]
    async fn ramping_readahead_caps_wire_depth_by_connection_count() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let make_pool = |max_connections| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                port,
                crate::TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            Pool::new(
                endpoint,
                PoolConfig {
                    max_connections,
                    pipeline_depth: 4,
                    idle_timeout: Duration::from_secs(5),
                    min_connections: 0,
                },
                Downloads::new(max_connections * 4),
            )
            .unwrap()
        };

        let large = make_pool(10);
        assert_eq!(large.readahead_weight(Some(750_000), true), 4);
        assert_eq!(large.readahead_weight(Some(750_000), false), 1);
        assert_eq!(large.readahead_weight(Some(4_000_000), true), 4);

        let small = make_pool(6);
        assert_eq!(small.readahead_weight(Some(750_000), true), 2);
        assert_eq!(small.readahead_weight(Some(750_000), false), 1);
        assert_eq!(small.readahead_weight(Some(4_000_000), true), 4);

        // On >8 connections, ramping read-ahead requires 4 slots while blocking stays at 1.
        let held = large
            .admission()
            .acquire(downloads::Request::Blocking, 37)
            .await
            .unwrap();
        assert_eq!(large.admission().available_permits(), 3);
        assert!(!large.stream_ready(Lane::ReadAhead, Some(750_000), None, true));
        assert!(large.stream_ready(Lane::ReadAhead, Some(750_000), None, false));
        assert!(large.stream_ready(Lane::Blocking, Some(750_000), None, true));
        drop(held);

        // On <=8 connections, ramping read-ahead requires 2 slots while blocking stays at 1.
        let held = small
            .admission()
            .acquire(downloads::Request::Blocking, 23)
            .await
            .unwrap();
        assert_eq!(small.admission().available_permits(), 1);
        assert!(!small.stream_ready(Lane::ReadAhead, Some(750_000), None, true));
        assert!(small.stream_ready(Lane::Blocking, Some(750_000), None, true));
        drop(held);
        let held = small
            .admission()
            .acquire(downloads::Request::Blocking, 22)
            .await
            .unwrap();
        assert_eq!(small.admission().available_permits(), 2);
        assert!(small.stream_ready(Lane::ReadAhead, Some(750_000), None, true));
        drop(held);
    }

    #[tokio::test]
    async fn dedicated_io_runtime_serves_tls_pipelined_bodies_and_cleans_up() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 16, 64 * 1024);
        let server = infinidysk_testkit::LoopbackServer::start_tls(corpus.articles.clone())
            .await
            .unwrap();
        let io = Arc::new(
            IoRuntime::new(crate::io_runtime::IoRuntimeConfig::fixed(1)).expect("io runtime"),
        );
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let pool = Arc::new(
            Pool::with_own_downloads(
                endpoint,
                PoolConfig {
                    max_connections: 4,
                    pipeline_depth: 4,
                    idle_timeout: Duration::from_secs(30),
                    min_connections: 0,
                },
            )
            .unwrap()
            .with_io_runtime(Arc::clone(&io)),
        );

        let mut tasks = Vec::new();
        for (i, article) in corpus.articles.iter().enumerate() {
            let pool = Arc::clone(&pool);
            let id = article.message_id.clone();
            tasks.push(tokio::spawn(async move {
                let body = pool.body(&id).await.unwrap();
                (i, body.data)
            }));
        }
        let mut received = vec![0_u8; corpus.data.len()];
        for task in tasks {
            let (i, data) = task.await.unwrap();
            let start = i * 64 * 1024;
            received[start..start + data.len()].copy_from_slice(&data);
        }
        assert_eq!(received, corpus.data);
        assert_eq!(io.stats().active_shards, 1);

        pool.close();
        tokio::time::timeout(Duration::from_secs(5), async {
            while pool.occupied() > 0 {
                let notified = pool.changed.notified();
                let mut notified = pin!(notified);
                notified.as_mut().enable();
                if pool.occupied() == 0 {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("pool did not drain closed workers in time");
        assert_released(&pool);
        assert_eq!(io.stats().shard_connections, vec![0]);
        io.shutdown_and_join();
    }

    #[tokio::test]
    async fn dedicated_io_runtime_migrates_live_tls_socket_and_preserves_abort() {
        let corpus = infinidysk_testkit::Corpus::generate(1025, 24, 64 * 1024);
        let server = infinidysk_testkit::LoopbackServer::start_tls(corpus.articles.clone())
            .await
            .unwrap();
        let io = Arc::new(
            IoRuntime::new(crate::io_runtime::IoRuntimeConfig {
                min_shards: 1,
                max_shards: 2,
                scale_up_busy_pct: 1,
                scale_up_window: Duration::from_millis(10),
            })
            .expect("io runtime"),
        );
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            crate::TlsMode::Unverified,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let pool = Arc::new(
            Pool::with_own_downloads(
                endpoint,
                PoolConfig {
                    max_connections: 4,
                    pipeline_depth: 4,
                    idle_timeout: Duration::from_secs(30),
                    min_connections: 0,
                },
            )
            .unwrap()
            .with_io_runtime(Arc::clone(&io)),
        );
        // Open 4 sockets upfront while shard 0 is idle so all 4 land on shard 0.
        pool.prewarm(4).await;
        assert_eq!(io.stats().active_shards, 1);
        assert_eq!(io.stats().shard_connections, vec![4]);

        // Drive continuous pipelined TLS reads across >250ms so shard 0 crosses 1% busy
        // and triggers live socket migration to shard 1 mid-pipeline.
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(350) || io.stats().migrations == 0 {
            let mut tasks = Vec::new();
            for (i, article) in corpus.articles.iter().enumerate() {
                let pool = Arc::clone(&pool);
                let id = article.message_id.clone();
                tasks.push(tokio::spawn(async move {
                    let body = pool.body(&id).await.unwrap();
                    (i, body.data)
                }));
            }
            for task in tasks {
                let (i, data) = task.await.unwrap();
                let start = i * 64 * 1024;
                assert_eq!(data.as_ref(), &corpus.data[start..start + data.len()]);
            }
            if started.elapsed() > Duration::from_secs(5) {
                break;
            }
        }
        let stats = io.stats();
        assert_eq!(stats.active_shards, 2, "scaled up to 2 shards: {stats:?}");
        assert!(
            stats.migrations > 0,
            "migrated at least one live socket: {stats:?}"
        );

        // `abort()` must still abort every worker, including migrated ones, releasing all slots.
        pool.abort();
        tokio::time::timeout(Duration::from_secs(5), async {
            while pool.occupied() > 0 {
                let notified = pool.changed.notified();
                let mut notified = pin!(notified);
                notified.as_mut().enable();
                if pool.occupied() == 0 {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("pool did not release aborted workers in time");
        assert_released(&pool);
        assert_eq!(io.stats().shard_connections, vec![0, 0]);
        io.shutdown_and_join();
    }

    #[tokio::test]
    async fn closed_io_runtime_fails_connect_and_releases_slot() {
        let server = infinidysk_testkit::LoopbackServer::start(Vec::new())
            .await
            .unwrap();
        let io = Arc::new(
            IoRuntime::new(crate::io_runtime::IoRuntimeConfig::fixed(1)).expect("io runtime"),
        );
        io.shutdown_and_join();
        let pool = login_pool(server.addr().port(), 2).with_io_runtime(Arc::clone(&io));
        let err = pool.stat("missing@test").await.unwrap_err();
        assert!(matches!(err, Error::Closed), "unexpected error: {err:?}");
        assert_released(&pool);
        assert_eq!(io.stats().shard_connections, vec![0]);
    }
}
