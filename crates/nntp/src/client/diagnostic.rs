//! Provider diagnostics on production connections.
//!
//! A [`Diagnostic`] leases one provider's own workers: the same tasks, sockets, login,
//! proxy route, TLS, yEnc and CRC paths that playback uses. Leased workers leave
//! production dispatch; every other worker stays where it is. Playback preempts a lease
//! at once: its workers go back to production dispatch with whatever diagnostic replies
//! they still owe, and those replies are drained in order, metered to the diagnostic,
//! before any playback command is flushed on that socket.
//!
//! The caller owns the job: which articles to send, budgets and quota admission, sample
//! validity and speed. This module owns transport, permits and sockets.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedRwLockWriteGuard, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::{Client, Entry};
use crate::connection::{READ_BUFFER_LEN, Silence, validate_message_id};
use crate::framing::MAX_LINE_LEN;
use crate::pool::{
    Command, Completion, Diag, DialFailure, DialProblem, Goodbye, Member, Ownership, Pool,
    PoolHandle, RecoveryHandle, begin_recovery_all,
};
use crate::{Endpoint, Usage};

/// Longest wait for one closing socket's goodbye: the connection's own QUIT wait plus
/// a margin for the reply it is still draining.
const GOODBYE_WAIT: Duration = Duration::from_secs(3);
/// Connects a diagnostic runs at once, at most.
const MAX_PARALLEL_DIALS: usize = 8;
/// Ambiguous setup failures retried once each, at most this many per opening.
const MAX_DIAL_RETRIES: usize = 1;

/// A conservative bound on the NNTP bytes one connect attempt counts, failed or not:
/// its greeting and two login replies at the longest line each, plus two read buffers
/// of whatever the provider sent beyond them (read ahead, and TLS records decrypted
/// when it closes). A real login is a few dozen bytes. Reserve this per
/// [`OpenPlan::max_attempts`] before [`Diagnostic::open`]; [`Opening::setup_bytes`] is
/// what was really counted.
pub const SETUP_ATTEMPT_MAX_BYTES: u64 = (3 * MAX_LINE_LEN + 2 * READ_BUFFER_LEN) as u64;

/// A conservative bound on the NNTP bytes one closing socket's QUIT counts, as for
/// [`SETUP_ATTEMPT_MAX_BYTES`]. A real 205 is a few dozen bytes.
pub const QUIT_MAX_BYTES: u64 = (MAX_LINE_LEN + 2 * READ_BUFFER_LEN) as u64;

/// A lease's shared state: playback ends it from any thread, without waiting.
pub(crate) struct LeaseShared {
    pub(crate) id: u64,
    /// Cancelled when the lease ends, by playback, the job, or the owner.
    pub(crate) token: CancellationToken,
    handles: Mutex<Vec<PoolHandle>>,
    /// Enabled pools on this account (target if enabled, plus enabled siblings) placed in
    /// recovery whenever target sockets close.
    recovery: Arc<[RecoveryHandle]>,
    /// Present only for a detached target so [`end`](Self::end) can arm sibling recovery
    /// synchronously before lifting `dial_hold`.
    detached: Option<Ownership>,
    /// Guards against double-counting recovery slots on a detached target.
    detached_armed: Arc<AtomicBool>,
    preempted: AtomicBool,
}

impl LeaseShared {
    pub(crate) fn new(
        token: CancellationToken,
        recovery: Arc<[RecoveryHandle]>,
        detached: Option<Ownership>,
    ) -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            token,
            handles: Mutex::default(),
            recovery,
            detached,
            detached_armed: Arc::new(AtomicBool::new(false)),
            preempted: AtomicBool::new(false),
        })
    }

    /// Ends the lease on `handle`'s pool along with the others; at once if it ended.
    fn add(&self, handle: PoolHandle) {
        let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        if self.token.is_cancelled() {
            drop(handles);
            handle.end(self.id);
        } else {
            handles.push(handle);
        }
    }

    /// Ends the lease everywhere now. Idempotent.
    pub(crate) fn end(&self) {
        if let Some(detached) = &self.detached
            && !self.detached_armed.swap(true, Ordering::AcqRel)
        {
            let (slots, _, _) = detached.sockets();
            begin_recovery_all(&self.recovery, slots);
        }
        self.token.cancel();
        let handles =
            std::mem::take(&mut *self.handles.lock().unwrap_or_else(PoisonError::into_inner));
        for handle in handles {
            handle.end(self.id);
        }
    }

    /// Playback needs the providers.
    pub(crate) fn preempt(&self) {
        self.preempted.store(true, Ordering::SeqCst);
        self.end();
    }
}

/// The one registered lease of a [`Client`]; dropping it unregisters and ends it.
pub(crate) struct Registration {
    slot: Arc<Mutex<Option<Arc<LeaseShared>>>>,
    active: Arc<AtomicBool>,
    pub(crate) shared: Arc<LeaseShared>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, &self.shared)) {
            *slot = None;
            self.active.store(false, Ordering::SeqCst);
        }
        drop(slot);
        self.shared.end();
    }
}

