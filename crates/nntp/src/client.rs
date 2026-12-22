use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use infinidysk_core::repair::Omitted;
use infinidysk_core::trace::{self, Probe};

use crate::article::{Body, Expect, Placement};
use crate::breaker::{Breaker, Outcome};
use crate::connection::validate_message_id;
use crate::downloads::{Demand, Downloads, Lane};
use crate::io_runtime::{IoRuntime, IoRuntimeStats};
use crate::missing::Missing;
use crate::pool::{
    CachePolicy, Command, DisplacedHandle, Failure, FetchGuard, Guarded, Load, Ownership, Pool,
    ProviderSlots, Tag, join_all,
};
use crate::stall::StallGuard;
use crate::stats::{self, ProviderStats, Rescue, Stats, Workload};
use crate::{ArticleFuture, Error, Progress, RunBudget};

mod checks;
mod diagnostic;
pub use checks::ImportChecks;
use diagnostic::LeaseShared;
pub use diagnostic::{
    Busy, CheckAdmission, Cleanup, Diagnostic, DiagnosticRequest, DiagnosticTarget, LimitEvidence,
    OpenPlan, Opening, QUIT_MAX_BYTES, Refused, Reserve, SETUP_ATTEMPT_MAX_BYTES, Sibling,
};

/// Sees bodies eligible for caching, with the message-id, who asked, and whether the
/// caller had already left (the reply was drained to keep the connection in sync).
pub type BodySink = Box<dyn Fn(&str, Workload, &Body, bool) + Send + Sync>;

/// None skips the lookup without allocating a future when no repairs can exist.
pub type RepairLookup =
    Box<dyn for<'a> Fn(RepairKey<'a>) -> Option<ArticleFuture<'a, Option<Body>>> + Send + Sync>;

#[derive(Clone, Copy)]
pub enum RepairKey<'a> {
    Article(&'a str),
    Omitted(&'a Omitted),
}

/// Maximum times one request follows successive [`Client::retire`] swaps.
const MAX_RETIRE_MOVES: usize = 16;

/// One provider's pool and its place in the cascade.
pub struct Provider {
    pub pool: Pool,
    /// Stable across settings edits, so counters survive a [`Client::replace`].
    pub key: String,
    pub name: String,
    /// Lower levels are asked first; providers sharing a level form one pool and the
    /// next level is asked only after this one missed or failed.
    pub priority: u32,
    /// Providers on one backbone store the same articles, so one miss covers all.
    pub backbone: Option<String>,
}

/// The active attempt a playback hedge is racing. Its provider is a preference
/// hint, while its connection must always be avoided.
#[derive(Clone, Copy, Debug, Default)]
pub struct HedgeHint {
    pub provider: Option<u16>,
    pub connection: Option<u32>,
}

impl From<Option<u32>> for HedgeHint {
    fn from(connection: Option<u32>) -> Self {
        Self {
            provider: None,
            connection,
        }
    }
}

/// Fetches bodies across providers by priority level, least busy first within a level,
/// failing over on misses, corrupt articles and provider failures.
// ponytail: providers are walked one at a time; add parallel STAT probing after the
// first miss when setups with 3+ backbones need it.
pub struct Client {
    /// Requests work on a snapshot, so a swap never cuts off transfers in flight; the old
    /// pools close once their last request finishes.
    providers: RwLock<Arc<[Entry]>>,
    checks: checks::Checks,
    /// Every provider ever configured; the index is its id.
    known: Mutex<Vec<Known>>,
    missing: Missing,
    sink: Arc<OnceLock<BodySink>>,
    repairs: OnceLock<RepairLookup>,
    /// Rare (a miss followed by a hit), so a lock is fine.
    rescues: Mutex<HashMap<(u16, u16, trace::Outcome), u64>>,
    /// Background requests pass this before being counted; a [`Diagnostic`] holds it shut.
    gate: Arc<tokio::sync::RwLock<()>>,
    /// Playback ends the registered diagnostic instead of waiting.
    preempt: Arc<Mutex<Option<Arc<LeaseShared>>>>,
    /// Set while a lease is registered, so playback skips the lock otherwise.
    lease_active: Arc<std::sync::atomic::AtomicBool>,
    /// Requests admitted and not yet finished.
    admitted: Arc<AtomicUsize>,
    /// Download budgets a [`Client::replace`] swapped out. Requests admitted under them can
    /// still hold their slots, which the current budget does not count.
    retired: Mutex<Vec<Weak<Downloads>>>,
    /// Replaced and detached pools, by settings id, until their last slot is gone.
    retired_pools: Mutex<Vec<(String, Ownership)>>,
    /// Dedicated NNTP I/O runtime shared across all provider pools on this client.
    io_runtime: Option<Arc<IoRuntime>>,
}

struct Known {
    key: String,
    name: String,
    stats: Arc<Stats>,
    /// Tracks sockets still draining on retired generations of this provider key across
    /// any mix of `retire` and `replace` calls, without blocking on un-retired pools.
    retired_slots: Arc<ProviderSlots>,
    /// Weak handles to pools displaced by [`Client::replace`] (not retired); a later
    /// [`Client::retire`] retires them into `retired_slots`, and [`Client::close`] /
    /// [`Client::exclusive`] wait for their open sockets to drain.
    displaced: Vec<DisplacedHandle>,
}

impl Known {
    fn has_occupied_draining(&mut self) -> bool {
        let mut occupied = self.retired_slots.occupied() > 0;
        self.displaced.retain(|handle| {
            if !handle.is_alive() {
                return false;
            }
            if handle.occupied() > 0 {
                occupied = true;
            }
            true
        });
        occupied
    }

    fn retire_displaced(&mut self) {
        self.displaced.retain(|handle| {
            if !handle.is_alive() {
                return false;
            }
            handle.retire();
            false
        });
    }
}

/// Background admission state for one provider: its per-pool budget and, if distinct,
/// the shared budget it draws from (with every provider id sharing that budget).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderBudget {
    /// Background slots free right now on this provider's own admission budget.
    pub pool_free: usize,
    /// Whether a weight-1 background request would be admitted on this provider's own
    /// admission budget right now (`false` when full or queued behind higher-priority
    /// waiters).
    pub pool_admits: bool,
    /// Total background slots on this provider's own admission budget (`None` while a
    /// replaced budget still holds slots).
    pub pool_total: Option<usize>,
    /// When this provider also draws from a separate shared [`Downloads`] budget:
    /// `(shared_admits, shared_total, provider_ids_sharing_it)`.
    pub shared: Option<(bool, Option<usize>, Vec<u16>)>,
}

struct Entry {
    provider: Provider,
    /// Miss-cache key: backbone when set, else provider key plus endpoint identity so
    /// changing a custom provider's host/port does not inherit misses from the old server.
    group: String,
    breaker: Arc<Breaker>,
    stall: Arc<StallGuard>,
    id: u16,
    stats: Arc<Stats>,
}

impl HedgeHint {
    /// Resolve the observed provider against each route snapshot, including after retirement.
    fn resolve(self, providers: &[Entry]) -> Option<&Entry> {
        let id = self.provider?;
        providers.iter().find(|entry| entry.id == id)
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum HedgeRank {
    Ready {
        demoted: bool,
        probing: bool,
        same_provider: bool,
        same_backbone: bool,
    },
    Ordinary,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum CircuitRank {
    Closed,
    Open,
}

/// Lower first. Priority always wins, including when only a fallback has spare capacity.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Preference {
    priority: u32,
    circuit: CircuitRank,
    hedge: HedgeRank,
    demoted: bool,
    probe_not_due: bool,
    saturated: bool,
    primary_load: usize,
    fallback_load: usize,
}

struct PreferenceQuery<'a> {
    workload: Workload,
    lane: Lane,
    size: Option<u32>,
    head: Option<&'a Entry>,
    avoid: Option<u32>,
    is_hedge: bool,
    ramping: bool,
}

impl Entry {
    fn group(&self) -> &str {
        &self.group
    }

    /// Whether this provider can serve new work right now.
    fn eligible(&self) -> bool {
        !self.breaker.is_open() && !self.provider.pool.exhausted() && !self.provider.pool.blocked()
    }

    fn preference(&self, query: &PreferenceQuery<'_>) -> Preference {
        let PreferenceQuery {
            workload,
            lane,
            size,
            head,
            avoid,
            is_hedge,
            ramping,
        } = *query;
        let pool = &self.provider.pool;
        let stream = workload == Workload::Stream;
        let breaker_due = self.breaker.probe_due() || pool.probe_due();
        let open = self.breaker.is_open() && !breaker_due;
        let stall_due = stream && !is_hedge && !self.breaker.is_open() && self.stall.probe_due();
        let due = breaker_due || stall_due;
        let demoted = stream && !due && self.stall.is_demoted();
        let circuit = if open {
            CircuitRank::Open
        } else {
            CircuitRank::Closed
        };
        let priority = self.provider.priority;
        // Background load on other sockets does not slow a stream read that has a
        // free permit and socket; fall back to total load only when saturated.
        let (saturated, primary_load, fallback_load) = match workload {
            Workload::Stream => {
                let saturated = !pool.stream_ready(lane, size, avoid, ramping);
                let fallback = if saturated { pool.busy_permille() } else { 0 };
                (saturated, pool.stream_busy_permille(), fallback)
            }
            Workload::Queue | Workload::Health => {
                (!pool.background_ready(size), pool.busy_permille(), 0)
            }
        };
        let hedge = if is_hedge && !saturated {
            match head.filter(|h| h.provider.priority == priority) {
                Some(h) => HedgeRank::Ready {
                    demoted,
                    probing: due,
                    same_provider: self.id == h.id,
                    // A custom provider without a backbone forms its own group.
                    same_backbone: self.provider.backbone.is_some()
                        && self.provider.backbone == h.provider.backbone,
                },
                None => HedgeRank::Ready {
                    demoted,
                    probing: due,
                    same_provider: false,
                    same_backbone: false,
                },
            }
        } else {
            HedgeRank::Ordinary
        };
        Preference {
            priority,
            circuit,
            hedge,
            demoted,
            // Ordinary requests put a due breaker, login or stall probe first so a serving
            // peer cannot starve recovery. A ready hedge prefers a serving peer.
            probe_not_due: !due,
            saturated,
            primary_load,
            fallback_load,
        }
    }
}

impl Client {
    /// Without providers, articles with no repair fail with [`Error::Unavailable`].
    pub fn new(providers: impl IntoIterator<Item = Provider>) -> Self {
        Self::with_io_runtime(providers, None)
    }

    /// Builds a client whose unconfigured provider pools (including replaced, retired, and
    /// diagnostic detached pools) default to `io_runtime` for NNTP socket I/O when provided.
    /// Pools already bound via [`Pool::with_io_runtime`] keep their explicit runtime;
    /// [`io_runtime_stats`](Self::io_runtime_stats) reports this client's default runtime.
    pub fn with_io_runtime(
        providers: impl IntoIterator<Item = Provider>,
        io_runtime: Option<Arc<IoRuntime>>,
    ) -> Self {
        let client = Self {
            providers: RwLock::new(Arc::new([])),
            checks: checks::Checks::default(),
            known: Mutex::default(),
            missing: Missing::default(),
            sink: Arc::default(),
            repairs: OnceLock::new(),
            rescues: Mutex::default(),
            gate: Arc::default(),
            preempt: Arc::default(),
            lease_active: Arc::default(),
            admitted: Arc::default(),
            retired: Mutex::default(),
            retired_pools: Mutex::default(),
            io_runtime,
        };
        client.replace(providers);
        client
    }

    /// Live utilization and sharding metrics for the dedicated NNTP I/O runtime, if enabled.
    #[must_use]
    pub fn io_runtime_stats(&self) -> Option<IoRuntimeStats> {
        self.io_runtime.as_ref().map(|io| io.stats())
    }

    /// Switches every new request to `providers`, with fresh circuit breakers.
    pub fn replace(&self, providers: impl IntoIterator<Item = Provider>) {
        drop(self.swap(providers, false));
    }

    /// [`replace`](Self::replace), and closes the old pools at once: requests already on
    /// a connection finish, and nothing opens another connection the old way. Shares
    /// per-provider socket reservations across the retiring and new generations so the
    /// new pool does not exceed the configured connection limit while old sockets drain.
    pub fn retire(&self, providers: impl IntoIterator<Item = Provider>) {
        drop(self.swap(providers, true));
    }

    fn swap(
        &self,
        providers: impl IntoIterator<Item = Provider>,
        retire_previous: bool,
    ) -> Arc<[Entry]> {
        // Keep `known` locked across `self.providers.write()` so concurrent `retire` and
        // `replace` calls assign trackers and publish snapshots in one serial order, and
        // no old pool can reserve a slot under its old limit after `next` is visible.
        // Drop both locks before `self.retired` and `refresh_checks` so awakened requests
        // can snapshot `next` immediately.
        let (next, previous) = {
            let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
            let next = providers
                .into_iter()
                .map(|mut provider| {
                    let index = known
                        .iter()
                        .position(|k| k.key == provider.key)
                        .unwrap_or_else(|| {
                            known.push(Known {
                                key: provider.key.clone(),
                                name: String::new(),
                                stats: Arc::default(),
                                retired_slots: Arc::default(),
                                displaced: Vec::new(),
                            });
                            known.len() - 1
                        });
                    known[index].name.clone_from(&provider.name);
                    provider.pool.set_stats(Arc::clone(&known[index].stats));
                    provider
                        .pool
                        .set_slots(Arc::clone(&known[index].retired_slots));
                    if let Some(io) = &self.io_runtime {
                        provider.pool.set_io_runtime(Arc::clone(io));
                    }
                    let group = provider.backbone.clone().unwrap_or_else(|| {
                        format!(
                            "{}\0{}:{}",
                            provider.key,
                            provider.pool.host(),
                            provider.pool.port()
                        )
                    });
                    Entry {
                        stats: Arc::clone(&known[index].stats),
                        id: u16::try_from(index).unwrap_or(u16::MAX),
                        group,
                        provider,
                        breaker: Arc::new(Breaker::new()),
                        stall: Arc::new(StallGuard::new()),
                    }
                })
                .collect::<Arc<[Entry]>>();
            let mut current = self
                .providers
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if retire_previous {
                for entry in current.iter() {
                    entry.provider.pool.retire();
                }
                // Also retire any earlier `replace`-displaced pools so a `replace -> retire`
                // sequence cannot let the new pool dial beside still-open displaced sockets.
                for k in known.iter_mut() {
                    k.retire_displaced();
                }
            } else {
                // `replace` leaves prior pools open for in-flight cascades; stop any
                // background warm-up on them and keep weak handles for a later `retire`,
                // `close`, or `exclusive` without blocking `next`.
                for entry in current.iter() {
                    entry.provider.pool.stop_warming();
                    if let Some(k) = known.get_mut(usize::from(entry.id)) {
                        k.displaced.retain(DisplacedHandle::is_alive);
                        k.displaced.push(entry.provider.pool.displaced_handle());
                    }
                }
            }
            // Registered before the new snapshot shows, so a lease that sees it also
            // sees the old sockets still closing. Weak handles: no socket lives longer.
            let mut pools = self
                .retired_pools
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pools.retain(|(_, owner)| owner.alive());
            pools.extend(
                current
                    .iter()
                    .map(|e| (e.provider.key.clone(), e.provider.pool.ownership())),
            );
            drop(pools);
            let previous = std::mem::replace(&mut *current, Arc::clone(&next));
            drop(current);
            drop(known);
            (next, previous)
        };
        let mut retired = self.retired.lock().unwrap_or_else(PoisonError::into_inner);
        let mut retire_budget = |old: &Arc<Downloads>| {
            let kept = next.iter().any(|e| {
                Arc::ptr_eq(e.provider.pool.downloads(), old)
                    || Arc::ptr_eq(e.provider.pool.admission(), old)
            });
            let known = retired.iter().any(|r| r.as_ptr() == Arc::as_ptr(old));
            if !kept && !known {
                retired.push(Arc::downgrade(old));
            }
        };
        for entry in previous.iter() {
            retire_budget(entry.provider.pool.downloads());
            retire_budget(entry.provider.pool.admission());
        }
        drop(retired);
        self.refresh_checks();
        previous
    }

    /// Sets the [`BodySink`]; only the first call takes effect.
    pub fn set_sink(&self, sink: BodySink) {
        let _ = self.sink.set(sink);
    }

    /// Install the verified, committed repair source once, below every delivery method.
    pub fn set_repairs(&self, lookup: RepairLookup) {
        let _ = self.repairs.set(lookup);
    }

    pub fn has_repair_lookup(&self) -> bool {
        self.repairs.get().is_some()
    }

    /// Whether callers must check repairs before bypassing this client with cached/filler bytes.
    pub fn may_repair(&self, key: RepairKey<'_>) -> bool {
        self.repairs.get().and_then(|lookup| lookup(key)).is_some()
    }

    /// Local bytes only. No provider, download permit, provider stats, or body sink.
    pub async fn repaired(&self, id: &str, expect: Option<Expect>) -> Result<Option<Body>, Error> {
        if id.is_empty() {
            return Ok(None);
        }
        let Some(read) = self
            .repairs
            .get()
            .and_then(|lookup| lookup(RepairKey::Article(id)))
        else {
            return Ok(None);
        };
        validate_message_id(id)?;
        let body = read.await?;
        if let Some(body) = &body
            && (body.data.is_empty()
                || body.data.len() > crate::MAX_DECODED_LEN
                || body
                    .offset
                    .checked_add(body.data.len() as u64)
                    .is_none_or(|end| end > body.file_size)
                || expect.is_some_and(|expect| !expect.admits_body(body)))
        {
            return Err(Error::Repair(
                "posted range differs from the requested article",
            ));
        }
        Ok(body)
    }

    pub async fn repaired_omitted(&self, key: &Omitted) -> Result<Option<Body>, Error> {
        if key.generation < 0
            || key.range.is_empty()
            || key.range.end > key.file_length
            || key.range.len() > crate::MAX_DECODED_LEN as u64
        {
            return Err(Error::Repair("invalid omitted article identity"));
        }
        let Some(read) = self
            .repairs
            .get()
            .and_then(|lookup| lookup(RepairKey::Omitted(key)))
        else {
            return Ok(None);
        };
        let body = read.await?;
        if let Some(body) = &body
            && (body.offset != key.range.start
                || body.data.len() as u64 != key.range.len()
                || body.file_size != key.file_length)
        {
            return Err(Error::Repair(
                "posted range differs from the omitted article",
            ));
        }
        Ok(body)
    }

    /// Requests that skipped a provider because it recently lacked the article.
    #[must_use]
    pub fn missing_hits(&self) -> u64 {
        self.missing.hits()
    }

    /// Display names by provider id, including providers no longer configured.
    #[must_use]
    pub fn provider_names(&self) -> Vec<String> {
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        known.iter().map(|k| k.name.clone()).collect()
    }

    /// Counters since start for every configured provider.
    #[must_use]
    pub fn stats(&self) -> Vec<ProviderStats> {
        self.snapshot()
            .iter()
            .map(|e| {
                let (connect_failures, trips, workloads) = e.stats.snapshot();
                let pool = &e.provider.pool;
                let (open, idle) = pool.connections();
                let (connections, connecting) = pool.links();
                let (connected, connect_error) = pool.connect_status();
                ProviderStats {
                    id: e.id,
                    key: e.provider.key.clone(),
                    name: e.provider.name.clone(),
                    priority: e.provider.priority,
                    live: pool.live(),
                    busy: pool.busy(),
                    active: open.saturating_sub(idle),
                    max_connections: pool.max_connections(),
                    pipeline_depth: pool.pipeline_depth(),
                    connections,
                    connecting,
                    connect_failures,
                    trips,
                    open_for: e.breaker.open_for(),
                    connected,
                    connect_error,
                    paused: pool.paused(),
                    workloads,
                }
            })
            .collect()
    }

