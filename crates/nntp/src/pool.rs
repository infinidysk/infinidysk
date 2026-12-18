use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};

use infinidysk_core::trace::{Outcome, Probe, Reason, SlotTracker, Step};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::article::{Body, Expect};
use crate::breaker::{Attempt, Breaker, Outcome as BreakerOutcome};
use crate::client::{BodySink, HedgeHint};
use crate::connection::{ConnectionStats, Link, Phase, Timing, validate_message_id};
use crate::downloads::{self, Demand, Downloads, Lane, Permit};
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
struct State {
    workers: Vec<Worker>,
    /// Reserved from before the handshake until the socket closes, including QUIT.
    slots: usize,
    /// Mirror of `slots` for tracking `replace`-displaced pools in `close`/`exclusive`.
    own_slots: Arc<AtomicUsize>,
    /// Relation to the provider's shared counter of draining retired sockets.
    retired_tracking: RetiredTracking,
    connecting: usize,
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
        self.slots += reserved;
        self.connecting += reserved;
        self.own_slots.fetch_add(reserved, Ordering::AcqRel);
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
    /// only when retired generations leave room under `cap`.
    fn reserve_retry(&mut self, cap: usize, now: Instant) -> Option<RetryReservation> {
        if self.total_occupied() >= cap {
            return None;
        }
        if let Some(pause) = &mut self.pause {
            pause.until = pause.until.min(now);
        }
        let (reserved, probe) = self.take_dials(1, now);
        debug_assert_eq!(reserved, 1);
        self.slots += reserved;
        self.connecting += reserved;
        self.own_slots.fetch_add(reserved, Ordering::AcqRel);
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
        self.pause.is_none() || self.probe_due(now)
    }

    /// A pause ended and its probe is not yet sent.
    fn probe_due(&self, now: Instant) -> bool {
        self.pause
            .as_ref()
            .is_some_and(|pause| now >= pause.until && pause.probing.is_none())
    }