/// How many idle workers a provider keeps for playback during a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reserve {
    /// A first-level provider: one idle worker from 2 usable sockets, two from 8.
    Primary,
    /// A fallback level, which playback reaches after a miss: one from 2 sockets.
    Fallback,
    /// Nothing kept, as for a disabled provider.
    None,
}

impl Reserve {
    /// Idle workers kept for playback out of `usable` sockets.
    #[must_use]
    pub const fn protected(self, usable: usize) -> usize {
        match self {
            Self::Primary if usable >= 8 => 2,
            Self::Primary | Self::Fallback if usable >= 2 => 1,
            Self::Primary | Self::Fallback | Self::None => 0,
        }
    }
}

/// The provider a [`Diagnostic`] measures.
pub enum DiagnosticTarget {
    /// A provider in the client's current configuration, by settings id.
    Enabled { key: String, reserve: Reserve },
    /// A provider not in use, such as a disabled one: a bounded pool of its own whose
    /// workers never serve other requests. `key` is its settings id, so sockets of an
    /// earlier, enabled generation are waited for.
    Detached {
        key: String,
        endpoint: Endpoint,
        max_connections: usize,
        /// Use the same large-article weighting as an enabled provider.
        weight_large: bool,
    },
}

/// A provider that likely shares the target's account (same username and catalog
/// profile or host). The caller decides which match.
#[derive(Debug, Clone)]
pub struct Sibling {
    pub key: String,
    pub reserve: Reserve,
}

/// What [`Client::diagnose`] needs.
pub struct DiagnosticRequest {
    pub target: DiagnosticTarget,
    pub siblings: Vec<Sibling>,
    /// BODY requests in flight per worker; the saved depth for a speed test.
    pub depth: usize,
    /// Counts every NNTP byte the diagnostic causes on the target, exactly once:
    /// connects it starts (failed ones included), its replies, also those drained
    /// after playback took the workers back, and the QUITs of sockets it closes. Never
    /// production's bytes, also not on workers it lent or kept for playback. Build it
    /// with [`Usage::within`] the provider's quota (the endpoint's usage), so each byte
    /// also counts there once.
    pub meter: Arc<Usage>,
    /// Diagnostic replies skip the download limit; their bytes are never billed to
    /// playback. The limit itself is not changed.
    pub uncapped: bool,
    /// Total time for the gate, quiescence and sibling cleanup.
    pub wait: Duration,
    /// The job's cancellation; also ends the lease.
    pub cancel: CancellationToken,
}

/// Why a lease was not granted. Always safe to retry later.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Busy {
    #[error("another diagnostic is using the providers")]
    Active,
    #[error("playback is using the providers")]
    Playback,
    #[error("the diagnostic was cancelled")]
    Cancelled,
    #[error("the providers did not become idle in time ({0})")]
    Deadline(&'static str),
    #[error("the provider is not configured")]
    Unknown,
    #[error("the provider settings changed")]
    Closing,
    #[error("a provider sharing this account is in use")]
    Sibling,
    #[error("invalid diagnostic: {0}")]
    Invalid(&'static str),
}

/// How the target's connections opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitEvidence {
    None,
    /// The provider named its connection limit.
    Explicit(DialFailure),
    /// A bare 502, a close or silence after accepting the socket: possibly a limit.
    Suspected(DialFailure),
}

/// [`Diagnostic::open`]'s pacing.
#[derive(Debug, Clone, Copy)]
pub struct OpenPlan {
    /// Target sockets wanted, reserve included; capped at the configured limit.
    pub connections: usize,
    /// Connects at once, at most 8.
    pub parallel: usize,
    /// New connects started per second, apart from `parallel`.
    pub starts_per_second: u32,
}

impl OpenPlan {
    /// Connect attempts [`Diagnostic::open`] starts at most, the one retry included.
    /// With [`SETUP_ATTEMPT_MAX_BYTES`] each, the setup budget to reserve before it.
    #[must_use]
    pub const fn max_attempts(&self) -> usize {
        let connections = if self.connections == 0 {
            1
        } else {
            self.connections
        };
        connections.saturating_add(MAX_DIAL_RETRIES)
    }
}