    /// Segments a later provider served after an earlier one missed or failed, since
    /// start.
    #[must_use]
    pub fn rescues(&self) -> Vec<Rescue> {
        let rescues = self.rescues.lock().unwrap_or_else(PoisonError::into_inner);
        rescues
            .iter()
            .map(|(&(from, to, reason), &count)| Rescue {
                from,
                to,
                reason,
                count,
            })
            .collect()
    }

    /// Handshakes and sockets, closing ones included, still alive in swapped-out pools
    /// of the providers with these settings ids.
    pub(crate) fn retired_sockets(&self, keys: &[&str]) -> usize {
        let mut pools = self
            .retired_pools
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut open = 0;
        pools.retain(|(key, owner)| {
            let (slots, _, _) = owner.sockets();
            if keys.contains(&key.as_str()) {
                open += slots;
            }
            owner.alive()
        });
        drop(pools);
        open
    }

    fn has_retired_in_flight(&self) -> bool {
        let mut retired = self.retired.lock().unwrap_or_else(PoisonError::into_inner);
        let mut in_flight = false;
        retired.retain(|r| match r.upgrade() {
            Some(d) => {
                if d.has_held() {
                    in_flight = true;
                }
                true
            }
            None => false,
        });
        in_flight
    }

    /// Sums permits across eligible providers on the lowest priority level that has at
    /// least one eligible provider, bounding each shared-budget group by its own budget.
    /// Returns `None` without providers, or `Some(0)` when every provider is unavailable
    /// (open circuit, exhausted quota, or paused).
    fn sum_active_permits(
        providers: &[Entry],
        shared: impl Fn(&Downloads) -> usize,
        pool: impl Fn(&Pool) -> usize,
    ) -> Option<usize> {
        if providers.is_empty() {
            return None;
        }
        Some(Self::sum_permits(
            &Self::active_level(providers),
            shared,
            pool,
        ))
    }

    fn active_level(providers: &[Entry]) -> Vec<&Entry> {
        // Snapshot eligibility once so a mid-call state change cannot pick a level
        // and then drop every provider on it.
        let mut active: Vec<&Entry> = Vec::with_capacity(providers.len());
        let mut level = u32::MAX;
        for entry in providers {
            if !entry.eligible() {
                continue;
            }
            if entry.provider.priority < level {
                level = entry.provider.priority;
                active.clear();
                active.push(entry);
            } else if entry.provider.priority == level {
                active.push(entry);
            }
        }
        active
    }

    fn sum_permits(
        active: &[&Entry],
        shared: impl Fn(&Downloads) -> usize,
        pool: impl Fn(&Pool) -> usize,
    ) -> usize {
        let mut total = 0;
        let mut shared_groups: Vec<(*const Downloads, usize, usize)> = Vec::new();
        for entry in active {
            let entry_pool = &entry.provider.pool;
            let local = pool(entry_pool);
            if Arc::ptr_eq(entry_pool.admission(), entry_pool.downloads()) {
                // Own-budget pool: `pool()` already synced admission; read it once.
                total += local;
                continue;
            }
            let downloads = entry_pool.downloads();
            let ptr = Arc::as_ptr(downloads);
            if let Some((_, _, group_sum)) = shared_groups.iter_mut().find(|(p, _, _)| *p == ptr) {
                *group_sum += local;
            } else {
                shared_groups.push((ptr, shared(downloads), local));
            }
        }
        for (_, cap, group_sum) in shared_groups {
            total += group_sum.min(cap);
        }
        total
    }

    /// Download permits not in use on the active priority level; `None` without providers.
    #[must_use]
    pub fn free_permits(&self) -> Option<usize> {
        let providers = self.snapshot();
        Self::sum_active_permits(&providers, Downloads::available_permits, Pool::free_permits)
    }

    /// Download permits in all on the active priority level. `None` without providers,
    /// and while requests admitted before a [`Client::replace`] still hold slots of the
    /// replaced budget: those slots count against neither budget, so held and total do
    /// not compare.
    #[must_use]
    pub fn total_permits(&self) -> Option<usize> {
        if self.has_retired_in_flight() {
            return None;
        }
        let providers = self.snapshot();
        Self::sum_active_permits(&providers, Downloads::total_permits, Pool::total_permits)
    }

    /// Download permits available to background work on the active priority level
    /// (excluding reserved playback headroom); `None` without providers.
    #[must_use]
    pub fn background_free_permits(&self) -> Option<usize> {
        let providers = self.snapshot();
        Self::sum_active_permits(
            &providers,
            Downloads::background_available_permits,
            Pool::background_free_permits,
        )
    }

    /// Total download permits usable by background work on the active priority level
    /// (excluding reserved playback headroom). Returns `None` without providers or while
    /// a replaced budget still holds slots.
    #[must_use]
    pub fn background_total_permits(&self) -> Option<usize> {
        if self.has_retired_in_flight() {
            return None;
        }
        let providers = self.snapshot();
        Self::sum_active_permits(
            &providers,
            Downloads::background_total_permits,
            Pool::background_total_permits,
        )
    }

    /// Background admission state for one provider id (matching [`infinidysk_core::trace::SlotTracker`]),
    /// or `None` if that provider is not in the current configuration.
    #[must_use]
    pub fn provider_background_budget(&self, provider: u16) -> Option<ProviderBudget> {
        let retired = self.has_retired_in_flight();
        let providers = self.snapshot();
        let entry = providers.iter().find(|e| e.id == provider)?;
        let pool = &entry.provider.pool;
        let (pool_free, pool_admits, own_total) = pool.own_background_snapshot();
        let pool_total = (!retired).then_some(own_total);
        let shared = if Arc::ptr_eq(pool.admission(), pool.downloads()) {
            None
        } else {
            let downloads = pool.downloads();
            let (_, shared_admits, shared_total) = downloads.background_snapshot();
            let peers = providers
                .iter()
                .filter(|e| Arc::ptr_eq(e.provider.pool.downloads(), downloads))
                .map(|e| e.id)
                .collect();
            Some((shared_admits, (!retired).then_some(shared_total), peers))
        };
        Some(ProviderBudget {
            pool_free,
            pool_admits,
            pool_total,
            shared,
        })
    }

    /// Open connections across providers, and how many have no request on them.
    #[must_use]
    pub fn connections(&self) -> (usize, usize) {
        self.snapshot()
            .iter()
            .map(|e| e.provider.pool.connections())
            .fold((0, 0), |(open, idle), (o, i)| (open + o, idle + i))
    }

    /// Whether the provider a request would try first has room for a [`hedge`](Self::hedge)
    /// of `size` bytes right now: a permit and an idle or new connection. A snapshot, not
    /// a reservation, and no promise that the provider has the article.
    #[must_use]
    pub fn can_hedge(&self, size: u32) -> bool {
        self.hedge_capacity(None, size, HedgeHint::default())
    }

    /// Whether a hedge for this article has spare capacity on the first level the
    /// cascade would try. A busy level never makes a lower priority eligible.
    #[must_use]
    pub fn can_hedge_for(&self, message_id: &str, size: u32, hint: HedgeHint) -> bool {
        !message_id.is_empty() && self.hedge_capacity(Some(message_id), size, hint)
    }

    fn hedge_capacity(&self, message_id: Option<&str>, size: u32, hint: HedgeHint) -> bool {
        let providers = self.snapshot();
        let head = hint.resolve(&providers);
        providers
            .iter()
            .filter(|entry| {
                !entry.provider.pool.exhausted()
                    && !entry.provider.pool.blocked()
                    && entry.breaker.may_attempt(false)
                    && message_id.is_none_or(|id| !self.missing.peek(entry.group(), id))
            })
            .map(|entry| {
                entry.preference(&PreferenceQuery {
                    workload: Workload::Stream,
                    lane: Lane::Blocking,
                    size: Some(size),
                    head,
                    avoid: hint.connection,
                    is_hedge: true,
                    ramping: false,
                })
            })
            .min()
            .is_some_and(|preference| !preference.saturated)
    }

    /// Connection limit of the first priority level.
    #[must_use]
    pub fn max_connections(&self) -> usize {
        let providers = self.snapshot();
        let level = providers.iter().map(|e| e.provider.priority).min();
        providers
            .iter()
            .filter(|e| Some(e.provider.priority) == level)
            .map(|e| e.provider.pool.max_connections())
            .sum()
    }