    /// Takes up to `want` connects, and the probe id when the first is the probe: after
    /// a pause ends, one connect goes alone and decides.
    fn take_dials(&mut self, want: usize, now: Instant) -> (usize, Option<u64>) {
        match &mut self.pause {
            _ if want == 0 => (0, None),
            None => (want, None),
            Some(pause) if now >= pause.until && pause.probing.is_none() => {
                self.probes += 1;
                pause.probing = Some(self.probes);
                (1, Some(self.probes))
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
    }

    fn live(&self) -> usize {
        self.workers.iter().filter(|w| !w.tx.is_closed()).count()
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Body,
    Stat,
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
    /// Gets bodies whose caller left before they arrived.
    pub(crate) sink: Option<Arc<OnceLock<BodySink>>>,
    /// A hedge waits for a fresh connection and avoids the stalled socket.
    pub(crate) hedge: Option<HedgeHint>,
    /// A provider's miss is remembered, so later requests skip that provider.
    pub(crate) remember: bool,
    /// Blocking vs read-ahead priority for playback stream requests; `None` treats a
    /// stream request as blocking.
    pub(crate) demand: Option<Demand>,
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
        sink: None,
        hedge: None,
        remember: true,
        demand: None,
        run: None,
    };

    fn step(&self, step: Step) {
        if let Some(probe) = &self.probe {
            probe.step(step);
        }
    }
}

type Reply = Result<Option<Body>, Error>;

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
    _ticket: Ticket,
}

impl Request {
    fn answer(
        mut self,
        result: Reply,
        decode: Duration,
        reply_wait: Option<Duration>,
        drain_cut: bool,
    ) {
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
            let (cap, reserve) = effective_admission(limit, self.config.pipeline_depth);
            let grew = self.admission.update_limits(cap, reserve);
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
            if state.closing || self.retired.is_cancelled() || self.stop_warm.is_cancelled() {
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
        let workers = std::mem::take(&mut self.lock().workers);
        for worker in workers {
            worker.task.abort();
        }
    }

    /// Closes connections with no request on them.
    pub(crate) fn close_idle(&self) {
        self.lock()
            .workers
            .retain(|w| !w.tx.is_closed() && w.load.load(Ordering::Relaxed) > 0);
    }

    /// Lets go of every connection: each says QUIT once its requests are answered.
    pub(crate) fn close(&self) {
        let mut state = self.lock();
        state.closing = true;
        state.workers.clear();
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
        let mut live = 0;
        let mut idle = 0;
        for worker in &state.workers {
            if !worker.tx.is_closed() {
                live += 1;
                if worker.load.load(Ordering::Relaxed) == 0 {
                    idle += 1;
                }
            }
        }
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
        !state.may_dial(Instant::now()) && state.live() == 0
    }

    /// Tries a login now, as the next probe of a paused provider would, and ends the
    /// pause when it works. Joins a probe or retry already running rather than send
    /// another. `Ok` once a connection is open; else why none could be.
    pub async fn retry(&self) -> Result<(), Arc<str>> {
        let mut joined = false;
        let mut slot_deadline: Option<tokio::time::Instant> = None;
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let (reservation, waiting_slot) = {
                let mut state = self.lock();
                if state.closing || self.retired.is_cancelled() {
                    return Err("The provider settings changed; try again.".into());
                }
                state.workers.retain(|w| !w.tx.is_closed());
                if !state.workers.is_empty() {
                    return Ok(());
                }
                let probing = state.pause.as_ref().is_some_and(|p| p.probing.is_some());
                let local_busy =
                    probing || state.retrying > 0 || state.slots >= self.config.max_connections;
                if joined && !local_busy {
                    // The probe this joined ended without opening a connection.
                    return Err(state
                        .connect_error
                        .clone()
                        .unwrap_or_else(|| "The provider could not be reached.".into()));
                }
                if local_busy {
                    joined = true;
                    (None, false)
                } else {
                    let reservation =
                        state.reserve_retry(self.config.max_connections, Instant::now());
                    drop(state);
                    let waiting = reservation.is_none();
                    (reservation, waiting)
                }
            };
            let Some(reservation) = reservation else {
                let wait = async {
                    tokio::select! {
                        () = changed => {},
                        () = self.retired.cancelled() => {},
                    }
                };
                if waiting_slot {
                    let until = *slot_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + RETRY_SLOT_WAIT.min(self.endpoint.timeout())
                    });
                    if tokio::time::timeout_at(until, wait).await.is_err() {
                        return Err(
                            "The provider's previous connections are still closing; try again."
                                .into(),
                        );
                    }
                } else {
                    wait.await;
                }
                continue;
            };
            let _retrying = Retrying(self);
            return match self.open(self.slot(reservation.probe), None).await {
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

    /// Whether a playback request of `size` bytes on `lane` would get a permit and an
    /// idle or new connection other than `avoid`. A snapshot, not a reservation.
    pub(crate) fn stream_ready(&self, lane: Lane, size: Option<u32>, avoid: Option<u32>) -> bool {
        self.sync_admission();
        let weight = self.weight(size);
        if !self.admission.can_acquire(lane, weight) {
            return false;
        }
        if !Arc::ptr_eq(&self.admission, &self.downloads)
            && !self.downloads.can_acquire(lane, weight)
        {
            return false;
        }
        let state = self.lock();
        if state.closing {
            return false;
        }
        let idle = state.workers.iter().any(|w| {
            !w.tx.is_closed() && avoid != Some(w.link.id) && w.load.load(Ordering::Relaxed) == 0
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
            w.link.id != avoided && !w.tx.is_closed() && w.load.load(Ordering::Relaxed) == 0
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
            _ticket: ticket,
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

    /// Open connections.
    pub(crate) fn live(&self) -> usize {
        let state = self.lock();
        state.slots - state.connecting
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
            let weight = self.weight(tag.probe.as_ref().map(|probe| probe.size));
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
                        let pool_permit = self.admission.acquire(permit_request, weight).await?;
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
                _ticket: ticket,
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
                    .workers
                    .iter()
                    .any(|w| w.load.load(Ordering::Relaxed) == 0 && fresh.avoid != Some(w.link.id));
                if idle || spare {
                    return Ok(());
                }
                if deadline.is_some_and(|d| now >= d) {
                    return Err(Failure::Request(Error::Unavailable));
                }
                if !dial && state.workers.is_empty() {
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
                let n = state.workers.len();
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
                held.map(tokio::time::Instant::from),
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
                let idle_count = state
                    .workers
                    .iter()
                    .filter(|worker| worker.load.load(Ordering::Relaxed) == 0)
                    .count();
                let hold_headroom =
                    !stream && State::hold_background_headroom(limit, idle_count, room);
                let spare = room > 0 && !hold_headroom && held.is_none() && dial;
                let live = !state.workers.is_empty();
                let n = state.workers.len();
                let usable_live = if is_fresh {
                    state
                        .workers
                        .iter()
                        .any(|w| fresh_fallback_candidate(w, n, avoid_connection, stall_age))
                } else {
                    live
                };
                // Only for a waiting hedge that can use the last idle socket: one that
                // avoids it leaves it to ordinary requests.
                let reserve_for_fresh = !is_fresh
                    && idle_count == 1
                    && state.workers.len() > 1
                    && state
                        .workers
                        .iter()
                        .find(|w| w.load.load(Ordering::Relaxed) == 0)
                        .is_some_and(|idle| {
                            state
                                .fresh_waiters
                                .iter()
                                .any(|&avoid| avoid != Some(idle.link.id))
                        });
                let start = state.next_pick;
                let pick_now = infinidysk_core::wait::now_ns();
                let best = state
                    .workers
                    .iter()
                    .enumerate()
                    .filter(|(_, worker)| !hold_headroom || worker.load.load(Ordering::Relaxed) > 0)
                    .min_by_key(|&(i, w)| {
                        let load = w.load.load(Ordering::Relaxed);
                        let avoided = avoid_connection == Some(w.link.id);
                        let stalled = w.link.is_suspected_stalled_at(pick_now, stall_age);
                        let yield_idle = reserve_for_fresh && load == 0;
                        // Prefer the lowest-index healthy idle socket (matching v2.1.0) so
                        // low-concurrency bursts reuse warm TCP congestion windows under
                        // Linux tcp_slow_start_after_idle without favoring slow finishers;
                        // rotate only when pipelining onto busy sockets (load > 0).
                        let tie = if load == 0 {
                            i
                        } else {
                            (i + n - (start % n)) % n
                        };
                        (avoided, stalled, yield_idle, load, tie)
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
                                && fresh_fallback_candidate(w, n, avoid_connection, stall_age)
                                && (impatient || !spare)) =>
                    {
                        let ahead = w.load.load(Ordering::Relaxed);
                        let chosen = (
                            w.tx.clone(),
                            Load::watched(&w.load, &self.changed),
                            ahead,
                            w.link.id,
                        );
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
            if let Some(probe) = reserved {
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
                let mut open = Box::pin(self.open(self.slot(probe), None));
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
                held.map(tokio::time::Instant::from),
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
        let n = state.workers.len();
        state.workers.iter().any(|w| {
            (w.load.load(Ordering::Relaxed) == 0 && avoid != Some(w.link.id))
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
        async move {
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
            let conn = match Connection::connect_staged_until(&endpoint, until, &cancel).await {
                Ok(conn) => conn,
                Err((stage, error)) => {
                    let mut state = slot.lock();
                    if state.closing || cancel.is_cancelled() {
                        return Err(Failure::Request(Error::Closed));
                    }
                    let live = state.workers.iter().filter(|w| !w.tx.is_closed()).count();
                    // Excludes this handshake's reservation.
                    let others = live + state.connecting - 1;
                    let now = Instant::now();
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
                    if refusal.is_none() && slot.probe.is_some() && !route {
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
                            let (cap, reserve) = effective_admission(limit, config.pipeline_depth);
                            slot.throttled.store(true, Ordering::Release);
                            grew = slot.admission.update_limits(cap, reserve);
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
                        .start(state, conn, config, usage, endpoint.host().to_owned())
                        .map(Some);
                }
            }
            // Shutdown won the race with the handshake. Never publish its sender.
            conn.quit().await;
            Err(Failure::Request(Error::Closed))
        }
    }

    /// Reserves nothing itself: the caller already counted the slot in `connecting`.
    /// A `probe` slot was taken by [`State::take_dials`] after a pause.
    fn slot(&self, probe: Option<u64>) -> Slot {
        Slot {
            state: Arc::clone(&self.state),
            changed: Arc::clone(&self.changed),
            admission: Arc::clone(&self.admission),
            throttled: Arc::clone(&self.throttled),
            connecting: true,
            probe,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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

/// `None` when the connection went away before this request was answered.
async fn dispatch(tx: &mpsc::Sender<Request>, mut request: Request) -> Option<Reply> {
    let (reply, response) = oneshot::channel();
    request.reply = Some(reply);
    tx.send(request).await.ok()?;
    response.await.ok()
}

/// One provider slot, owned first by the handshake and then by the worker.
struct Slot {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
    admission: Arc<Downloads>,
    throttled: Arc<AtomicBool>,
    connecting: bool,
    /// The one connect after a pause, by id; ending it in any way lets the next one go.
    probe: Option<u64>,
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers the new connection's worker under `state` and hands this slot to it.
    /// [`Error::Closed`] when the runtime is shutting down and the worker cannot run.
    fn start(
        mut self,
        mut state: MutexGuard<'_, State>,
        conn: Connection,
        config: PoolConfig,
        usage: Option<Arc<Usage>>,
        host: String,
    ) -> Result<(mpsc::Sender<Request>, Load, u32), Failure> {
        state.connecting -= 1;
        self.connecting = false;
        if let Some(id) = self.probe.take() {
            state.end_probe(id);
        }
        let (tx, rx) = mpsc::channel(config.pipeline_depth);
        let load = Arc::new(AtomicUsize::new(0));
        let acquired = Load::watched(&load, &self.changed);
        let link = Arc::clone(conn.link());
        let id = link.id;
        // A runtime that is shutting down drops the new task inside `spawn`, while
        // `state` is still locked. The task holds no slot yet, so that drop never locks.
        // The slot follows through `give` once the lock is released.
        let (give, take) = oneshot::channel::<Self>();
        let task = tokio::spawn(async move {
            if let Ok(slot) = take.await {
                run(slot, conn, rx, config, usage, host).await;
            }
        });
        state.failed_at = None;
        state.connect_error = None;
        state.connected = true;
        state.workers.push(Worker {
            tx: tx.clone(),
            load,
            task: task.abort_handle(),
            link,
        });
        // A throttle set while these connects were pending must not hold below them, and
        // any elapsed regrowth step widens admission for already-parked waiters.
        let mut grew = false;
        if state.throttle.is_some() {
            let regrown = state.limit(config.max_connections);
            let open = state.workers.iter().filter(|w| !w.tx.is_closed()).count();
            let limit = open.max(regrown).min(config.max_connections);
            let (cap, reserve) = effective_admission(limit, config.pipeline_depth);
            grew = self.admission.update_limits(cap, reserve);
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

    fn retire(&self, rx: &mut mpsc::Receiver<Request>, floor: usize) -> bool {
        let state = self.lock();
        if state.workers.iter().filter(|w| !w.tx.is_closed()).count() <= floor {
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
            if self.connecting {
                state.connecting -= 1;
            }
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
/// stalled, and never the sole live socket when the caller did not identify which socket
/// it is racing.
fn fresh_fallback_candidate(
    worker: &Worker,
    workers_len: usize,
    avoid: Option<u32>,
    stall_age: Duration,
) -> bool {
    avoid != Some(worker.link.id)
        && !worker.link.is_suspected_stalled(stall_age)
        && (avoid.is_some() || workers_len > 1)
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
}

/// Owns one connection: keeps up to `pipeline_depth` requests in flight and answers
/// them in order. On idle timeout above the warm floor or when the pool lets go of it,
/// it says QUIT and exits; it also exits when the provider hangs up or on a
/// connection-level error. Any requests still queued are dropped, which callers see
/// as unanswered and retry.
async fn run(
    slot: Slot,
    mut conn: Connection,
    mut rx: mpsc::Receiver<Request>,
    config: PoolConfig,
    usage: Option<Arc<Usage>>,
    host: String,
) {
    let mut in_flight = VecDeque::with_capacity(config.pipeline_depth);
    loop {
        if in_flight.is_empty() {
            conn.link().set(Phase::Idle);
            let mut received = None;
            let idle = tokio::select! {
                biased;
                request = rx.recv() => {
                    received = request;
                    Idle::Received
                }
                () = conn.hung_up() => Idle::HungUp,
                () = tokio::time::sleep(config.idle_timeout) => Idle::TimedOut,
            };
            match idle {
                Idle::Received => match received {
                    Some(request) => enqueue(&mut conn, &mut in_flight, request),
                    None => return conn.quit().await,
                },
                Idle::HungUp => {
                    drop(rx);
                    slot.changed.notify_waiters();
                    let reason = conn.hang_up_reason().await;
                    tracing::debug!(
                        host = host.as_str(),
                        %reason,
                        "provider closed an idle connection"
                    );
                    return;
                }
                Idle::TimedOut => {
                    let floor = if usage.as_ref().is_some_and(|u| u.exhausted()) {
                        0
                    } else {
                        config.min_connections
                    };
                    if slot.retire(&mut rx, floor) {
                        // Closed before QUIT, so no request is sent to this connection.
                        drop(rx);
                        return conn.quit().await;
                    }
                    // A warm connection waits on, silent like a downloader's.
                    continue;
                }
            }
        }
        while in_flight.len() < config.pipeline_depth {
            match rx.try_recv() {
                Ok(request) => enqueue(&mut conn, &mut in_flight, request),
                Err(_) => break,
            }
        }
        if let Err(error) = conn.flush().await {
            let head = in_flight.pop_front();
            dropped(&host, &error, in_flight.len() + rx.len());
            if let Some(request) = head {
                request.answer(Err(error), Duration::ZERO, None, false);
            }
            return;
        }
        let Some(mut request) = in_flight.pop_front() else {
            continue;
        };
        let provider = request.tag.provider;
        request.tag.step(Step::Reading { provider });
        let abandoned = request
            .reply
            .as_ref()
            .is_none_or(oneshot::Sender::is_closed);
        let link = Arc::clone(conn.link());
        link.set(if abandoned {
            Phase::Draining
        } else {
            Phase::Reply
        });
        let wait = request.tag.probe.as_ref().and_then(|p| p.wait.clone());
        conn.serve(wait, abandoned);
        let mut reply_wait = None;
        let result = {
            let (command, tag) = (&request.command, &request.tag);
            let read = async {
                match command {
                    Command::Body => conn
                        .read_body_for(tag.workload, tag.progress.as_ref(), tag.expect, |wait| {
                            reply_wait = Some(wait);
                            tag.step(Step::Receiving { provider });
                        })
                        .await
                        .map(Some),
                    Command::Stat => conn.read_stat().await.map(|()| None),
                }
            };
            let mut read = pin!(read);
            // A caller that leaves mid-read shortens the wait for a silent provider.
            match request.reply.as_mut().filter(|_| !abandoned) {
                Some(reply) => tokio::select! {
                    biased;
                    result = &mut read => result,
                    () = reply.closed() => {
                        link.leave();
                        read.await
                    }
                },
                None => read.await,
            }
        };
        let drain_cut = conn.served();
        let timing = match request.command {
            Command::Body => conn.timing(),
            Command::Stat => Timing::default(),
        };
        let reusable = result
            .as_ref()
            .map_or_else(Error::is_connection_reusable, |_| true);
        if let Err(error) = &result
            && !reusable
        {
            dropped(&host, error, in_flight.len() + rx.len());
        }
        // A dropped receiver means the caller was cancelled; the reply is drained anyway.
        request.answer(result, timing.decode, reply_wait, drain_cut);
        if !reusable {
            return;
        }
    }
}

/// Expected now and then (provider resets, stalls); the requests are re-dispatched.
fn dropped(host: &str, error: &Error, requeued: usize) {
    tracing::debug!(host, reason = %error, requeued, "provider connection dropped");
}

fn enqueue(conn: &mut Connection, in_flight: &mut VecDeque<Request>, request: Request) {
    // The caller left while it was queued: sending it would only delay the requests
    // behind it. Dropping records it cancelled.
    if request
        .reply
        .as_ref()
        .is_none_or(oneshot::Sender::is_closed)
    {
        return;
    }
    let sent = match request.command {
        Command::Body => conn.send_body(&request.message_id),
        Command::Stat => conn.send_stat(&request.message_id),
    };
    match sent {
        Ok(()) => in_flight.push_back(request),
        Err(error) => request.answer(Err(error), Duration::ZERO, None, false),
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
        assert!(pool.stream_ready(Lane::Blocking, Some(1024), None));
        assert!(!pool.stream_ready(Lane::Blocking, Some(1024), Some(id)));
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
            assert!(pool.stream_ready(Lane::Blocking, Some(1_000_000), None));
            assert!(!pool.stream_ready(Lane::Blocking, Some(1_000_001), None));
            drop(held);
            assert!(pool.stream_ready(Lane::Blocking, Some(1_000_001), None));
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
        let started = slot.start(pool.lock(), conn, pool.config, None, "127.0.0.1".into());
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
        let Ok((_tx, load, _)) =
            slot.start(pool.lock(), conn, pool.config, None, "127.0.0.1".into())
        else {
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
}