/// The cohort a diagnostic measures, and how it came to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    /// The provider's configured connection limit.
    pub configured: usize,
    /// Idle production workers taken over.
    pub reused: usize,
    /// New connects that logged in.
    pub dialed: usize,
    /// New connects started, retries included; never above
    /// [`OpenPlan::max_attempts`].
    pub attempts: usize,
    /// NNTP bytes the meter counted while opening: every connect attempt's greeting
    /// and login, failed ones included. Already in the meter and its parent.
    pub setup_bytes: u64,
    /// Most authenticated target sockets open at once, the reserve included.
    pub peak_open: usize,
    /// Idle production workers kept usable by playback.
    pub reserved: usize,
    /// Workers in the cohort; [`Diagnostic::send`] takes indexes below this.
    pub tested: usize,
    /// Requests in flight per worker. 1 with a single usable socket.
    pub depth: usize,
    /// Requests both permit budgets admit right now without the playback reserve;
    /// below `tested * depth` the trial depth cannot be reached.
    pub permit_limit: usize,
    pub limit: LimitEvidence,
    /// Every failed connect, in order.
    pub failures: Vec<DialFailure>,
    /// Idle sockets of account siblings left open, and closed for this diagnostic.
    pub sibling_open: usize,
    pub sibling_closed: usize,
    /// Longest wait for a closed sibling socket's goodbye.
    pub sibling_release: Duration,
    /// Playback or the job ended the lease while opening.
    pub ended: bool,
}

/// Why [`Diagnostic::send`] did not accept a request. Nothing was sent or charged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("the lease ended")]
    Ended,
    #[error("no such worker in the cohort")]
    NoWorker,
    #[error("the worker's connection is gone")]
    Lost,
    #[error("the worker already has its depth in flight")]
    Full,
    #[error("the permit budgets cannot admit it without the playback reserve")]
    Permits,
    #[error("the provider's quota is used up")]
    Exhausted,
    #[error("invalid message-id")]
    Invalid,
}

/// How a diagnostic ended. Once [`Diagnostic::finish`] returns, every accepted request
/// has completed and the meter is final, unless a closing socket's goodbye wait ran
/// out (`unverified` or `lost`): its last bytes may still be counted.
#[derive(Debug, Default)]
pub struct Cleanup {
    /// Playback ended the lease, as [`Diagnostic::preempted`].
    pub preempted: bool,
    /// Playback or the job ended the lease before `finish` could clean up: workers
    /// went back to production at once, with any replies they still owed.
    pub handed_over: bool,
    /// Requests still outstanding when `finish` found the lease ended; they completed
    /// as `after_handover` before it returned, and are in `completions`.
    pub owed_at_handover: usize,
    /// Workers returned to production.
    pub returned: usize,
    /// Sockets closed, and how their goodbyes went.
    pub closed: usize,
    pub verified: usize,
    pub unverified: usize,
    pub lost: usize,
    /// Completions not taken with [`Diagnostic::next`] or
    /// [`try_next`](Diagnostic::try_next) before `finish`.
    pub completions: Vec<Completion>,
}

impl Cleanup {
    /// `finish` cleaned up itself and every closed socket confirmed its QUIT.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        !self.handed_over && self.unverified == 0 && self.lost == 0
    }
}

enum TargetPool {
    Enabled {
        providers: Arc<[Entry]>,
        index: usize,
    },
    Detached(Box<Pool>),
}

impl TargetPool {
    fn pool(&self) -> &Pool {
        match self {
            Self::Enabled { providers, index } => &providers[*index].provider.pool,
            Self::Detached(pool) => pool,
        }
    }
}

/// A granted lease on one provider. Background work and new connects to the account
/// wait while it lives; playback ends it at once. Dropping it ends it too: its workers
/// go back to production (a detached target's close) after their owed replies.
pub struct Diagnostic {
    shared: Arc<LeaseShared>,
    target: TargetPool,
    dials: CancellationToken,
    /// A caller can stop awaiting `open` during a login. Keep its slot and meter
    /// under the lease until `finish` has joined the cancelled dial.
    opening: JoinSet<Result<u32, DialFailure>>,
    reserve: Reserve,
    depth: usize,
    meter: Arc<Usage>,
    uncapped: bool,
    cohort: Vec<Member>,
    /// Per-worker FIFO queue of `(sequence, metered_consumed_bytes)` for active requests.
    in_flight: Vec<VecDeque<(u64, Arc<AtomicU64>)>>,
    protected: usize,
    reused: usize,
    /// Requests accepted; the last sequence number.
    sequence: u64,
    /// Completions handed out; `sequence - received` are outstanding.
    received: u64,
    done_tx: mpsc::UnboundedSender<Completion>,
    done_rx: mpsc::UnboundedReceiver<Completion>,
    siblings: (usize, usize, Duration),
    // Dropped last: background work stays out until the workers are back.
    _registration: Registration,
    _gate: OwnedRwLockWriteGuard<()>,
}

impl Client {
    /// Whether a lease or diagnostic is registered, from its first wait until it ends.
    /// Playback that starts while this is true preempts it.
    #[must_use]
    pub fn lease_registered(&self) -> bool {
        self.lease_active.load(Ordering::SeqCst)
    }