    fn snapshot(&self) -> Arc<[Entry]> {
        Arc::clone(
            &self
                .providers
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Opens up to `connections` across the first healthy level, split by connection
    /// limits, so a stream's first reads skip the handshakes.
    pub async fn prewarm(&self, connections: usize) {
        // Counted before preempting so a diagnostic being granted sees playback prewarm,
        // without waiting on `self.gate` (which a preempted diagnostic still holds).
        let _admitted = Load::acquire(&self.admitted);
        self.cancel_lease();
        let providers = self.snapshot();
        let healthy = || providers.iter().filter(|e| e.eligible());
        let Some(level) = healthy().map(|e| e.provider.priority).min() else {
            return;
        };
        let pools: Vec<_> = healthy()
            .filter(|e| e.provider.priority == level)
            .map(|e| &e.provider.pool)
            .collect();
        let total: usize = pools.iter().map(|p| p.max_connections()).sum();
        join_all(
            pools
                .iter()
                .map(|p| p.prewarm((connections * p.max_connections()).div_ceil(total.max(1)))),
        )
        .await;
    }

    /// Tops each pool up to its warm floor, skipping open circuits and used-up quotas.
    /// Does nothing while a [`Diagnostic`] is held, and a lease waits for it to finish.
    /// Failed opens are left to the pool's connect backoff, not the circuit breaker.
    pub async fn warm(&self) {
        let Ok(_open) = self.gate.try_read() else {
            return;
        };
        let providers = self.snapshot();
        join_all(
            providers
                .iter()
                .filter(|e| {
                    e.provider.pool.min_connections() > 0
                        && !e.breaker.is_open()
                        && !e.provider.pool.exhausted()
                        && !e.provider.pool.blocked()
                })
                .map(|e| e.provider.pool.prewarm(e.provider.pool.min_connections())),
        )
        .await;
    }

    /// Tops each pool up to its warm floor, retrying as retiring sockets from previous
    /// generations close. Releases the diagnostic gate while waiting so a speed test or
    /// tuning run is never held up by draining sockets, and stops if a newer swap retires
    /// or displaces these pools.
    pub async fn warm_after_retire(&self) {
        let providers = self.snapshot();
        join_all(
            providers
                .iter()
                .filter(|e| e.provider.pool.min_connections() > 0)
                .map(|e| {
                    let providers = Arc::clone(&providers);
                    async move {
                        let pool = &e.provider.pool;
                        loop {
                            if !Arc::ptr_eq(&providers, &self.snapshot())
                                || pool.is_closing()
                                || e.breaker.is_open()
                                || pool.exhausted()
                                || pool.blocked()
                            {
                                break;
                            }
                            let limited_by_retired = {
                                let Ok(_open) = self.gate.try_read() else {
                                    break;
                                };
                                pool.prewarm_inner(pool.min_connections()).await
                            };
                            if !limited_by_retired || !pool.wait_for_warm_room().await {
                                break;
                            }
                        }
                    }
                }),
        )
        .await;
    }

    /// Tries a login to the provider with settings id `key` now, ending its pause when
    /// it works, and closes its circuit once a connection is open. Shares a login
    /// already being tried. Refused while a [`Diagnostic`] is held, as the login could take
    /// a connection the diagnostic counts on. `None` when no provider in use has that id.
    pub async fn retry(&self, key: &str) -> Option<Result<(), Arc<str>>> {
        let providers = self.snapshot();
        let entry = providers.iter().find(|e| e.provider.key == key)?;
        let Ok(_open) = self.gate.try_read() else {
            return Some(Err(
                "A speed test is using the providers. Try again when it ends.".into(),
            ));
        };
        let result = entry.provider.pool.retry().await;
        if result.is_ok() {
            entry.breaker.reset();
            entry.stall.reset();
        }
        Some(result)
    }

    /// Stops provider pools from accepting work. Waits up to `wait` for handshakes
    /// and sockets to close (including retired and displaced generations); a handshake
    /// finishing later cannot publish a worker.
    pub async fn close(&self, wait: Duration) {
        let providers = {
            let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
            let current = self
                .providers
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            for entry in current.iter() {
                entry.provider.pool.close();
            }
            // Also retire any `replace`-displaced pools under the same lock order as
            // `swap()` so queued requests on them cannot dial after `close()` returns.
            for k in known.iter_mut() {
                k.retire_displaced();
            }
            let snapshot = Arc::clone(&*current);
            drop(current);
            drop(known);
            snapshot
        };
        let deadline = tokio::time::Instant::now() + wait;
        while (providers.iter().any(|e| e.provider.pool.occupied() > 0)
            || self
                .known
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter_mut()
                .any(Known::has_occupied_draining))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Fetches and decodes one body (message-id without angle brackets); `probe` traces
    /// each provider attempt.
    ///
    /// [`Error::NotFound`] only when every eligible provider (or a backbone sibling)
    /// answered that it lacks the article, or the id is empty (an article the NZB never
    /// listed); otherwise the last provider error, [`Error::Unavailable`] when a provider
    /// was skipped for a transient reason (open circuit, paused login, proxy fault or
    /// slot timeout), or [`Error::QuotaExhausted`] when every provider that could still
    /// have the article has used up its download quota. A final corrupt copy becomes
    /// [`Error::Unavailable`] when another provider was transiently skipped or failed.
    pub async fn body(
        &self,
        message_id: &str,
        workload: Workload,
        probe: Option<&Probe>,
    ) -> Result<Body, Error> {
        self.body_with(message_id, workload, probe, None, None)
            .await
    }

    /// One follow-up pass after discovery rejected a provider. A prefix
    /// identifies a possible first slice only after the index has been read.
    pub async fn alternate(
        &self,
        id: &str,
        probe: &Probe,
        except: u16,
        expect: Expect,
        prefixes: Prefixes,
    ) -> Result<Body, Error> {
        self.provider_body_tagged(
            id,
            Tag {
                workload: Workload::Queue,
                probe: Some(probe.clone()),
                expect: Some(expect),
                retry: Some(Arc::new(Alternates {
                    except: vec![except],
                    prefixes,
                })),
                cache: CachePolicy::SkipBody,
                ..Tag::UNTRACKED
            },
        )
        .await
    }

    /// Warm the normal queue sink after private discovery verified a copy.
    pub fn remember_verified(&self, id: &str, body: &Body) {
        if let Some(sink) = self.sink.get() {
            sink(id, Workload::Queue, body, false);
        }
    }

    /// Fetch a one-time import probe. Leave the file retryable if a quota kept
    /// a possible copy unchecked, even when a different backbone returned 430.
    pub async fn migration_body(&self, message_id: &str) -> Result<Body, Error> {
        self.migration_probe(message_id, None).await
    }

    /// Opt into discovery only when the importer can verify a complete run.
    pub async fn migration_probe(
        &self,
        message_id: &str,
        expect: Option<Expect>,
    ) -> Result<Body, Error> {
        let tag = Tag {
            expect,
            workload: Workload::Queue,
            migration: true,
            ..Tag::UNTRACKED
        };
        self.body_tagged(message_id, tag).await
    }

    /// [`body`](Self::body), sending decoded bytes to `progress` as they arrive once it is
    /// wanted. With `expect` (where the caller's layout puts the article), a provider
    /// serving a copy posted elsewhere counts as corrupt and the next provider is tried.
    /// When no provider has a fitting copy the error is [`Error::Placement`], unless a
    /// provider was skipped or failed.
    pub async fn body_with(
        &self,
        message_id: &str,
        workload: Workload,
        probe: Option<&Probe>,
        progress: Option<&Progress>,
        expect: Option<Expect>,
    ) -> Result<Body, Error> {
        let tag = Tag {
            workload,
            probe: probe.cloned(),
            progress: progress.cloned(),
            expect,
            ..Tag::UNTRACKED
        };
        self.body_tagged(message_id, tag).await
    }

    /// Scan queue articles without filling the playback cache. The initial read
    /// (no `expect`, or [`Expect::discovery`]) includes committed repairs. A
    /// subsequent placement probe asks providers alone, since the local copy's
    /// range is already known.
    pub async fn scan_body(
        &self,
        message_id: &str,
        probe: &Probe,
        expect: Option<Expect>,
    ) -> Result<Body, Error> {
        let tag = Tag {
            workload: Workload::Queue,
            probe: Some(probe.clone()),
            expect,
            cache: CachePolicy::SkipBody,
            ..Tag::UNTRACKED
        };
        if expect.is_none_or(|e| e == Expect::discovery()) {
            self.body_tagged(message_id, tag).await
        } else {
            self.provider_body_tagged(message_id, tag).await
        }
    }

    /// Provider-only BODY after a caller has checked repairs, or for diagnostics.
    pub async fn provider_body_with(
        &self,
        message_id: &str,
        workload: Workload,
        probe: Option<&Probe>,
        progress: Option<&Progress>,
        expect: Option<Expect>,
    ) -> Result<Body, Error> {
        let tag = Tag {
            workload,
            probe: probe.cloned(),
            progress: progress.cloned(),
            expect,
            ..Tag::UNTRACKED
        };
        self.provider_body_tagged(message_id, tag).await
    }

    /// [`provider_body_with`](Self::provider_body_with) charging every transfer, retries
    /// and other providers included, to `run` when given. Once `run` cannot cover another
    /// transfer the request ends with [`Error::BudgetSpent`]: no further provider is
    /// tried, and no miss or provider failure is recorded for it.
    pub async fn provider_body_within(
        &self,
        message_id: &str,
        workload: Workload,
        probe: Option<&Probe>,
        run: Option<&Arc<RunBudget>>,
    ) -> Result<Body, Error> {
        self.provider_body_placed_within(message_id, workload, probe, run, None, &[])
            .await
    }

    /// Keep the transfer budget across providers when a repaired layout requires
    /// a particular copy of a message ID.
    pub async fn provider_body_placed_within(
        &self,
        message_id: &str,
        workload: Workload,
        probe: Option<&Probe>,
        run: Option<&Arc<RunBudget>>,
        expect: Option<Expect>,
        except: &[u16],
    ) -> Result<Body, Error> {
        let tag = Tag {
            retry: (!except.is_empty()).then(|| {
                Arc::new(Alternates {
                    except: except.to_vec(),
                    prefixes: HashMap::new(),
                })
            }),
            expect,
            workload,
            probe: probe.cloned(),
            run: run.cloned(),
            ..Tag::UNTRACKED
        };
        self.provider_body_tagged(message_id, tag).await
    }

    /// Provider-only playback BODY whose permit priority follows `demand` (read-ahead
    /// until promoted to blocking).
    pub async fn provider_stream_body(
        &self,
        message_id: &str,
        probe: Option<&Probe>,
        progress: Option<&Progress>,
        expect: Option<Expect>,
        demand: &Demand,
    ) -> Result<Body, Error> {
        self.provider_stream_body_ramping(message_id, probe, progress, expect, demand, false)
            .await
    }

    /// Like [`Self::provider_stream_body`], marking open-ended read-ahead still in its
    /// initial ramp so provider pools cap per-connection wire depth until promoted.
    pub async fn provider_stream_body_ramping(
        &self,
        message_id: &str,
        probe: Option<&Probe>,
        progress: Option<&Progress>,
        expect: Option<Expect>,
        demand: &Demand,
        ramping: bool,
    ) -> Result<Body, Error> {
        let tag = Tag {
            workload: Workload::Stream,
            probe: probe.cloned(),
            progress: progress.cloned(),
            expect,
            demand: Some(demand.clone()),
            ramping,
            ..Tag::UNTRACKED
        };
        self.provider_body_tagged(message_id, tag).await
    }

    /// [`body_with`](Self::body_with) for a dry run: a provider's miss is not remembered,
    /// so later requests still ask that provider. Misses remembered earlier are skipped
    /// as usual.
    pub async fn body_unremembered(
        &self,
        message_id: &str,
        workload: Workload,
        probe: Option<&Probe>,
        expect: Option<Expect>,
    ) -> Result<Body, Error> {
        let tag = Tag {
            workload,
            probe: probe.cloned(),
            expect,
            cache: CachePolicy::SkipMiss,
            ..Tag::UNTRACKED
        };
        self.body_tagged(message_id, tag).await
    }

    /// A playback body racing a slow fetch of the same article: waits for an idle
    /// connection rather than pipeline behind another request.
    pub async fn hedge(
        &self,
        message_id: &str,
        probe: Option<&Probe>,
        expect: Option<Expect>,
    ) -> Result<Body, Error> {
        let local = match self.repaired(message_id, expect).await {
            Ok(Some(body)) => return Ok(body),
            Ok(None) => None,
            Err(error) => Some(error),
        };
        // A damaged local repair must not hide a provider's copy; report it if none has one.
        self.provider_hedge(message_id, probe, expect)
            .await
            .map_err(|error| local.unwrap_or(error))
    }

    /// Race a provider read after the caller has checked and validated repairs.
    pub async fn provider_hedge(
        &self,
        message_id: &str,
        probe: Option<&Probe>,
        expect: Option<Expect>,
    ) -> Result<Body, Error> {
        self.provider_hedge_with(message_id, probe, None, expect, None)
            .await
    }

    /// Like [`provider_hedge`](Self::provider_hedge), streaming decoded bytes to
    /// `progress` when supplied. Pass the stalled socket or a full [`HedgeHint`]
    /// to prefer a ready peer on the same priority level.
    pub async fn provider_hedge_with(
        &self,
        message_id: &str,
        probe: Option<&Probe>,
        progress: Option<&Progress>,
        expect: Option<Expect>,
        avoid: impl Into<HedgeHint>,
    ) -> Result<Body, Error> {
        let tag = Tag {
            probe: probe.cloned(),
            progress: progress.cloned(),
            expect,
            hedge: Some(avoid.into()),
            ..Tag::UNTRACKED
        };
        self.provider_body_tagged(message_id, tag).await
    }

    /// Duplicates a silent BODY on an idle socket of its current provider.
    /// Admission and dispatch are synchronous. A skip has no side effects on
    /// the provider's health or missing-article cache.
    pub fn try_read_ahead_hedge(
        &self,
        message_id: &str,
        probe: Probe,
        expect: Option<Expect>,
        provider: u16,
        connection: u32,
        silence: Duration,
    ) -> Option<impl Future<Output = Result<Body, Error>> + Send + use<>> {
        validate_message_id(message_id).ok()?;
        let _gate = self.gate.try_read().ok()?;
        let providers = self.providers.try_read().ok()?;
        let entry = providers.iter().find(|e| e.id == provider)?;
        let pool = &entry.provider.pool;
        if self.missing.contains(entry.group(), message_id) {
            return None;
        }
        let shared_headroom = providers
            .iter()
            .map(|e| &e.provider.pool)
            .filter(|p| Arc::ptr_eq(p.downloads(), pool.downloads()))
            .map(Pool::pipeline_depth)
            .max()?;
        let attempt = entry.breaker.speculative()?;
        let stall = entry.stall.speculative();
        let stats = Arc::clone(&entry.stats);
        let sink = Arc::clone(&self.sink);
        let tag = Tag {
            provider,
            probe: Some(probe),
            attempt: Some(attempt.clone()),
            stall,
            stats: Some(Arc::clone(&stats)),
            expect,
            hedge: Some(HedgeHint {
                provider: Some(provider),
                connection: Some(connection),
            }),
            // A drained duplicate never passes the reader's exact-size check.
            sink: None,
            cache: CachePolicy::SkipMiss,
            ..Tag::UNTRACKED
        };
        let admitted = Load::acquire(&self.admitted);
        let rx = pool.try_early_body(message_id, tag, silence, shared_headroom)?;
        drop(providers);
        let id = message_id.to_owned();
        Some(async move {
            let _admitted = admitted;
            let result = match rx.await.map_err(|_| Error::Closed)? {
                Err(Error::NoRange(candidate)) => {
                    Ok(Some(candidate.place(expect.ok_or(Error::Unresolved)?)?))
                }
                Err(Error::Unresolved) => return Err(Error::Unresolved),
                other => other,
            };
            let outcome = match &result {
                Ok(Some(_)) => Outcome::Success,
                Ok(None) | Err(Error::NotFound) => Outcome::Miss,
                Err(error) if error.is_bad_copy() => Outcome::Miss,
                Err(Error::Status { code: 502, .. }) => Outcome::Fatal,
                Err(_) => Outcome::Failure,
            };
            if attempt.finish(outcome) {
                stats.tripped();
            }
            let mut body = result?.ok_or(Error::Protocol)?;
            body.provider = Some(provider);
            if let Some(sink) = sink.get() {
                sink(&id, Workload::Stream, &body, false);
            }
            Ok(body)
        })
    }

    async fn body_tagged(&self, message_id: &str, tag: Tag) -> Result<Body, Error> {
        // During import the layout is still a guess. A valid repair at
        // another range is placement evidence if no provider can match it.
        let requested = tag.expect.filter(|_| tag.workload != Workload::Queue);
        let local = match self.repaired(message_id, requested).await {
            Ok(Some(body)) if tag.expect.is_some_and(|e| !e.admits_body(&body)) => {
                let mut local = Placement {
                    offset: body.offset,
                    len: body.announced,
                    decoded: Some(body.data.len() as u64),
                    file_size: body.file_size,
                    part: body.part,
                    total: body.total,
                    provider: 0,
                    providers: 0,
                    agree: true,
                };
                return self.provider_body_tagged(message_id, tag).await.map_err(
                    |error| match error {
                        Error::Placement(mut p) => {
                            // The framer rejects a wrong offset before decoding.
                            // In that case only the posted headers can be compared.
                            if p.decoded.is_none() {
                                local.decoded = None;
                            }
                            p.agree &= same_place(&p, &local);
                            Error::Placement(p)
                        }
                        Error::NotFound => Error::Placement(Box::new(local)),
                        e if e.is_bad_copy() => Error::Placement(Box::new(local)),
                        e => e,
                    },
                );
            }
            Ok(Some(body)) => return Ok(body),
            Ok(None) => None,
            Err(error) => Some(error),
        };
        // A damaged local repair must not hide a provider's copy; report it if none has one.
        let health = tag.workload == Workload::Health;
        self.provider_body_tagged(message_id, tag)
            .await
            .map_err(|error| match local {
                _ if matches!(error, Error::NoRange(_) | Error::Unresolved) => error,
                Some(Error::DamagedRepair(_)) if health => error,
                other => other.unwrap_or(error),
            })
    }

    async fn provider_body_tagged(&self, message_id: &str, tag: Tag) -> Result<Body, Error> {
        let workload = tag.workload;
        let cache = tag.cache;
        let body = self
            .request(Command::Body, message_id, tag)
            .await?
            .ok_or(Error::Protocol)?;
        if cache != CachePolicy::SkipBody
            && let Some(sink) = self.sink.get()
        {
            sink(message_id, workload, &body, false);
        }
        Ok(body)
    }

    /// Whether a verified repair or a provider can serve the article.
    /// [`provider_stat`](Self::provider_stat) checks providers alone.
    pub async fn stat(
        &self,
        message_id: &str,
        workload: Workload,
        probe: Option<&Probe>,
    ) -> Result<(), Error> {
        match self.repaired(message_id, None).await {
            Ok(Some(_)) => return Ok(()),
            Err(Error::DamagedRepair(_)) if workload == Workload::Health => {}
            // A storage outage is no verdict: a provider may still answer, and its miss
            // must not stand in for the repair that could not be read.
            Err(Error::RepairUnavailable) => {
                return self
                    .provider_stat(message_id, workload, probe)
                    .await
                    .map_err(|_| Error::RepairUnavailable);
            }
            Err(error) => return Err(error),
            Ok(None) => {}
        }
        self.provider_stat(message_id, workload, probe).await
    }

    /// Provider availability only, for diagnostics that must not count local repairs.
    pub async fn provider_stat(
        &self,
        message_id: &str,
        workload: Workload,
        probe: Option<&Probe>,
    ) -> Result<(), Error> {
        let tag = Tag {
            workload,
            probe: probe.cloned(),
            ..Tag::UNTRACKED
        };
        self.request(Command::Stat, message_id, tag).await.map(drop)
    }

    /// Ends a registered lease at once. Lock-free unless one is registered.
    fn cancel_lease(&self) {
        // Pairs with the fence in `grant`: either this sees the lease, or the lease
        // sees this request counted in `admitted`.
        std::sync::atomic::fence(Ordering::SeqCst);
        if !self.lease_active.load(Ordering::SeqCst) {
            return;
        }
        if let Some(lease) = &*self.preempt.lock().unwrap_or_else(PoisonError::into_inner) {
            lease.preempt();
        }
    }

    /// Playback preempts a [`Diagnostic`]; other work waits for it.
    async fn admit(&self, workload: Workload) -> Load {
        if workload == Workload::Stream {
            // Counted before the lease check, so a lease granted after it sees it.
            let admitted = Load::acquire(&self.admitted);
            self.cancel_lease();
            return admitted;
        }
        // Counted before the gate opens again, so a lease sees it.
        let _open = self.gate.read().await;
        Load::acquire(&self.admitted)
    }

    #[allow(clippy::significant_drop_tightening)] // False positive: `order` holds only references.
    async fn request(
        &self,
        command: Command,
        message_id: &str,
        base: Tag,
    ) -> Result<Option<Body>, Error> {
        if message_id.is_empty() {
            return Err(Error::NotFound);
        }
        validate_message_id(message_id)?;
        let _admitted = self.admit(base.workload).await;
        // A settings or route change retires the pools under a request; move to newer
        // snapshots up to MAX_RETIRE_MOVES times while providers keep changing.
        let mut providers = self.snapshot();
        let mut moves = 0;
        loop {
            let outcome = self.cascade(&providers, command, message_id, &base).await;
            if matches!(outcome.result, Ok(_) | Err(Error::BudgetSpent)) {
                return outcome.result;
            }
            let retired = outcome.retired
                || providers
                    .iter()
                    .any(|entry| entry.provider.pool.is_closing());
            if retired && moves < MAX_RETIRE_MOVES {
                let next = self.snapshot();
                if !Arc::ptr_eq(&providers, &next) {
                    providers = next;
                    moves += 1;
                    continue;
                }
            }
            let result = match outcome.result {
                // If retirement migration ran out while a retired provider could still
                // hold an intact copy, report a transient error rather than a false miss
                // or bad-copy failure.
                Err(error)
                    if retired
                        && moves >= MAX_RETIRE_MOVES
                        && (error.is_bad_copy()
                            || matches!(
                                error,
                                Error::NotFound | Error::Unresolved | Error::NoRange(_)
                            )) =>
                {
                    Err(Error::Unavailable)
                }
                other => other,
            };
            if result.is_err()
                && let Some(stats) = outcome.failed_stats
            {
                stats.failed(base.workload);
            }
            return result;
        }
    }

    /// One pass of [`request`](Self::request) over `providers`; also reports the provider
    /// stats to blame if this error is returned to the caller, and whether any provider
    /// was skipped because its pool was retired.
    #[allow(clippy::significant_drop_tightening)] // False positive: `order` holds only references.
    async fn cascade(
        &self,
        providers: &Arc<[Entry]>,
        command: Command,
        message_id: &str,
        base: &Tag,
    ) -> CascadeOutcome {
        let workload = base.workload;
        if providers.is_empty() {
            return CascadeOutcome {
                result: Err(Error::Unavailable),
                failed_stats: None,
                retired: false,
            };
        }
        let mut retired = false;
        let is_hedge = base.hedge.is_some();
        let track_stall = workload == Workload::Stream && command == Command::Body;
        let hint = base.hedge.unwrap_or_default();
        let head = hint.resolve(providers);
        let lane = if is_hedge || base.demand.as_ref().is_none_or(Demand::is_blocking) {
            Lane::Blocking
        } else {
            Lane::ReadAhead
        };
        let size = base.probe.as_ref().map(|probe| probe.size);
        let ramping = base.ramping && !base.demand.as_ref().is_some_and(Demand::is_unramped);
        let query = PreferenceQuery {
            workload,
            lane,
            size,
            head,
            avoid: hint.connection,
            is_hedge,
            ramping,
        };
        let mut order: Vec<_> = providers.iter().collect();
        order.sort_by_cached_key(|entry| entry.preference(&query));

        let mut state = CascadeState::default();
        // When every circuit is open, try them anyway: the fault is likely ours.
        'pass: for force in [false, true] {
            let mut attempted = false;
            let req = CascadeReq {
                command,
                message_id,
                base,
                size,
                avoid: hint.connection,
                force,
                track_stall,
                is_hedge,
            };
            let mut start = 0;
            while start < order.len() {
                let priority = order[start].provider.priority;
                let end = order[start..]
                    .iter()
                    .position(|e| e.provider.priority != priority)
                    .map_or(order.len(), |offset| start + offset);
                let level = &order[start..end];
                start = end;
                let mut deferred = Vec::new();
                for (idx, &entry) in level.iter().enumerate() {
                    match self
                        .try_entry(entry, &level[idx + 1..], &req, &mut state)
                        .await
                    {
                        EntryStep::Done(result) => {
                            return CascadeOutcome {
                                result,
                                failed_stats: None,
                                retired,
                            };
                        }
                        EntryStep::Deferred => deferred.push(entry),
                        EntryStep::Continue => {}
                        EntryStep::Attempted => attempted = true,
                        EntryStep::Retired => {
                            retired = true;
                            // After `Client::retire`, stop walking the old snapshot at once
                            // so a backup whose `retire()` is next in line cannot answer and
                            // bypass migration. A route retired on its own leaves the
                            // snapshot in place, so the other providers still serve.
                            if self.superseded(providers) {
                                break 'pass;
                            }
                        }
                    }
                }
                for entry in deferred {
                    match self.try_entry(entry, &[], &req, &mut state).await {
                        EntryStep::Done(result) => {
                            return CascadeOutcome {
                                result,
                                failed_stats: None,
                                retired,
                            };
                        }
                        EntryStep::Deferred | EntryStep::Continue => {}
                        EntryStep::Attempted => attempted = true,
                        EntryStep::Retired => {
                            retired = true;
                            if self.superseded(providers) {
                                break 'pass;
                            }
                        }
                    }
                }
            }
            if attempted || !state.skipped || force {
                break;
            }
            state.skipped = false;
        }
        if let Some(unplaced) = state.unplaced {
            let error = if state.skipped || state.failed {
                Error::Unavailable
            } else if state.quota_skipped {
                Error::QuotaExhausted
            } else {
                match (&unplaced, &state.placed) {
                    (Error::NoRange(p), Some((b, _)))
                        if !b.agree
                            || b.offset == 0
                            || b.part != Some(p.part)
                            || b.total != p.total
                            || b.file_size != p.file_size
                            || b.decoded.unwrap_or(b.len) != p.data.len() as u64 =>
                    {
                        Error::Unresolved
                    }
                    _ => unplaced,
                }
            };
            return CascadeOutcome {
                result: Err(error),
                failed_stats: None,
                retired,
            };
        }
        // A misplaced copy outranks another provider's corrupt one: it is the evidence
        // that the layout and the provider disagree.
        let last_error = match (state.last_error, state.placed) {
            (Some((error, _)), Some((placement, stats))) if error.is_bad_copy() => {
                Some((Error::Placement(placement), stats))
            }
            (last, _) => last,
        };
        // A sibling may have answered after we skipped its exhausted peer.
        let pending_quota = state
            .migration_quotas
            .iter()
            .any(|backbone| backbone.is_none_or(|name| !state.missed.contains(&name)));
        // ponytail: a request that never reached a provider (all skipped) is not
        // counted; give the client its own counter if quota cut-offs need showing.
        let (error, failed_stats) = match last_error {
            // A transiently skipped or failed provider may hold an intact copy.
            Some((error, stats)) if error.is_bad_copy() && (state.skipped || state.failed) => {
                (Error::Unavailable, Some(Arc::clone(stats)))
            }
            Some((error, _)) if error.is_bad_copy() && pending_quota => {
                (Error::QuotaExhausted, None)
            }
            Some((error, stats)) => (error, Some(Arc::clone(stats))),
            None if retired => (Error::Closed, None),
            None if state.skipped => (Error::Unavailable, None),
            None if pending_quota || (state.quota_skipped && state.first_miss.is_none()) => {
                (Error::QuotaExhausted, None)
            }
            None => (Error::NotFound, None),
        };
        CascadeOutcome {
            result: Err(error),
            failed_stats,
            retired,
        }
    }

    /// Whether [`swap`](Self::swap) has published a newer snapshot than `providers`.
    /// `swap` retires the old pools under the write lock, so a request that sees a
    /// retired pool from a swap waits here until the new snapshot is visible.
    fn superseded(&self, providers: &Arc<[Entry]>) -> bool {
        !Arc::ptr_eq(providers, &self.snapshot())
    }

    fn has_same_priority_peer(
        &self,
        peers: &[&Entry],
        message_id: &str,
        missed: &[&str],
        ready: Option<(Option<u32>, Option<u32>)>,
    ) -> bool {
        peers.iter().any(|other| {
            other
                .provider
                .backbone
                .as_deref()
                .is_none_or(|b| !missed.contains(&b))
                && !self.missing.peek(other.group(), message_id)
                && !other.provider.pool.exhausted()
                && !other.provider.pool.blocked()
                && other.breaker.may_attempt(false)
                && other.stall.may_attempt(false)
                && ready.is_none_or(|(size, avoid)| {
                    other
                        .provider
                        .pool
                        .stream_ready(Lane::Blocking, size, avoid, false)
                })
        })
    }

    async fn try_entry<'a>(
        &self,
        entry: &'a Entry,
        peers: &[&Entry],
        req: &CascadeReq<'_>,
        state: &mut CascadeState<'a>,
    ) -> EntryStep {
        if req
            .base
            .retry
            .as_ref()
            .is_some_and(|r| r.except.contains(&entry.id))
        {
            return EntryStep::Continue;
        }
        if entry.provider.pool.is_closing() {
            return EntryStep::Retired;
        }
        let backbone = entry.provider.backbone.as_deref();
        if backbone.is_some_and(|b| state.missed.contains(&b)) {
            return EntryStep::Continue;
        }
        let group = entry.group();
        if self.missing.contains(group, req.message_id) {
            state.missed.extend(backbone);
            state
                .first_miss
                .get_or_insert((entry.id, trace::Outcome::NotFound));
            return EntryStep::Continue;
        }
        // Never force a request past the user's quota.
        if entry.provider.pool.exhausted() {
            state.skip_quota(req.base, backbone);
            return EntryStep::Continue;
        }
        // Never forced either: its pause, not the circuit breaker, paces logins.
        if entry.provider.pool.blocked() {
            state.skipped = true;
            return EntryStep::Continue;
        }
        if !entry.breaker.may_attempt(req.force) {
            state.skipped = true;
            return EntryStep::Continue;
        }
        let tag = Tag {
            provider: entry.id,
            stats: Some(Arc::clone(&entry.stats)),
            sink: (req.base.cache != CachePolicy::SkipBody).then(|| Arc::clone(&self.sink)),
            ..req.base.clone()
        };
        let has_peer = req.track_stall
            && !req.force
            && !entry.breaker.probe_due()
            && self.has_same_priority_peer(peers, req.message_id, &state.missed, None);
        let peer_ready = || {
            self.has_same_priority_peer(
                peers,
                req.message_id,
                &state.missed,
                Some((req.size, req.avoid)),
            )
        };
        let defer = has_peer && (!req.is_hedge || peer_ready());
        let check_bg_peer =
            req.base.workload != Workload::Stream && !req.force && !peers.is_empty();
        let bg_peer_ready = |held_shared: Option<(&Arc<Downloads>, usize)>| {
            peers.iter().any(|other| {
                other
                    .provider
                    .backbone
                    .as_deref()
                    .is_none_or(|b| !state.missed.contains(&b))
                    && !self.missing.peek(other.group(), req.message_id)
                    && !other.provider.pool.is_closing()
                    && !other.provider.pool.exhausted()
                    && !other.provider.pool.blocked()
                    && other.breaker.may_attempt(false)
                    && other
                        .provider
                        .pool
                        .background_ready_for(req.size, held_shared)
            })
        };
        let guard = FetchGuard {
            breaker: &entry.breaker,
            force: req.force,
            stall: req.track_stall.then_some((&entry.stall, defer)),
            peer_ready: has_peer.then_some(&peer_ready as &(dyn Fn() -> bool + Sync)),
            bg_peer_ready: check_bg_peer.then_some(&bg_peer_ready as crate::pool::BgPeerReady<'_>),
        };
        let guarded = entry
            .provider
            .pool
            .fetch_guarded(req.command, req.message_id, &tag, guard)
            .await;
        let (result, attempt) = match guarded {
            Guarded::Skipped => {
                state.skipped = true;
                return EntryStep::Continue;
            }
            Guarded::Deferred => return EntryStep::Deferred,
            Guarded::Exhausted => {
                state.skip_quota(req.base, backbone);
                return EntryStep::Continue;
            }
            // The caller's limit, not the provider's: any attempt drops unrecorded.
            Guarded::Unattempted(Failure::Request(Error::BudgetSpent))
            | Guarded::Finished {
                result: Err(Failure::Request(Error::BudgetSpent)),
                ..
            } => return EntryStep::Done(Err(Error::BudgetSpent)),
            Guarded::Unattempted(failure) => {
                return match failure {
                    Failure::Request(Error::Closed) if entry.provider.pool.is_closing() => {
                        EntryStep::Retired
                    }
                    _ => {
                        state.skipped = true;
                        EntryStep::Attempted
                    }
                };
            }
            Guarded::Finished { result, attempt } => (result, attempt),
        };
        if let Err(Failure::Request(
            error @ (Error::Status { .. } | Error::Protocol | Error::WrongArticle),
        )) = &result
        {
            let code = match error {
                Error::Status { code, .. } => Some(*code),
                _ => None,
            };
            if let Some(suppressed) = entry.stats.unexpected(code, Instant::now()) {
                tracing::warn!(
                    provider = entry.provider.name.as_str(),
                    reason = %error,
                    suppressed,
                    "provider sent an unexpected reply; trying the next provider"
                );
            }
        }
        let mut expected = tag.expect;
        // A search for first slices looks up the prefix of each decoded copy.
        let prefix = tag
            .retry
            .as_ref()
            .filter(|retry| !retry.prefixes.is_empty())
            .and_then(|retry| {
                let (data, size) = match &result {
                    Ok(Some(b)) => (&b.data, b.file_size),
                    Err(Failure::Request(Error::NoRange(p))) => (&p.data, p.file_size),
                    _ => return None,
                };
                let slot = retry.prefixes.get(&(size, infinidysk_par2::hash_16k(data)));
                Some((slot.copied(), data.len() as u64))
            });
        // A copy whose prefix matches an aligned first slice may carry
        // either numbering. It still has to be that whole checked slice:
        // a ranged copy here, an unranged one when it is placed below.
        let aligned = prefix
            .and_then(|(slot, len)| slot.flatten().map(|(e, _)| e).filter(|e| e.admits(0, len)));
        let slice = aligned.filter(|e| e.check().is_some());
        if let Some(e) = expected
            && match &result {
                Ok(Some(b)) => !e.measures_body(b) && !slice.is_some_and(|s| s.holds_body(b)),
                Err(Failure::Request(Error::NoRange(p))) => {
                    !e.measures_numbered(p) && slice.is_none()
                }
                _ => false,
            }
        {
            state.unplaced = Some(Error::Unresolved);
            return EntryStep::Attempted;
        }
        if let Some((slot, _)) = prefix {
            // A prefix search requires a match. When resolving a disputed
            // count, unrelated indexes cannot veto an ordered candidate,
            // but a matching, aligned slice still has to verify.
            if expected == Some(Expect::header()) {
                let Some(slot) = slot else {
                    state.unplaced = Some(Error::Unresolved);
                    return EntryStep::Attempted;
                };
                // Another length is evidence only, unless the slice binds every copy.
                expected = aligned
                    .or_else(|| slot.filter(|&(_, every)| every).map(|(e, _)| e))
                    .or(expected);
                // Nothing below places a ranged copy: it has to be the bound
                // slice here, or another provider's copy can still be.
                if let (Some(e), Ok(Some(b))) = (expected, &result)
                    && e != Expect::header()
                    && !e.checks_body(b)
                {
                    state.unplaced = Some(Error::Unresolved);
                    return EntryStep::Attempted;
                }
            } else if aligned.is_some() {
                expected = aligned;
            }
        }
        // A cleanly decoded, unranged reply is evidence only. Keep looking
        // on this backbone too, without recording a miss or breaker failure.
        let result = match result {
            Err(Failure::Request(Error::NoRange(mut part))) => {
                use crate::numbered::Rule;
                part.provider = entry.id;
                match expected.map(|e| e.rule) {
                    Some(Rule::Header) if part.part != 1 => {
                        match &state.unplaced {
                            None => state.unplaced = Some(Error::NoRange(part)),
                            Some(Error::NoRange(old))
                                if old.part == part.part
                                    && old.total == part.total
                                    && old.file_size == part.file_size
                                    && old.data.len() == part.data.len() => {}
                            _ => state.unplaced = Some(Error::Unresolved),
                        }
                        return EntryStep::Attempted;
                    }
                    Some(
                        Rule::Discover
                        | Rule::DiscoverAt
                        | Rule::Measure { .. }
                        | Rule::Header
                        | Rule::Compatibility,
                    ) => {
                        return EntryStep::Done(Err(Error::NoRange(part)));
                    }
                    _ => {
                        let Some(body) = expected.and_then(|e| part.place(e).ok()) else {
                            state.unplaced = Some(Error::Unresolved);
                            return EntryStep::Attempted;
                        };
                        Ok(Some(body))
                    }
                }
            }
            Err(Failure::Request(Error::Unresolved)) => {
                state.unplaced = Some(Error::Unresolved);
                return EntryStep::Attempted;
            }
            other => other,
        };
        let (outcome, mut error) = match result {
            // No slot in time, or a failed SOCKS5 proxy, says nothing about the
            // provider: the attempt drops unrecorded. A pause paces its own logins.
            Err(Failure::Request(Error::Unavailable) | Failure::Route(_) | Failure::Paused(_)) => {
                state.skipped = true;
                return EntryStep::Attempted;
            }
            // Retired by a route change: the request moves to the new pools.
            Err(Failure::Request(Error::Closed)) if entry.provider.pool.is_closing() => {
                return EntryStep::Retired;
            }
            Ok(mut body) => {
                if let Some(copy) = &mut body {
                    copy.provider = Some(entry.id);
                }
                // Only a delivered body proves the provider fully healthy.
                attempt.finish(if body.is_some() {
                    Outcome::Success
                } else {
                    Outcome::Miss
                });
                if let Some((placement, _)) = &state.placed {
                    tracing::debug!(
                        provider = entry.provider.name.as_str(),
                        offset = placement.offset,
                        len = placement.len,
                        providers = placement.providers,
                        "served a copy that fits after another provider's did not"
                    );
                }
                if let Some((from, reason)) = state.first_miss {
                    *self
                        .rescues
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .entry((from, entry.id, reason))
                        .or_default() += 1;
                }
                return EntryStep::Done(Ok(body));
            }
            Err(Failure::Request(Error::NotFound)) => (Outcome::Miss, None),
            Err(Failure::Request(error)) if error.is_bad_copy() => (Outcome::Miss, Some(error)),
            Err(
                Failure::Connect(error) | Failure::Request(error @ Error::Status { code: 502, .. }),
            ) => (Outcome::Fatal, Some(error)),
            Err(Failure::Request(error)) => (Outcome::Failure, Some(error)),
        };
        state.failed |= matches!(outcome, Outcome::Failure | Outcome::Fatal);
        if matches!(outcome, Outcome::Miss) {
            state.missed.extend(backbone);
            if error.is_none() && req.base.cache != CachePolicy::SkipMiss {
                self.missing.insert(group, req.message_id);
            }
        }
        state.first_miss.get_or_insert_with(|| {
            let reason = error
                .as_ref()
                .map_or(trace::Outcome::NotFound, stats::outcome);
            (entry.id, reason)
        });
        if attempt.finish(outcome) {
            entry.stats.tripped();
        }
        if let Some(Error::Placement(placement)) = &mut error {
            placement.provider = entry.id;
            state.placed = Some(match state.placed.take() {
                None => (placement.clone(), &entry.stats),
                // The first copy stays the sample, with the provider that sent it
                // and that provider's statistics.
                Some((mut merged, stats)) => {
                    merged.agree &= same_place(&merged, placement);
                    merged.providers = merged.providers.saturating_add(1);
                    (merged, stats)
                }
            });
        }
        state.last_error = error
            .map(|e| (e, &entry.stats))
            .or_else(|| state.last_error.take());
        EntryStep::Attempted
    }
}

/// First slices by file size and 16 KiB prefix hash. With `Some((slice,
/// every))`, a copy with that prefix must be `slice`: every such copy, or
/// with `every` false only one of the slice's length.
pub type Prefixes = HashMap<(u64, [u8; 16]), Option<(Expect, bool)>>;

pub(crate) struct Alternates {
    except: Vec<u16>,
    prefixes: Prefixes,
}

struct CascadeReq<'a> {
    command: Command,
    message_id: &'a str,
    base: &'a Tag,
    size: Option<u32>,
    avoid: Option<u32>,
    force: bool,
    track_stall: bool,
    is_hedge: bool,
}

#[derive(Default)]
struct CascadeState<'a> {
    // An unresolved copy takes precedence over a confirmed later part.
    unplaced: Option<Error>,
    last_error: Option<(Error, &'a Arc<Stats>)>,
    skipped: bool,
    quota_skipped: bool,
    /// Only migration probes need to distinguish unchecked backbones from
    /// those covered by a sibling. A provider without a backbone stands alone.
    migration_quotas: Vec<Option<&'a str>>,
    /// Some attempt ended in a provider failure rather than an answer.
    failed: bool,
    /// The first provider that missed or failed, for rescue counts.
    first_miss: Option<(u16, trace::Outcome)>,
    /// Backbones whose stored copy is missing or corrupt.
    missed: Vec<&'a str>,
    /// Copies posted somewhere other than the caller expects, merged across providers.
    placed: Option<(Box<Placement>, &'a Arc<Stats>)>,
}

impl<'a> CascadeState<'a> {
    fn skip_quota(&mut self, tag: &Tag, backbone: Option<&'a str>) {
        self.quota_skipped = true;
        if tag.migration {
            self.migration_quotas.push(backbone);
        }
    }
}

struct CascadeOutcome {
    result: Result<Option<Body>, Error>,
    failed_stats: Option<Arc<Stats>>,
    retired: bool,
}

enum EntryStep {
    /// A successful request or an exhausted run budget ends the cascade.
    Done(Result<Option<Body>, Error>),
    Deferred,
    Continue,
    Attempted,
    Retired,
}

/// Two misplaced copies are posted at the same place with the same length.
fn same_place(a: &Placement, b: &Placement) -> bool {
    (a.offset, a.len, a.decoded, a.file_size, a.part, a.total)
        == (b.offset, b.len, b.decoded, b.file_size, b.part, b.total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Downloads, Endpoint, PauseKind, PoolConfig, TlsMode};
    use infinidysk_testkit::{Corpus, Impairment, LoopbackServer};
    use tokio_util::sync::CancellationToken;

    #[allow(clippy::unwrap_used)] // Test helper; panics are the assertions.
    fn provider(server: &LoopbackServer, downloads: &Arc<Downloads>) -> Provider {
        let port = server.addr().port();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(downloads)).unwrap(),
            key: port.to_string(),
            name: port.to_string(),
            priority: 0,
            backbone: None,
        }
    }

