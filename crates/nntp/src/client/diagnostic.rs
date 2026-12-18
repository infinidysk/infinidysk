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

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedRwLockWriteGuard, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::{Client, Entry};
use crate::connection::validate_message_id;
use crate::pool::{Completion, Diag, DialFailure, DialProblem, Goodbye, Member, Pool, PoolHandle};
use crate::{Endpoint, Usage};

/// Longest wait for one closing socket's goodbye: the connection's own QUIT wait plus
/// a margin for the reply it is still draining.
const GOODBYE_WAIT: Duration = Duration::from_secs(3);
/// Connects a diagnostic runs at once, at most.
const MAX_PARALLEL_DIALS: usize = 8;
/// Ambiguous setup failures retried once each, at most this many per opening.
const MAX_DIAL_RETRIES: usize = 1;

/// A lease's shared state: playback ends it from any thread, without waiting.
pub(crate) struct LeaseShared {
    pub(crate) id: u64,
    /// Cancelled when the lease ends, by playback, the job, or the owner.
    pub(crate) token: CancellationToken,
    handles: Mutex<Vec<PoolHandle>>,
    preempted: AtomicBool,
}

impl LeaseShared {
    pub(crate) fn new(token: CancellationToken) -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            token,
            handles: Mutex::default(),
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
    /// Counts every diagnostic reply's NNTP bytes. Build it with
    /// [`Usage::within`] the provider's quota, so each byte also counts there once.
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

/// The cohort a diagnostic measures, and how it came to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    /// The provider's configured connection limit.
    pub configured: usize,
    /// Idle production workers taken over.
    pub reused: usize,
    /// New connects that logged in.
    pub dialed: usize,
    /// New connects started, retries included.
    pub attempts: usize,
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

/// How a diagnostic ended.
#[derive(Debug, Default)]
pub struct Cleanup {
    /// Playback or the job ended the lease first; workers went back with replies owed.
    pub preempted: bool,
    /// Replies still owed when the workers went back; they complete as
    /// `after_handover`.
    pub owed_at_handover: usize,
    /// Workers returned to production.
    pub returned: usize,
    /// Sockets closed, and how their goodbyes went.
    pub closed: usize,
    pub verified: usize,
    pub unverified: usize,
    pub lost: usize,
    /// Completions that arrived during cleanup.
    pub completions: Vec<Completion>,
}

impl Cleanup {
    /// Every closed socket confirmed its QUIT and nothing was owed at handover.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        !self.preempted && self.unverified == 0 && self.lost == 0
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
    reserve: Reserve,
    depth: usize,
    meter: Arc<Usage>,
    uncapped: bool,
    cohort: Vec<Member>,
    protected: usize,
    reused: usize,
    sequence: u64,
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
            } => {
                if max_connections == 0 {
                    return Err(Busy::Invalid("max_connections"));
                }
                let pool = Pool::detached(endpoint, max_connections, depth)
                    .map_err(|_| Busy::Invalid("endpoint"))?;
                (key, Reserve::None, TargetPool::Detached(Box::new(pool)))
            }
        };
        if target.pool().is_closing() {
            return Err(Busy::Closing);
        }
        let shared = LeaseShared::new(cancel.child_token());
        let registration = self.register(&shared).ok_or(Busy::Active)?;
        let gate = tokio::select! {
            biased;
            () = shared.token.cancelled() => return Err(self.why_ended(&shared)),
            gate = tokio::time::timeout_at(deadline, Arc::clone(&self.gate).write_owned()) => {
                gate.map_err(|_| Busy::Deadline("background work"))?
            }
        };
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
            reserve,
            depth,
            meter,
            uncapped,
            cohort: Vec::new(),
            protected: 0,
            reused: 0,
            sequence: 0,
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
        let reused = pool.lend_idle(id, &self.shared.token);
        let parallel = plan.parallel.clamp(1, MAX_PARALLEL_DIALS);
        let pace = Duration::from_secs(1) / plan.starts_per_second.max(1);
        let mut failures = Vec::new();
        let (mut attempts, mut dialed, mut retries) = (0, 0, 0);
        let mut dials = JoinSet::new();
        let mut next_start = tokio::time::Instant::now();
        let mut stop = false;
        let open = |pool: &Pool| pool.production().0 + pool.cohort(id).len();
        // Log in on one connection before ramping, unless one is already open.
        let mut limit_now = if open(pool) == 0 { 1 } else { parallel };
        loop {
            let can_start = !stop && dials.len() < limit_now && open(pool) + dials.len() < want;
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
                    match pool.dial_lent(id, &self.dials) {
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
        let diag = Diag::new(
            worker,
            sequence,
            member.id,
            Arc::clone(&self.meter),
            self.uncapped,
            self.done_tx.clone(),
            self.shared.token.clone(),
        );
        pool.send_diag(member, message_id, permits, diag)
            .map_err(|closed| if closed { Refused::Lost } else { Refused::Full })?;
        self.sequence = sequence;
        Ok(sequence)
    }

    /// The next completion, in the order they finish. Waits forever when nothing is
    /// owed; check [`owed_total`](Self::owed_total) first.
    pub async fn next(&mut self) -> Option<Completion> {
        self.done_rx.recv().await
    }

    /// A completion that already arrived.
    pub fn try_next(&mut self) -> Option<Completion> {
        self.done_rx.try_recv().ok()
    }

    /// Ends the lease. When nothing preempted it, waits for every owed reply (a
    /// silent socket is given up on by its own read guards, so no total timer cuts a
    /// healthy slow one), returns the workers production had plus any needed for its
    /// warm floor, and closes the rest with QUIT at a clean boundary, confirming each
    /// 205. A detached pool closes everything. After preemption, it reports what was
    /// still owed when the workers went back.
    pub async fn finish(mut self) -> Cleanup {
        let mut cleanup = Cleanup::default();
        while !self.shared.token.is_cancelled() && self.owed_total() > 0 {
            tokio::select! {
                biased;
                completion = self.done_rx.recv() => {
                    cleanup.completions.extend(completion);
                }
                () = self.shared.token.cancelled() => {}
            }
        }
        if self.shared.token.is_cancelled() {
            cleanup.preempted = true;
            cleanup.owed_at_handover = self.owed_total();
            self.shared.end();
            while let Ok(completion) = self.done_rx.try_recv() {
                cleanup.completions.push(completion);
            }
            return cleanup;
        }
        let pool = self.target.pool();
        let keep = match &self.target {
            TargetPool::Enabled { .. } => {
                let (open, _) = pool.production();
                self.reused.max(pool.min_connections().saturating_sub(open))
            }
            TargetPool::Detached(_) => 0,
        };
        let (returned, farewells) = pool.release_lent(self.shared.id, keep);
        cleanup.closed = farewells.len();
        cleanup.returned = returned;
        cleanup.lost = self.cohort.len().saturating_sub(returned + cleanup.closed);
        // The cohort's senders keep the closing workers' queues open.
        self.cohort.clear();
        if matches!(self.target, TargetPool::Enabled { .. }) {
            pool.begin_recovery(farewells.len());
        }
        let tally = goodbyes(farewells, tokio::time::Instant::now() + GOODBYE_WAIT).await;
        cleanup.verified = tally.verified;
        cleanup.unverified = tally.unverified;
        cleanup.lost += tally.lost;
        self.shared.end();
        while let Ok(completion) = self.done_rx.try_recv() {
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