    /// Registers `shared` as the lease playback preempts; `None` while another is.
    pub(crate) fn register(&self, shared: &Arc<LeaseShared>) -> Option<Registration> {
        let mut slot = self.preempt.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return None;
        }
        *slot = Some(Arc::clone(shared));
        self.lease_active.store(true, Ordering::SeqCst);
        drop(slot);
        Some(Registration {
            slot: Arc::clone(&self.preempt),
            active: Arc::clone(&self.lease_active),
            shared: Arc::clone(shared),
        })
    }

    /// The last step of every lease: no playback arrived since it registered. Under
    /// the same lock playback takes to preempt, so one of them always sees the other.
    pub(crate) fn grant(&self, shared: &LeaseShared) -> Result<(), Busy> {
        let slot = self.preempt.lock().unwrap_or_else(PoisonError::into_inner);
        fence(Ordering::SeqCst);
        let result = if shared.preempted.load(Ordering::SeqCst)
            || self.admitted.load(Ordering::SeqCst) > 0
        {
            Err(Busy::Playback)
        } else if shared.token.is_cancelled() {
            Err(Busy::Cancelled)
        } else {
            Ok(())
        };
        drop(slot);
        result
    }

    /// Takes a lease for a provider diagnostic, within `request.wait` in all:
    /// registers first so playback arriving at any point wins, then shuts the
    /// background gate, waits until no request, connect or closing socket remains on
    /// the target and its siblings (retired route generations included), holds their
    /// new connects, and closes idle sibling sockets beyond each sibling's reserve.
    ///
    /// # Errors
    /// [`Busy`] when the providers do not become free in time, playback or another
    /// diagnostic uses them, or the target is unknown.
    pub async fn diagnose(&self, request: DiagnosticRequest) -> Result<Diagnostic, Busy> {
        let DiagnosticRequest {
            target,
            siblings,
            depth,
            meter,
            uncapped,
            wait,
            cancel,
        } = request;
        if depth == 0 {
            return Err(Busy::Invalid("depth"));
        }
        let deadline = tokio::time::Instant::now() + wait;
        let providers = self.snapshot();
        let (key, reserve, target) = match target {
            DiagnosticTarget::Enabled { key, reserve } => {
                let index = providers
                    .iter()
                    .position(|e| e.provider.key == key)
                    .ok_or(Busy::Unknown)?;
                let target = TargetPool::Enabled {
                    providers: Arc::clone(&providers),
                    index,
                };
                (key, reserve, target)
            }
            DiagnosticTarget::Detached {
                key,
                endpoint,
                max_connections,
                weight_large,
            } => {
                if max_connections == 0 {
                    return Err(Busy::Invalid("max_connections"));
                }
                let mut pool = Pool::detached(endpoint, max_connections, depth)
                    .map_err(|_| Busy::Invalid("endpoint"))?
                    .with_weight_large(weight_large);
                if let Some(io) = &self.io_runtime {
                    pool.set_io_runtime(Arc::clone(io));
                }
                (key, Reserve::None, TargetPool::Detached(Box::new(pool)))
            }
        };
        if target.pool().is_closing() {
            return Err(Busy::Closing);
        }
        let sibling_pools: Vec<(&Pool, Reserve)> = siblings
            .iter()
            .filter(|s| s.key != key)
            .filter_map(|s| {
                providers
                    .iter()
                    .find(|e| e.provider.key == s.key)
                    .map(|e| (&e.provider.pool, s.reserve))
            })
            .collect();
        let mut recovery = Vec::with_capacity(sibling_pools.len() + 1);
        if matches!(target, TargetPool::Enabled { .. }) {
            recovery.push(target.pool().recovery_handle());
        }
        for (pool, _) in &sibling_pools {
            recovery.push(pool.recovery_handle());
        }
        let detached = match &target {
            TargetPool::Detached(pool) => Some(pool.ownership()),
            TargetPool::Enabled { .. } => None,
        };
        let shared = LeaseShared::new(cancel.child_token(), recovery.into(), detached);
        let registration = self.register(&shared).ok_or(Busy::Active)?;
        let gate = tokio::select! {
            biased;
            () = shared.token.cancelled() => return Err(self.why_ended(&shared)),
            gate = tokio::time::timeout_at(deadline, Arc::clone(&self.gate).write_owned()) => {
                gate.map_err(|_| Busy::Deadline("background work"))?
            }
        };
        let mut keys: Vec<&str> = siblings.iter().map(|s| s.key.as_str()).collect();
        keys.push(&key);
        loop {
            if shared.token.is_cancelled() {
                return Err(self.why_ended(&shared));
            }
            let waiting = if self.admitted.load(Ordering::SeqCst) > 0 {
                Some("requests")
            } else if !target.pool().quiescent() {
                Some("the provider")
            } else if sibling_pools.iter().any(|(p, _)| !p.quiescent()) {
                Some("a provider sharing the account")
            } else if self.retired_sockets(&keys) > 0 {
                Some("connections of an earlier route")
            } else {
                None
            };
            let Some(waiting) = waiting else { break };
            if tokio::time::Instant::now() >= deadline {
                return Err(Busy::Deadline(waiting));
            }
            tokio::select! {
                () = shared.token.cancelled() => {}
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
        let handle = target.pool().handle();
        let dials = handle.dials.clone();
        target.pool().hold_dials(true);
        shared.add(handle);
        for (pool, _) in &sibling_pools {
            pool.hold_dials(true);
            shared.add(pool.handle());
        }
        // Idle sibling sockets beyond their reserve close, so the account's slots go to
        // the target; the provider may count them a while longer.
        let mut farewells = Vec::new();
        let mut sibling_open = 0;
        for (pool, reserve) in &sibling_pools {
            let (open, _) = pool.production();
            let keep = reserve.protected(open);
            let closing = pool.close_idle_beyond(keep);
            sibling_open += open - closing.len();
            pool.begin_recovery(closing.len());
            farewells.extend(closing);
        }
        let sibling_closed = farewells.len();
        let started = Instant::now();
        let goodbyes = goodbyes(farewells, deadline).await;
        let sibling_release = started.elapsed();
        self.grant(&shared)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(Busy::Deadline("sibling cleanup"));
        }
        if goodbyes.lost + goodbyes.unverified > 0
            || sibling_pools.iter().any(|(p, _)| !p.quiescent())
        {
            return Err(Busy::Sibling);
        }
        if !target.pool().quiescent() {
            return Err(Busy::Deadline("the provider"));
        }
        if let TargetPool::Detached(pool) = &target {
            // Closing workers can outlive a cancelled diagnostic.
            self.retired_pools
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((key, pool.ownership()));
        }
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        Ok(Diagnostic {
            shared,
            target,
            dials,
            opening: JoinSet::new(),
            reserve,
            depth,
            meter,
            uncapped,
            cohort: Vec::new(),
            in_flight: Vec::new(),
            protected: 0,
            reused: 0,
            sequence: 0,
            received: 0,
            done_tx,
            done_rx,
            siblings: (sibling_open, sibling_closed, sibling_release),
            _registration: registration,
            _gate: gate,
        })
    }

    fn why_ended(&self, shared: &LeaseShared) -> Busy {
        if shared.preempted.load(Ordering::SeqCst) {
            Busy::Playback
        } else {
            let _ = self;
            Busy::Cancelled
        }
    }
}