    #[allow(clippy::unwrap_used)] // A test hedge must finish with a valid body.
    async fn hedge_from(client: &Client, id: &str, observed: Option<u16>) -> Body {
        let hint = HedgeHint {
            provider: observed,
            connection: None,
        };
        tokio::time::timeout(
            Duration::from_secs(2),
            client.provider_hedge_with(id, None, None, None, hint),
        )
        .await
        .unwrap()
        .unwrap()
    }

    #[tokio::test]
    async fn hedge_prefers_other_backbones_then_other_providers_on_the_same_level() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;
        let mut servers = Vec::new();
        for _ in 0..3 {
            servers.push(
                LoopbackServer::start(corpus.articles.clone())
                    .await
                    .unwrap(),
            );
        }
        let downloads = Downloads::new(8);
        let client = Client::new([]);
        // Use stable ids across route changes. The observed provider can change
        // before it gets a socket, and a retired provider can disappear entirely.
        let configure = |backbones: [Option<&str>; 3], last_priority| {
            let mut providers = Vec::new();
            for (server, backbone) in servers.iter().zip(backbones) {
                let mut entry = provider(server, &downloads);
                entry.backbone = backbone.map(str::to_owned);
                providers.push(entry);
            }
            providers[2].priority = last_priority;
            client.retire(providers);
        };
        let check = async |observed, expected: usize| {
            let before = servers[expected].body_commands();
            let body = hedge_from(&client, id, observed).await;
            assert_eq!(body.data, corpus.data);
            assert_eq!(servers[expected].body_commands(), before + 1);
        };
        let shared = Some("shared");
        configure([shared, shared, Some("other")], 0);
        check(Some(0), 2).await;
        check(Some(2), 0).await;
        configure([shared, shared, shared], 0);
        check(Some(0), 1).await;
        configure([shared, shared, Some("other")], 1);
        check(Some(0), 1).await;
        configure([None, None, Some("other")], 0);
        check(Some(0), 1).await;
        check(None, 0).await;
        client.retire([
            provider(&servers[1], &downloads),
            provider(&servers[0], &downloads),
        ]);
        check(Some(2), 1).await;
        check(Some(1), 0).await;
    }

    #[tokio::test]
    async fn hedge_capacity_stays_on_the_first_level_that_can_serve_the_article() {
        let primary = LoopbackServer::start([]).await.unwrap();
        let peer = LoopbackServer::start([]).await.unwrap();
        let backup = LoopbackServer::start([]).await.unwrap();
        let downloads = Downloads::new(4);
        let mut fallback = provider(&backup, &downloads);
        fallback.priority = 1;
        let client = Client::new([
            provider(&primary, &downloads),
            provider(&peer, &downloads),
            fallback,
        ]);
        let route = client.snapshot();
        let id = "hedge@loopback";
        let hint = HedgeHint {
            provider: Some(0),
            connection: None,
        };
        let held = tokio::time::timeout(
            Duration::from_secs(1),
            route[0]
                .provider
                .pool
                .admission()
                .acquire(crate::downloads::Request::Blocking, 2),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(client.can_hedge_for(id, 1024, hint));
        let breaker = &route[1].breaker;
        assert!(breaker.attempt(false).unwrap().finish(Outcome::Fatal));
        assert!(!client.can_hedge_for(id, 1024, hint));
        breaker.lapse();
        assert!(client.can_hedge_for(id, 1024, hint));
        assert!(
            breaker.probe_due(),
            "checking capacity must not reserve the probe"
        );
        client.missing.insert(route[1].group(), id);
        assert!(!client.can_hedge_for(id, 1024, hint));
        assert_eq!(client.missing_hits(), 0);
        client.missing.insert(route[0].group(), id);
        assert!(client.can_hedge_for(id, 1024, hint));
        assert_eq!(client.missing_hits(), 0);
        drop(held);
    }

    #[tokio::test]
    async fn hedge_uses_the_original_provider_when_a_peer_has_no_permits() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;
        let a = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let b = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let busy = Downloads::new(1);
        let client = Client::new([provider(&a, &Downloads::new(4)), provider(&b, &busy)]);
        let held = tokio::time::timeout(
            Duration::from_secs(1),
            busy.acquire(crate::downloads::Request::Blocking, 1),
        )
        .await
        .unwrap()
        .unwrap();
        let hint = HedgeHint {
            provider: Some(0),
            connection: None,
        };
        assert!(client.can_hedge_for(id, 1024, hint));
        let body = hedge_from(&client, id, hint.provider).await;
        assert_eq!(body.data, corpus.data);
        assert_eq!((a.body_commands(), b.body_commands()), (1, 0));
        drop(held);
    }

    #[allow(clippy::unwrap_used)] // Test helper; panics are the assertions.
    fn login_provider(
        server: &LoopbackServer,
        downloads: &Arc<Downloads>,
        priority: u32,
    ) -> Provider {
        let mut provider = provider(server, downloads);
        let credentials = crate::Credentials {
            username: "user".into(),
            password: "secret".into(),
        };
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            Some(credentials),
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 2,
        };
        provider.pool = Pool::new(endpoint, config, Arc::clone(downloads)).unwrap();
        provider.priority = priority;
        provider
    }

    #[tokio::test]
    async fn a_refused_login_pauses_the_provider_and_one_probe_decides() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;
        let refusing = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        refusing.refuse_logins(Some("481 Authentication failed"));
        let fallback = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(8);
        let client = Client::new([
            login_provider(&refusing, &downloads, 0),
            login_provider(&fallback, &downloads, 1),
        ]);

        client.body(id, Workload::Stream, None).await.unwrap();
        let first = refusing.logins();
        assert!(first >= 1);
        let stats = client.stats();
        let paused = stats[0].paused.as_ref().expect("paused");
        assert_eq!(paused.kind, PauseKind::Login);
        assert!(
            paused.reason.contains("rejected the login"),
            "{}",
            paused.reason
        );
        assert!(
            !client.snapshot()[0].breaker.is_open(),
            "the pause paces logins"
        );

        // Playback, background work, warm-up and the forced pass add no login.
        for workload in [Workload::Stream, Workload::Queue, Workload::Health] {
            client.body(id, workload, None).await.unwrap();
        }
        client.warm().await;
        client.prewarm(4).await;
        for entry in client.snapshot().iter() {
            assert!(entry.breaker.attempt(true).unwrap().finish(Outcome::Fatal));
        }
        client.body(id, Workload::Stream, None).await.unwrap();
        assert_eq!(refusing.logins(), first);
        for entry in client.snapshot().iter() {
            entry.breaker.reset();
        }

        // When the pause ends, racing callers and a retry send exactly one login.
        client.snapshot()[0].provider.pool.lapse_pause();
        let key = client.snapshot()[0].provider.key.clone();
        let (retried, ..) = tokio::join!(
            client.retry(&key),
            client.body(id, Workload::Stream, None),
            client.body(id, Workload::Queue, None),
            client.warm(),
        );
        let reason = retried.expect("provider").expect_err("still refused");
        assert!(reason.contains("rejected the login"), "{reason}");
        assert_eq!(refusing.logins(), first + 1);
        let retry_in = client.stats()[0].paused.as_ref().unwrap().retry_in;
        assert!(retry_in > Duration::from_secs(100), "{retry_in:?}");

        // Fixed at the provider: a retry ends the pause before it would have.
        refusing.refuse_logins(None);
        assert_eq!(client.retry(&key).await, Some(Ok(())));
        assert_eq!(refusing.logins(), first + 2);
        assert!(client.stats()[0].paused.is_none());
        assert!(client.stats()[0].connect_error.is_none());
        let served = refusing.body_commands();
        client.body(id, Workload::Stream, None).await.unwrap();
        assert_eq!(refusing.body_commands(), served + 1);
        assert_eq!(client.retry("unknown").await, None);
    }

    #[tokio::test]
    async fn a_full_connection_limit_with_none_open_pauses_briefly() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;
        let full = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        full.refuse_logins(Some("481 Too many connections for this user"));
        let fallback = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(8);
        let client = Client::new([
            login_provider(&full, &downloads, 0),
            login_provider(&fallback, &downloads, 1),
        ]);
        client.body(id, Workload::Stream, None).await.unwrap();
        let paused = client.stats()[0].paused.clone().expect("paused");
        assert_eq!(paused.kind, PauseKind::Limit);
        assert!(paused.retry_in <= LIMIT_PAUSE_FOR_TESTS);
        let logins = full.logins();
        client.body(id, Workload::Stream, None).await.unwrap();
        assert_eq!(full.logins(), logins);
    }

    #[tokio::test]
    async fn a_due_login_probe_goes_before_a_serving_peer() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;
        let refusing = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        refusing.refuse_logins(Some("481 Authentication failed"));
        let peer = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(8);
        let client = Client::new([
            login_provider(&peer, &downloads, 0),
            login_provider(&refusing, &downloads, 0),
        ]);
        client.body(id, Workload::Stream, None).await.unwrap();
        let key = client.snapshot()[1].provider.key.clone();
        assert!(client.retry(&key).await.unwrap().is_err());
        assert!(client.stats()[1].paused.is_some());

        refusing.refuse_logins(None);
        client.snapshot()[1].provider.pool.lapse_pause();
        let logins = refusing.logins();
        hedge_from(&client, id, Some(0)).await;
        assert_eq!(refusing.logins(), logins, "a hedge prefers a serving peer");
        for _ in 0..8 {
            client.body(id, Workload::Stream, None).await.unwrap();
        }
        assert!(refusing.logins() > logins, "the probe was sent");
        assert!(client.stats()[1].paused.is_none());
    }

    #[tokio::test]
    async fn a_retry_waits_for_no_diagnostic() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let client = Client::new([login_provider(&server, &Downloads::new(4), 0)]);
        let key = client.snapshot()[0].provider.key.clone();
        let diagnostic = client
            .diagnose(DiagnosticRequest {
                target: DiagnosticTarget::Enabled {
                    key: key.clone(),
                    reserve: Reserve::Primary,
                },
                siblings: Vec::new(),
                depth: 1,
                meter: Arc::new(crate::Usage::default()),
                uncapped: false,
                wait: Duration::from_secs(1),
                cancel: CancellationToken::new(),
            })
            .await
            .unwrap();
        let reason = client.retry(&key).await.unwrap().expect_err("busy");
        assert!(reason.contains("speed test"), "{reason}");
        assert_eq!(server.logins(), 0);
        drop(diagnostic);
        assert_eq!(client.retry(&key).await, Some(Ok(())));
        assert_eq!(server.logins(), 1);
    }

    const LIMIT_PAUSE_FOR_TESTS: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn a_stat_probe_closes_without_resetting_the_back_off() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let client = Client::new([provider(&server, &Downloads::new(4))]);
        let providers = client.snapshot();
        let breaker = &providers[0].breaker;
        let trip = || breaker.attempt(true).unwrap().finish(Outcome::Fatal);

        assert!(trip());
        breaker.lapse();
        client
            .stat(&corpus.articles[0].message_id, Workload::Health, None)
            .await
            .unwrap();
        assert!(!breaker.is_open());
        assert!(trip());
        assert!(breaker.open_for().unwrap() > Duration::from_secs(60));
    }

    #[tokio::test]
    async fn a_tripped_provider_is_probed_once_its_cooldown_ends() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let peer = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let tripped = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(4);
        let client = Client::new([provider(&peer, &downloads), provider(&tripped, &downloads)]);
        let providers = client.snapshot();
        let breaker = &providers[1].breaker;
        assert!(breaker.attempt(true).unwrap().finish(Outcome::Fatal));
        breaker.lapse();

        hedge_from(&client, &corpus.articles[0].message_id, Some(0)).await;
        assert!(
            breaker.probe_due(),
            "the hedge left recovery to the next ordinary read"
        );
        client
            .body(&corpus.articles[0].message_id, Workload::Stream, None)
            .await
            .unwrap();
        assert_eq!((tripped.body_commands(), peer.body_commands()), (1, 1));
        assert!(!breaker.is_open());
    }

    #[tokio::test]
    async fn a_corrupt_copy_is_not_final_while_a_provider_was_skipped() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let mut corrupt = corpus.articles[0].clone();
        let at = corrupt
            .wire
            .windows(7)
            .position(|w| w == b"pcrc32=")
            .unwrap()
            + 7;
        corrupt.wire[at] = if corrupt.wire[at] == b'0' { b'1' } else { b'0' };
        let bad = LoopbackServer::start([corrupt]).await.unwrap();
        let skipped = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(4);
        let client = Client::new([provider(&skipped, &downloads), provider(&bad, &downloads)]);
        let providers = client.snapshot();
        assert!(
            providers[0]
                .breaker
                .attempt(true)
                .unwrap()
                .finish(Outcome::Fatal)
        );

        let result = client
            .body(&corpus.articles[0].message_id, Workload::Stream, None)
            .await;
        assert!(
            matches!(result, Err(Error::Unavailable)),
            "{:?}",
            result.err()
        );
        assert_eq!(bad.body_commands(), 1);
    }

    #[tokio::test]
    async fn a_stream_read_gives_up_without_a_download_slot() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(1);
        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let mut provider = provider(&server, &downloads);
        provider.pool = provider.pool.with_stream_wait(Duration::from_millis(100));
        let client = Client::new([provider]);
        let providers = client.snapshot();
        let breaker = &providers[0].breaker;
        assert!(breaker.attempt(true).unwrap().finish(Outcome::Fatal));
        breaker.lapse();

        let result = client
            .body(&corpus.articles[0].message_id, Workload::Stream, None)
            .await;
        assert!(matches!(result, Err(Error::Unavailable)));
        assert!(
            breaker.probe_due(),
            "the probe recorded nothing and freed its slot"
        );
        drop(held);
    }

    #[tokio::test]
    async fn abandoned_silent_mid_body_probe_restarts_breaker_cooldown() {
        let corpus = Corpus::generate(1025, 1, 64 * 1024);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let id = corpus.articles[0].message_id.clone();
        let (arrived, _release) = server.drop_midway(&id);
        let downloads = Downloads::new(4);
        let client = Arc::new(Client::new([provider(&server, &downloads)]));
        let providers = client.snapshot();
        let breaker = Arc::clone(&providers[0].breaker);
        assert!(breaker.attempt(true).unwrap().finish(Outcome::Fatal));
        breaker.lapse();
        assert!(breaker.probe_due());

        let probe = tokio::spawn({
            let (client, id) = (Arc::clone(&client), id.clone());
            async move { client.body(&id, Workload::Stream, None).await }
        });
        arrived.await.unwrap();
        probe.abort();
        // While the abandoned probe drains, it still owns the probe slot.
        assert!(!breaker.probe_due());

        let started = Instant::now();
        while client.stats()[0].busy != 0 {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "probe drain did not finish in time"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(breaker.is_open());
        assert!(!breaker.probe_due());
        assert!(
            breaker.open_for().unwrap() > Duration::from_secs(60),
            "abandoned mid-body probe timeout must restart and double cooldown: {:?}",
            breaker.open_for()
        );
    }

    #[tokio::test]
    async fn a_read_waiting_for_a_slot_moves_to_the_new_route() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        // The old route's only slot stays held for the whole test.
        let old = Downloads::new(1);
        let held = old.acquire(crate::downloads::Request::Background, 1).await;
        let client = Arc::new(Client::new([provider(&server, &old)]));
        let waiting = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            async move { client.body(&id, Workload::Stream, None).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "the read waits for the held slot");

        client.retire([provider(&server, &Downloads::new(4))]);
        let body = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("the read leaves the old queue before its slot frees")
            .unwrap()
            .unwrap();
        assert_eq!(body.data, corpus.data);
        assert!(!client.snapshot()[0].breaker.is_open());
        drop(held);
    }

    #[allow(clippy::unwrap_used)] // Test helper; panics are the assertions.
    fn timed(
        server: &LoopbackServer,
        downloads: &Arc<Downloads>,
        timeout: Duration,
        wait: Duration,
    ) -> Provider {
        let mut provider = provider(server, downloads);
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            timeout,
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        provider.pool = Pool::new(endpoint, config, Arc::clone(downloads))
            .unwrap()
            .with_stream_wait(wait);
        provider
    }

    #[tokio::test]
    async fn a_cold_hung_handshake_counts_against_the_provider_for_playback() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;
        // Accepts and never greets.
        let hung =
            LoopbackServer::start_hanging(corpus.articles.clone(), 0, usize::MAX, Duration::ZERO)
                .await
                .unwrap();
        let downloads = Downloads::new(4);
        let client = Client::new([timed(
            &hung,
            &downloads,
            Duration::from_millis(300),
            Duration::from_millis(100),
        )]);

        let started = Instant::now();
        let result = client.body(id, Workload::Stream, None).await;
        assert!(matches!(result, Err(Error::Timeout)), "{:?}", result.err());
        // Its own connect ran to the endpoint timeout, past the 100 ms admission wait.
        assert!(started.elapsed() >= Duration::from_millis(300));
        let stats = &client.stats()[0];
        assert_eq!((stats.connect_failures, stats.connecting), (1, 0));
        assert!(client.snapshot()[0].breaker.is_open());
        assert_eq!(downloads.available_permits(), 4);

        // A connect admitted just before the deadline may finish after it.
        let slow = LoopbackServer::start_impaired(
            corpus.articles.clone(),
            Impairment {
                handshake_delay: Duration::from_millis(800),
                ..Impairment::default()
            },
        )
        .await
        .unwrap();
        let downloads = Downloads::new(1);
        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let client = Client::new([timed(
            &slow,
            &downloads,
            Duration::from_secs(5),
            Duration::from_millis(500),
        )]);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(held);
        });
        let body = client.body(id, Workload::Stream, None).await.unwrap();
        assert_eq!(body.data, corpus.data);
        let stats = &client.stats()[0];
        assert_eq!(stats.connect_failures, 0);
        assert!(!client.snapshot()[0].breaker.is_open());
    }

    #[tokio::test]
    async fn read_ahead_wait_does_not_spend_stream_wait_budget_until_promoted() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(1);
        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let mut p = provider(&server, &downloads);
        p.pool = p.pool.with_stream_wait(Duration::from_millis(120));
        let client = Arc::new(Client::new([p]));

        // Wait longer than `stream_wait` as read-ahead, then promote and free a slot shortly
        // after: the full wait budget starts at promotion.
        let demand = Demand::read_ahead();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            let demand = demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !fetch.is_finished(),
            "read-ahead stays queued past stream_wait while unpromoted"
        );
        let _blocker = demand.block();
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(held);
        let body = fetch.await.unwrap().unwrap();
        assert_eq!(body.data, corpus.data);

        // Once promoted, holding the slot past `stream_wait` times out as Unavailable.
        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let demand = Demand::read_ahead();
        let timed_out = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            let demand = demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _blocker = demand.block();
        let result = tokio::time::timeout(Duration::from_secs(2), timed_out)
            .await
            .expect("promoted wait times out after stream_wait")
            .unwrap();
        assert!(matches!(result, Err(Error::Unavailable)));
        drop(held);
        assert_eq!(downloads.available_permits(), 1);
    }

    #[tokio::test]
    async fn read_ahead_permit_wait_does_not_reserve_recovery_probe_from_live_reads() {
        let corpus = Corpus::generate(1025, 2, 1024);
        // Primary has both articles; fallback has neither.
        let primary = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let fallback = LoopbackServer::start([]).await.unwrap();
        let downloads = Downloads::new(1);

        let mut p0 = timed(
            &primary,
            &downloads,
            Duration::from_secs(5),
            Duration::from_millis(120),
        );
        p0.key = "p0".into();
        p0.priority = 0;
        let mut p1 = timed(
            &fallback,
            &downloads,
            Duration::from_secs(5),
            Duration::from_millis(120),
        );
        p1.key = "p1".into();
        p1.priority = 1;
        let client = Arc::new(Client::new([p0, p1]));

        // Trip primary's breaker and lapse its cooldown so exactly one recovery probe is due.
        {
            let providers = client.snapshot();
            let breaker = &providers[0].breaker;
            assert!(breaker.attempt(true).unwrap().finish(Outcome::Fatal));
            breaker.lapse();
            assert!(breaker.probe_due());
        }

        // Hold the only slot and queue a speculative read-ahead past `stream_wait`.
        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let ra_demand = Demand::read_ahead();
        let ra = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[1].message_id.clone();
            let demand = ra_demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(
            client.snapshot()[0].breaker.probe_due(),
            "queued read-ahead must not hold the circuit-breaker probe"
        );

        // A live blocking read arrives and a slot frees: it must probe primary and succeed
        // instead of skipping primary and missing on fallback.
        let live = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            async move { client.body(&id, Workload::Stream, None).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(held);

        let body = tokio::time::timeout(Duration::from_secs(2), live)
            .await
            .expect("live read probes the recovered primary")
            .unwrap()
            .unwrap();
        assert_eq!(body.data, corpus.data[..1024]);
        assert!(!client.snapshot()[0].breaker.is_open());

        let ra_body = tokio::time::timeout(Duration::from_secs(2), ra)
            .await
            .expect("read-ahead finishes after primary closes its breaker")
            .unwrap()
            .unwrap();
        assert_eq!(ra_body.data, corpus.data[1024..]);
        assert_eq!(downloads.available_permits(), 1);
    }

    #[tokio::test]
    async fn promotion_during_worker_setup_gets_full_stream_wait_budget() {
        let corpus = Corpus::generate(1025, 1, 1024);
        // Handshake takes 650ms across the single connection slot; prewarm starts it.
        let server = LoopbackServer::start_impaired(
            corpus.articles.clone(),
            Impairment {
                handshake_delay: Duration::from_millis(650),
                ..Impairment::default()
            },
        )
        .await
        .unwrap();
        let downloads = Downloads::new(2);
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let mut p = provider(&server, &downloads);
        p.pool = Pool::new(endpoint, config, Arc::clone(&downloads))
            .unwrap()
            .with_stream_wait(Duration::from_millis(500));
        let client = Arc::new(Client::new([p]));

        // Start a prewarm so the only connection slot is connecting for ~650ms.
        let prewarm = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.prewarm(1).await }
        });
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Read-ahead immediately gets a permit and waits in `Pool::worker` for prewarm.
        let demand = Demand::read_ahead();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            let demand = demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });

        // Promote after ~350ms: ~300ms remain until prewarm completes, well inside the 500ms
        // budget if the budget starts at promotion rather than when the permit arrived.
        tokio::time::sleep(Duration::from_millis(350)).await;
        let _blocker = demand.block();

        let body = tokio::time::timeout(Duration::from_secs(2), fetch)
            .await
            .expect("promoted fetch must wait out the remaining prewarm within its 500ms budget")
            .unwrap()
            .unwrap();
        assert_eq!(body.data, corpus.data);
        prewarm.await.unwrap();
        assert_eq!(downloads.available_permits(), 2);

        // Now hold the only connection in prewarm well beyond the post-promotion budget
        // and verify `Pool::worker` actually wakes on promotion, times out as Unavailable
        // before the handshake finishes, and returns its download permit.
        let slow = LoopbackServer::start_impaired(
            corpus.articles.clone(),
            Impairment {
                handshake_delay: Duration::from_millis(1200),
                ..Impairment::default()
            },
        )
        .await
        .unwrap();
        let downloads = Downloads::new(2);
        let endpoint = Endpoint::new(
            "127.0.0.1",
            slow.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let mut p = provider(&slow, &downloads);
        p.pool = Pool::new(endpoint, config, Arc::clone(&downloads))
            .unwrap()
            .with_stream_wait(Duration::from_millis(150));
        let client = Arc::new(Client::new([p]));

        let prewarm = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.prewarm(1).await }
        });
        tokio::time::sleep(Duration::from_millis(40)).await;

        let demand = Demand::read_ahead();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            let demand = demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _blocker = demand.block();

        let result = tokio::time::timeout(Duration::from_millis(500), fetch)
            .await
            .expect("promoted worker wait must time out before the 1200ms handshake finishes")
            .unwrap();
        assert!(matches!(result, Err(Error::Unavailable)));
        assert!(
            !prewarm.is_finished(),
            "timeout happened before prewarm handshake finished"
        );
        assert_eq!(
            downloads.available_permits(),
            2,
            "timed-out worker wait returned its download permit"
        );
        prewarm.await.unwrap();
    }

    #[tokio::test]
    async fn demoted_then_repromoted_demand_gets_fresh_stream_wait_budget() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(1);
        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let mut p = provider(&server, &downloads);
        p.pool = p.pool.with_stream_wait(Duration::from_millis(250));
        let client = Arc::new(Client::new([p]));

        // Reader A promotes at t=0 (deadline t=250ms), cancels at t=140ms (demoted),
        // then Reader B promotes at t=210ms (new blocking interval -> deadline t=460ms).
        // When `held` drops at t=310ms (past A's old t=250ms deadline, well within B's),
        // the fetch must still succeed rather than failing with Unavailable at t=250ms.
        let demand = Demand::read_ahead();
        let blocker_a = demand.block();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            let demand = demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });

        tokio::time::sleep(Duration::from_millis(140)).await;
        drop(blocker_a);
        tokio::time::sleep(Duration::from_millis(70)).await;
        let _blocker_b = demand.block();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !fetch.is_finished(),
            "new blocking interval must not expire on the earlier demoted interval's deadline"
        );

        drop(held);
        let body = tokio::time::timeout(Duration::from_secs(2), fetch)
            .await
            .expect("re-promoted fetch completes once a permit frees")
            .unwrap()
            .unwrap();
        assert_eq!(body.data, corpus.data);
        assert_eq!(downloads.available_permits(), 1);
    }

    #[tokio::test]
    async fn reader_handoff_during_cold_connect_does_not_trip_healthy_provider() {
        let corpus = Corpus::generate(1025, 1, 1024);
        // Greeting arrives at 3.9s, inside the 4.5s endpoint timeout but past the 3.0s
        // minimum cold-connect floor of Reader A's 2.0s stream_wait.
        let server = LoopbackServer::start_impaired(
            corpus.articles.clone(),
            Impairment {
                handshake_delay: Duration::from_millis(3900),
                ..Impairment::default()
            },
        )
        .await
        .unwrap();
        let downloads = Downloads::new(1);
        let client = Arc::new(Client::new([timed(
            &server,
            &downloads,
            Duration::from_millis(4500),
            Duration::from_secs(2),
        )]));

        let demand = Demand::read_ahead();
        let blocker_a = demand.block();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            let demand = demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });

        // Hand off from Reader A to Reader B at 2.2s so Reader B's 2.0s deadline (4.2s)
        // covers the 3.9s greeting.
        tokio::time::sleep(Duration::from_millis(2200)).await;
        drop(blocker_a);
        let _blocker_b = demand.block();

        let body = tokio::time::timeout(Duration::from_secs(3), fetch)
            .await
            .expect("cold connect completes for Reader B without expiring on Reader A's deadline")
            .unwrap()
            .unwrap();
        assert_eq!(body.data, corpus.data);
        assert!(
            !client.snapshot()[0].breaker.is_open(),
            "a healthy provider's circuit breaker must stay closed across reader handoff"
        );
        assert_eq!(client.stats()[0].connect_failures, 0);
        assert_eq!(downloads.available_permits(), 1);
    }

    #[tokio::test]
    async fn first_promotion_uses_recorded_time_while_new_provider_attempt_gets_fresh_budget() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(1);
        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let mut p = provider(&server, &downloads);
        p.pool = p.pool.with_stream_wait(Duration::from_millis(200));
        let client = Arc::new(Client::new([p]));

        let demand = Demand::read_ahead();
        let id = corpus.articles[0].message_id.clone();
        {
            let fetch = client.provider_stream_body(&id, None, None, None, &demand);
            tokio::pin!(fetch);
            // Poll long enough to queue as read-ahead in `Downloads`.
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut fetch)
                    .await
                    .is_err()
            );

            // Promote while queued, then leave the future unpolled past the 200ms budget.
            let _blocker = demand.block();
            tokio::time::sleep(Duration::from_millis(250)).await;

            // On the next poll, the budget must already be expired rather than waiting
            // another 200ms from this poll.
            let result = tokio::time::timeout(Duration::from_millis(50), &mut fetch)
                .await
                .expect("already-queued fetch must expire using its recorded promotion time");
            assert!(matches!(result, Err(Error::Unavailable)));

            // A genuinely new provider attempt on the same already-promoted `demand`
            // (promoted > 250ms ago) must still get a fresh 200ms budget.
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                drop(held);
            });
            let body = client
                .provider_stream_body(&id, None, None, None, &demand)
                .await
                .expect("new provider attempt gets a fresh budget despite older promotion");
            assert_eq!(body.data, corpus.data);
        }
        assert_eq!(downloads.available_permits(), 1);
    }

    #[tokio::test]
    async fn promoted_demand_stays_blocking_when_failing_over_to_second_provider() {
        let corpus = Corpus::generate(1025, 3, 1024);
        // Primary holds a corrupt copy of article 0 so the fetch fails over to fallback.
        let mut corrupt = corpus.articles[0].clone();
        let key = b"pcrc32=";
        let at = corrupt
            .wire
            .windows(key.len())
            .rposition(|w| w == key)
            .unwrap()
            + key.len();
        corrupt.wire[at..at + 8].copy_from_slice(b"0badc0de");
        let primary = LoopbackServer::start([
            corrupt,
            corpus.articles[1].clone(),
            corpus.articles[2].clone(),
        ])
        .await
        .unwrap();
        let fallback = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(2);

        let mut p0 = provider(&primary, &downloads);
        p0.key = "p0".into();
        p0.priority = 0;
        let mut p1 = provider(&fallback, &downloads);
        p1.key = "p1".into();
        p1.priority = 1;
        let client = Arc::new(Client::new([p0, p1]));

        let (arrived0, release0) = primary.hold_article(&corpus.articles[0].message_id);
        let (arrived1, release1) = primary.hold_article(&corpus.articles[1].message_id);
        let (_arrived2, release2) = primary.hold_article(&corpus.articles[2].message_id);

        // Hold one of the two slots; `failover` starts as read-ahead and takes the other.
        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let failover_demand = Demand::read_ahead();
        let failover = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            let demand = failover_demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });
        arrived0.await.unwrap();

        // Promote while in flight on primary, and queue two read-ahead fetches behind it.
        let _failover_blocker = failover_demand.block();
        let ra1_demand = Demand::read_ahead();
        let ra1 = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[1].message_id.clone();
            let demand = ra1_demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });
        tokio::task::yield_now().await;
        let ra2_demand = Demand::read_ahead();
        let ra2 = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[2].message_id.clone();
            let demand = ra2_demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Release primary's corrupt copy: `failover` drops its slot (which `ra1` takes and
        // holds on primary), then fails over to fallback and queues for a permit ahead of `ra2`.
        let _ = release0.send(());
        arrived1.await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!failover.is_finished());

        // Free `held`: `failover` must beat queued `ra2` and finish from fallback while
        // `ra1` and `ra2` are still held on primary.
        drop(held);
        let body = tokio::time::timeout(Duration::from_secs(2), failover)
            .await
            .expect("promoted fetch stays blocking across failover to fallback provider")
            .unwrap()
            .unwrap();
        assert_eq!(body.data, corpus.data[..1024]);

        let _ = release1.send(());
        let _ = release2.send(());
        ra1.await.unwrap().unwrap();
        ra2.await.unwrap().unwrap();
        assert_eq!(downloads.available_permits(), 2);
    }

    #[tokio::test]
    async fn detached_cold_handshake_timeout_trips_circuit_breaker_after_early_failover() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;
        // Accepts and never greets; its endpoint timeout (4.0s) outlives the 3.0s cold-connect
        // floor so the reader detaches and fails over early before the handshake times out.
        let hung =
            LoopbackServer::start_hanging(corpus.articles.clone(), 0, usize::MAX, Duration::ZERO)
                .await
                .unwrap();
        let healthy = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(4);

        let mut p0 = timed(
            &hung,
            &downloads,
            Duration::from_secs(4),
            Duration::from_millis(100),
        );
        p0.key = "p0".into();
        p0.priority = 0;
        let mut p1 = provider(&healthy, &downloads);
        p1.key = "p1".into();
        p1.priority = 1;
        let client = Client::new([p0, p1]);

        let started = Instant::now();
        let body = client.body(id, Workload::Stream, None).await.unwrap();
        assert_eq!(body.data, corpus.data);
        // Reader detached around STREAM_CONNECT_WAIT (3s) and failed over before the 4s timeout.
        assert!(
            started.elapsed() < Duration::from_millis(3700),
            "reader should fail over at the cold-connect floor, not wait for the 4s timeout (took {:?})",
            started.elapsed()
        );
        assert!(
            !client.snapshot()[0].breaker.is_open(),
            "circuit breaker must not open before the detached handshake actually fails"
        );

        // Once the detached handshake hits its 4s endpoint timeout, it reports Failure::Connect
        // to the breaker so future requests skip the dead provider.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !client.snapshot()[0].breaker.is_open() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            client.snapshot()[0].breaker.is_open(),
            "detached cold handshake timeout must trip the circuit breaker"
        );
        assert_eq!(client.stats()[0].connect_failures, 1);
        assert_eq!(client.stats()[0].trips, 1);
        assert_eq!(downloads.available_permits(), 4);
    }

    #[tokio::test]
    async fn detached_probe_post_accept_timeout_with_peer_connecting_restarts_cooldown() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = corpus.articles[0].message_id.clone();
        // Accepts and never greets: when a second handshake is still connecting at timeout,
        // `Pool::open` returns `Failure::Request(Error::Timeout)` instead of `Failure::Connect`.
        let hung =
            LoopbackServer::start_hanging(corpus.articles.clone(), 0, usize::MAX, Duration::ZERO)
                .await
                .unwrap();
        let healthy = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(4);

        let mut p0 = timed(
            &hung,
            &downloads,
            Duration::from_millis(3800),
            Duration::from_millis(100),
        );
        p0.key = "p0".into();
        p0.priority = 0;
        let mut p1 = provider(&healthy, &downloads);
        p1.key = "p1".into();
        p1.priority = 1;
        let client = Arc::new(Client::new([p0, p1]));

        let snapshot = client.snapshot();
        let breaker = Arc::clone(&snapshot[0].breaker);
        assert!(breaker.attempt(true).unwrap().finish(Outcome::Fatal));
        breaker.lapse();
        assert!(breaker.probe_due());

        // Start a recovery probe that will detach at STREAM_CONNECT_WAIT (3s) and time out at 3.8s.
        let probe = tokio::spawn({
            let client = Arc::clone(&client);
            let id = id.clone();
            async move { client.body(&id, Workload::Stream, None).await }
        });

        // Start a second handshake via `Client::retry` 1s later (times out at ~4.8s) so
        // `others > 0` when the probe's detached handshake expires at 3.8s.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let peer = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.retry("p0").await }
        });

        let body = probe.await.unwrap().unwrap();
        assert_eq!(body.data, corpus.data);
        // While the detached probe is still in flight, it owns the probe slot.
        assert!(!breaker.probe_due());

        // Wait for the probe's detached handshake to expire at 3.8s (while `peer` is still
        // connecting) and settle the breaker with `Outcome::Failure`, doubling cooldown.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while breaker
            .open_for()
            .is_none_or(|d| d <= Duration::from_secs(60))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(breaker.is_open());
        assert!(
            !breaker.probe_due(),
            "post-accept timeout on detached probe must restart cooldown, not re-expose probe"
        );
        assert!(
            breaker.open_for().unwrap() > Duration::from_secs(60),
            "detached probe Failure::Request(Timeout) must double breaker cooldown: {:?}",
            breaker.open_for()
        );

        peer.abort();
    }

    #[tokio::test]
    async fn queued_read_ahead_skips_provider_when_quota_exhausts_during_wait() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;
        let primary = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let fallback = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(1);

        let usage = Arc::new(crate::Usage::default());
        usage.set_cap(Some(100));
        let endpoint = Endpoint::new(
            "127.0.0.1",
            primary.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage));
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let p0 = Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        };
        let mut p1 = provider(&fallback, &downloads);
        p1.key = "p1".into();
        p1.priority = 1;
        let client = Arc::new(Client::new([p0, p1]));

        // Hold the sole download permit so the speculative read-ahead queues on p0 after
        // passing the initial `exhausted()` pre-check.
        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let demand = Demand::read_ahead();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            let id = id.clone();
            let demand = demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!fetch.is_finished());

        // Exhaust p0's quota while the read-ahead is queued, then free the permit.
        usage.set_used(100);
        drop(held);

        let body = tokio::time::timeout(Duration::from_secs(2), fetch)
            .await
            .expect("read-ahead should fail over to fallback once p0's quota is exhausted")
            .unwrap()
            .unwrap();
        assert_eq!(body.data, corpus.data);
        assert_eq!(
            primary.body_commands(),
            0,
            "exhausted primary must not receive BODY after quota ran out during the wait"
        );
        assert_eq!(fallback.body_commands(), 1);
        assert_eq!(downloads.available_permits(), 1);
    }

    #[tokio::test]
    async fn read_ahead_waiting_for_worker_skips_provider_when_quota_exhausts_during_wait() {
        let corpus = Corpus::generate(1025, 2, 1024);
        let primary = LoopbackServer::start_impaired(
            corpus.articles.clone(),
            Impairment {
                handshake_delay: Duration::from_millis(150),
                ..Impairment::default()
            },
        )
        .await
        .unwrap();
        let fallback = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(2);

        let usage = Arc::new(crate::Usage::default());
        usage.set_cap(Some(100));
        let endpoint = Endpoint::new(
            "127.0.0.1",
            primary.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage));
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let p0 = Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        };
        let mut p1 = provider(&fallback, &downloads);
        p1.key = "p1".into();
        p1.priority = 1;
        let client = Arc::new(Client::new([p0, p1]));

        // First request takes the sole connection slot and starts a 150 ms handshake.
        let first = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            async move { client.body(&id, Workload::Stream, None).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Second request (read-ahead) acquires the second download permit immediately and
        // parks inside `worker_with_budget` waiting for the first handshake to finish.
        let demand = Demand::read_ahead();
        let second = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[1].message_id.clone();
            let demand = demand.clone();
            async move {
                client
                    .provider_stream_body(&id, None, None, None, &demand)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!second.is_finished());

        // Exhaust primary's quota while `second` is parked in `worker_with_budget`.
        usage.set_used(100);

        let body0 = tokio::time::timeout(Duration::from_secs(2), first)
            .await
            .expect("already-connecting request should finish on primary")
            .unwrap()
            .unwrap();
        let body1 = tokio::time::timeout(Duration::from_secs(2), second)
            .await
            .expect("worker-wait read-ahead should fail over once quota is exhausted")
            .unwrap()
            .unwrap();
        assert_eq!(body0.data, corpus.data[..1024]);
        assert_eq!(body1.data, corpus.data[1024..]);
        assert_eq!(
            primary.body_commands(),
            1,
            "only the already-admitted connecting request should dispatch BODY on primary"
        );
        assert_eq!(fallback.body_commands(), 1);
        assert_eq!(downloads.available_permits(), 2);
    }

    #[tokio::test]
    async fn exhausted_provider_with_open_circuit_still_returns_unavailable() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;

        let mut corrupt = corpus.articles[0].clone();
        let at = corrupt
            .wire
            .windows(7)
            .position(|w| w == b"pcrc32=")
            .unwrap()
            + 7;
        corrupt.wire[at] = if corrupt.wire[at] == b'0' { b'1' } else { b'0' };

        let full = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let empty = LoopbackServer::start([]).await.unwrap();
        let bad = LoopbackServer::start([corrupt]).await.unwrap();
        let tripped = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();

        let downloads = Downloads::new(8);
        let usage = Arc::new(crate::Usage::default());
        usage.set_cap(Some(1));
        usage.set_used(1);

        let exhausted = || {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                full.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap()
            .with_usage(Arc::clone(&usage));
            let config = PoolConfig {
                max_connections: 2,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            };
            Provider {
                pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
                key: "quota".into(),
                name: "quota".into(),
                priority: 0,
                backbone: None,
            }
        };

        // Exhausted + healthy 430 + open circuit -> Unavailable (not NotFound).
        let client = Client::new([
            exhausted(),
            provider(&empty, &downloads),
            provider(&tripped, &downloads),
        ]);
        let snap = client.snapshot();
        assert!(
            snap[2]
                .breaker
                .attempt(true)
                .unwrap()
                .finish(Outcome::Fatal)
        );
        let result = client.body(id, Workload::Stream, None).await;
        assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
        assert_eq!(full.body_commands(), 0);
        assert_eq!(empty.body_commands(), 1);
        assert_eq!(tripped.body_commands(), 0);

        // Exhausted + corrupt copy + open circuit -> Unavailable (not CrcMismatch).
        let client = Client::new([
            exhausted(),
            provider(&bad, &downloads),
            provider(&tripped, &downloads),
        ]);
        let snap = client.snapshot();
        assert!(
            snap[2]
                .breaker
                .attempt(true)
                .unwrap()
                .finish(Outcome::Fatal)
        );
        let result = client.body(id, Workload::Stream, None).await;
        assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
        assert_eq!(bad.body_commands(), 1);
        assert_eq!(tripped.body_commands(), 0);
    }

    #[tokio::test]
    async fn mid_wait_quota_exhaustion_still_allows_not_found_from_fallback() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let id = &corpus.articles[0].message_id;
        let primary = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let empty = LoopbackServer::start([]).await.unwrap();
        let downloads = Downloads::new(1);

        let usage = Arc::new(crate::Usage::default());
        usage.set_cap(Some(100));
        let endpoint = Endpoint::new(
            "127.0.0.1",
            primary.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .with_usage(Arc::clone(&usage));
        let config = PoolConfig {
            max_connections: 1,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let p0 = Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            key: "p0".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        };
        let mut p1 = provider(&empty, &downloads);
        p1.key = "p1".into();
        p1.priority = 1;
        let client = Arc::new(Client::new([p0, p1]));

        let held = downloads
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let tracker = Arc::new(trace::SlotTracker::default());
        let probe = Probe {
            trace: None,
            wait: None,
            watch: None,
            segment: 0,
            hedge: false,
            size: 0,
            held: Some(Arc::clone(&tracker)),
        };
        let demand = Demand::read_ahead();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            let id = id.clone();
            async move {
                client
                    .provider_stream_body(&id, Some(&probe), None, None, &demand)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while tracker.active_providers().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fetch parked on p0's permit wait");

        // Exhaust p0's quota while the request waits for the permit, then release it.
        usage.set_used(100);
        drop(held);

        let result = tokio::time::timeout(Duration::from_secs(2), fetch)
            .await
            .expect("fetch finished")
            .unwrap();
        assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
        assert_eq!(primary.body_commands(), 0);
        assert_eq!(empty.body_commands(), 1);
    }

    #[tokio::test]
    async fn demoted_provider_sorts_behind_same_priority_peer_stays_available_on_430_and_recovers_on_probe()
     {
        let corpus = Corpus::generate(1025, 3, 1024);
        // p0 has every article; p1 (same priority) lacks article 1; p2 (priority 1) has all.
        let p0_srv = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let p1_srv =
            LoopbackServer::start(vec![corpus.articles[0].clone(), corpus.articles[2].clone()])
                .await
                .unwrap();
        let p2_srv = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(8);

        let mut p0 = provider(&p0_srv, &downloads);
        p0.key = "p0".into();
        p0.priority = 0;
        let mut p1 = provider(&p1_srv, &downloads);
        p1.key = "p1".into();
        p1.priority = 0;
        let mut p2 = provider(&p2_srv, &downloads);
        p2.key = "p2".into();
        p2.priority = 1;
        let client = Client::new([p0, p1, p2]);

        // Demote p0 for playback without tripping its circuit breaker.
        {
            let snap = client.snapshot();
            snap[0].stall.demote();
            assert!(snap[0].stall.is_demoted());
            assert!(!snap[0].breaker.is_open());
        }

        // Normal playback routes to healthy same-priority p1 without touching demoted p0.
        let got0 = client
            .body(&corpus.articles[0].message_id, Workload::Stream, None)
            .await
            .unwrap();
        assert_eq!(got0.data, corpus.data[..1024]);
        assert_eq!(p0_srv.body_commands(), 0);
        assert_eq!(p1_srv.body_commands(), 1);
        assert_eq!(p2_srv.body_commands(), 0);

        // Background health STAT still reaches p0 unaffected by playback demotion.
        client
            .stat(&corpus.articles[1].message_id, Workload::Health, None)
            .await
            .unwrap();

        // Retention gap: p1 returns 430 for article 1; cascade falls back to demoted p0
        // within priority 0 and never escalates to priority-1 p2.
        let got1 = client
            .body(&corpus.articles[1].message_id, Workload::Stream, None)
            .await
            .unwrap();
        assert_eq!(got1.data, corpus.data[1024..2048]);
        assert_eq!(p0_srv.body_commands(), 1);
        assert_eq!(p2_srv.body_commands(), 0);
        assert!(
            client.snapshot()[0].stall.is_demoted(),
            "fallback delivery while cooling down waits for the recovery probe"
        );

        // Once cooldown lapses, one prompt playback probe clears demotion.
        client.snapshot()[0].stall.lapse();
        assert!(client.snapshot()[0].stall.probe_due());
        let got2 = client
            .body(&corpus.articles[2].message_id, Workload::Stream, None)
            .await
            .unwrap();
        assert_eq!(got2.data, corpus.data[2048..]);
        assert_eq!(p0_srv.body_commands(), 2);
        assert!(!client.snapshot()[0].stall.is_demoted());
        assert_eq!(client.stats()[0].trips, 0);
    }

    #[tokio::test]
    async fn parked_admission_waiters_wake_when_breaker_trips_or_stall_demotes() {
        let corpus = Corpus::generate(1025, 2, 1024);
        let p0_srv = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let p1_srv = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();

        // Case 1: same-priority playback demotion wakes a parked read-ahead onto p1.
        let p0_dl = Downloads::new(1);
        let p1_dl = Downloads::new(1);
        let mut p0 = timed(
            &p0_srv,
            &p0_dl,
            Duration::from_secs(10),
            Duration::from_secs(10),
        );
        p0.key = "p0".into();
        p0.priority = 0;
        let mut p1 = timed(
            &p1_srv,
            &p1_dl,
            Duration::from_secs(10),
            Duration::from_secs(10),
        );
        p1.key = "p1".into();
        p1.priority = 0;
        let client = Arc::new(Client::new([p0, p1]));

        // Hold both slots so the waiter parks on p0, then release p1 before demoting p0.
        let held_p0 = p0_dl
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let held_p1 = p1_dl
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let tracker = Arc::new(trace::SlotTracker::default());
        let probe = Probe {
            trace: None,
            wait: None,
            watch: None,
            segment: 0,
            hedge: false,
            size: 0,
            held: Some(Arc::clone(&tracker)),
        };
        let demand = Demand::read_ahead();
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            async move {
                client
                    .provider_stream_body(&id, Some(&probe), None, None, &demand)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while tracker.active_providers() != vec![0] {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiter parked on p0");
        drop(held_p1);

        // Demoting p0 wakes the waiter immediately even while p0's permit stays held.
        client.snapshot()[0].stall.demote();
        let body = tokio::time::timeout(Duration::from_secs(1), fetch)
            .await
            .expect("demotion woke parked waiter")
            .unwrap()
            .unwrap();
        assert_eq!(body.data, corpus.data[..1024]);
        assert_eq!(p0_srv.body_commands(), 0);
        assert_eq!(p1_srv.body_commands(), 1);
        drop(held_p0);

        // Case 2: circuit-breaker trip wakes a parked read-ahead onto priority-1 backup.
        let p0_dl2 = Downloads::new(1);
        let p1_dl2 = Downloads::new(1);
        let mut b0 = timed(
            &p0_srv,
            &p0_dl2,
            Duration::from_secs(10),
            Duration::from_secs(10),
        );
        b0.key = "b0".into();
        b0.priority = 0;
        let mut b1 = timed(
            &p1_srv,
            &p1_dl2,
            Duration::from_secs(10),
            Duration::from_secs(10),
        );
        b1.key = "b1".into();
        b1.priority = 1;
        let client2 = Arc::new(Client::new([b0, b1]));
        let held_b0 = p0_dl2
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let tracker2 = Arc::new(trace::SlotTracker::default());
        let probe2 = Probe {
            trace: None,
            wait: None,
            watch: None,
            segment: 1,
            hedge: false,
            size: 0,
            held: Some(Arc::clone(&tracker2)),
        };
        let demand2 = Demand::read_ahead();
        let fetch2 = tokio::spawn({
            let client = Arc::clone(&client2);
            let id = corpus.articles[1].message_id.clone();
            async move {
                client
                    .provider_stream_body(&id, Some(&probe2), None, None, &demand2)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while tracker2.active_providers() != vec![0] {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiter parked on b0");
        assert!(
            client2.snapshot()[0]
                .breaker
                .attempt(true)
                .unwrap()
                .finish(Outcome::Fatal)
        );
        let body2 = tokio::time::timeout(Duration::from_secs(1), fetch2)
            .await
            .expect("breaker trip woke parked waiter")
            .unwrap()
            .unwrap();
        assert_eq!(body2.data, corpus.data[1024..]);
        assert_eq!(p0_srv.body_commands(), 0);
        assert_eq!(p1_srv.body_commands(), 2);
        drop(held_b0);
    }

    #[tokio::test]
    async fn blocking_read_stays_on_original_pool_when_same_priority_peer_is_also_full() {
        let corpus = Corpus::generate(1025, 1, 1024);
        let p0_srv = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let p1_srv = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let p0_dl = Downloads::new(1);
        let p1_dl = Downloads::new(1);
        let mut p0 = timed(
            &p0_srv,
            &p0_dl,
            Duration::from_secs(10),
            Duration::from_secs(10),
        );
        p0.key = "p0".into();
        p0.priority = 0;
        let mut p1 = timed(
            &p1_srv,
            &p1_dl,
            Duration::from_secs(10),
            Duration::from_secs(10),
        );
        p1.key = "p1".into();
        p1.priority = 0;
        let client = Arc::new(Client::new([p0, p1]));

        // Both same-priority pools are full. Release p0 after the 400 ms deferral check
        // while keeping p1 full; the blocking read must remain on p0 and finish promptly.
        let held_p0 = p0_dl
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let held_p1 = p1_dl
            .acquire(crate::downloads::Request::Background, 1)
            .await;
        let fetch = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            async move { client.body(&id, Workload::Stream, None).await }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(held_p0);

        let body = tokio::time::timeout(Duration::from_secs(1), fetch)
            .await
            .expect("blocking read must stay on p0 while p1 is also full")
            .unwrap()
            .unwrap();
        assert_eq!(body.data, corpus.data);
        assert_eq!(p0_srv.body_commands(), 1);
        assert_eq!(p1_srv.body_commands(), 0);
        drop(held_p1);
    }

    #[tokio::test]
    async fn demoted_ready_peer_offers_hedge_capacity_and_rescues_saturated_healthy_peer() {
        let corpus = Corpus::generate(1025, 2, 1024);
        let p0_srv = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let p1_srv = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let (arrived, release) = p1_srv.hold_article(&corpus.articles[0].message_id);

        let make = |srv: &LoopbackServer, key: &str| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                srv.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(10),
            )
            .unwrap();
            let config = PoolConfig {
                max_connections: 1,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(10),
                min_connections: 0,
            };
            Provider {
                pool: Pool::new(endpoint, config, Downloads::new(1)).unwrap(),
                key: key.into(),
                name: String::new(),
                priority: 0,
                backbone: None,
            }
        };
        let client = Arc::new(Client::new([make(&p0_srv, "p0"), make(&p1_srv, "p1")]));
        client.snapshot()[0].stall.demote();

        // Primary read routes to healthy p1 and stalls on its sole socket.
        let stalled = tokio::spawn({
            let client = Arc::clone(&client);
            let id = corpus.articles[0].message_id.clone();
            async move { client.body(&id, Workload::Stream, None).await }
        });
        tokio::time::timeout(Duration::from_secs(2), arrived)
            .await
            .expect("primary read reached p1")
            .unwrap();

        let p1_id = client.snapshot()[1].id;
        let p1_conn = client.stats()[1].connections[0].id;
        let hint = HedgeHint {
            provider: Some(p1_id),
            connection: Some(p1_conn),
        };
        assert!(
            client.can_hedge_for(&corpus.articles[0].message_id, 1024, hint),
            "ready demoted same-priority peer must offer hedge capacity when healthy peer is saturated"
        );
        let rescued = tokio::time::timeout(
            Duration::from_secs(2),
            client.provider_hedge_with(&corpus.articles[0].message_id, None, None, None, hint),
        )
        .await
        .expect("hedge must dispatch immediately to ready demoted p0 instead of deferring to saturated p1")
        .unwrap();
        assert_eq!(rescued.data, corpus.data[..1024]);
        assert_eq!(p0_srv.body_commands(), 1);

        stalled.abort();
        drop(release);
    }

    #[tokio::test]
    async fn lowering_limit_waits_for_client_side_slot_release_before_new_pool_dials() {
        use std::task::{Context, Poll, Waker};

        let corpus = Corpus::generate(1025, 3, 1024);
        let server = LoopbackServer::start_limited(corpus.articles.clone(), 2)
            .await
            .unwrap();
        let make = |max_connections, min_connections| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                Some(crate::Credentials {
                    username: "u".to_owned(),
                    password: "p".to_owned(),
                }),
                Duration::from_secs(5),
            )
            .unwrap();
            let config = PoolConfig {
                max_connections,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(5),
                min_connections,
            };
            Provider {
                pool: Pool::with_own_downloads(endpoint, config).unwrap(),
                key: "lowered".to_owned(),
                name: "lowered".to_owned(),
                priority: 0,
                backbone: None,
            }
        };
        let client = Arc::new(Client::new([make(2, 0)]));
        let retired_slots = Arc::clone(&client.known.lock().unwrap()[0].retired_slots);

        let (a0, r0) = server.hold_article(&corpus.articles[0].message_id);
        let (a1, r1) = server.hold_article(&corpus.articles[1].message_id);
        let f0 = tokio::spawn({
            let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
            async move { client.body(&id, Workload::Queue, None).await.map(drop) }
        });
        let f1 = tokio::spawn({
            let (client, id) = (Arc::clone(&client), corpus.articles[1].message_id.clone());
            async move { client.body(&id, Workload::Queue, None).await.map(drop) }
        });
        tokio::time::timeout(Duration::from_secs(2), a0)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), a1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retired_slots.occupied(), 0);
        let logins_before = server.logins();
        assert_eq!(logins_before, 2);

        // Lower cap from 2 to 1 with warm floor 1, and poll f2 into the new pool's slot wait.
        client.retire([make(1, 1)]);
        assert_eq!(retired_slots.occupied(), 2);
        let mut f2 = Box::pin(client.body(&corpus.articles[2].message_id, Workload::Queue, None));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(f2.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(client.free_permits(), Some(0));

        // Release only the first held BODY and wait for the client-side `Slot::drop` to
        // decrement `retired_slots.occupied()` from 2 to 1.
        r0.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), f0)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while retired_slots.occupied() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("first retired slot dropped on the client side");

        // Explicitly poll f2 and invoke warm() while the second old socket still holds
        // the lone slot: neither may reserve or dial a replacement.
        assert!(matches!(f2.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(client.stats()[0].connecting, 0);
        client.warm().await;
        assert_eq!(client.stats()[0].connecting, 0);
        assert_eq!(retired_slots.occupied(), 1);
        assert_eq!(server.logins(), logins_before);
        assert_eq!(server.open_connections(), 1);

        // Releasing the second old socket frees the final slot so f2 dials and completes.
        r1.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), f1)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), f2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(server.logins(), logins_before + 1);
        assert_eq!(server.peak_connections(), 2);
        assert_eq!(client.stats()[0].connect_failures, 0);
    }

    #[tokio::test]
    async fn warm_after_retire_warms_once_retired_sockets_quit_and_mixed_replace_retire_keeps_cap()
    {
        let corpus = Corpus::generate(1025, 2, 1024);
        let server = LoopbackServer::start_limited(corpus.articles.clone(), 1)
            .await
            .unwrap();
        let make = |min_connections| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                Some(crate::Credentials {
                    username: "u".to_owned(),
                    password: "p".to_owned(),
                }),
                Duration::from_secs(5),
            )
            .unwrap();
            let config = PoolConfig {
                max_connections: 1,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(5),
                min_connections,
            };
            Provider {
                pool: Pool::with_own_downloads(endpoint, config).unwrap(),
                key: "mixed".to_owned(),
                name: "mixed".to_owned(),
                priority: 0,
                backbone: None,
            }
        };
        let client = Arc::new(Client::new([make(1)]));
        let (a0, r0) = server.hold_article(&corpus.articles[0].message_id);
        let f0 = tokio::spawn({
            let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
            async move { client.body(&id, Workload::Queue, None).await.map(drop) }
        });
        tokio::time::timeout(Duration::from_secs(2), a0)
            .await
            .unwrap()
            .unwrap();

        // Mix retire(B) -> replace(C) -> retire(D) while A still holds the sole slot.
        client.retire([make(1)]);
        client.replace([make(1)]);
        client.retire([make(1)]);
        let mut warm = Box::pin(client.warm_after_retire());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            warm.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));
        // D must not bypass cap 1 while retired A still holds the slot, and warm_after_retire
        // must release the diagnostic gate while parked in wait_for_warm_room.
        let gate_guard = client
            .gate
            .try_write()
            .expect("warm_after_retire must drop the diagnostic gate while waiting");
        drop(gate_guard);
        assert_eq!(server.peak_connections(), 1);
        assert_eq!(server.logins(), 1);

        r0.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), f0)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), warm)
            .await
            .unwrap();
        assert_eq!(client.stats()[0].live, 1);
        assert_eq!(server.peak_connections(), 1);
        assert_eq!(server.logins(), 2);
        assert_eq!(client.stats()[0].connect_failures, 0);

        // Also test the opposite mix: hold BODY on A -> replace(B) -> retire(C).
        // `retire(C)` must retire displaced A too so C cannot dial while A holds the slot.
        let (a1, r1) = server.hold_article(&corpus.articles[1].message_id);
        let f1 = tokio::spawn({
            let (client, id) = (Arc::clone(&client), corpus.articles[1].message_id.clone());
            async move { client.body(&id, Workload::Queue, None).await.map(drop) }
        });
        tokio::time::timeout(Duration::from_secs(2), a1)
            .await
            .unwrap()
            .unwrap();
        let logins_before = server.logins();
        client.replace([make(1)]);
        client.retire([make(1)]);
        let mut warm2 = Box::pin(client.warm_after_retire());
        assert!(matches!(
            warm2.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));
        assert_eq!(server.peak_connections(), 1);
        assert_eq!(server.logins(), logins_before);

        r1.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), f1)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), warm2)
            .await
            .unwrap();
        assert_eq!(client.stats()[0].live, 1);
        assert_eq!(server.peak_connections(), 1);
        assert_eq!(server.logins(), logins_before + 1);
        assert_eq!(client.stats()[0].connect_failures, 0);
    }

    #[tokio::test]
    async fn replace_and_retire_detach_warm_handshake_releasing_gate_while_holding_slot_through_quit()
     {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let make = |key: &str| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                port,
                TlsMode::Plain,
                Some(crate::Credentials {
                    username: "u".to_owned(),
                    password: "p".to_owned(),
                }),
                Duration::from_secs(30),
            )
            .unwrap();
            let config = PoolConfig {
                max_connections: 1,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(5),
                min_connections: 1,
            };
            Provider {
                pool: Pool::with_own_downloads(endpoint, config).unwrap(),
                key: key.to_owned(),
                name: key.to_owned(),
                priority: 0,
                backbone: None,
            }
        };
        let client = Arc::new(Client::new([make("warm")]));
        let warm_task = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.warm_after_retire().await }
        });
        // Accept TCP, greet, and wait for AUTHINFO USER so the warm dial is guaranteed to
        // be past the cancellable TCP stage and inside authentication before retiring.
        let (stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut conn = BufReader::new(stream);
        conn.get_mut().write_all(b"200 ready\r\n").await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), conn.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.trim_end(), "AUTHINFO USER u");
        assert_eq!(client.stats()[0].connecting, 1);

        // Retiring for the same provider must release the diagnostic gate promptly while
        // keeping the slot reserved through auth + QUIT so the replacement cannot overlap.
        client.retire([make("warm")]);
        tokio::time::timeout(Duration::from_secs(1), warm_task)
            .await
            .expect("warm_after_retire detached promptly instead of holding the gate")
            .unwrap();
        let gate_guard = client
            .gate
            .try_write()
            .expect("detached warm handshake released the diagnostic gate");
        drop(gate_guard);
        let retired_slots = Arc::clone(&client.known.lock().unwrap()[0].retired_slots);
        assert_eq!(retired_slots.occupied(), 1);

        // Finish AUTHINFO PASS on the retired warm dial; it must send QUIT without
        // publishing a worker, and the replacement must NOT dial until QUIT finishes.
        let mut replacement_warm = Box::pin(client.warm_after_retire());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            replacement_warm.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));
        conn.get_mut().write_all(b"381 pass\r\n").await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(2), conn.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.trim_end(), "AUTHINFO PASS p");
        conn.get_mut().write_all(b"281 ok\r\n").await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(2), conn.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line.trim_end(), "QUIT");

        tokio::select! {
            () = &mut replacement_warm => panic!("replacement warmed before old QUIT finished"),
            accepted = listener.accept() => {
                panic!("replacement dialed before old warm session finished QUIT: {accepted:?}")
            }
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        assert_eq!(retired_slots.occupied(), 1);

        // Answering QUIT releases the slot and lets the replacement warm up cleanly.
        conn.get_mut().write_all(b"205 closing\r\n").await.unwrap();
        drop(conn);
        let accept_replacement = async {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut next = BufReader::new(stream);
            next.get_mut().write_all(b"200 ready\r\n").await.unwrap();
            let mut cmd = String::new();
            tokio::time::timeout(Duration::from_secs(2), next.read_line(&mut cmd))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cmd.trim_end(), "AUTHINFO USER u");
            next.get_mut().write_all(b"381 pass\r\n").await.unwrap();
            cmd.clear();
            tokio::time::timeout(Duration::from_secs(2), next.read_line(&mut cmd))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cmd.trim_end(), "AUTHINFO PASS p");
            next.get_mut().write_all(b"281 ok\r\n").await.unwrap();
            next
        };
        let ((), _next) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(replacement_warm, accept_replacement)
        })
        .await
        .unwrap();
        assert_eq!(retired_slots.occupied(), 0);
        assert_eq!(client.stats()[0].live, 1);

        // Plain `replace` must also stop and detach an in-flight warm handshake (releasing
        // the diagnostic gate immediately), and a subsequent `retire` must still keep that
        // displaced handshake's slot reserved through QUIT before the next pool dials.
        let client2 = Arc::new(Client::new([make("warm-replace")]));
        let warm_task2 = tokio::spawn({
            let client = Arc::clone(&client2);
            async move { client.warm_after_retire().await }
        });
        let (stream2, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut conn2 = BufReader::new(stream2);
        conn2.get_mut().write_all(b"200 ready\r\n").await.unwrap();
        let mut line2 = String::new();
        tokio::time::timeout(Duration::from_secs(2), conn2.read_line(&mut line2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line2.trim_end(), "AUTHINFO USER u");
        assert_eq!(client2.stats()[0].connecting, 1);

        client2.replace([make("warm-replace")]);
        tokio::time::timeout(Duration::from_secs(1), warm_task2)
            .await
            .expect("replace detached warm_after_retire promptly instead of holding the gate")
            .unwrap();
        let gate_guard2 = client2
            .gate
            .try_write()
            .expect("plain replace released the diagnostic gate");
        drop(gate_guard2);

        client2.retire([make("warm-replace")]);
        let retired_slots2 = Arc::clone(&client2.known.lock().unwrap()[0].retired_slots);
        assert_eq!(retired_slots2.occupied(), 1);
        let mut replacement_warm2 = Box::pin(client2.warm_after_retire());
        assert!(matches!(
            replacement_warm2.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));

        conn2.get_mut().write_all(b"381 pass\r\n").await.unwrap();
        line2.clear();
        tokio::time::timeout(Duration::from_secs(2), conn2.read_line(&mut line2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line2.trim_end(), "AUTHINFO PASS p");
        conn2.get_mut().write_all(b"281 ok\r\n").await.unwrap();
        line2.clear();
        tokio::time::timeout(Duration::from_secs(2), conn2.read_line(&mut line2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line2.trim_end(), "QUIT");

        tokio::select! {
            () = &mut replacement_warm2 => panic!("replacement warmed before displaced QUIT finished"),
            accepted = listener.accept() => {
                panic!("replacement dialed before displaced warm session finished QUIT: {accepted:?}")
            }
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        assert_eq!(retired_slots2.occupied(), 1);

        conn2.get_mut().write_all(b"205 closing\r\n").await.unwrap();
        drop(conn2);
        let accept_replacement2 = async {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut next = BufReader::new(stream);
            next.get_mut().write_all(b"200 ready\r\n").await.unwrap();
            let mut cmd = String::new();
            tokio::time::timeout(Duration::from_secs(2), next.read_line(&mut cmd))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cmd.trim_end(), "AUTHINFO USER u");
            next.get_mut().write_all(b"381 pass\r\n").await.unwrap();
            cmd.clear();
            tokio::time::timeout(Duration::from_secs(2), next.read_line(&mut cmd))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cmd.trim_end(), "AUTHINFO PASS p");
            next.get_mut().write_all(b"281 ok\r\n").await.unwrap();
            next
        };
        let ((), _next2) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(replacement_warm2, accept_replacement2)
        })
        .await
        .unwrap();
        assert_eq!(retired_slots2.occupied(), 0);
        assert_eq!(client2.stats()[0].live, 1);
    }

    #[tokio::test]
    async fn background_work_defers_pool_blocked_by_retired_sockets_to_same_priority_peer() {
        let corpus = Corpus::generate(1025, 3, 1024);
        let a_srv = LoopbackServer::start_limited(corpus.articles.clone(), 1)
            .await
            .unwrap();
        let b_srv = LoopbackServer::start_limited(corpus.articles.clone(), 1)
            .await
            .unwrap();
        let make = |port, key: &str| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                port,
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            let config = PoolConfig {
                max_connections: 1,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            };
            Provider {
                pool: Pool::with_own_downloads(endpoint, config).unwrap(),
                key: key.to_owned(),
                name: key.to_owned(),
                priority: 0,
                backbone: None,
            }
        };
        let client = Arc::new(Client::new([make(a_srv.addr().port(), "a")]));
        let (a0, r0) = a_srv.hold_article(&corpus.articles[0].message_id);
        let f0 = tokio::spawn({
            let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
            async move { client.body(&id, Workload::Queue, None).await.map(drop) }
        });
        tokio::time::timeout(Duration::from_secs(2), a0)
            .await
            .unwrap()
            .unwrap();

        // Retire A and add same-priority peer B while A's sole slot is still held.
        client.retire([
            make(a_srv.addr().port(), "a"),
            make(b_srv.addr().port(), "b"),
        ]);
        // Queue and Health requests must pick ready same-priority peer B immediately
        // instead of parking behind A's retired socket.
        tokio::time::timeout(
            Duration::from_secs(2),
            client.body(&corpus.articles[1].message_id, Workload::Queue, None),
        )
        .await
        .expect("queue read used ready peer B without waiting for A's retired socket")
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            client.stat(&corpus.articles[2].message_id, Workload::Health, None),
        )
        .await
        .expect("health stat used ready peer B without waiting for A's retired socket")
        .unwrap();
        assert_eq!(b_srv.body_commands(), 1);
        assert_eq!(b_srv.stat_commands(), 1);
        assert_eq!(a_srv.peak_connections(), 1);

        r0.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), f0)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // Also cover the 4-slot playback headroom case: with limit 4 and 3 retired sockets
        // (and after warm() turns the 4th slot into A's sole idle worker), background work
        // still cannot use A and must pick ready same-priority peer B immediately.
        let corpus4 = Corpus::generate(1025, 6, 1024);
        let a4_srv = LoopbackServer::start_limited(corpus4.articles.clone(), 4)
            .await
            .unwrap();
        let b4_srv = LoopbackServer::start_limited(corpus4.articles.clone(), 4)
            .await
            .unwrap();
        let make4 = |port, key: &str, min_connections| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                port,
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            let config = PoolConfig {
                max_connections: 4,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(5),
                min_connections,
            };
            Provider {
                pool: Pool::with_own_downloads(endpoint, config).unwrap(),
                key: key.to_owned(),
                name: key.to_owned(),
                priority: 0,
                backbone: None,
            }
        };
        let client4 = Arc::new(Client::new([make4(a4_srv.addr().port(), "a4", 0)]));
        let mut releases = Vec::new();
        let mut tasks = Vec::new();
        for article in &corpus4.articles[..3] {
            let (arrived, release) = a4_srv.hold_article(&article.message_id);
            let task = tokio::spawn({
                let (client, id) = (Arc::clone(&client4), article.message_id.clone());
                async move { client.body(&id, Workload::Stream, None).await.map(drop) }
            });
            tokio::time::timeout(Duration::from_secs(2), arrived)
                .await
                .unwrap()
                .unwrap();
            releases.push(release);
            tasks.push(task);
        }

        // First with 1 unopened headroom slot remaining (3 retired of 4): Queue picks B.
        client4.retire([
            make4(a4_srv.addr().port(), "a4", 1),
            make4(b4_srv.addr().port(), "b4", 0),
        ]);
        tokio::time::timeout(
            Duration::from_secs(2),
            client4.body(&corpus4.articles[3].message_id, Workload::Queue, None),
        )
        .await
        .expect("queue read deferred to peer B while A held 3 retired + 1 headroom slot")
        .unwrap();
        assert_eq!(b4_srv.body_commands(), 1);

        // Next warm A so the 4th slot becomes A's sole idle worker: Health still picks B.
        client4.warm().await;
        assert_eq!(client4.stats()[0].live, 1);
        tokio::time::timeout(
            Duration::from_secs(2),
            client4.stat(&corpus4.articles[4].message_id, Workload::Health, None),
        )
        .await
        .expect("health stat deferred to peer B while A held 3 retired + 1 idle headroom worker")
        .unwrap();
        assert_eq!(b4_srv.stat_commands(), 1);

        // Force A to sort FIRST (a due breaker probe outranks `saturated` in Preference)
        // so the request enters A and exercises `WorkerStep::Deferred` directly onto B.
        {
            let snap = client4.snapshot();
            assert!(
                snap[0]
                    .breaker
                    .attempt(true)
                    .unwrap()
                    .finish(Outcome::Fatal)
            );
            snap[0].breaker.lapse();
            assert!(snap[0].breaker.probe_due());
        }
        tokio::time::timeout(
            Duration::from_secs(2),
            client4.body(&corpus4.articles[5].message_id, Workload::Queue, None),
        )
        .await
        .expect("due-probe A deferred via WorkerStep::Deferred to ready peer B")
        .unwrap();
        assert_eq!(b4_srv.body_commands(), 2);
        assert_eq!(a4_srv.peak_connections(), 4);

        for release in releases {
            release.send(()).unwrap();
        }
        for task in tasks {
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn background_deferral_counts_own_shared_permit_and_rechecks_busy_peer() {
        // Case 1: Shared `Downloads` budget of capacity 2. Request X holds 1 shared permit
        // on A's retired socket. Queue request R enters A (forced first by a due breaker
        // probe) holding the 2nd shared permit. `bg_peer_ready` must count R's own held
        // shared permit as available on ready peer B and defer R immediately to B.
        let corpus = Corpus::generate(1025, 4, 1024);
        let a_srv = LoopbackServer::start_limited(corpus.articles.clone(), 1)
            .await
            .unwrap();
        let b_srv = LoopbackServer::start_limited(corpus.articles.clone(), 1)
            .await
            .unwrap();
        let shared = Downloads::new(2);
        let make_shared = |port, key: &str| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                port,
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            let config = PoolConfig {
                max_connections: 1,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            };
            Provider {
                pool: Pool::new(endpoint, config, Arc::clone(&shared)).unwrap(),
                key: key.to_owned(),
                name: key.to_owned(),
                priority: 0,
                backbone: None,
            }
        };
        let client = Arc::new(Client::new([make_shared(a_srv.addr().port(), "a")]));
        let (ax, rx) = a_srv.hold_article(&corpus.articles[0].message_id);
        let fx = tokio::spawn({
            let (client, id) = (Arc::clone(&client), corpus.articles[0].message_id.clone());
            async move { client.body(&id, Workload::Queue, None).await.map(drop) }
        });
        tokio::time::timeout(Duration::from_secs(2), ax)
            .await
            .unwrap()
            .unwrap();

        client.retire([
            make_shared(a_srv.addr().port(), "a"),
            make_shared(b_srv.addr().port(), "b"),
        ]);
        // Force A to sort ahead of ready peer B via a due breaker probe so R enters A
        // holding the 2nd shared permit and exercises `bg_peer_ready` with `held == 2`.
        {
            let snap = client.snapshot();
            assert!(
                snap[0]
                    .breaker
                    .attempt(true)
                    .unwrap()
                    .finish(Outcome::Fatal)
            );
            snap[0].breaker.lapse();
            assert!(snap[0].breaker.probe_due());
        }
        tokio::time::timeout(
            Duration::from_secs(2),
            client.body(&corpus.articles[1].message_id, Workload::Queue, None),
        )
        .await
        .expect("queue read counted its own shared permit and deferred immediately to peer B")
        .unwrap();
        assert_eq!(b_srv.body_commands(), 1);
        assert_eq!(a_srv.peak_connections(), 1);

        rx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), fx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // Case 2: Separate budgets where peer B is initially busy when Queue request R
        // enters retired-blocked A. R parks on A; once B finishes and frees capacity, A's
        // bounded recheck wakes R and defers it to B before A's retired socket closes.
        let a2_srv = LoopbackServer::start_limited(corpus.articles.clone(), 1)
            .await
            .unwrap();
        let b2_srv = LoopbackServer::start_limited(corpus.articles.clone(), 1)
            .await
            .unwrap();
        let make_own = |port, key: &str| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                port,
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            let config = PoolConfig {
                max_connections: 1,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            };
            Provider {
                pool: Pool::with_own_downloads(endpoint, config).unwrap(),
                key: key.to_owned(),
                name: key.to_owned(),
                priority: 0,
                backbone: None,
            }
        };
        let client2 = Arc::new(Client::new([make_own(a2_srv.addr().port(), "a2")]));
        let (a_arrived, a_release) = a2_srv.hold_article(&corpus.articles[0].message_id);
        let fa = tokio::spawn({
            let (client, id) = (Arc::clone(&client2), corpus.articles[0].message_id.clone());
            async move { client.body(&id, Workload::Queue, None).await.map(drop) }
        });
        tokio::time::timeout(Duration::from_secs(2), a_arrived)
            .await
            .unwrap()
            .unwrap();

        client2.retire([
            make_own(a2_srv.addr().port(), "a2"),
            make_own(b2_srv.addr().port(), "b2"),
        ]);
        // Occupy B's sole permit/socket before R starts.
        let (b_arrived, b_release) = b2_srv.hold_article(&corpus.articles[1].message_id);
        let fb = tokio::spawn({
            let (client, id) = (Arc::clone(&client2), corpus.articles[1].message_id.clone());
            async move { client.body(&id, Workload::Queue, None).await.map(drop) }
        });
        tokio::time::timeout(Duration::from_secs(2), b_arrived)
            .await
            .unwrap()
            .unwrap();

        // Force A first so R parks on A while B is busy.
        {
            let snap = client2.snapshot();
            assert!(
                snap[0]
                    .breaker
                    .attempt(true)
                    .unwrap()
                    .finish(Outcome::Fatal)
            );
            snap[0].breaker.lapse();
            assert!(snap[0].breaker.probe_due());
        }
        assert!(!client2.snapshot()[0].provider.pool.downloads().has_held());
        let mut fr = Box::pin(client2.body(&corpus.articles[2].message_id, Workload::Queue, None));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            fr.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));
        // Confirm R entered A, acquired A's permit, checked busy peer B, and parked.
        assert!(client2.snapshot()[0].provider.pool.downloads().has_held());

        // Now free B while A's retired socket stays held: R must wake via recheck and
        // finish on B without waiting for A.
        b_release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), fb)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), fr)
            .await
            .expect("parked background read rechecked peer B after B freed capacity")
            .unwrap();
        assert_eq!(b2_srv.body_commands(), 2);
        assert_eq!(a2_srv.peak_connections(), 1);

        a_release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), fa)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_run_budget_charges_every_transfer_and_stops_without_blaming_a_provider() {
        use crate::usage::wire_estimate;
        const RESERVE: u64 = RunBudget::RESERVE;
        let corpus = Corpus::generate(1025, 1, 64 * 1024);
        let id = corpus.articles[0].message_id.clone();
        let primary = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let backup = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(4);
        let mut fallback = provider(&backup, &downloads);
        fallback.priority = 1;
        let client = Arc::new(Client::new([provider(&primary, &downloads), fallback]));
        let body = wire_estimate(corpus.data.len());

        // A body costs its estimate, a clean miss on every provider nothing, and a
        // dropped transfer its whole reservation before the retry's body.
        let run = Arc::new(RunBudget::new(4 * RESERVE));
        let read = client.provider_body_within(&id, Workload::Health, None, Some(&run));
        assert_eq!(read.await.unwrap().data, corpus.data);
        assert_eq!(run.spent(), body);
        let missing =
            client.provider_body_within("gone@loopback", Workload::Health, None, Some(&run));
        assert!(matches!(missing.await, Err(Error::NotFound)));
        assert_eq!(backup.body_commands(), 1, "the miss failed over");
        assert_eq!(run.spent(), body);
        let (arrived, release) = primary.drop_midway(&id);
        let read = tokio::spawn({
            let (client, id, run) = (Arc::clone(&client), id.clone(), Arc::clone(&run));
            async move {
                client
                    .provider_body_within(&id, Workload::Health, None, Some(&run))
                    .await
            }
        });
        arrived.await.unwrap();
        drop(release);
        assert_eq!(read.await.unwrap().unwrap().data, corpus.data);
        assert_eq!(run.spent(), body + RESERVE + body);
        assert_eq!(run.remaining(), 4 * RESERVE - run.spent());

        // A run with room for one transfer: the dropped one spends it, so the retry
        // stops the request. The breaker probe it ran as records nothing and the next
        // provider is not asked.
        let breaker = Arc::clone(&client.snapshot()[0].breaker);
        assert!(breaker.attempt(true).unwrap().finish(Outcome::Fatal));
        breaker.lapse();
        let run = Arc::new(RunBudget::new(RESERVE + RESERVE / 2));
        let (sent, backup_sent) = (primary.body_commands(), backup.body_commands());
        let (arrived, release) = primary.drop_midway(&id);
        let read = tokio::spawn({
            let (client, id, run) = (Arc::clone(&client), id.clone(), Arc::clone(&run));
            async move {
                client
                    .provider_body_within(&id, Workload::Health, None, Some(&run))
                    .await
            }
        });
        arrived.await.unwrap();
        drop(release);
        assert!(matches!(read.await.unwrap(), Err(Error::BudgetSpent)));
        assert_eq!(primary.body_commands(), sent + 1);
        assert_eq!(backup.body_commands(), backup_sent);
        assert_eq!(run.spent(), RESERVE);
        assert!(run.exhausted());
        assert!(
            breaker.probe_due(),
            "the probe recorded nothing and freed its slot"
        );
        assert_eq!(client.stats()[0].workloads[2].failed, 0);
        let spent = client.provider_body_within(&id, Workload::Health, None, Some(&run));
        assert!(matches!(spent.await, Err(Error::BudgetSpent)));
        assert_eq!(
            primary.body_commands(),
            sent + 1,
            "a spent run sends nothing"
        );

        // Requests without the budget are untouched, and no miss was remembered.
        let body = client.provider_body_with(&id, Workload::Health, None, None, None);
        assert_eq!(body.await.unwrap().data, corpus.data);
        assert_eq!(primary.body_commands(), sent + 2);
    }

    #[tokio::test]
    async fn a_run_budget_holds_transfers_in_flight_and_charges_abandoned_ones() {
        use crate::usage::wire_estimate;
        const RESERVE: u64 = RunBudget::RESERVE;
        let corpus = Corpus::generate(1025, 1, 64 * 1024);
        let id = corpus.articles[0].message_id.clone();
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(4);
        let client = Arc::new(Client::new([provider(&server, &downloads)]));
        let body = wire_estimate(corpus.data.len());
        let run = Arc::new(RunBudget::new(RESERVE + RESERVE / 2));
        let read = || {
            let (client, id, run) = (Arc::clone(&client), id.clone(), Arc::clone(&run));
            tokio::spawn(async move {
                client
                    .provider_body_within(&id, Workload::Health, None, Some(&run))
                    .await
            })
        };

        // Room for one transfer at a time: the second waits for the first to settle.
        let (arrived, release) = server.hold_article(&id);
        let first = read();
        arrived.await.unwrap();
        let second = read();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(server.body_commands(), 1);
        assert_eq!(run.remaining(), RESERVE / 2);
        release.send(()).unwrap();
        assert_eq!(first.await.unwrap().unwrap().data, corpus.data);
        assert_eq!(second.await.unwrap().unwrap().data, corpus.data);
        assert_eq!(run.spent(), 2 * body);

        // A caller that leaves mid-transfer is charged the whole reservation.
        let (arrived, release) = server.hold_article(&id);
        let third = read();
        arrived.await.unwrap();
        third.abort();
        assert!(third.await.unwrap_err().is_cancelled());
        assert_eq!(run.spent(), 2 * body + RESERVE);
        assert!(run.exhausted());
        drop(release);
    }

    #[tokio::test]
    async fn a_retired_generation_keeps_its_sockets_counted_until_they_close() {
        let corpus = Corpus::generate(1025, 1, 4096);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(4);
        let client = Arc::new(Client::new([provider(&server, &downloads)]));
        let key = server.addr().port().to_string();
        let id = corpus.articles[0].message_id.clone();
        let (arrived, release) = server.hold_article(&id);
        let read = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.body(&id, Workload::Queue, None).await }
        });
        arrived.await.unwrap();
        assert_eq!(client.retired_sockets(&[key.as_str()]), 0);
        client.retire([provider(&server, &downloads)]);
        assert_eq!(client.retired_sockets(&[key.as_str()]), 1);
        assert_eq!(client.retired_sockets(&["other"]), 0);
        release.send(()).unwrap();
        read.await.unwrap().unwrap();
        for _ in 0..200 {
            if client.retired_sockets(&[key.as_str()]) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(client.retired_sockets(&[key.as_str()]), 0);
    }
}