#[derive(Default)]
struct Goodbyes {
    verified: usize,
    unverified: usize,
    lost: usize,
}

/// Waits for each closing socket's goodbye, until `deadline` at the latest.
async fn goodbyes(
    farewells: Vec<tokio::sync::oneshot::Receiver<Goodbye>>,
    deadline: tokio::time::Instant,
) -> Goodbyes {
    let mut tally = Goodbyes::default();
    let deadline = deadline.min(tokio::time::Instant::now() + GOODBYE_WAIT);
    for farewell in farewells {
        match tokio::time::timeout_at(deadline, farewell).await {
            Ok(Ok(Goodbye::Verified)) => tally.verified += 1,
            Ok(Ok(Goodbye::Unverified(_))) | Err(_) => tally.unverified += 1,
            Ok(Ok(Goodbye::Lost) | Err(_)) => tally.lost += 1,
        }
    }
    tally
}

impl Diagnostic {
    /// Cancelled when the lease ends: playback preempted it, the job was cancelled,
    /// or it was finished.
    #[must_use]
    pub fn token(&self) -> &CancellationToken {
        &self.shared.token
    }

    /// Playback ended the lease.
    #[must_use]
    pub fn preempted(&self) -> bool {
        self.shared.preempted.load(Ordering::SeqCst)
    }

    /// The meter every diagnostic reply's bytes count into.
    #[must_use]
    pub const fn meter(&self) -> &Arc<Usage> {
        &self.meter
    }

    /// Takes over the target's idle workers, then opens connections up to
    /// `plan.connections` (never past the configured limit): one alone first when
    /// none was idle, then paced, at most eight at once. Starts stop at the first
    /// explicit limit, login refusal or proxy fault; an ambiguous failure is retried
    /// once. Outstanding connects settle before the cohort freezes, and the reserve is
    /// handed back to playback from it.
    pub async fn open(&mut self, plan: OpenPlan) -> Opening {
        let id = self.shared.id;
        let pool = self.target.pool();
        let configured = pool.max_connections();
        let want = plan.connections.clamp(1, configured);
        // Never past what the caller reserved setup for.
        let max_attempts = want + MAX_DIAL_RETRIES;
        let counted = self.meter.used();
        let reused = pool.lend_idle(id, &self.shared.token, &self.meter, self.uncapped);
        let parallel = plan.parallel.clamp(1, MAX_PARALLEL_DIALS);
        let pace = Duration::from_secs(1) / plan.starts_per_second.max(1);
        let mut failures = Vec::new();
        let (mut attempts, mut dialed, mut retries) = (0, 0, 0);
        let dials = &mut self.opening;
        let mut next_start = tokio::time::Instant::now();
        let mut stop = false;
        let open = |pool: &Pool| pool.production().0 + pool.cohort(id).len();
        // Log in on one connection before ramping, unless one is already open.
        let mut limit_now = if open(pool) == 0 { 1 } else { parallel };
        loop {
            let can_start = !stop
                && attempts < max_attempts
                && dials.len() < limit_now
                && open(pool) + dials.len() < want;
            if !can_start && dials.is_empty() {
                break;
            }
            // Observe refusals during the pacing delay before starting another dial.
            let joined = tokio::select! {
                biased;
                () = self.shared.token.cancelled() => {
                    self.shared.end();
                    // A dial past TCP connect can still be waiting for a greeting.
                    dials.shutdown().await;
                    break;
                }
                Some(joined) = dials.join_next(), if !dials.is_empty() => joined,
                () = tokio::time::sleep_until(next_start), if can_start => {
                    match pool.dial_lent(id, &self.dials, &self.meter, self.uncapped) {
                        Ok(Some(dial)) => {
                            attempts += 1;
                            next_start = tokio::time::Instant::now() + pace;
                            dials.spawn(dial);
                        }
                        Ok(None) => stop = true,
                        Err(failure) => {
                            failures.push(failure);
                            stop = true;
                        }
                    }
                    continue;
                }
            };
            match joined {
                Ok(Ok(_)) => {
                    dialed += 1;
                    limit_now = parallel;
                }
                Ok(Err(failure)) => {
                    let retry = failure.is_ambiguous() && retries < MAX_DIAL_RETRIES;
                    let fatal = failure.is_explicit_limit()
                        || matches!(
                            failure.problem,
                            DialProblem::Auth
                                | DialProblem::Proxy
                                | DialProblem::Tunnel
                                | DialProblem::Cancelled
                        );
                    if retry && !fatal {
                        retries += 1;
                        next_start = tokio::time::Instant::now() + pace.max(PACE_RETRY);
                    } else {
                        stop = true;
                    }
                    failures.push(failure);
                }
                // A connect task panicked; it released its slot.
                Err(_) => stop = true,
            }
        }
        // Frozen: the reserve goes back to playback from the cohort.
        let usable = open(pool);
        let protected = self.reserve.protected(usable);
        pool.rebalance(id, protected);
        self.cohort = pool.cohort(id);
        self.in_flight = vec![VecDeque::new(); self.cohort.len()];
        self.protected = protected;
        self.reused = reused;
        if usable == 1 && matches!(self.target, TargetPool::Enabled { .. }) {
            // One socket and no spare: one outstanding BODY, so playback waits behind
            // at most one reply.
            self.depth = 1;
        }
        let tested = self.cohort.len();
        let limit = failures
            .iter()
            .find(|f| f.is_explicit_limit())
            .map(|f| LimitEvidence::Explicit(f.clone()))
            .or_else(|| {
                failures
                    .iter()
                    .find(|f| f.is_suspected_limit())
                    .map(|f| LimitEvidence::Suspected(f.clone()))
            })
            .unwrap_or(LimitEvidence::None);
        Opening {
            configured,
            reused,
            dialed,
            attempts,
            setup_bytes: self.meter.used().saturating_sub(counted),
            peak_open: usable,
            reserved: protected,
            tested,
            depth: self.depth,
            permit_limit: (tested * self.depth).min(pool.diag_capacity(self.headroom())),
            limit,
            failures,
            sibling_open: self.siblings.0,
            sibling_closed: self.siblings.1,
            sibling_release: self.siblings.2,
            ended: self.shared.token.is_cancelled(),
        }
    }

    /// Permit slots kept free for the reserved workers.
    fn headroom(&self) -> usize {
        self.protected * self.target.pool().pipeline_depth()
    }

    /// Whether the reserved workers are still idle in production; if not, playback
    /// has no ready socket and the trial should stop.
    #[must_use]
    pub fn reserve_intact(&self) -> bool {
        let (_, idle) = self.target.pool().production();
        idle >= self.protected
    }

    /// Requests owed by cohort worker `worker`: queued, in flight or draining.
    #[must_use]
    pub fn owed(&self, worker: usize) -> usize {
        self.cohort.get(worker).map_or(0, Member::owed)
    }

    /// Requests owed across the cohort.
    #[must_use]
    pub fn owed_total(&self) -> usize {
        self.cohort.iter().map(Member::owed).sum()
    }

    /// The cohort's connection ids, by worker index.
    #[must_use]
    pub fn connections(&self) -> Vec<u32> {
        self.cohort.iter().map(|m| m.id).collect()
    }

    /// Starts measuring each cohort worker's wire silence now, forgetting earlier
    /// silences; a silence of `stall` or more counts as a stall. Only this
    /// diagnostic's reads are measured, so production reads pay nothing for it.
    pub fn watch(&self, stall: Duration) {
        for member in &self.cohort {
            member.link.watch(stall);
        }
    }

    /// Each cohort worker's wire silence since [`watch`](Self::watch), up to now, by
    /// worker index. Default (none) for a worker never watched.
    #[must_use]
    pub fn silence(&self) -> Vec<Silence> {
        let now = infinidysk_core::wait::now_ns();
        self.cohort.iter().map(|m| m.link.silence(now)).collect()
    }

    /// Sends one BODY pinned to cohort worker `worker`, holding its permits until its
    /// [`Completion`]. Never waits, never redials and never moves to another worker.
    /// `size` (declared article bytes) weighs its permits as production does.
    /// Returns the sequence number its completion carries.
    ///
    /// # Errors
    /// [`Refused`] when the lease ended, the worker is gone or has its depth in flight,
    /// the permits cannot be had without the playback reserve, or the quota is used up.
    pub fn send(
        &mut self,
        worker: usize,
        message_id: &str,
        size: Option<u32>,
    ) -> Result<u64, Refused> {
        self.submit(Command::Body, worker, message_id, size)
    }

    /// Sends one STAT pinned to cohort worker `worker`, as [`send`](Self::send) does a
    /// BODY: the same worker, permits, meter and completion, and no fallback, retry,
    /// missing-article memory, breaker or health statistics. Its completion is `Ok(0)`
    /// when the provider has the article and [`Error::NotFound`](crate::Error::NotFound)
    /// when not.
    ///
    /// # Errors
    /// As [`send`](Self::send).
    pub fn stat(&mut self, worker: usize, message_id: &str) -> Result<u64, Refused> {
        self.submit(Command::Stat, worker, message_id, None)
    }

    fn submit(
        &mut self,
        command: Command,
        worker: usize,
        message_id: &str,
        size: Option<u32>,
    ) -> Result<u64, Refused> {
        if self.shared.token.is_cancelled() {
            return Err(Refused::Ended);
        }
        validate_message_id(message_id).map_err(|_| Refused::Invalid)?;
        let member = self.cohort.get(worker).ok_or(Refused::NoWorker)?;
        if member.is_closed() {
            return Err(Refused::Lost);
        }
        if member.owed() >= self.depth {
            return Err(Refused::Full);
        }
        if self.meter.exhausted() {
            return Err(Refused::Exhausted);
        }
        let pool = self.target.pool();
        let permits = pool
            .diag_permits(size, self.protected * pool.pipeline_depth())
            .ok_or(Refused::Permits)?;
        let sequence = self.sequence + 1;
        let progress = Arc::new(AtomicU64::new(0));
        let diag = Diag::new(
            worker,
            sequence,
            member.id,
            Arc::clone(&self.meter),
            self.uncapped,
            self.done_tx.clone(),
            self.shared.token.clone(),
            Arc::clone(&self.shared.recovery),
            Arc::clone(&self.shared.detached_armed),
            Arc::clone(&progress),
        );
        pool.send_diag(member, command, message_id, permits, diag)
            .map_err(|closed| if closed { Refused::Lost } else { Refused::Full })?;
        self.in_flight[worker].push_back((sequence, progress));
        self.sequence = sequence;
        Ok(sequence)
    }

    /// Accepted requests whose [`Completion`] was not handed out yet. Unlike
    /// [`owed_total`](Self::owed_total), it counts this diagnostic's requests only,
    /// also after playback took the workers back.
    #[must_use]
    pub const fn outstanding(&self) -> u64 {
        self.sequence - self.received
    }

    /// Reports `(sequence, wire_bytes)` for every in-flight diagnostic request that has
    /// already consumed metered bytes from its socket. Every reported byte is already in
    /// [`meter`](Self::meter) and its parent quota counter.
    pub fn progress(&self, mut visit: impl FnMut(u64, u64)) {
        for queue in &self.in_flight {
            for (sequence, bytes) in queue {
                let arrived = bytes.load(Ordering::Acquire);
                if arrived == 0 {
                    break;
                }
                visit(*sequence, arrived);
            }
        }
    }

    fn record_completion(&mut self, completion: &Completion) {
        self.received += 1;
        if let Some(queue) = self.in_flight.get_mut(completion.worker) {
            if queue
                .front()
                .is_some_and(|(seq, _)| *seq == completion.sequence)
            {
                queue.pop_front();
            } else if let Some(pos) = queue
                .iter()
                .position(|(seq, _)| *seq == completion.sequence)
            {
                queue.remove(pos);
            }
        }
    }

    /// The next completion, in the order they finish; `None` once none is
    /// [`outstanding`](Self::outstanding). Also after the lease ended: replies owed at
    /// handover complete here as their production worker drains them.
    pub async fn next(&mut self) -> Option<Completion> {
        if self.outstanding() == 0 {
            return None;
        }
        let completion = self.done_rx.recv().await;
        if let Some(done) = &completion {
            self.record_completion(done);
        }
        completion
    }

    /// A completion that already arrived.
    pub fn try_next(&mut self) -> Option<Completion> {
        let completion = self.done_rx.try_recv().ok();
        if let Some(done) = &completion {
            self.record_completion(done);
        }
        completion
    }

    /// Ends the lease and returns once everything it started has ended, so the meter
    /// can be read as the diagnostic's total.
    ///
    /// When nothing preempted it, waits for every outstanding reply (a silent socket is
    /// given up on by its own read guards, so no total timer cuts a healthy slow one),
    /// tops production up to the workers it had before the lease (or its warm floor,
    /// if higher), counting the reserve it kept, and closes the rest with QUIT at a
    /// clean boundary, confirming each 205. A detached pool closes everything.
    ///
    /// After preemption, or when the job's token is already cancelled, the workers are
    /// production's again at once; this still waits until each outstanding request
    /// completes there (`owed_at_handover`), and a detached pool's sockets close with
    /// QUIT. Background work stays held until it returns.
    pub async fn finish(mut self) -> Cleanup {
        self.opening.shutdown().await;
        let mut cleanup = Cleanup::default();
        let ended = self.shared.token.clone();
        while !ended.is_cancelled() && self.outstanding() > 0 {
            tokio::select! {
                biased;
                completion = self.next() => cleanup.completions.extend(completion),
                () = ended.cancelled() => {}
            }
        }
        let keep = if ended.is_cancelled() {
            cleanup.handed_over = true;
            // Playback, not the job; playback arriving after this changes nothing here.
            cleanup.preempted = self.preempted();
            cleanup.owed_at_handover = usize::try_from(self.outstanding()).unwrap_or(usize::MAX);
            // Hands an enabled pool's workers back now; playback must not wait for this.
            self.shared.end();
            while let Some(completion) = self.next().await {
                cleanup.completions.push(completion);
            }
            0
        } else {
            let pool = self.target.pool();
            match &self.target {
                TargetPool::Enabled { .. } => {
                    // Production already holds the reserve handed back at `open`.
                    let (open, _) = pool.production();
                    self.reused.max(pool.min_connections()).saturating_sub(open)
                }
                TargetPool::Detached(_) => 0,
            }
        };
        // After preemption only a detached pool still lends its workers.
        let pool = self.target.pool();
        let (returned, farewells) = pool.release_lent(self.shared.id, keep);
        cleanup.closed = farewells.len();
        cleanup.returned = returned;
        if !cleanup.handed_over {
            cleanup.lost = self.cohort.len().saturating_sub(returned + cleanup.closed);
        }
        // The cohort's senders keep the closing workers' queues open.
        self.cohort.clear();
        if matches!(self.target, TargetPool::Enabled { .. })
            || !self.shared.detached_armed.swap(true, Ordering::AcqRel)
        {
            begin_recovery_all(&self.shared.recovery, farewells.len());
        }
        let tally = goodbyes(farewells, tokio::time::Instant::now() + GOODBYE_WAIT).await;
        cleanup.verified = tally.verified;
        cleanup.unverified = tally.unverified;
        cleanup.lost += tally.lost;
        if !cleanup.handed_over {
            // Playback that preempted the lease during the goodbyes still counts; read
            // before this teardown ends the lease.
            cleanup.preempted = self.preempted();
        }
        self.shared.end();
        while let Some(completion) = self.try_next() {
            cleanup.completions.push(completion);
        }
        cleanup
    }
}

/// Pause before retrying an ambiguous setup failure.
const PACE_RETRY: Duration = Duration::from_millis(250);

impl Drop for Diagnostic {
    fn drop(&mut self) {
        self.shared.end();
        if let TargetPool::Detached(pool) = &self.target {
            pool.close();
        }
    }
}

/// A manual provider or proxy check admitted past a diagnostic: it holds the
/// background gate open, so a lease waits for it, and is refused while one is held.
pub struct CheckAdmission<'a> {
    _open: tokio::sync::RwLockReadGuard<'a, ()>,
    _admitted: crate::pool::Load,
}

impl Client {
    /// Admits a manual provider or proxy check, or `None` while a diagnostic holds the
    /// providers. Hold it until the check's connection has closed, with
    /// [`Connection::quit_verified`](crate::Connection::quit_verified) after a login.
    #[must_use]
    pub fn admit_check(&self) -> Option<CheckAdmission<'_>> {
        let open = self.gate.try_read().ok()?;
        Some(CheckAdmission {
            _open: open,
            _admitted: crate::pool::Load::acquire(&self.admitted),
        })
    }
}
