//! Usage metrics: a 2 s sampler for the live dashboard, one write a minute to the metrics
//! store, the overview history and Prometheus text.
//!
//! Metrics never get in the way of playback: a store that fails pauses history and says
//! so in the UI, while live numbers keep working.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::mem::DropGuard;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use infinidysk_core::trace::Outcome;
use infinidysk_core::{ItemId, JobId};
use infinidysk_db::metrics::{
    BreakerEvent, Grain, Metrics as Store, ProviderUsageSnapshot, Records, SessionRecord, Usage,
};
use infinidysk_health::Health;
use infinidysk_nntp::{Client, LATENCY_BUCKETS, Phase, ProviderStats, Workload};
use infinidysk_queue::Queue;
use infinidysk_queue::import::{Snapshot, Step};
use infinidysk_stream::{Cache, CacheStats};
use infinidysk_vfs::{Delivery, Kernel, Session, Vfs};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::{info, warn};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::admin::{Admin, Fail};

mod debrid;
mod idle_trim;
mod runtime;
pub(crate) mod unread;
use idle_trim::{IdleTrim, ReleaseOutcome, TrimRecord};
use unread::Unread;

const SAMPLE_EVERY: Duration = Duration::from_secs(2);
const SAMPLES_PER_MINUTE: usize = 30;
const MAX_TRIM_HISTORY: usize = 20;
/// Swap and `/proc/self/status` are read this often, not every sample.
const SLOW_READ_EVERY: Duration = Duration::from_mins(1);
/// Memory samples kept for support packs: 10 minutes at [`SAMPLE_EVERY`].
const RESOURCE_SAMPLES: usize = 300;
const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;
/// All-time history draws a bar per day up to this many days, then a bar per week.
const DAILY_BARS: i64 = 120;
/// Stale query planner statistics are refreshed at the first prune and then this often.
const OPTIMIZE_HOURS: i64 = 6;
/// Finished reads and breaker events kept in memory while the store is failing.
const MAX_PENDING: usize = 10_000;
const RECENT_READS: u32 = 200;
const TOP_READS: u32 = 10;
const FILE_READS: u32 = 100;
const TOP_APPS: usize = 20;
/// A read without data this long is logged as stalled.
const STALL_WARN_MS: u64 = 30_000;
/// Stalls logged one by one per sample; the rest are summed up.
const STALL_DETAILS: usize = 3;
/// Baseline non-cache process memory assumed when checking settings against a memory limit:
/// binary, SQLite, provider connections, and allocator headroom.
const MEMORY_BASELINE_BYTES: u64 = 150_000_000;
/// Warn when configured working set or live anonymous memory exceeds this share of the limit.
const MEMORY_WARN_PERCENT: u64 = 85;
/// Minimum interval between live container anonymous memory pressure warnings.
const MEMORY_PRESSURE_WARN_EVERY: Duration = Duration::from_mins(15);

/// What the sampler reads.
pub struct Sources {
    pub(crate) notifications: Arc<crate::notifications::Notifications>,
    pub client: Arc<Client>,
    pub vfs: Arc<Vfs>,
    pub queue: Arc<Queue>,
    pub health: Arc<Health>,
    pub cache: Arc<Cache>,
    pub maintenance: Arc<crate::maintenance::Tracker>,
    pub debrid: Arc<infinidysk_debrid::Accounts>,
    pub torrents: Arc<infinidysk_queue::torrents::Torrents>,
    /// The checks of torrent files.
    pub(crate) checks: Arc<crate::debrid::checks::Checks>,
    /// FUSE mount state: the kernel's limits while mounted.
    pub mount: watch::Receiver<Result<Kernel, String>>,
}

pub struct Metrics {
    sources: Sources,
    path: PathBuf,
    /// Set by [`run`](Self::run) once the file is open and checked; history is off
    /// until then, and for good when it cannot be opened.
    store: OnceLock<Store>,
    /// Coordinates SQLite commits (`write`/`prune`) with cache-miss `server_stats` reads.
    /// Never held by `sample()` or playback paths.
    store_sync: tokio::sync::RwLock<()>,
    /// Why CPU and memory are not reported when it is an error.
    cgroup: Result<Cgroup, String>,
    state: Mutex<Sampled>,
    live: watch::Sender<Arc<LiveView>>,
    /// External reads for remove unread downloads, fed by every sample.
    pub(crate) unread: Arc<Unread>,
    /// The scheduler-lag probe, run by [`run`](Self::run).
    probe: Arc<runtime::Probe>,
}

#[derive(Default)]
struct Sampled {
    /// Not yet written.
    pending: Pending,
    /// The minute `pending` is written as next.
    pending_minute: i64,
    /// Counters currently being written to SQLite by `write()`, timestamped at their minute.
    /// Kept visible to cache-hit `server_stats` readers until `store.write` finishes.
    flushing: Option<(i64, HashMap<String, u64>)>,
    /// Counters since start at the last sample.
    last: HashMap<String, u64>,
    last_at: Option<Instant>,
    maintenance_generation: u64,
    /// Providers whose breaker is open, by key.
    open: HashMap<String, Outage>,
    alerts: crate::notifications::ProviderAlerts,
    import_idle: ImportIdle,
    /// Bytes served per open read at the last sample.
    served: HashMap<u64, u64>,
    /// Bytes each provider delivered per open read at the last sample.
    supplied: HashMap<(u64, u16), u64>,
    /// What each sample of the last minute added.
    minute: VecDeque<Added>,
    /// CPU time in microseconds at the last sample.
    cpu: Option<(Instant, u64)>,
    error: Option<String>,
    /// Reads logged as stalled, and since when they stall.
    stalled: HashMap<u64, Instant>,
    /// Since when the kernel holds a full background window of FUSE requests we have not
    /// received, and whether that was logged.
    kernel_queued: Option<(Instant, bool)>,
    /// The last [`SlowRead`].
    slow: Option<SlowRead>,
    /// Memory evidence per sample, newest last.
    resources: VecDeque<ResourceSample>,
    /// Why the last sample had no resources.
    resources_unavailable: Option<String>,
    /// Completed idle trims since start.
    trim_count: u64,
    /// Cumulative RSS drop observed across idle trims.
    trim_released_bytes: u64,
    /// Most recent idle trims, oldest first, capped at [`MAX_TRIM_HISTORY`].
    trims: VecDeque<TrimRecord>,
    /// When the last container anonymous memory pressure warning was logged.
    last_anon_pressure_warn: Option<Instant>,
    /// Tokio runtime load per sample.
    runtime: runtime::Tracker,
    /// Incremented whenever the metrics store commits a write or prune.
    write_epoch: u64,
    /// Cached SQLite aggregation for SAB `mode=server_stats`.
    server_stats_cache: Option<CachedServerStats>,
}

// ponytail: caches the 400-day hourly provider scan per metrics write epoch (~150 ms raw
// SQLite scan on a 4-provider / 825k-row synthetic store). Replace with a `provider_daily`
// rollup table in the metrics DB if once-per-minute polling ever becomes noticeable.
#[derive(Clone)]
struct CachedServerStats {
    epoch: u64,
    boundaries: CalendarBoundaries,
    hour_bucket: i64,
    by_provider: HashMap<String, ProviderServerStats>,
}

impl Sampled {
    fn cached_server_stats(
        &self,
        boundaries: CalendarBoundaries,
        hour_bucket: i64,
    ) -> Option<HashMap<String, ProviderServerStats>> {
        self.server_stats_cache.as_ref().and_then(|c| {
            (c.epoch == self.write_epoch
                && c.boundaries == boundaries
                && c.hour_bucket == hour_bucket)
                .then(|| c.by_provider.clone())
        })
    }

    fn store_server_stats_cache(
        &mut self,
        epoch_before: u64,
        boundaries: CalendarBoundaries,
        hour_bucket: i64,
        by_provider: HashMap<String, ProviderServerStats>,
    ) {
        if self.write_epoch == epoch_before {
            self.server_stats_cache = Some(CachedServerStats {
                epoch: epoch_before,
                boundaries,
                hour_bucket,
                by_provider,
            });
        }
    }

    fn invalidate_server_stats_cache(&mut self) {
        self.write_epoch = self.write_epoch.wrapping_add(1);
        self.server_stats_cache = None;
    }
}

/// Per-provider totals and dated maps returned by SAB `mode=server_stats`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct ProviderServerStats {
    pub total: u64,
    pub month: u64,
    pub week: u64,
    pub day: u64,
    pub daily: BTreeMap<String, u64>,
    pub articles_tried: BTreeMap<String, u64>,
    pub articles_success: BTreeMap<String, u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CalendarBoundaries {
    day: i64,
    week: i64,
    month: i64,
}

#[derive(Clone, Default)]
struct Pending {
    counters: HashMap<String, u64>,
    sessions: Vec<SessionRecord>,
    events: Vec<BreakerEvent>,
}

impl Pending {
    /// `peak.` keys keep the largest value; the rest add up.
    fn add(&mut self, key: &str, value: u64) {
        if value == 0 {
            return;
        }
        let slot = self.counters.entry(key.to_owned()).or_default();
        *slot = if key.starts_with("peak.") {
            (*slot).max(value)
        } else {
            slot.saturating_add(value)
        };
    }

    /// Puts `newer` after `self`, dropping the oldest reads and events past the cap.
    fn merge(&mut self, newer: Self) {
        for (key, value) in newer.counters {
            self.add(&key, value);
        }
        self.sessions.extend(newer.sessions);
        self.events.extend(newer.events);
        let excess = self.sessions.len().saturating_sub(MAX_PENDING);
        self.sessions.drain(..excess);
        let excess = self.events.len().saturating_sub(MAX_PENDING);
        self.events.drain(..excess);
    }

    fn is_empty(&self) -> bool {
        self.counters.is_empty() && self.sessions.is_empty() && self.events.is_empty()
    }
}

/// What one sample added, or those of a minute together.
#[derive(Default)]
struct Added {
    requests: u64,
    failures: u64,
    read_bytes: u64,
    debrid_bytes: u64,
    debrid_failures: u64,
}

/// The latest 2 s sample; also sent as the `live` server-sent event.
#[derive(Clone, Default, Serialize, ToSchema)]
pub struct LiveView {
    /// Unix milliseconds.
    at: i64,
    /// Bytes per second returned to readers.
    read_bps: u64,
    /// Bytes per second received from providers, all workloads.
    fetch_bps: u64,
    /// Over the last minute: finished requests, requests that failed for the caller
    /// (missing articles and recovered errors not counted) and bytes returned to readers.
    requests_minute: u64,
    failures_minute: u64,
    read_minute: u64,
    /// What came from debrid services, which no number above contains: bytes per second,
    /// bytes over the last minute, and reads that failed for the caller in it.
    debrid_bps: u64,
    debrid_minute: u64,
    debrid_failures_minute: u64,
    /// Decoded bytes readers hold now, and the most they may hold together.
    article_bytes: u64,
    article_cap: u64,
    /// Physical backing heap bytes held by in-flight yEnc decode buffers.
    decoding_article_bytes: u64,
    /// Estimated decoded metadata bytes held in the VFS metadata cache.
    vfs_meta_bytes: u64,
    /// Reads waiting for budget other reads hold.
    budget_waiters: usize,
    /// What the kernel applied to the FUSE mount; none while not mounted.
    fuse: Option<LiveFuse>,
    reads: Vec<LiveRead>,
    imports: Vec<LiveImport>,
    /// The maintenance job running now.
    maintenance: Option<crate::maintenance::LiveMaintenance>,
    providers: Vec<LiveProvider>,
    /// Global download permits not in use.
    permits_free: Option<usize>,
    resources: Option<Resources>,
    /// Why `resources` is missing.
    resources_unavailable: Option<String>,
    /// This process alone from `/proc/self/status`, populated even when cgroup reads fail.
    process_memory: Option<ProcessMemory>,
    /// Linux glibc allocator stats (`mallinfo2`), read once a minute on a blocking thread.
    allocator_memory: Option<AllocatorMemory>,
    /// Why history is not being saved.
    writer_error: Option<String>,
}

/// A queue job importing now.
#[derive(Clone, Serialize, ToSchema)]
struct LiveImport {
    id: Uuid,
    /// 0 to 99 while importing.
    percent: u8,
    /// What the import is doing, for people.
    step: &'static str,
    /// Estimated time left; none until there is enough to go on.
    eta_ms: Option<u64>,
    /// How long the import has stood still: no provider answered it and its step stayed the same.
    idle_ms: u64,
    /// It only waits for a connection that playback, health checks or other imports use.
    waiting: bool,
}

/// When each running import last moved, so that a slow one can be told from one that hangs.
#[derive(Default)]
struct ImportIdle(HashMap<JobId, (u64, Step, Instant)>);

impl ImportIdle {
    /// How long each of `imports` has stood still. Forgets the ones that ended.
    fn sample(&mut self, imports: &[(JobId, Snapshot)], now: Instant) -> Vec<Duration> {
        self.0
            .retain(|id, _| imports.iter().any(|(running, _)| running == id));
        imports
            .iter()
            .map(|(id, p)| {
                let seen = self.0.entry(*id).or_insert((p.answered, p.step, now));
                if (seen.0, seen.1) != (p.answered, p.step) {
                    *seen = (p.answered, p.step, now);
                }
                now.saturating_duration_since(seen.2)
            })
            .collect()
    }
}

/// CPU and memory of infinidysk's cgroup (the whole container under Docker), and of this
/// process alone in `process_memory`. Apart from `cgroup_swap_bytes`, `cgroup_<kind>_bytes`
/// are the kinds in the cgroup's `memory.stat`, none when this kernel does not report one.
/// They overlap, so never add them to each other or to the `memory_*` fields: `kernel`
/// includes `slab`, `slab` includes `slab_reclaimable`, `anon_thp` is part of `anon` and
/// `file` includes `shmem`.
#[derive(Clone, Copy, Serialize, ToSchema)]
struct Resources {
    /// Cores busy on average since the previous sample; none on the first.
    cpu_cores: Option<f64>,
    /// The CPU quota, else the CPUs this process may run on.
    cpu_limit_cores: f64,
    /// Memory in use apart from the kernel cache: the process, kernel and socket buffers.
    memory_process_bytes: u64,
    /// Part of `memory_process_bytes` held by the in-memory segment cache.
    memory_segment_cache_bytes: u64,
    /// Configured size of the in-memory segment cache; 0 when it is off.
    memory_segment_cache_limit_bytes: u64,
    /// Page cache and reclaimable slab (dentries, inodes); the kernel may free it under
    /// memory pressure, but it still counts toward the cgroup limit.
    memory_kernel_cache_bytes: u64,
    /// `memory.max`, or the host's memory when that is lower or unset.
    memory_limit_bytes: u64,
    /// Whether `memory_limit_bytes` is a cgroup limit rather than the host's memory.
    memory_limited: bool,
    /// Raw finite `memory.max` from the leaf cgroup, even when equal to or above host memory.
    #[serde(skip)]
    cgroup_memory_max_bytes: Option<u64>,
    /// Most pressured `(anon_bytes, limit_bytes)` pair across the leaf cgroup and any visible
    /// ancestor enforcing a finite `memory.max` below host memory.
    #[serde(skip)]
    cgroup_limit_pressure: Option<(u64, u64)>,
    /// Sum of the segment lengths the in-memory cache holds, not capped like
    /// `memory_segment_cache_bytes`. Logical bytes, not resident memory.
    segment_cache_logical_bytes: u64,
    /// Configured size of the in-memory segment cache, also while it is off.
    segment_cache_capacity_bytes: u64,
    cgroup_anon_bytes: Option<u64>,
    cgroup_file_bytes: Option<u64>,
    cgroup_kernel_bytes: Option<u64>,
    cgroup_sock_bytes: Option<u64>,
    cgroup_slab_bytes: Option<u64>,
    cgroup_slab_reclaimable_bytes: Option<u64>,
    cgroup_anon_thp_bytes: Option<u64>,
    cgroup_shmem_bytes: Option<u64>,
    /// `memory.swap.current`, read once a minute with `process_memory` (at its `at`); none
    /// without swap accounting. Swap in use shows what was swapped out at some point, not
    /// that anything waits on it now; `memory_pressure` shows stalls.
    cgroup_swap_bytes: Option<u64>,
    /// `memory.events`, read every sample; none when unreadable.
    memory_events: Option<MemoryEvents>,
    /// `memory.pressure` (PSI), read every sample; none when unreadable, or when this
    /// kernel has no PSI.
    memory_pressure: Option<MemoryPressure>,
    process_memory: ProcessMemory,
}

/// The cgroup's `memory.events`: cumulative counts since the cgroup was created, so
/// compare two samples. `high` and `max` count throttling and reclaim at those limits,
/// `oom_kill` processes killed. None for a key this kernel does not report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
struct MemoryEvents {
    low: Option<u64>,
    high: Option<u64>,
    max: Option<u64>,
    oom: Option<u64>,
    oom_kill: Option<u64>,
}

impl MemoryEvents {
    fn parse(text: &str) -> Self {
        Self {
            low: stat_field(text, "low"),
            high: stat_field(text, "high"),
            max: stat_field(text, "max"),
            oom: stat_field(text, "oom"),
            oom_kill: stat_field(text, "oom_kill"),
        }
    }
}

/// The cgroup's `memory.pressure` (pressure stall information).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, ToSchema)]
struct MemoryPressure {
    /// Some tasks stalled on memory: reclaim, swap-in, refaults.
    some: Option<Psi>,
    /// All non-idle tasks stalled on memory at once.
    full: Option<Psi>,
}

impl MemoryPressure {
    fn parse(text: &str) -> Self {
        let line = |kind: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(kind)?.strip_prefix(' '))
                .and_then(Psi::parse)
        };
        Self {
            some: line("some"),
            full: line("full"),
        }
    }
}

/// One pressure line: percent of wall time stalled, averaged by the kernel over 10, 60 and
/// 300 s, and `total_us` stalled since the cgroup was created (cumulative).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, ToSchema)]
struct Psi {
    avg10: f64,
    avg60: f64,
    avg300: f64,
    total_us: u64,
}

impl Psi {
    /// `avg10=0.00 avg60=0.00 avg300=0.00 total=0`.
    fn parse(fields: &str) -> Option<Self> {
        let field = |key: &str| {
            fields
                .split_whitespace()
                .find_map(|f| f.strip_prefix(key)?.strip_prefix('='))
        };
        Some(Self {
            avg10: field("avg10")?.parse().ok()?,
            avg60: field("avg60")?.parse().ok()?,
            avg300: field("avg300")?.parse().ok()?,
            total_us: field("total")?.parse().ok()?,
        })
    }
}

/// Memory evidence of one sample, for support packs.
#[derive(Clone, Copy, Serialize)]
struct ResourceSample {
    /// When it was sampled, Unix milliseconds.
    at: i64,
    /// `memory.current`: the process, the kernel for it, and page cache.
    memory_current_bytes: u64,
    memory_kernel_cache_bytes: u64,
    /// `memory.max`, or the host's memory when that is lower or unset.
    memory_limit_bytes: u64,
    memory_limited: bool,
    /// `memory.swap.current` as read at `swap_at` (once a minute), not at `at`.
    swap_bytes: Option<u64>,
    swap_at: i64,
    events: Option<MemoryEvents>,
    pressure: Option<MemoryPressure>,
}

/// The last 10 minutes of memory evidence.
#[derive(Serialize)]
pub struct ResourceHistory {
    sample_every_ms: u64,
    max_samples: usize,
    /// Why the newest sample had no resources; samples stop while this is set.
    unavailable: Option<String>,
    notes: &'static str,
    /// Oldest first.
    samples: Vec<ResourceSample>,
}

const RESOURCE_NOTES: &str = "memory.events counters and PSI total_us are cumulative since \
    the cgroup was created: compare samples. PSI avg10/avg60/avg300 are percentages the \
    kernel averages itself. Swap is read once a minute at swap_at. Swap in use does not show \
    that anything waits on memory now; only pressure does. null means the file was missing \
    or unreadable (no PSI in this kernel, or no swap accounting).";

impl ResourceSample {
    fn of(at: i64, r: &Resources) -> Self {
        Self {
            at,
            memory_current_bytes: r.memory_process_bytes + r.memory_kernel_cache_bytes,
            memory_kernel_cache_bytes: r.memory_kernel_cache_bytes,
            memory_limit_bytes: r.memory_limit_bytes,
            memory_limited: r.memory_limited,
            swap_bytes: r.cgroup_swap_bytes,
            swap_at: r.process_memory.at,
            events: r.memory_events,
            pressure: r.memory_pressure,
        }
    }
}

impl Resources {
    /// Fills in the in-memory segment cache fields from `cache`.
    fn set_segment_cache(&mut self, cache: &CacheStats) {
        self.memory_segment_cache_bytes = cache.memory_bytes.min(self.memory_process_bytes);
        self.memory_segment_cache_limit_bytes = if cache.memory_enabled {
            cache.memory_capacity
        } else {
            0
        };
        self.segment_cache_logical_bytes = cache.memory_bytes;
        self.segment_cache_capacity_bytes = cache.memory_capacity;
    }
}

/// This process alone, from `/proc/self/status` and `/proc/self/smaps_rollup` once a
/// minute; none for a line this kernel does not report.
#[derive(Clone, Copy, Default, Serialize, ToSchema)]
struct ProcessMemory {
    /// When it was read, Unix milliseconds.
    at: i64,
    /// Since the process last started; a restart from the UI resets it.
    uptime_ms: u64,
    /// `VmRSS`.
    rss_bytes: Option<u64>,
    /// `RssAnon`: the heap and other anonymous memory.
    rss_anon_bytes: Option<u64>,
    /// `RssFile`: mapped files such as the binary.
    rss_file_bytes: Option<u64>,
    /// `AnonHugePages` from `/proc/self/smaps_rollup`: anonymous memory backed by THP.
    anon_huge_pages_bytes: Option<u64>,
    /// `VmHWM`: the most `rss_bytes` has been since the process last started.
    rss_peak_bytes: Option<u64>,
    /// `VmSwap`.
    swap_bytes: Option<u64>,
    /// `Threads`.
    threads: Option<u32>,
}

/// Linux glibc allocator counters from `mallinfo2`, sampled on a blocking thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
struct AllocatorMemory {
    /// When it was read, Unix milliseconds.
    at: i64,
    /// Bytes allocated by the program across arenas and direct `mmap` blocks (`uordblks + hblkhd`).
    in_use_bytes: u64,
    /// Bytes glibc obtained from the OS for arenas (`arena`).
    arena_bytes: u64,
    /// Bytes held in active direct `mmap` blocks (`hblkhd`).
    mmapped_bytes: u64,
    /// Count of active direct `mmap` blocks (`hblks`).
    mmapped_blocks: u64,
    /// Free chunks in glibc arena bins and tops (`fordblks`). Includes pages already
    /// returned to the OS via `MADV_DONTNEED`, so it is not resident RSS.
    free_bytes: u64,
    /// Wall time spent inside `mallinfo2`, in milliseconds.
    sample_ms: u64,
}

/// Point-in-time memory breakdown for support packs (`status/memory.json`).
#[derive(Serialize)]
pub struct MemorySnapshot {
    at: i64,
    notes: &'static str,
    process_memory: Option<ProcessMemory>,
    allocator: Option<AllocatorMemory>,
    /// Signed difference `(rss_anon_bytes + swap_bytes) - allocator.in_use_bytes`.
    ///
    /// Positive values reflect resident anonymous memory beyond glibc's live allocations
    /// (unreturned arenas, thread stacks, THP inflation). Negative values occur when
    /// allocated buffers reserve virtual capacity whose pages have not been touched yet.
    anon_minus_in_use_bytes: Option<i64>,
    subsystems: SubsystemMemory,
    transparent_hugepage: Option<TransparentHugepage>,
    threads_by_name: Option<BTreeMap<String, usize>>,
    idle_trims: TrimSummary,
}

#[derive(Serialize)]
struct SubsystemMemory {
    decoding_articles_bytes: u64,
    article_budget_bytes: u64,
    article_budget_capacity_bytes: u64,
    segment_cache_enabled: bool,
    segment_cache_bytes: u64,
    segment_cache_capacity_bytes: u64,
    segment_cache_items: u64,
    vfs_meta_bytes: u64,
    vfs_meta_capacity_bytes: u64,
    vfs_meta_items: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct TransparentHugepage {
    enabled: Option<String>,
    defrag: Option<String>,
}

#[derive(Serialize)]
struct TrimSummary {
    supported: bool,
    total_runs: u64,
    total_released_bytes: u64,
    recent: Vec<TrimRecord>,
}

const MEMORY_SNAPSHOT_NOTES: &str = "allocator.in_use_bytes = mallinfo2 uordblks + hblkhd \
    (deduplicated live heap across arenas and active mmap regions). anon_minus_in_use_bytes is \
    the signed delta (rss_anon_bytes + swap_bytes) - allocator.in_use_bytes (omitted when either \
    input is unavailable); it does not, by itself, identify the cause because positive values mix \
    unreturned glibc heaps, thread stacks and THP inflation, while negative values occur when \
    allocated buffers reserve virtual capacity whose pages have not been touched yet. \
    allocator.free_bytes (fordblks) includes pages already returned to the kernel via \
    MADV_DONTNEED and does not measure resident RSS. subsystems.decoding_articles_bytes tracks \
    in-flight yEnc decode buffer capacity.";

#[derive(Clone, Serialize, ToSchema)]
struct LiveRead {
    id: u64,
    path: String,
    /// `fuse` or `webdav`.
    delivery: &'static str,
    client: String,
    opened_at: i64,
    size: u64,
    position: u64,
    served: u64,
    bps: u64,
    /// Stream wait of the first read that returned bytes. Excludes FUSE ordering and
    /// handle-lock waits and time before that read; not click-to-play time.
    first_byte_ms: Option<u64>,
    stalls: u64,
    stall_ms: u64,
    seeks: u64,
    traced: bool,
    /// Read-ahead budget this read holds.
    budget_bytes: u64,
    /// How long the reader has waited for data; none while it is not waiting.
    waiting_ms: Option<u64>,
    /// FUSE file handle, once the open replied.
    handle: Option<u64>,
    /// FUSE requests on this read not answered yet, oldest first.
    pending: Vec<LivePending>,
    /// The segment the reader is blocked on.
    head: Option<LiveHead>,
    /// Providers that delivered articles to this read, in the order they first did.
    /// Cache hits and fetches shared with another read are not counted.
    sources: Vec<LiveSource>,
    /// `usenet` or `torrent`.
    source: &'static str,
    /// The debrid account that serves a torrent file.
    hosted: Option<LiveHosted>,
}

#[derive(Clone, Copy, Serialize, ToSchema)]
struct LiveHosted {
    /// Its id in the settings.
    account: Uuid,
    /// `torbox` or `real_debrid`.
    service: &'static str,
}

#[derive(Clone, Serialize, ToSchema)]
struct LiveSource {
    /// Provider display name.
    name: String,
    articles: u64,
    bytes: u64,
    /// Bytes per second delivered since the last sample.
    bps: u64,
}

#[derive(Clone, Serialize, ToSchema)]
struct LiveFuse {
    read_ahead_kb: Option<u64>,
    /// Requests the kernel hands over at once; the rest wait in the kernel.
    max_background: Option<u32>,
    congestion_threshold: Option<u32>,
    /// Requests the kernel holds that are not answered yet.
    waiting: Option<u64>,
}

#[derive(Clone, Serialize, ToSchema)]
struct LivePending {
    /// FUSE request id, as in trace `request` events.
    request: u64,
    offset: u64,
    size: u32,
    /// Since the request reached the daemon.
    age_ms: u64,
    /// `order` (behind earlier reads of the handle), `handle_lock` or `read`.
    stage: &'static str,
    /// Time in `stage`.
    stage_ms: u64,
}

#[derive(Clone, Serialize, ToSchema)]
struct LiveHead {
    segment: u32,
    /// What its fetch waits on; none when it has no fetch of its own yet.
    stage: Option<&'static str>,
    /// Time in `stage`.
    stage_ms: Option<u64>,
    /// Provider key.
    provider: Option<String>,
    connection: Option<u32>,
    /// Waits on another read's fetch of the same article; the rest describes that fetch.
    joined: bool,
}

/// A provider connection with work on it.
#[derive(Clone, Serialize, ToSchema)]
struct LiveConnection {
    id: u32,
    /// `reply`, `transfer`, `bandwidth` or `draining`.
    phase: &'static str,
    phase_ms: u64,
    /// Since the last byte arrived; none before the first.
    since_byte_ms: Option<u64>,
    requests: usize,
}

#[derive(Clone, Serialize, ToSchema)]
struct LiveProvider {
    key: String,
    name: String,
    priority: u32,
    live: usize,
    busy: usize,
    /// Connections with at least one request on them; at most `max_connections`.
    active: usize,
    max_connections: usize,
    /// Cooldown left while the circuit breaker is open.
    open_for_ms: Option<u64>,
    bps: u64,
    /// Requests and requests that failed for the caller since the previous sample.
    requests: u64,
    failures: u64,
    /// Connections with work on them.
    connections: Vec<LiveConnection>,
    /// Connections being opened.
    connecting: usize,
}

/// How far back the overview looks.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, ToSchema)]
pub enum Window {
    #[serde(rename = "1h")]
    Hour,
    #[default]
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
    #[serde(rename = "all")]
    All,
}

impl Window {
    /// Span (none for all), row grain and bucket size; `all` sizes its buckets to the `kept`
    /// history.
    const fn shape(self, kept: i64) -> (Option<i64>, Grain, i64) {
        match self {
            Self::Hour => (Some(HOUR_MS), Grain::Minute, MINUTE_MS),
            Self::Day => (Some(DAY_MS), Grain::Minute, 15 * MINUTE_MS),
            Self::Week => (Some(7 * DAY_MS), Grain::Hour, 2 * HOUR_MS),
            Self::Month => (Some(30 * DAY_MS), Grain::Hour, 8 * HOUR_MS),
            Self::All if kept > DAILY_BARS * DAY_MS => (None, Grain::Hour, 7 * DAY_MS),
            Self::All => (None, Grain::Hour, DAY_MS),
        }
    }
}

#[derive(Serialize, ToSchema)]
pub struct Overview {
    window: Window,
    /// When this was built, Unix milliseconds: the last point's bucket has filled up to here.
    at: i64,
    bucket_ms: i64,
    points: Vec<Point>,
    totals: Totals,
    /// Since the metrics store was created.
    lifetime: Totals,
    providers: Vec<ProviderScore>,
    /// Provider traffic by who asked: `stream`, `queue` and `health`.
    workloads: Vec<WorkloadView>,
    rescues: Vec<RescueView>,
    /// Rescues in the window just before this one; none for `all`.
    previous_rescues: Option<u64>,
    /// Traffic of each debrid account. `points` have it by time, and nothing else here does.
    debrid: Vec<debrid::DebridTraffic>,
    records: RecordsView,
    catalogue: CatalogueView,
    /// Newest first.
    reads: Vec<RecentRead>,
    /// Files with the most bytes served in the window (at most 90 days), most first.
    top_reads: Vec<TopRead>,
    /// Reads in the window (at most 90 days) by program, most bytes first.
    apps: Vec<AppUsage>,
    /// Newest first.
    breaker_events: Vec<BreakerView>,
    writer_error: Option<String>,
}

/// Bytes and requests in one bucket starting at `ts`. `served`, `peak_bps`, `reads`, `stalls`
/// and `peak_download_bps` count the files of debrid accounts too. Everything else they did
/// is in `debrid` alone.
#[derive(Clone, Copy, Default, Serialize, ToSchema)]
struct Point {
    ts: i64,
    served: u64,
    fetched: u64,
    /// `fetched` by workload.
    stream_bytes: u64,
    queue_bytes: u64,
    health_bytes: u64,
    /// Fastest 2 s read rate in the bucket, bytes per second.
    peak_bps: u64,
    /// Fastest 2 s rate from providers in the bucket, bytes per second.
    peak_fetch_bps: u64,
    /// The same from providers and debrid services together.
    peak_download_bps: u64,
    /// Finished requests by workload, cancelled ones left out.
    stream: u64,
    queue: u64,
    health: u64,
    /// Requests that failed for the caller after every retry and fallback; missing
    /// articles not counted.
    errors: u64,
    /// Articles a provider did not have.
    missing: u64,
    rescues: u64,
    /// Finished reads and their stalls.
    reads: u64,
    stalls: u64,
    imports: u64,
    import_failures: u64,
    /// Health checks, any result.
    checks: u64,
    unhealthy: u64,
    cache_hits: u64,
    cache_misses: u64,
    debrid: debrid::DebridPoint,
}

/// One provider's bucket, aligned with [`Point`].
#[derive(Clone, Copy, Default, Serialize, ToSchema)]
struct ProviderPoint {
    requests: u64,
    bytes: u64,
    failures: u64,
    missing: u64,
    /// Circuit breaker openings.
    trips: u64,
}

#[derive(Default, Serialize, ToSchema)]
struct Mark {
    /// Unix milliseconds, start of the hour or UTC day.
    at: i64,
    bytes: u64,
}

/// Busiest kept hour and day by bytes from providers.
#[derive(Default, Serialize, ToSchema)]
struct RecordsView {
    busiest_hour: Option<Mark>,
    busiest_day: Option<Mark>,
    /// Oldest hour of history kept.
    since: Option<i64>,
}

#[derive(Default, Serialize, ToSchema)]
struct CatalogueView {
    files: u64,
    bytes: u64,
    largest: u64,
    added_7d: u64,
}

#[derive(Default, Serialize, ToSchema)]
struct Totals {
    served: u64,
    fetched: u64,
    /// Fastest 2 s rate from providers, bytes per second.
    peak_fetch_bps: u64,
    /// Finished requests, cancelled ones left out.
    requests: u64,
    retrieved: u64,
    missing: u64,
    failures: u64,
    reads: u64,
    /// Time files were open, summed over finished reads.
    read_ms: u64,
    stalls: u64,
    stall_ms: u64,
    seeks: u64,
    first_byte_ms_avg: Option<u64>,
    imports: u64,
    import_failures: u64,
    import_bytes: u64,
    /// Time spent importing, summed over completed and failed imports.
    import_ms: u64,
    /// Imports put back in the queue to try again.
    import_retries: u64,
    healthy: u64,
    unhealthy: u64,
    /// Checks that could not decide, for example when every provider failed.
    inconclusive: u64,
    repaired: u64,
    rescues: u64,
    trips: u64,
    cache_hits: u64,
    cache_misses: u64,
}

#[derive(Serialize, ToSchema)]
struct ProviderScore {
    key: String,
    /// The key when the provider is no longer configured.
    name: String,
    bytes: u64,
    /// Finished requests, cancelled ones left out.
    attempts: u64,
    missing: u64,
    /// Requests that failed for the caller, ending on this provider's error.
    failures: u64,
    /// Attempts that failed but were retried or sent to another provider.
    retried: u64,
    trips: u64,
    connect_failures: u64,
    /// Fastest 2 s rate, bytes per second.
    peak_bps: u64,
    /// Time spent receiving; `bytes` over this is the average rate while busy.
    active_ms: u64,
    /// Playback request latency percentiles, microseconds.
    p50_us: Option<u64>,
    p95_us: Option<u64>,
    p99_us: Option<u64>,
    /// Aligned with the overview's points.
    points: Vec<ProviderPoint>,
}

#[derive(Default, Serialize, ToSchema)]
struct WorkloadView {
    /// `stream`, `queue` or `health`.
    workload: &'static str,
    bytes: u64,
    /// Finished requests, cancelled ones left out.
    requests: u64,
    missing: u64,
    failures: u64,
    /// Request latency percentiles, microseconds.
    p50_us: Option<u64>,
    p95_us: Option<u64>,
}

#[derive(Serialize, ToSchema)]
struct RescueView {
    from: String,
    to: String,
    /// How the first provider's attempt ended.
    reason: String,
    count: u64,
}

#[derive(Serialize, ToSchema)]
pub struct RecentRead {
    /// None for reads recorded before items were.
    item_id: Option<Uuid>,
    opened_at: i64,
    closed_at: i64,
    path: String,
    delivery: String,
    client: String,
    size: i64,
    served: i64,
    first_byte_ms: Option<i64>,
    stalls: i64,
    stall_ms: i64,
    seeks: i64,
    /// `eof` when read to the end, else `closed`.
    end_reason: String,
}

#[derive(Serialize, ToSchema)]
struct TopRead {
    item_id: Uuid,
    /// Path of the newest read.
    path: String,
    reads: u64,
    served: u64,
    last_read_at: i64,
}

#[derive(Serialize, ToSchema)]
struct AppUsage {
    /// `fuse` or `webdav`.
    delivery: String,
    /// The process name, or the `WebDAV` user agent's first product without its
    /// version; empty when the process was hidden.
    app: String,
    reads: u64,
    served: u64,
    /// Time files were open, summed over reads.
    open_ms: u64,
}

#[derive(Serialize, ToSchema)]
struct BreakerView {
    at: i64,
    /// The provider's key; none on outages stored before keys were.
    provider_key: Option<String>,
    /// Display name when it opened.
    provider: String,
    /// How long it stayed open; up to now while it still is.
    open_ms: i64,
}

/// A provider's open breaker, since `at`.
#[derive(Clone)]
struct Outage {
    at: i64,
    name: String,
}

/// Starts outages for providers in `now_open` (key, name) and ends the rest at `at`.
fn track_outages<'a>(
    open: &mut HashMap<String, Outage>,
    now_open: impl IntoIterator<Item = (&'a str, &'a str)>,
    at: i64,
) -> Vec<BreakerEvent> {
    let now_open: HashSet<&str> = now_open
        .into_iter()
        .map(|(key, name)| {
            open.entry(key.to_owned()).or_insert_with(|| Outage {
                at,
                name: name.to_owned(),
            });
            key
        })
        .collect();
    let mut ended = Vec::new();
    open.retain(|key, o| {
        let still = now_open.contains(key.as_str());
        if !still {
            ended.push(o.event(key, at));
        }
        still
    });
    ended
}

impl Outage {
    fn event(&self, key: &str, now: i64) -> BreakerEvent {
        BreakerEvent {
            at: self.at,
            provider_key: Some(key.to_owned()),
            provider: self.name.clone(),
            open_ms: (now - self.at).max(0),
        }
    }
}

impl Metrics {
    /// Metrics with history in the store at `path`, opened by [`run`](Self::run).
    pub(crate) fn new(path: &Path, sources: Sources, unread: Arc<Unread>) -> Self {
        Self {
            unread,
            sources,
            path: path.to_path_buf(),
            store: OnceLock::new(),
            store_sync: tokio::sync::RwLock::new(()),
            cgroup: Cgroup::find(),
            state: Mutex::default(),
            live: watch::channel(Arc::default()).0,
            probe: Arc::default(),
        }
    }

    /// Opens the store; without it only live numbers work. Its integrity check reads the
    /// whole file, so this runs in the metrics task rather than holding up startup.
    async fn open(&self) {
        let path = &self.path;
        match Store::open(path).await {
            Ok(store) => {
                if store.recreated() {
                    warn!(path = %path.display(), reason = "the file was corrupt",
                        "started a new metrics store; the old file was kept as .unreadable");
                }
                // Only `run` sets it, once.
                let _ = self.store.set(store);
            }
            Err(error) => {
                let reason = match &error {
                    infinidysk_db::Error::Migrate(e) => format!(
                        "its schema does not match this version ({e}); the file was left as \
                         is, move it away to start a new store"
                    ),
                    error => error.to_string(),
                };
                warn!(path = %path.display(), reason = %reason,
                    "metrics history is off; live numbers still work");
                self.state().error = Some(format!(
                    "The metrics store at {} could not be opened: {reason}",
                    path.display()
                ));
            }
        }
    }

    pub fn live(&self) -> Arc<LiveView> {
        Arc::clone(&self.live.borrow())
    }

    /// The history store, once [`run`](Self::run) opened it.
    pub fn store(&self) -> Option<&Store> {
        self.store.get()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<LiveView>> {
        self.live.subscribe()
    }

    /// Memory evidence of the last 10 minutes, for support packs.
    pub fn resource_history(&self) -> ResourceHistory {
        let state = self.state();
        ResourceHistory {
            sample_every_ms: u64::try_from(SAMPLE_EVERY.as_millis()).unwrap_or(u64::MAX),
            max_samples: RESOURCE_SAMPLES,
            unavailable: state.resources_unavailable.clone(),
            notes: RESOURCE_NOTES,
            samples: state.resources.iter().copied().collect(),
        }
    }

    /// Tokio runtime load of the last 10 minutes, for support packs.
    pub(crate) fn runtime_history(&self) -> runtime::RuntimeHistory {
        self.state().runtime.history()
    }

    /// Fresh process, allocator, THP and thread-name snapshot for support packs.
    pub async fn memory_snapshot(&self) -> MemorySnapshot {
        let now = Instant::now();
        let (process_memory, allocator, transparent_hugepage, threads_by_name) =
            tokio::task::spawn_blocking(move || {
                let slow = read_slow(
                    None,
                    Path::new("/proc/self/status"),
                    Path::new("/proc/self/smaps_rollup"),
                    now,
                    infinidysk_allocator::SUPPORTED,
                );
                let proc_mem = slow.process_readable.then_some(slow.process);
                let thp =
                    read_transparent_hugepage(Path::new("/sys/kernel/mm/transparent_hugepage"));
                let threads = read_thread_counts(Path::new("/proc/self/task"));
                (proc_mem, slow.allocator, thp, threads)
            })
            .await
            .unwrap_or((None, None, None, None));

        let anon_minus_in_use_bytes = process_memory
            .zip(allocator)
            .and_then(|(p, a)| anon_minus_in_use_bytes(p, a));

        let budget = self.sources.vfs.budget();
        let article_cap = budget.capacity() as u64;
        let cache = self.sources.cache.stats();
        let vfs_meta = self.sources.vfs.meta_cache_stats();
        let idle_trims = {
            let state = self.state();
            TrimSummary {
                supported: infinidysk_allocator::SUPPORTED,
                total_runs: state.trim_count,
                total_released_bytes: state.trim_released_bytes,
                recent: state.trims.iter().copied().collect(),
            }
        };

        MemorySnapshot {
            at: now_ms(),
            notes: MEMORY_SNAPSHOT_NOTES,
            process_memory,
            allocator,
            anon_minus_in_use_bytes,
            subsystems: SubsystemMemory {
                decoding_articles_bytes: infinidysk_nntp::decoding_article_bytes(),
                article_budget_bytes: budget.held() as u64,
                article_budget_capacity_bytes: article_cap,
                segment_cache_enabled: cache.memory_enabled,
                segment_cache_bytes: cache.memory_bytes,
                segment_cache_capacity_bytes: cache.memory_capacity,
                segment_cache_items: cache.memory_items,
                vfs_meta_bytes: vfs_meta.bytes,
                vfs_meta_capacity_bytes: vfs_meta.capacity,
                vfs_meta_items: vfs_meta.items,
            },
            transparent_hugepage,
            threads_by_name,
            idle_trims,
        }
    }

    async fn refresh_slow(&self, now: Instant) {
        let swap = self
            .cgroup
            .as_ref()
            .ok()
            .map(|c| c.dir.join("memory.swap.current"));
        refresh_slow_slot(
            &self.state,
            SlowPaths {
                swap,
                status: PathBuf::from("/proc/self/status"),
                smaps_rollup: PathBuf::from("/proc/self/smaps_rollup"),
            },
            now,
            infinidysk_allocator::SUPPORTED,
        )
        .await;
    }

    fn record_trim(&self, record: TrimRecord) {
        let mut state = self.state();
        state.trim_count = state.trim_count.saturating_add(1);
        if let Some(drop_bytes) = record.rss_drop_bytes {
            state.trim_released_bytes = state.trim_released_bytes.saturating_add(drop_bytes);
        }
        if state.trims.len() == MAX_TRIM_HISTORY {
            state.trims.pop_front();
        }
        state.trims.push_back(record);
    }

    /// Opens the store, then samples every 2 s and writes each finished minute until
    /// `cancel`, then writes the rest and closes the store.
    pub async fn run(&self, cancel: CancellationToken) {
        // First, so startup is covered; it ends with `run`.
        let probe = Arc::clone(&self.probe);
        let _probe = AbortOnDropHandle::new(tokio::spawn({
            let cancel = cancel.clone();
            async move { probe.run(cancel).await }
        }));
        self.open().await;
        let mut tick = tokio::time::interval(SAMPLE_EVERY);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut minute = now_ms() / MINUTE_MS;
        self.state().pending_minute = minute * MINUTE_MS;
        let mut pruned = None;
        let mut idle_trim = infinidysk_allocator::SUPPORTED.then(IdleTrim::default);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = tick.tick() => {}
            }
            self.refresh_slow(Instant::now()).await;
            // After a stall this task can run before the probe: their timers fired in one
            // turn with this one first, or this task was already queued behind the task
            // that stalled. The yield lets Tokio run the probe first, and in the second
            // case publish busy time, so this sample holds the lag and the busy time of
            // that stall. A stall can also start while this task waits to run again; when
            // that wait took one probe period (250 ms) or longer, it yields once more.
            // Not certain: a shorter stall in the first wait, a stall in the second wait,
            // or the multi-thread scheduler can still put the lag in the next sample.
            let yielded = Instant::now();
            tokio::task::yield_now().await;
            if yielded.elapsed() >= runtime::PROBE_EVERY {
                tokio::task::yield_now().await;
            }
            if let Some(sampled_at) = self.sample(idle_trim.as_mut()) {
                match idle_trim::release(
                    sampled_at,
                    cancel.clone(),
                    idle_trim::TRIM_OVERHEAD_THRESHOLD,
                )
                .await
                {
                    ReleaseOutcome::Trimmed(record) => {
                        self.record_trim(record);
                        if let Some(idle) = &mut idle_trim {
                            idle.mark_trimmed(Instant::now());
                        }
                    }
                    ReleaseOutcome::SkippedBelowThreshold => {}
                    ReleaseOutcome::Aborted => {
                        if let Some(idle) = &mut idle_trim {
                            idle.rearm();
                        }
                    }
                }
            }
            let now = now_ms();
            if now / MINUTE_MS == minute {
                continue;
            }
            self.write(minute * MINUTE_MS).await;
            minute = now / MINUTE_MS;
            self.state().pending_minute = minute * MINUTE_MS;
            if pruned != Some(now / HOUR_MS) {
                let first = pruned.is_none();
                pruned = Some(now / HOUR_MS);
                if let Some(store) = self.store.get() {
                    {
                        let _sync = self.store_sync.write().await;
                        match store.prune(now).await {
                            Ok(()) => self.state().invalidate_server_stats_cache(),
                            Err(error) => warn!(reason = %error, "could not prune old metrics"),
                        }
                    }
                    if (first || (now / HOUR_MS) % OPTIMIZE_HOURS == 0)
                        && let Err(error) = store.optimize().await
                    {
                        warn!(reason = %error, "could not refresh metrics statistics");
                    }
                }
            }
        }
        let _ = self.sample(None);
        self.end_outages();
        self.write(minute * MINUTE_MS).await;
        if let Some(store) = self.store.get() {
            store.close().await;
        }
    }

    /// Saves the outages still open as ending now, so a shutdown keeps them.
    fn end_outages(&self) {
        let mut state = self.state();
        let ended = track_outages(&mut state.open, [], now_ms());
        state.pending.events.extend(ended);
    }

    fn state(&self) -> MutexGuard<'_, Sampled> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counters since start, keyed like the store.
    fn totals(&self, providers: &[ProviderStats]) -> HashMap<String, u64> {
        let mut t = HashMap::new();
        let sessions = self.sources.vfs.sessions();
        for d in Delivery::ALL {
            t.insert(format!("served.{}", d.label()), sessions.served(d));
        }
        for p in providers {
            for (w, s) in Workload::ALL.iter().zip(&p.workloads) {
                let base = format!("p.{}.{}", p.key, w.label());
                t.insert(format!("{base}.bytes"), s.bytes);
                t.insert(format!("{base}.failed"), s.failed);
                for (o, n) in Outcome::ALL.iter().zip(s.attempts) {
                    t.insert(format!("{base}.{}", o.label()), n);
                }
                for (i, n) in s.latency.iter().enumerate() {
                    t.insert(format!("{base}.lat.{i}"), *n);
                }
            }
            t.insert(format!("p.{}.connect_failures", p.key), p.connect_failures);
            t.insert(format!("p.{}.trips", p.key), p.trips);
        }
        let keys: HashMap<u16, &str> = providers.iter().map(|p| (p.id, p.key.as_str())).collect();
        for r in self.sources.client.rescues() {
            if let (Some(from), Some(to)) = (keys.get(&r.from), keys.get(&r.to)) {
                *t.entry(format!("rescue.{from}.{to}.{}", r.reason.label()))
                    .or_default() += r.count;
            }
        }
        let c = self.sources.cache.stats();
        let q = self.sources.queue.stats();
        let h = self.sources.health.stats();
        let (torrents, checks) = (self.sources.torrents.stats(), self.sources.checks.stats());
        for (key, value) in [
            ("cache.memory_hits", c.memory_hits),
            ("cache.disk_hits", c.disk_hits),
            ("cache.joined", c.joined),
            ("cache.misses", c.misses),
            ("cache.bytes_served", c.bytes_served),
            ("queue.completed", q.completed),
            ("queue.failed", q.failed),
            ("queue.retried", q.retried),
            ("queue.bytes", q.bytes),
            ("queue.import_ms", q.import_ms),
            ("health.healthy", h.healthy),
            ("health.unhealthy", h.unhealthy),
            ("health.inconclusive", h.inconclusive),
            ("health.repaired", h.repaired),
            ("torrents.completed", torrents.completed),
            ("torrents.failed", torrents.failed),
            ("torrents.bytes", torrents.bytes),
            ("hosted.healthy", checks.healthy),
            ("hosted.unhealthy", checks.unhealthy),
            ("hosted.inconclusive", checks.inconclusive),
        ] {
            t.insert(key.to_owned(), value);
        }
        debrid::count(&mut t, &self.sources.debrid);
        t
    }

    fn sample(&self, idle_trim: Option<&mut IdleTrim>) -> Option<Instant> {
        let now = Instant::now();
        let at = now_ms();
        let providers = self.sources.client.stats();
        let totals = self.totals(&providers);
        let sessions = self.sources.vfs.sessions();
        let ended = self.unread.take_ended(sessions, at);
        let open = sessions.open();
        let resources = self
            .cgroup
            .as_ref()
            .map_err(String::clone)
            .and_then(Cgroup::read);
        let runtime = runtime::read();

        let mut guard = self.state();
        let state = &mut *guard;
        state
            .alerts
            .sample(&providers, now, &self.sources.notifications);
        let slow = state.slow;
        let elapsed_ms = state.last_at.map_or(0, |then| {
            u64::try_from((now - then).as_millis()).unwrap_or(u64::MAX)
        });
        state.last_at = Some(now);
        let (resources, resources_unavailable) = match resources {
            Ok((usec, mut r)) => {
                r.cpu_cores = state.cpu.replace((now, usec)).and_then(|(then, prev)| {
                    let wall = (now - then).as_secs_f64();
                    let busy = u32::try_from(usec.saturating_sub(prev)).unwrap_or(u32::MAX);
                    (wall > 0.0).then(|| f64::from(busy) / 1e6 / wall)
                });
                r.set_segment_cache(&self.sources.cache.stats());
                if let Some(slow) = slow {
                    r.cgroup_swap_bytes = slow.cgroup_swap_bytes;
                    r.process_memory = slow.process;
                }
                if state.resources.len() == RESOURCE_SAMPLES {
                    state.resources.pop_front();
                }
                state.resources.push_back(ResourceSample::of(at, &r));
                state.resources_unavailable = None;
                if let Some((anon_bytes, limit_bytes)) =
                    check_anon_pressure(&r, &mut state.last_anon_pressure_warn, now)
                {
                    warn!(
                        anon_mb = anon_bytes / 1_000_000,
                        limit_mb = limit_bytes / 1_000_000,
                        reason = "container anonymous memory exceeded 85% of memory.max",
                        "container memory pressure is high; lower read-ahead or memory cache settings or raise the container memory limit"
                    );
                }
                (Some(r), None)
            }
            Err(reason) => {
                state.cpu = None;
                state.resources_unavailable = Some(reason.clone());
                (None, Some(reason))
            }
        };
        let rate = |bytes: u64| {
            bytes
                .saturating_mul(1000)
                .checked_div(elapsed_ms)
                .unwrap_or(0)
        };

        let mut deltas = HashMap::new();
        for (key, &value) in &totals {
            let prev = state.last.get(key).copied().unwrap_or(0);
            // A counter that went down restarted (providers were replaced).
            let delta = value.checked_sub(prev).unwrap_or(value);
            if delta > 0 {
                state.pending.add(key, delta);
                deltas.insert(key.as_str(), delta);
            }
        }
        let get = |key: &str| deltas.get(key).copied().unwrap_or(0);

        let read_bps = rate(
            Delivery::ALL
                .iter()
                .map(|d| get(&format!("served.{}", d.label())))
                .sum(),
        );
        let mut fetched = 0;
        let mut open_now = Vec::new();
        let mut live_providers = Vec::with_capacity(providers.len());
        for p in &providers {
            let (mut bytes, mut requests, mut failures) = (0, 0, 0);
            for w in Workload::ALL {
                let base = format!("p.{}.{}", p.key, w.label());
                bytes += get(&format!("{base}.bytes"));
                failures += get(&format!("{base}.failed"));
                for o in Outcome::ALL {
                    requests += get(&format!("{base}.{}", o.label()));
                }
            }
            fetched += bytes;
            if bytes > 0 {
                state
                    .pending
                    .add(&format!("p.{}.active_ms", p.key), elapsed_ms);
                state
                    .pending
                    .add(&format!("peak.p.{}.bps", p.key), rate(bytes));
            }
            if p.open_for.is_some() {
                open_now.push((p.key.as_str(), p.name.as_str()));
            }
            live_providers.push(LiveProvider {
                key: p.key.clone(),
                name: p.name.clone(),
                priority: p.priority,
                live: p.live,
                busy: p.busy,
                active: p.active,
                max_connections: p.max_connections,
                open_for_ms: p
                    .open_for
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                bps: rate(bytes),
                requests,
                failures,
                connections: p
                    .connections
                    .iter()
                    .filter(|c| c.phase != Phase::Idle)
                    .map(|c| LiveConnection {
                        id: c.id,
                        phase: c.phase.label(),
                        phase_ms: ms(c.elapsed),
                        since_byte_ms: c.since_byte.map(ms),
                        requests: c.requests,
                    })
                    .collect(),
                connecting: p.connecting,
            });
        }
        for ended in track_outages(&mut state.open, open_now, at) {
            if state.pending.events.len() < MAX_PENDING {
                state.pending.events.push(ended);
            }
        }

        for s in &ended {
            let r = record(s);
            let pending = &mut state.pending;
            pending.add("reads.ended", 1);
            pending.add(
                "reads.open_ms",
                (r.closed_at - r.opened_at).max(0).cast_unsigned(),
            );
            pending.add("reads.stalls", r.stalls.cast_unsigned());
            pending.add("reads.stall_ms", r.stall_ms.cast_unsigned());
            pending.add("reads.seeks", r.seeks.cast_unsigned());
            if let Some(ms) = r.first_byte_ms {
                pending.add("reads.first_byte_ms", ms.cast_unsigned());
                pending.add("reads.first_bytes", 1);
            }
            if pending.sessions.len() < MAX_PENDING {
                pending.sessions.push(r);
            }
        }

        let mut served = HashMap::with_capacity(open.len());
        let mut supplied = HashMap::new();
        let names = self.sources.client.provider_names();
        let provider_key: HashMap<u16, &str> =
            providers.iter().map(|p| (p.id, p.key.as_str())).collect();
        let reads: Vec<LiveRead> = open
            .iter()
            .map(|s| {
                let now_served = s.served();
                let previous = state.served.get(&s.id).copied();
                let bps = previous.map_or(0, |prev| rate(now_served.saturating_sub(prev)));
                self.unread
                    .note_open(s.item, s.size, previous.unwrap_or(0), now_served, at);
                served.insert(s.id, now_served);
                let (stalls, stall) = s.stalls();
                LiveRead {
                    id: s.id,
                    path: s.path.clone(),
                    delivery: s.delivery.label(),
                    client: s.client.clone(),
                    opened_at: unix_ms(s.opened_at),
                    size: s.size,
                    position: s.pos(),
                    served: now_served,
                    bps,
                    first_byte_ms: s
                        .first_byte()
                        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                    stalls,
                    stall_ms: u64::try_from(stall.as_millis()).unwrap_or(u64::MAX),
                    seeks: s.seeks(),
                    traced: s.trace.is_some(),
                    budget_bytes: s.watch().budget(),
                    waiting_ms: s.waiting().map(ms),
                    handle: s.handle(),
                    pending: s
                        .requests()
                        .into_iter()
                        .map(|r| LivePending {
                            request: r.request,
                            offset: r.offset,
                            size: r.size,
                            age_ms: ms(r.age),
                            stage: r.stage.label(),
                            stage_ms: ms(r.stage_age),
                        })
                        .collect(),
                    head: s.watch().head().map(|(segment, wait)| LiveHead {
                        segment,
                        stage: wait.map(|w| w.stage.label()),
                        stage_ms: wait.map(|w| ms(w.elapsed)),
                        provider: wait
                            .and_then(|w| w.provider)
                            .and_then(|p| provider_key.get(&p))
                            .map(|k| (*k).to_owned()),
                        connection: wait.and_then(|w| w.connection),
                        joined: wait.is_some_and(|w| w.joined),
                    }),
                    sources: s
                        .watch()
                        .supplied()
                        .into_iter()
                        .map(|p| {
                            let key = (s.id, p.provider);
                            let bps = state
                                .supplied
                                .get(&key)
                                .map_or(0, |&prev| rate(p.bytes.saturating_sub(prev)));
                            supplied.insert(key, p.bytes);
                            LiveSource {
                                name: names
                                    .get(usize::from(p.provider))
                                    .cloned()
                                    .unwrap_or_default(),
                                articles: p.articles,
                                bytes: p.bytes,
                                bps,
                            }
                        })
                        .collect(),
                    source: if s.hosted.is_some() {
                        "torrent"
                    } else {
                        "usenet"
                    },
                    hosted: s.hosted.map(|h| LiveHosted {
                        account: h.account,
                        service: h.service.as_str(),
                    }),
                }
            })
            .collect();
        state.served = served;
        state.supplied = supplied;
        state.pending.add("peak.read_bps", read_bps);
        state.pending.add("peak.fetch_bps", rate(fetched));
        let (debrid_bytes, debrid_failures) = debrid::received(&deltas);
        if debrid_bytes > 0 {
            let all = rate(fetched.saturating_add(debrid_bytes));
            state.pending.add("peak.download_bps", all);
        }
        state.pending.add("peak.reads", open.len() as u64);
        let (requests, failures) = live_providers
            .iter()
            .fold((0, 0), |(r, f), p| (r + p.requests, f + p.failures));
        let read_bytes = Delivery::ALL
            .iter()
            .map(|d| get(&format!("served.{}", d.label())))
            .sum();
        // Only playback, import and cache traffic count as foreground work; routine
        // background health checks must not starve idle memory trimming.
        let interval_work = idle_trim.is_some() && deltas.keys().any(|k| is_foreground_work_key(k));
        state.last = totals;
        if state.minute.len() == SAMPLES_PER_MINUTE {
            state.minute.pop_front();
        }
        state.minute.push_back(Added {
            requests,
            failures,
            read_bytes,
            debrid_bytes,
            debrid_failures,
        });
        let minute = state.minute.iter().fold(Added::default(), |sum, m| Added {
            requests: sum.requests + m.requests,
            failures: sum.failures + m.failures,
            read_bytes: sum.read_bytes + m.read_bytes,
            debrid_bytes: sum.debrid_bytes + m.debrid_bytes,
            debrid_failures: sum.debrid_failures + m.debrid_failures,
        });
        let budget = self.sources.vfs.budget();
        let article_cap = budget.capacity() as u64;
        let budget_waiters = budget.waiters();
        let fuse = self.sources.mount.borrow().as_ref().ok().map(|k| LiveFuse {
            read_ahead_kb: k.read_ahead_kb,
            max_background: k.max_background,
            congestion_threshold: k.congestion_threshold,
            waiting: k.waiting(),
        });
        let runtime = runtime.map(|r| state.runtime.sample(&r, self.probe.take_max(), at, now));
        // Any read of this sample counts, open or ended since the last one: a player may
        // give up on a stalled read, and a read that opened just before the stall must not
        // be missed. So a read that opened just after the stall counts too.
        if let Some(r) = &runtime
            && state.runtime.overloaded(r, reads.len() + ended.len(), now)
        {
            warn!(
                scheduler_lag_ms = r.scheduler_lag_max_ms,
                workers = r.workers,
                workers_busy_percent = r.workers_busy_percent,
                global_queue_depth = r.global_queue_depth,
                alive_tasks = r.alive_tasks,
                open_reads = reads.len(),
                ended_reads = ended.len(),
                reason = "a timer ran 1 s or more late",
                "the server could not run ready work on time; playback may stutter. The cause \
                 can be CPU overload or throttling, memory pressure, or a task that blocked \
                 the runtime thread"
            );
        }
        watch_stalls(
            state,
            &reads,
            &live_providers,
            fuse.as_ref(),
            budget_waiters,
            runtime.as_ref(),
            now,
        );
        let (maintenance, maintenance_started) = self
            .sources
            .maintenance
            .sample(&mut state.maintenance_generation);
        let imports = self.sources.queue.progress();
        let waiting = self.sources.queue.waiting_for_slot();
        let idle = state.import_idle.sample(&imports, now);
        let millis = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let view = LiveView {
            at,
            read_bps,
            fetch_bps: rate(fetched),
            requests_minute: minute.requests,
            failures_minute: minute.failures,
            read_minute: minute.read_bytes,
            debrid_bps: rate(debrid_bytes),
            debrid_minute: minute.debrid_bytes,
            debrid_failures_minute: minute.debrid_failures,
            article_bytes: budget.held() as u64,
            article_cap,
            decoding_article_bytes: infinidysk_nntp::decoding_article_bytes(),
            vfs_meta_bytes: self.sources.vfs.meta_cache_stats().bytes,
            budget_waiters,
            fuse,
            reads,
            imports: imports
                .into_iter()
                .zip(idle)
                .map(|((id, p), idle)| LiveImport {
                    id: id.0,
                    percent: p.percent,
                    step: p.step.label(),
                    eta_ms: p.eta.map(millis),
                    idle_ms: millis(idle),
                    waiting: waiting.contains(&id),
                })
                .collect(),
            maintenance,
            providers: live_providers,
            permits_free: self.sources.client.free_permits(),
            resources,
            resources_unavailable,
            process_memory: slow.filter(|s| s.process_readable).map(|s| s.process),
            allocator_memory: slow.and_then(|s| s.allocator),
            writer_error: state.error.clone(),
        };
        drop(guard);
        let trim_due = idle_trim.is_some_and(|idle| {
            let busy = interval_work
                || maintenance_started
                || !view.reads.is_empty()
                || !view.imports.is_empty()
                || view.maintenance.is_some()
                || view.article_bytes != 0
                || view.budget_waiters != 0
                // Routine health check decodes do not reset the quiet timer.
                || infinidysk_nntp::decoding_foreground_article_bytes() != 0;
            let overhead_high = slow
                .and_then(slow_allocator_overhead)
                .is_some_and(|bytes| bytes >= idle_trim::TRIM_OVERHEAD_THRESHOLD);
            idle.sample(now, busy, overhead_high)
        });
        self.live.send_replace(Arc::new(view));
        trim_due.then_some(now)
    }

    /// Writes what is pending as the minute starting at `minute_ms`; on failure keeps it
    /// for the next try.
    async fn write(&self, minute_ms: i64) {
        let _sync = self.store_sync.write().await;
        let has_store = self.store.get().is_some();
        let (pending, mut events) = {
            let mut state = self.state();
            let now = now_ms();
            // Open outages are saved too, so a crash keeps them up to the last write.
            let open: Vec<BreakerEvent> = state
                .open
                .iter()
                .map(|(key, o)| o.event(key, now))
                .collect();
            let pending = std::mem::take(&mut state.pending);
            if has_store && !pending.counters.is_empty() {
                state.flushing = Some((minute_ms, pending.counters.clone()));
            }
            drop(state);
            (pending, open)
        };
        // A cancelled write must stop exposing its counters to server_stats readers.
        let clear_flushing = DropGuard::new(self, |metrics| metrics.state().flushing = None);
        let Some(store) = self.store.get() else {
            return;
        };
        if pending.is_empty() && events.is_empty() {
            return;
        }
        let counters: Vec<_> = pending
            .counters
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        events.extend(pending.events.iter().cloned());
        let written = store
            .write(minute_ms, &counters, &pending.sessions, &events)
            .await;
        let mut state = self.state();
        state.flushing = None;
        DropGuard::dismiss(clear_flushing);
        match written {
            Ok(()) => {
                state.invalidate_server_stats_cache();
                if state.error.take().is_some() {
                    info!("metrics history is being saved again");
                }
            }
            Err(error) => {
                if state.error.is_none() {
                    warn!(reason = %error,
                        "could not save metrics history; keeping it in memory and retrying");
                }
                state.error = Some(format!("Metrics history could not be saved: {error}"));
                let newer = std::mem::replace(&mut state.pending, pending);
                state.pending.merge(newer);
            }
        }
    }

    pub async fn overview(&self, window: Window) -> Result<Overview, infinidysk_db::Error> {
        let now = now_ms();
        let records = match self.store.get() {
            Some(store) => store.records().await?,
            None => Records::default(),
        };
        let kept = records.first_hour.map_or(0, |first| now - first);
        let (span, grain, bucket) = window.shape(kept);
        let since = span.map_or(0, |span| {
            let since = now - span;
            since - since.rem_euclid(bucket)
        });
        let (rows, lifetime, stored_reads, top, usage, events, previous_rescues) =
            match self.store.get() {
                Some(store) => (
                    store.series(grain, since, bucket).await?,
                    store.lifetime().await?,
                    store.sessions(RECENT_READS).await?,
                    store.top_items(since, TOP_READS).await?,
                    store.usage(since).await?,
                    store.breaker_events(since).await?,
                    match span {
                        Some(span) => Some(store.sum(grain, since - span, since, "rescue.").await?),
                        None => None,
                    },
                ),
                None => Default::default(),
            };
        let catalogue = self.sources.vfs.db().catalogue(now - 7 * DAY_MS).await?;
        let (pending, error, at, pending_minute, open) = {
            let state = self.state();
            (
                state.pending.clone(),
                state.error.clone(),
                now_ms(),
                state.pending_minute,
                state.open.clone(),
            )
        };

        let current = at - at.rem_euclid(bucket);
        let mut points = BTreeMap::new();
        let mut sparks: HashMap<&str, BTreeMap<i64, ProviderPoint>> = HashMap::new();
        let mut sums = HashMap::new();
        let unwritten_at = pending_minute - pending_minute.rem_euclid(bucket);
        let unwritten = pending.counters.iter().map(|(k, v)| (unwritten_at, k, *v));
        for (ts, key, value) in rows.iter().map(|(t, k, v)| (*t, k, *v)).chain(unwritten) {
            tally(points.entry(ts).or_default(), key, value);
            if let Some((provider, field)) = provider_field(key) {
                let spark = sparks.entry(provider).or_default().entry(ts).or_default();
                match field {
                    Field::Bytes(_) => spark.bytes += value,
                    Field::Attempt(_, Outcome::Cancelled) => {}
                    Field::Attempt(_, outcome) => {
                        spark.requests += value;
                        if outcome == Outcome::NotFound {
                            spark.missing += value;
                        }
                    }
                    Field::Failed(_) => spark.failures += value,
                    Field::Trips => spark.trips += value,
                    _ => {}
                }
            }
            merge(&mut sums, key, value);
        }
        let first = points.keys().next().copied().unwrap_or(current);
        let start = if span.is_some() { since } else { first };
        let stamps: Vec<i64> = (start..=current)
            .step_by(usize::try_from(bucket).unwrap_or(usize::MAX))
            .collect();
        let points = stamps
            .iter()
            .map(|&ts| Point {
                ts,
                ..points.get(&ts).copied().unwrap_or_default()
            })
            .collect();
        let name = name_of(&self.sources.client);
        let mut providers = scores(&sums, &name);
        for p in &mut providers {
            let spark = sparks.get(p.key.as_str());
            p.points = stamps
                .iter()
                .map(|ts| spark.and_then(|s| s.get(ts)).copied().unwrap_or_default())
                .collect();
        }

        let mut lifetime: HashMap<String, u64> = lifetime.into_iter().collect();
        for (key, value) in &pending.counters {
            merge(&mut lifetime, key, *value);
        }

        let mut reads: Vec<RecentRead> = pending
            .sessions
            .iter()
            .rev()
            .chain(&stored_reads)
            .take(RECENT_READS as usize)
            .map(recent_read)
            .collect();
        reads.sort_by_key(|r| std::cmp::Reverse(r.closed_at));
        let ongoing: Vec<BreakerEvent> = open.iter().map(|(key, o)| o.event(key, at)).collect();
        let mut seen = HashSet::new();
        let mut breaker_events: Vec<BreakerView> = pending
            .events
            .iter()
            .rev()
            .chain(&ongoing)
            .chain(&events)
            // The store holds open outages as of the last write; the copy in memory is newer.
            .filter(|e| e.provider_key.is_none() || seen.insert((e.provider_key.clone(), e.at)))
            .map(|e| BreakerView {
                at: e.at,
                provider_key: e.provider_key.clone(),
                provider: e.provider.clone(),
                open_ms: e.open_ms,
            })
            .collect();
        breaker_events.sort_by_key(|e| std::cmp::Reverse(e.at));

        Ok(Overview {
            window,
            at,
            bucket_ms: bucket,
            points,
            totals: totals(&sums),
            lifetime: totals(&lifetime),
            providers,
            workloads: workloads(&sums),
            rescues: rescues(&sums, &name),
            previous_rescues,
            debrid: debrid::traffic(&sums),
            records: RecordsView {
                busiest_hour: records.busiest_hour.map(|(at, bytes)| Mark { at, bytes }),
                busiest_day: records.busiest_day.map(|(at, bytes)| Mark { at, bytes }),
                since: records.first_hour,
            },
            catalogue: CatalogueView {
                files: catalogue.files,
                bytes: catalogue.bytes,
                largest: catalogue.largest,
                added_7d: catalogue.added,
            },
            reads,
            top_reads: top
                .into_iter()
                .map(|t| TopRead {
                    item_id: t.item.0,
                    path: t.path,
                    reads: t.reads,
                    served: t.served,
                    last_read_at: t.last_closed_at,
                })
                .collect(),
            apps: apps(usage),
            breaker_events,
            writer_error: error,
        })
    }

    /// Aggregated per-provider usage for SAB `mode=server_stats`, including unsaved
    /// in-memory counters. Returns only pending counters while the metrics store is unavailable.
    pub(crate) async fn sab_server_stats(
        &self,
        now_ms: i64,
        tz: &TimeZone,
    ) -> Result<HashMap<String, ProviderServerStats>, infinidysk_db::Error> {
        sab_server_stats_with(self.store.get(), &self.state, &self.store_sync, now_ms, tz).await
    }

    /// The newest finished reads of one item, unsaved ones included.
    async fn item_reads(&self, item: ItemId) -> Result<Vec<RecentRead>, infinidysk_db::Error> {
        let stored = match self.store.get() {
            Some(store) => store.item_sessions(item, FILE_READS).await?,
            None => Vec::new(),
        };
        let pending: Vec<SessionRecord> = self
            .state()
            .pending
            .sessions
            .iter()
            .rev()
            .filter(|s| s.item == Some(item))
            .cloned()
            .collect();
        Ok(pending
            .iter()
            .chain(&stored)
            .take(FILE_READS as usize)
            .map(recent_read)
            .collect())
    }

    /// Prometheus text exposition, built from the counters since start.
    pub fn prometheus(&self) -> String {
        let mut out = String::new();
        let sessions = self.sources.vfs.sessions();
        family(
            &mut out,
            "served_bytes_total",
            "counter",
            "Bytes returned to readers.",
        );
        for d in Delivery::ALL {
            let _ = writeln!(
                out,
                "infinidysk_served_bytes_total{{delivery=\"{}\"}} {}",
                d.label(),
                sessions.served(d)
            );
        }
        write_reads_prometheus(&mut out, &sessions.open());

        let providers = self.sources.client.stats();
        family(
            &mut out,
            "provider_bytes_total",
            "counter",
            "Decoded bytes received.",
        );
        for p in &providers {
            for (w, s) in Workload::ALL.iter().zip(&p.workloads) {
                let _ = writeln!(
                    out,
                    "infinidysk_provider_bytes_total{{provider=\"{}\",workload=\"{}\"}} {}",
                    escape(&p.name),
                    w.label(),
                    s.bytes
                );
            }
        }
        family(
            &mut out,
            "provider_requests_total",
            "counter",
            "Requests by outcome.",
        );
        for p in &providers {
            for (w, s) in Workload::ALL.iter().zip(&p.workloads) {
                for (o, n) in Outcome::ALL.iter().zip(s.attempts) {
                    let _ = writeln!(
                        out,
                        "infinidysk_provider_requests_total{{provider=\"{}\",workload=\"{}\",\
                         outcome=\"{}\"}} {n}",
                        escape(&p.name),
                        w.label(),
                        o.label()
                    );
                }
            }
        }
        family(
            &mut out,
            "provider_failed_requests_total",
            "counter",
            "Requests that failed for the caller after every retry and fallback, by the \
             provider whose error ended them. Missing articles are not counted.",
        );
        for p in &providers {
            for (w, s) in Workload::ALL.iter().zip(&p.workloads) {
                let _ = writeln!(
                    out,
                    "infinidysk_provider_failed_requests_total{{provider=\"{}\",workload=\"{}\"}} {}",
                    escape(&p.name),
                    w.label(),
                    s.failed
                );
            }
        }
        // ponytail: buckets carry no sum of durations, so `_sum` is left out; add one to
        // the provider stats if a dashboard needs averages.
        family(
            &mut out,
            "provider_latency_seconds",
            "histogram",
            "Request latency, cancelled requests left out.",
        );
        for p in &providers {
            for (w, s) in Workload::ALL.iter().zip(&p.workloads) {
                let labels = format!(
                    "provider=\"{}\",workload=\"{}\"",
                    escape(&p.name),
                    w.label()
                );
                let mut seen = 0;
                for (i, n) in s.latency.iter().enumerate().take(LATENCY_BUCKETS - 1) {
                    seen += n;
                    let le = f64::from(1_u32 << i) / 1e6;
                    let _ = writeln!(
                        out,
                        "infinidysk_provider_latency_seconds_bucket{{{labels},le=\"{le}\"}} {seen}"
                    );
                }
                let count: u64 = s.latency.iter().sum();
                let _ = writeln!(
                    out,
                    "infinidysk_provider_latency_seconds_bucket{{{labels},le=\"+Inf\"}} {count}"
                );
                let _ = writeln!(
                    out,
                    "infinidysk_provider_latency_seconds_count{{{labels}}} {count}"
                );
            }
        }
        for (name, kind, help, value) in [
            (
                "provider_connections",
                "gauge",
                "Open connections.",
                provider_gauge(|p| p.live as u64),
            ),
            (
                "provider_busy",
                "gauge",
                "Requests in flight or queued.",
                provider_gauge(|p| p.busy as u64),
            ),
            (
                "provider_max_connections",
                "gauge",
                "Connection limit.",
                provider_gauge(|p| p.max_connections as u64),
            ),
            (
                "provider_circuit_open",
                "gauge",
                "1 while the circuit breaker is open.",
                provider_gauge(|p| u64::from(p.open_for.is_some())),
            ),
            (
                "provider_circuit_trips_total",
                "counter",
                "Times the circuit breaker opened.",
                provider_gauge(|p| p.trips),
            ),
            (
                "provider_connect_failures_total",
                "counter",
                "Failed connection attempts.",
                provider_gauge(|p| p.connect_failures),
            ),
        ] {
            family(&mut out, name, kind, help);
            for p in &providers {
                let _ = writeln!(
                    out,
                    "infinidysk_{name}{{provider=\"{}\"}} {}",
                    escape(&p.name),
                    value(p)
                );
            }
        }

        let names: HashMap<u16, &str> = providers.iter().map(|p| (p.id, p.name.as_str())).collect();
        family(
            &mut out,
            "provider_rescues_total",
            "counter",
            "Segments a later provider served after an earlier one missed or failed.",
        );
        for r in self.sources.client.rescues() {
            if let (Some(from), Some(to)) = (names.get(&r.from), names.get(&r.to)) {
                let _ = writeln!(
                    out,
                    "infinidysk_provider_rescues_total{{from=\"{}\",to=\"{}\",reason=\"{}\"}} {}",
                    escape(from),
                    escape(to),
                    r.reason.label(),
                    r.count
                );
            }
        }
        if let Some(free) = self.sources.client.free_permits() {
            family(
                &mut out,
                "download_permits_free",
                "gauge",
                "Download permits not in use on the active priority level.",
            );
            let _ = writeln!(out, "infinidysk_download_permits_free {free}");
        }

        let c = self.sources.cache.stats();
        if let Some(disk) = &c.disk {
            for (name, help, value) in [
                (
                    "cache_protected_bytes",
                    "Disk cache bytes protected by pins.",
                    disk.protected_bytes,
                ),
                (
                    "cache_committed_bytes",
                    "Protected and reserved disk cache bytes.",
                    disk.committed_bytes,
                ),
            ] {
                family(&mut out, name, "gauge", help);
                let _ = writeln!(out, "infinidysk_{name} {value}");
            }
        }
        family(
            &mut out,
            "cache_hits_total",
            "counter",
            "Segments served without a provider request of their own.",
        );
        for (tier, n) in [
            ("memory", c.memory_hits),
            ("disk", c.disk_hits),
            ("shared", c.joined),
        ] {
            let _ = writeln!(out, "infinidysk_cache_hits_total{{tier=\"{tier}\"}} {n}");
        }
        let q = self.sources.queue.stats();
        let h = self.sources.health.stats();
        for (name, help, value) in [
            (
                "cache_misses_total",
                "Segments fetched from providers.",
                c.misses,
            ),
            (
                "cache_bytes_served_total",
                "Bytes served from the cache.",
                c.bytes_served,
            ),
            (
                "health_repairs_total",
                "Unhealthy files an Arr is replacing.",
                h.repaired,
            ),
        ] {
            family(&mut out, name, "counter", help);
            let _ = writeln!(out, "infinidysk_{name} {value}");
        }
        family(
            &mut out,
            "imports_total",
            "counter",
            "Finished import attempts.",
        );
        for (result, n) in [
            ("completed", q.completed),
            ("failed", q.failed),
            ("retried", q.retried),
        ] {
            let _ = writeln!(out, "infinidysk_imports_total{{result=\"{result}\"}} {n}");
        }
        family(
            &mut out,
            "health_checks_total",
            "counter",
            "Health checks by result.",
        );
        for (result, n) in [
            ("healthy", h.healthy),
            ("unhealthy", h.unhealthy),
            ("inconclusive", h.inconclusive),
        ] {
            let _ = writeln!(
                out,
                "infinidysk_health_checks_total{{result=\"{result}\"}} {n}"
            );
        }

        let live = self.live();
        let budget = self.sources.vfs.budget();
        let article_cap = budget.capacity() as u64;
        let vfs_meta = self.sources.vfs.meta_cache_stats();
        let (trim_count, trim_released_bytes) = {
            let state = self.state();
            (state.trim_count, state.trim_released_bytes)
        };
        write_memory_prometheus(
            &mut out,
            &MemoryPrometheus {
                article_budget_bytes: budget.held() as u64,
                article_budget_cap: article_cap,
                decoding_articles_bytes: infinidysk_nntp::decoding_article_bytes(),
                cache: &c,
                vfs_meta,
                process: live.process_memory,
                resources: live.resources,
                allocator: live.allocator_memory,
                trims: infinidysk_allocator::SUPPORTED.then_some((trim_count, trim_released_bytes)),
            },
        );
        runtime::write_prometheus(&mut out, runtime::read().as_ref(), &self.probe);
        out
    }
}

/// Both gauges come from one snapshot, so waiting reads never exceed open reads.
fn write_reads_prometheus(out: &mut String, open: &[Arc<Session>]) {
    family(out, "open_reads", "gauge", "Files being read now.");
    let _ = writeln!(out, "infinidysk_open_reads {}", open.len());
    family(
        out,
        "waiting_reads",
        "gauge",
        "Open reads whose current stream read waits for data. Short waits are normal. Waits \
         before the stream read starts, such as FUSE ordering, are not counted.",
    );
    let waiting = open.iter().filter(|s| s.waiting().is_some()).count();
    let _ = writeln!(out, "infinidysk_waiting_reads {waiting}");
}

struct MemoryPrometheus<'a> {
    article_budget_bytes: u64,
    article_budget_cap: u64,
    decoding_articles_bytes: u64,
    cache: &'a CacheStats,
    vfs_meta: infinidysk_vfs::MetaCacheStats,
    process: Option<ProcessMemory>,
    resources: Option<Resources>,
    allocator: Option<AllocatorMemory>,
    trims: Option<(u64, u64)>,
}

fn write_memory_prometheus(out: &mut String, m: &MemoryPrometheus<'_>) {
    let &MemoryPrometheus {
        article_budget_bytes,
        article_budget_cap,
        decoding_articles_bytes,
        cache,
        vfs_meta,
        process,
        resources,
        allocator,
        trims,
    } = m;
    for (name, help, value) in [
        (
            "memory_article_budget_bytes",
            "Read-ahead budget bytes held by completed leases of open readers.",
            article_budget_bytes,
        ),
        (
            "memory_article_budget_capacity_bytes",
            "Configured read-ahead budget across all open readers.",
            article_budget_cap,
        ),
        (
            "memory_decoding_articles_bytes",
            "Backing heap bytes of in-flight yEnc decode buffers.",
            decoding_articles_bytes,
        ),
        (
            "memory_segment_cache_bytes",
            "Logical bytes stored in the in-memory segment cache.",
            cache.memory_bytes,
        ),
        (
            "memory_segment_cache_capacity_bytes",
            "Configured capacity of the in-memory segment cache.",
            cache.memory_capacity,
        ),
        (
            "memory_vfs_meta_bytes",
            "Estimated bytes stored in the VFS decoded metadata cache.",
            vfs_meta.bytes,
        ),
        (
            "memory_vfs_meta_capacity_bytes",
            "Configured capacity of the VFS decoded metadata cache.",
            vfs_meta.capacity,
        ),
    ] {
        family(out, name, "gauge", help);
        let _ = writeln!(out, "infinidysk_{name} {value}");
    }
    if let Some(p) = process {
        for (name, help, value) in [
            (
                "process_resident_memory_bytes",
                "Process resident set size (VmRSS).",
                p.rss_bytes,
            ),
            (
                "process_anon_memory_bytes",
                "Process anonymous resident memory (RssAnon).",
                p.rss_anon_bytes,
            ),
            (
                "process_file_memory_bytes",
                "Process file-backed resident memory (RssFile).",
                p.rss_file_bytes,
            ),
            (
                "process_anon_huge_pages_bytes",
                "Process anonymous memory backed by transparent huge pages (AnonHugePages).",
                p.anon_huge_pages_bytes,
            ),
            (
                "process_swap_bytes",
                "Process swapped-out memory (VmSwap).",
                p.swap_bytes,
            ),
            (
                "process_threads",
                "OS threads in the infinidysk process.",
                p.threads.map(u64::from),
            ),
        ] {
            if let Some(value) = value {
                family(out, name, "gauge", help);
                let _ = writeln!(out, "infinidysk_{name} {value}");
            }
        }
    }
    if let Some(r) = resources {
        family(
            out,
            "cgroup_memory_bytes",
            "gauge",
            "Total cgroup memory in use (memory.current).",
        );
        let _ = writeln!(
            out,
            "infinidysk_cgroup_memory_bytes {}",
            r.memory_process_bytes
                .saturating_add(r.memory_kernel_cache_bytes)
        );
        if let Some(anon) = r.cgroup_anon_bytes {
            family(
                out,
                "cgroup_anon_memory_bytes",
                "gauge",
                "Anonymous memory in the cgroup (memory.stat anon).",
            );
            let _ = writeln!(out, "infinidysk_cgroup_anon_memory_bytes {anon}");
        }
        if let Some(max) = r.cgroup_memory_max_bytes {
            family(
                out,
                "cgroup_memory_limit_bytes",
                "gauge",
                "Configured cgroup memory limit (memory.max).",
            );
            let _ = writeln!(out, "infinidysk_cgroup_memory_limit_bytes {max}");
        }
    }
    if let Some(a) = allocator {
        for (name, help, value) in [
            (
                "allocator_in_use_bytes",
                "Live heap bytes allocated by the program (glibc mallinfo2 uordblks + hblkhd).",
                a.in_use_bytes,
            ),
            (
                "allocator_arena_bytes",
                "Bytes obtained from the OS for glibc arenas (mallinfo2 arena).",
                a.arena_bytes,
            ),
            (
                "allocator_mmapped_bytes",
                "Bytes in active glibc direct mmap regions (mallinfo2 hblkhd).",
                a.mmapped_bytes,
            ),
        ] {
            family(out, name, "gauge", help);
            let _ = writeln!(out, "infinidysk_{name} {value}");
        }
    }
    if let Some((count, released)) = trims {
        family(
            out,
            "allocator_trim_total",
            "counter",
            "Idle allocator trim calls completed.",
        );
        let _ = writeln!(out, "infinidysk_allocator_trim_total {count}");
        family(
            out,
            "allocator_trim_released_bytes_total",
            "counter",
            "Cumulative process RSS drop observed across idle allocator trims.",
        );
        let _ = writeln!(
            out,
            "infinidysk_allocator_trim_released_bytes_total {released}"
        );
    }
}

/// Lets the table in [`Metrics::prometheus`] hold plain function pointers.
const fn provider_gauge(f: fn(&ProviderStats) -> u64) -> fn(&ProviderStats) -> u64 {
    f
}

fn family(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(
        out,
        "# HELP infinidysk_{name} {help}\n# TYPE infinidysk_{name} {kind}"
    );
}

fn escape(label: &str) -> String {
    label
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn merge(sums: &mut HashMap<String, u64>, key: &str, value: u64) {
    let slot = sums.entry(key.to_owned()).or_default();
    *slot = if key.starts_with("peak.") {
        (*slot).max(value)
    } else {
        slot.saturating_add(value)
    };
}

async fn sab_server_stats_with(
    store: Option<&Store>,
    state: &Mutex<Sampled>,
    store_sync: &tokio::sync::RwLock<()>,
    now_ms: i64,
    tz: &TimeZone,
) -> Result<HashMap<String, ProviderServerStats>, infinidysk_db::Error> {
    let boundaries = calendar_boundaries(now_ms, tz);
    let hour_bucket = now_ms.div_euclid(HOUR_MS);
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);

    // Fast path: cache hit or unopened store never waits on `store_sync`.
    // When a flush is in flight, `cached` belongs to `write_epoch` (pre-commit), so
    // `cached + flushing + pending` is exact.
    let fast = {
        let s = lock();
        if store.is_none() {
            Some((
                HashMap::new(),
                s.flushing.clone(),
                s.pending_minute,
                s.pending.counters.clone(),
            ))
        } else {
            s.cached_server_stats(boundaries, hour_bucket).map(|by| {
                (
                    by,
                    s.flushing.clone(),
                    s.pending_minute,
                    s.pending.counters.clone(),
                )
            })
        }
    };

    let (mut by_provider, flushing, pending_minute, pending) = if let Some(hit) = fast {
        hit
    } else {
        // Slow path: synchronize with `write()` / `prune()` so SQLite and `pending` form
        // one consistent snapshot with no in-flight flush.
        let _sync = store_sync.read().await;
        let cached = {
            let s = lock();
            s.cached_server_stats(boundaries, hour_bucket).map(|by| {
                (
                    by,
                    s.flushing.clone(),
                    s.pending_minute,
                    s.pending.counters.clone(),
                )
            })
        };
        if let Some(hit) = cached {
            hit
        } else if let Some(store) = store {
            let epoch_before = lock().write_epoch;
            let snapshot = store.provider_usage_snapshot(now_ms).await?;
            let stored = aggregate_stored_stats(&snapshot, now_ms, boundaries, tz);
            let mut s = lock();
            s.store_server_stats_cache(epoch_before, boundaries, hour_bucket, stored.clone());
            (
                stored,
                s.flushing.clone(),
                s.pending_minute,
                s.pending.counters.clone(),
            )
        } else {
            let s = lock();
            (
                HashMap::new(),
                s.flushing.clone(),
                s.pending_minute,
                s.pending.counters.clone(),
            )
        }
    };

    if let Some((flushing_minute, flushing_counters)) = flushing {
        apply_pending_stats(
            &mut by_provider,
            flushing_minute,
            &flushing_counters,
            now_ms,
            boundaries,
            tz,
        );
    }
    apply_pending_stats(
        &mut by_provider,
        pending_minute,
        &pending,
        now_ms,
        boundaries,
        tz,
    );
    Ok(by_provider)
}

/// Counter snapshots needed by SAB `mode=server_stats` (used by unit tests and aggregation).
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ProviderCounters {
    pub lifetime_bytes: Vec<(String, u64)>,
    pub future_bytes: Vec<(String, u64)>,
    pub hourly: Vec<(i64, String, u64)>,
    pub pending_minute: i64,
    pub pending: HashMap<String, u64>,
}

/// One provider byte or non-cancelled article counter parsed from a metrics key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderCounter {
    Bytes,
    Attempt { retrieved: bool },
}

fn parse_provider_counter(key: &str) -> Option<(&str, ProviderCounter)> {
    let (provider, field) = provider_field(key)?;
    let kind = match field {
        Field::Bytes(_) => ProviderCounter::Bytes,
        Field::Attempt(_, Outcome::Cancelled) => return None,
        Field::Attempt(_, outcome) => ProviderCounter::Attempt {
            retrieved: outcome == Outcome::Retrieved,
        },
        _ => return None,
    };
    Some((provider, kind))
}

fn local_start_ms(date: Date, tz: &TimeZone) -> i64 {
    date.at(0, 0, 0, 0)
        .to_zoned_datetime(tz.clone())
        .map_or(0, |z| z.timestamp().as_millisecond())
}

fn local_day_label(ts_ms: i64, tz: &TimeZone) -> Option<String> {
    let ts = Timestamp::from_millisecond(ts_ms).ok()?;
    Some(ts.to_zoned_datetime(tz.clone()).date().to_string())
}

fn calendar_boundaries(now_ms: i64, tz: &TimeZone) -> CalendarBoundaries {
    let now = Timestamp::from_millisecond(now_ms).unwrap_or(Timestamp::UNIX_EPOCH);
    let today = now.to_zoned_datetime(tz.clone()).date();
    let monday_offset = i64::from(today.weekday().to_monday_zero_offset());
    let week_date = today
        .checked_sub(Span::new().days(monday_offset))
        .unwrap_or(today);
    let month_date = today.first_of_month();
    CalendarBoundaries {
        day: local_start_ms(today, tz),
        week: local_start_ms(week_date, tz),
        month: local_start_ms(month_date, tz),
    }
}

fn add_timed_counter(
    agg: &mut ProviderServerStats,
    ts_ms: i64,
    kind: ProviderCounter,
    value: u64,
    boundaries: CalendarBoundaries,
    tz: &TimeZone,
) {
    let Some(day_label) = local_day_label(ts_ms, tz) else {
        return;
    };
    match kind {
        ProviderCounter::Bytes => {
            if ts_ms >= boundaries.day {
                agg.day = agg.day.saturating_add(value);
            }
            if ts_ms >= boundaries.week {
                agg.week = agg.week.saturating_add(value);
            }
            if ts_ms >= boundaries.month {
                agg.month = agg.month.saturating_add(value);
            }
            let daily = agg.daily.entry(day_label).or_default();
            *daily = daily.saturating_add(value);
        }
        ProviderCounter::Attempt { retrieved } => {
            let tried = agg.articles_tried.entry(day_label.clone()).or_default();
            *tried = tried.saturating_add(value);
            let success = agg.articles_success.entry(day_label).or_default();
            if retrieved {
                *success = success.saturating_add(value);
            }
        }
    }
}

fn aggregate_stored_stats(
    snapshot: &ProviderUsageSnapshot,
    now_ms: i64,
    boundaries: CalendarBoundaries,
    tz: &TimeZone,
) -> HashMap<String, ProviderServerStats> {
    let mut by_key: HashMap<String, ProviderServerStats> = HashMap::new();
    for (key, value) in &snapshot.lifetime_bytes {
        if *value == 0 {
            continue;
        }
        if let Some((provider, ProviderCounter::Bytes)) = parse_provider_counter(key) {
            let agg = by_key.entry(provider.to_owned()).or_default();
            agg.total = agg.total.saturating_add(*value);
        }
    }
    for (key, value) in &snapshot.future_bytes {
        if *value == 0 {
            continue;
        }
        if let Some((provider, ProviderCounter::Bytes)) = parse_provider_counter(key)
            && let Some(agg) = by_key.get_mut(provider)
        {
            agg.total = agg.total.saturating_sub(*value);
        }
    }
    for (ts, key, value) in &snapshot.hourly {
        if *value == 0 || *ts > now_ms {
            continue;
        }
        if let Some((provider, kind)) = parse_provider_counter(key) {
            let agg = by_key.entry(provider.to_owned()).or_default();
            add_timed_counter(agg, *ts, kind, *value, boundaries, tz);
        }
    }
    by_key
}

fn apply_pending_stats(
    by_key: &mut HashMap<String, ProviderServerStats>,
    pending_minute: i64,
    pending: &HashMap<String, u64>,
    now_ms: i64,
    boundaries: CalendarBoundaries,
    tz: &TimeZone,
) {
    let pending_ts = if pending_minute > 0 {
        pending_minute
    } else {
        now_ms
    };
    // Align to the same UTC hour bucket `Store::write` persists in `counters` before
    // applying the future cutoff, so a backward clock step within the same hour stays
    // consistent across flush while genuinely future hour buckets stay excluded.
    let pending_hour = pending_ts - pending_ts.rem_euclid(HOUR_MS);
    if pending_hour > now_ms {
        return;
    }
    for (key, value) in pending {
        if *value == 0 {
            continue;
        }
        if let Some((provider, kind)) = parse_provider_counter(key) {
            let agg = by_key.entry(provider.to_owned()).or_default();
            if kind == ProviderCounter::Bytes {
                agg.total = agg.total.saturating_add(*value);
            }
            add_timed_counter(agg, pending_hour, kind, *value, boundaries, tz);
        }
    }
}

#[cfg(test)]
pub(crate) fn aggregate_provider_stats(
    counters: &ProviderCounters,
    now_ms: i64,
    tz: &TimeZone,
) -> HashMap<String, ProviderServerStats> {
    let boundaries = calendar_boundaries(now_ms, tz);
    let snapshot = ProviderUsageSnapshot {
        lifetime_bytes: counters.lifetime_bytes.clone(),
        future_bytes: counters.future_bytes.clone(),
        hourly: counters.hourly.clone(),
    };
    let mut by_key = aggregate_stored_stats(&snapshot, now_ms, boundaries, tz);
    apply_pending_stats(
        &mut by_key,
        counters.pending_minute,
        &counters.pending,
        now_ms,
        boundaries,
        tz,
    );
    by_key
}

/// A provider counter, from keys like `p.<provider>.<workload>.<outcome>`.
#[derive(Clone, Copy)]
enum Field {
    Bytes(Workload),
    Attempt(Workload, Outcome),
    /// Requests that failed for the caller.
    Failed(Workload),
    Latency(Workload, usize),
    Trips,
    ConnectFailures,
    ActiveMs,
}

fn provider_field(key: &str) -> Option<(&str, Field)> {
    let (provider, rest) = key.strip_prefix("p.")?.split_once('.')?;
    let field = match rest.split_once('.') {
        Some((workload, field)) => {
            let workload = *Workload::ALL.iter().find(|w| w.label() == workload)?;
            match (field, field.strip_prefix("lat.")) {
                ("bytes", _) => Field::Bytes(workload),
                ("failed", _) => Field::Failed(workload),
                (_, Some(i)) => Field::Latency(workload, i.parse().ok()?),
                (_, None) => {
                    Field::Attempt(workload, *Outcome::ALL.iter().find(|o| o.label() == field)?)
                }
            }
        }
        None => match rest {
            "trips" => Field::Trips,
            "connect_failures" => Field::ConnectFailures,
            "active_ms" => Field::ActiveMs,
            _ => return None,
        },
    };
    Some((provider, field))
}

/// Adds counter `key` to the bucket `point`.
fn tally(point: &mut Point, key: &str, value: u64) {
    match key {
        "peak.read_bps" => point.peak_bps = point.peak_bps.max(value),
        "peak.fetch_bps" => {
            point.peak_fetch_bps = point.peak_fetch_bps.max(value);
            point.peak_download_bps = point.peak_download_bps.max(value);
        }
        "peak.download_bps" => point.peak_download_bps = point.peak_download_bps.max(value),
        "reads.ended" => point.reads += value,
        "reads.stalls" => point.stalls += value,
        "queue.completed" => point.imports += value,
        "queue.failed" => point.import_failures += value,
        "health.healthy" | "health.inconclusive" => point.checks += value,
        "health.unhealthy" => {
            point.checks += value;
            point.unhealthy += value;
        }
        "cache.memory_hits" | "cache.disk_hits" | "cache.joined" => {
            point.cache_hits += value;
        }
        "cache.misses" => point.cache_misses += value,
        k if k.starts_with("served.") => point.served += value,
        k if k.starts_with("rescue.") => point.rescues += value,
        k => point.debrid.tally(k, value),
    }
    match provider_field(key).map(|(_, field)| field) {
        Some(Field::Bytes(workload)) => {
            point.fetched += value;
            match workload {
                Workload::Stream => point.stream_bytes += value,
                Workload::Queue => point.queue_bytes += value,
                Workload::Health => point.health_bytes += value,
            }
        }
        Some(Field::Attempt(workload, outcome)) if outcome != Outcome::Cancelled => {
            match workload {
                Workload::Stream => point.stream += value,
                Workload::Queue => point.queue += value,
                Workload::Health => point.health += value,
            }
            if outcome == Outcome::NotFound {
                point.missing += value;
            }
        }
        Some(Field::Failed(_)) => point.errors += value,
        _ => {}
    }
}

/// Provider name by key; the key itself for providers no longer configured.
fn name_of(client: &Client) -> impl Fn(&str) -> String {
    let names: HashMap<String, String> = client
        .stats()
        .into_iter()
        .map(|p| (p.key, p.name))
        .collect();
    move |key| names.get(key).cloned().unwrap_or_else(|| key.to_owned())
}

fn totals(sums: &HashMap<String, u64>) -> Totals {
    let get = |key: &str| sums.get(key).copied().unwrap_or(0);
    let sum =
        |keep: &dyn Fn(&str) -> bool| sums.iter().filter(|(k, _)| keep(k)).map(|(_, v)| *v).sum();
    let first_bytes = get("reads.first_bytes");
    let mut t = Totals {
        served: sum(&|k| k.starts_with("served.")),
        peak_fetch_bps: get("peak.fetch_bps"),
        reads: get("reads.ended"),
        read_ms: get("reads.open_ms"),
        stalls: get("reads.stalls"),
        stall_ms: get("reads.stall_ms"),
        seeks: get("reads.seeks"),
        first_byte_ms_avg: get("reads.first_byte_ms").checked_div(first_bytes),
        imports: get("queue.completed"),
        import_failures: get("queue.failed"),
        import_bytes: get("queue.bytes"),
        import_ms: get("queue.import_ms"),
        import_retries: get("queue.retried"),
        healthy: get("health.healthy"),
        unhealthy: get("health.unhealthy"),
        inconclusive: get("health.inconclusive"),
        repaired: get("health.repaired"),
        rescues: sum(&|k| k.starts_with("rescue.")),
        cache_hits: get("cache.memory_hits") + get("cache.disk_hits") + get("cache.joined"),
        cache_misses: get("cache.misses"),
        ..Totals::default()
    };
    for (key, &value) in sums {
        match provider_field(key).map(|(_, f)| f) {
            Some(Field::Bytes(_)) => t.fetched += value,
            Some(Field::Trips) => t.trips += value,
            Some(Field::Failed(_)) => t.failures += value,
            Some(Field::Attempt(_, o)) if o != Outcome::Cancelled => {
                t.requests += value;
                match o {
                    Outcome::Retrieved => t.retrieved += value,
                    Outcome::NotFound => t.missing += value,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    t
}

#[derive(Default)]
struct Score {
    bytes: u64,
    attempts: u64,
    missing: u64,
    failures: u64,
    retried: u64,
    trips: u64,
    connect_failures: u64,
    peak_bps: u64,
    active_ms: u64,
    latency: [u64; LATENCY_BUCKETS],
}

fn scores(sums: &HashMap<String, u64>, name: &dyn Fn(&str) -> String) -> Vec<ProviderScore> {
    let mut by: BTreeMap<&str, Score> = BTreeMap::new();
    for (key, &value) in sums {
        if let Some(provider) = key
            .strip_prefix("peak.p.")
            .and_then(|k| k.strip_suffix(".bps"))
        {
            let score = by.entry(provider).or_default();
            score.peak_bps = score.peak_bps.max(value);
            continue;
        }
        let Some((provider, field)) = provider_field(key) else {
            continue;
        };
        let score = by.entry(provider).or_default();
        match field {
            Field::Bytes(_) => score.bytes += value,
            Field::Latency(Workload::Stream, i) => {
                if let Some(slot) = score.latency.get_mut(i) {
                    *slot += value;
                }
            }
            Field::Latency(..) | Field::Attempt(_, Outcome::Cancelled) => {}
            Field::Attempt(_, o) => {
                match o {
                    Outcome::NotFound => score.missing += value,
                    Outcome::NotRetrieved(_) => score.retried += value,
                    _ => {}
                }
                score.attempts += value;
            }
            Field::Failed(_) => score.failures += value,
            Field::Trips => score.trips += value,
            Field::ConnectFailures => score.connect_failures += value,
            Field::ActiveMs => score.active_ms += value,
        }
    }
    by.into_iter()
        .map(|(key, s)| ProviderScore {
            key: key.to_owned(),
            name: name(key),
            bytes: s.bytes,
            attempts: s.attempts,
            missing: s.missing,
            failures: s.failures,
            retried: s.retried.saturating_sub(s.failures),
            trips: s.trips,
            connect_failures: s.connect_failures,
            peak_bps: s.peak_bps,
            active_ms: s.active_ms,
            p50_us: percentile(&s.latency, 500),
            p95_us: percentile(&s.latency, 950),
            p99_us: percentile(&s.latency, 990),
            points: Vec::new(),
        })
        .collect()
}

fn workloads(sums: &HashMap<String, u64>) -> Vec<WorkloadView> {
    let fields: Vec<(Field, u64)> = sums
        .iter()
        .filter_map(|(key, &value)| Some((provider_field(key)?.1, value)))
        .collect();
    Workload::ALL
        .iter()
        .map(|&w| {
            let mut view = WorkloadView {
                workload: w.label(),
                ..WorkloadView::default()
            };
            let mut latency = [0; LATENCY_BUCKETS];
            for &(field, value) in &fields {
                match field {
                    Field::Bytes(x) if x == w => view.bytes += value,
                    Field::Latency(x, i) if x == w => {
                        if let Some(slot) = latency.get_mut(i) {
                            *slot += value;
                        }
                    }
                    Field::Attempt(x, o) if x == w && o != Outcome::Cancelled => {
                        view.requests += value;
                        if o == Outcome::NotFound {
                            view.missing += value;
                        }
                    }
                    Field::Failed(x) if x == w => view.failures += value,
                    _ => {}
                }
            }
            view.p50_us = percentile(&latency, 500);
            view.p95_us = percentile(&latency, 950);
            view
        })
        .collect()
}

fn rescues(sums: &HashMap<String, u64>, name: &dyn Fn(&str) -> String) -> Vec<RescueView> {
    let mut out: Vec<_> = sums
        .iter()
        .filter_map(|(key, &count)| {
            let mut parts = key.strip_prefix("rescue.")?.splitn(3, '.');
            Some(RescueView {
                from: name(parts.next()?),
                to: name(parts.next()?),
                reason: parts.next()?.to_owned(),
                count,
            })
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.count));
    out
}

/// Usage by app: a program's first word (`Plex Media Scan` → `Plex`, `silo › ffmpeg` →
/// `silo`), and for `WebDAV`
/// agents the product before its version (`rclone/1.69` → `rclone`), so one app's
/// processes and versions add up.
fn apps(usage: Vec<Usage>) -> Vec<AppUsage> {
    let mut merged: BTreeMap<(String, String), AppUsage> = BTreeMap::new();
    for u in usage {
        let first = u.program.split_whitespace().next().unwrap_or_default();
        let app = first.split('/').next().unwrap_or_default().to_owned();
        let entry = merged
            .entry((u.delivery.clone(), app.clone()))
            .or_insert(AppUsage {
                delivery: u.delivery,
                app,
                reads: 0,
                served: 0,
                open_ms: 0,
            });
        entry.reads += u.reads;
        entry.served += u.served;
        entry.open_ms += u.open_ms;
    }
    let mut out: Vec<AppUsage> = merged.into_values().collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.served));
    out.truncate(TOP_APPS);
    out
}

/// The `permille`th latency in microseconds, interpolated inside its bucket.
fn percentile(buckets: &[u64; LATENCY_BUCKETS], permille: u64) -> Option<u64> {
    let total: u64 = buckets.iter().sum();
    let target = total.checked_mul(permille)?.div_ceil(1000).max(1);
    let mut seen = 0;
    for (i, &n) in buckets.iter().enumerate() {
        if n > 0 && seen + n >= target {
            let low = if i == 0 { 0 } else { 1_u64 << (i - 1) };
            let high = 1_u64 << i;
            return Some(low + (high - low) * (target - seen) / n);
        }
        seen += n;
    }
    None
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// How long a read has gone without data: its reader's wait or its oldest FUSE request.
fn stalled_ms(r: &LiveRead) -> u64 {
    let oldest = r.pending.first().map_or(0, |p| p.age_ms);
    r.waiting_ms.unwrap_or(0).max(oldest)
}

/// Tracks stall episodes in `stalled`: returns reads stalled past the threshold for the
/// first time, and episodes that ended as (session, how long, still open).
fn stall_episodes<'a>(
    stalled: &mut HashMap<u64, Instant>,
    reads: &'a [LiveRead],
    now: Instant,
) -> (Vec<&'a LiveRead>, Vec<(u64, Duration, bool)>) {
    let mut started = Vec::new();
    let mut still = HashSet::new();
    for r in reads {
        let for_ms = stalled_ms(r);
        if for_ms >= STALL_WARN_MS {
            still.insert(r.id);
            stalled.entry(r.id).or_insert_with(|| {
                started.push(r);
                now.checked_sub(Duration::from_millis(for_ms))
                    .unwrap_or(now)
            });
        }
    }
    let mut ended = Vec::new();
    stalled.retain(|id, since| {
        let keep = still.contains(id);
        if !keep {
            ended.push((*id, now - *since, reads.iter().any(|r| r.id == *id)));
        }
        keep
    });
    (started, ended)
}

/// What a stalled read waits on, for people.
fn stall_reason(r: &LiveRead) -> &'static str {
    match (r.head.as_ref().and_then(|h| h.stage), r.pending.first()) {
        (Some("budget"), _) => "read-ahead budget is held by other reads",
        (Some("permit"), _) => "no download permit is free",
        (Some("connection"), _) => "no provider connection is free",
        (Some("pipeline"), _) => "earlier requests on its provider connection are not done",
        (Some("reply"), _) => "the provider has not answered",
        (Some("transfer"), _) => "the article is still arriving from the provider",
        (Some("disk"), _) => "the disk cache has not returned the segment",
        (Some("done"), _) => "the segment is in but the reader has not taken it",
        (_, Some(p)) if p.stage == "order" => "FUSE reads wait for earlier reads of the file",
        (_, Some(p)) if p.stage == "handle_lock" => "the file's reader is busy with another read",
        _ if r.hosted.is_some() && r.waiting_ms.is_some() => {
            "the debrid service has not sent the data yet"
        }
        (_, Some(_)) => "the reader has not returned",
        _ => "the reader is waiting without a known cause",
    }
}

/// Logs reads without data for [`STALL_WARN_MS`] once per episode, with the runtime load
/// of the sample, and FUSE requests the kernel holds back for as long.
fn watch_stalls(
    state: &mut Sampled,
    reads: &[LiveRead],
    providers: &[LiveProvider],
    fuse: Option<&LiveFuse>,
    budget_waiters: usize,
    runtime: Option<&runtime::RuntimeSample>,
    now: Instant,
) {
    let kernel_waiting = fuse.and_then(|f| f.waiting);
    let (started, ended) = stall_episodes(&mut state.stalled, reads, now);
    for r in started.iter().take(STALL_DETAILS) {
        let head = r.head.as_ref();
        let connection = head.and_then(|h| {
            let (key, id) = (h.provider.as_deref()?, h.connection?);
            providers
                .iter()
                .find(|p| p.key == key)?
                .connections
                .iter()
                .find(|c| c.id == id)
        });
        let oldest = r.pending.first();
        warn!(
            session = r.id,
            delivery = r.delivery,
            stalled_ms = stalled_ms(r),
            position = r.position,
            segment = head.map(|h| h.segment),
            stage = head.and_then(|h| h.stage),
            stage_ms = head.and_then(|h| h.stage_ms),
            provider = head.and_then(|h| h.provider.as_deref()),
            connection = head.and_then(|h| h.connection),
            connection_phase = connection.map(|c| c.phase),
            since_byte_ms = connection.and_then(|c| c.since_byte_ms),
            joined = head.is_some_and(|h| h.joined),
            budget_bytes = r.budget_bytes,
            budget_waiters,
            pending = r.pending.len(),
            pending_stage = oldest.map(|p| p.stage),
            kernel_waiting,
            scheduler_lag_ms = runtime.and_then(|s| s.scheduler_lag_max_ms),
            workers_busy_percent = runtime.and_then(|s| s.workers_busy_percent),
            reason = stall_reason(r),
            "read stalled"
        );
    }
    if started.len() > STALL_DETAILS {
        let mut stages = BTreeMap::new();
        for r in &started[STALL_DETAILS..] {
            let stage = r.head.as_ref().and_then(|h| h.stage).unwrap_or("none");
            *stages.entry(stage).or_insert(0_usize) += 1;
        }
        let stages = stages
            .iter()
            .map(|(s, n)| format!("{s}={n}"))
            .collect::<Vec<_>>()
            .join(" ");
        warn!(
            count = started.len() - STALL_DETAILS,
            stages, budget_waiters, kernel_waiting, "more reads stalled"
        );
    }
    for (session, stalled, open) in ended {
        let stalled_ms = ms(stalled);
        if open {
            info!(session, stalled_ms, "stalled read recovered");
        } else {
            info!(session, stalled_ms, "stalled read closed");
        }
    }

    // More requests in the kernel than we hold, by a whole background window: the
    // kernel queues reads we never see.
    let listed = reads.iter().map(|r| r.pending.len() as u64).sum::<u64>();
    let queued = fuse.and_then(|f| {
        let excess = f.waiting?.saturating_sub(listed);
        (excess >= u64::from(f.max_background?)).then_some(excess)
    });
    match (queued, &mut state.kernel_queued) {
        (Some(excess), Some((since, logged))) => {
            if !*logged && now - *since >= Duration::from_millis(STALL_WARN_MS) {
                *logged = true;
                warn!(
                    kernel_waiting,
                    listed,
                    excess,
                    max_background = fuse.and_then(|f| f.max_background),
                    reason = "the kernel holds FUSE requests infinidysk has not received",
                    "FUSE requests are queued in the kernel"
                );
            }
        }
        (Some(_), slot) => *slot = Some((now, false)),
        (None, slot) => {
            if slot.take().is_some_and(|(_, logged)| logged) {
                info!(kernel_waiting, listed, "FUSE kernel queue drained");
            }
        }
    }
}

fn record(s: &Session) -> SessionRecord {
    let (stalls, stall) = s.stalls();
    let ms = |d: Duration| i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
    SessionRecord {
        item: Some(s.item),
        opened_at: unix_ms(s.opened_at),
        closed_at: s.closed_at().map_or_else(now_ms, unix_ms),
        path: s.path.clone(),
        delivery: s.delivery.label().to_owned(),
        client: s.client.clone(),
        size: s.size.cast_signed(),
        served: s.served().cast_signed(),
        first_byte_ms: s.first_byte().map(ms),
        stalls: stalls.cast_signed(),
        stall_ms: ms(stall),
        seeks: s.seeks().cast_signed(),
        end_reason: if s.pos() >= s.size { "eof" } else { "closed" }.to_owned(),
    }
}

fn recent_read(r: &SessionRecord) -> RecentRead {
    RecentRead {
        item_id: r.item.map(|i| i.0),
        opened_at: r.opened_at,
        closed_at: r.closed_at,
        path: r.path.clone(),
        delivery: r.delivery.clone(),
        client: r.client.clone(),
        size: r.size,
        served: r.served,
        first_byte_ms: r.first_byte_ms,
        stalls: r.stalls,
        stall_ms: r.stall_ms,
        seeks: r.seeks,
        end_reason: r.end_reason.clone(),
    }
}

pub fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn now_ms() -> i64 {
    unix_ms(SystemTime::now())
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct OverviewQuery {
    /// Default `24h`.
    window: Option<Window>,
}

/// Throughput, provider scores and recent reads over a window, unsaved minutes included.
#[utoipa::path(get, path = "/api/v1/overview", tag = "metrics", params(OverviewQuery),
    responses((status = 200, body = Overview)))]
pub async fn get_overview(
    State(admin): State<Arc<Admin>>,
    Query(query): Query<OverviewQuery>,
) -> Result<Json<Overview>, Fail> {
    Ok(Json(
        admin
            .metrics
            .overview(query.window.unwrap_or_default())
            .await?,
    ))
}

/// The newest reads of one file (up to 100, kept 90 days), newest first.
#[utoipa::path(get, path = "/api/v1/files/{id}/reads", tag = "metrics",
    params(("id" = Uuid, Path)),
    responses((status = 200, body = Vec<RecentRead>)))]
pub async fn get_file_reads(
    State(admin): State<Arc<Admin>>,
    AxumPath(id): AxumPath<Uuid>,
) -> Result<Json<Vec<RecentRead>>, Fail> {
    Ok(Json(admin.metrics.item_reads(ItemId(id)).await?))
}

/// The latest 2 s sample; `/api/v1/events` sends each new one as a `live` event.
#[utoipa::path(get, path = "/api/v1/live", tag = "metrics",
    responses((status = 200, body = LiveView)))]
pub async fn get_live(State(admin): State<Arc<Admin>>) -> Json<LiveView> {
    Json(LiveView::clone(&admin.metrics.live()))
}

/// Prometheus metrics when `metrics.prometheus` is on; scrapers authenticate with
/// `Authorization: Bearer <api key>`.
#[utoipa::path(get, path = "/metrics", tag = "metrics", responses(
    (status = 200, content_type = "text/plain", body = String),
    (status = 404, description = "Prometheus metrics are turned off")))]
pub async fn get_prometheus(State(admin): State<Arc<Admin>>) -> Response {
    let accounts = {
        let config = admin.config.read().await;
        if !config.settings().metrics.prometheus {
            return StatusCode::NOT_FOUND.into_response();
        }
        config.settings().debrid.accounts.clone()
    };
    let mut text = admin.metrics.prometheus();
    debrid::export(
        &mut text,
        admin.vfs.db(),
        &accounts,
        admin.debrid.accounts(),
    )
    .await;
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response()
}

/// Counter keys that count as foreground work for idle memory trimming.
///
/// Playback, imports and cache traffic reset the idle timer; routine background health
/// checks (`p.<key>.health.bytes`) do not starve trimming.
fn is_foreground_work_key(key: &str) -> bool {
    key.starts_with("served.")
        || (key.starts_with("p.")
            && (key.ends_with(".stream.bytes") || key.ends_with(".queue.bytes")))
        || matches!(
            key,
            "cache.memory_hits" | "cache.disk_hits" | "cache.joined"
        )
}

/// Resident anonymous memory plus swap above glibc's live `in_use_bytes`.
fn allocator_overhead_bytes(process: ProcessMemory, allocator: AllocatorMemory) -> Option<u64> {
    let anon = process.rss_anon_bytes?;
    let swap = process.swap_bytes.unwrap_or(0);
    Some(
        anon.saturating_add(swap)
            .saturating_sub(allocator.in_use_bytes),
    )
}

fn slow_allocator_overhead(slow: SlowRead) -> Option<u64> {
    if !slow.process_readable {
        return None;
    }
    allocator_overhead_bytes(slow.process, slow.allocator?)
}

/// Result of checking performance settings against the container or host memory limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryBudgetWarning {
    pub estimated_bytes: u64,
    pub limit_bytes: u64,
    pub container_limited: bool,
    pub recommended_preset: Option<crate::config::Preset>,
}

/// Container or host memory limit in bytes, and whether a cgroup `memory.max` below host
/// memory enforces it. Without cgroup v2 (for example on cgroup v1) the host memory from
/// `/proc/meminfo` is the limit. Returns `None` when host memory is unreadable (outside
/// Linux).
#[must_use]
pub fn cgroup_memory_limit() -> Option<(u64, bool)> {
    let host_memory = host_memory_bytes()?;
    let max = Cgroup::find()
        .ok()
        .and_then(|cgroup| effective_memory_max(&cgroup.dir, &cgroup.root));
    Some(memory_limit(host_memory, max))
}

/// The tighter of host memory and a cgroup `memory.max`, and whether the cgroup limit is
/// the tighter one.
fn memory_limit(host_memory: u64, max: Option<u64>) -> (u64, bool) {
    let limit_bytes = max.map_or(host_memory, |m| m.min(host_memory));
    let container_limited = max.is_some_and(|m| m < host_memory);
    (limit_bytes, container_limited)
}

/// `MemTotal` from `/proc/meminfo` in bytes.
fn host_memory_bytes() -> Option<u64> {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .as_deref()
        .and_then(|meminfo| kb_field(meminfo, "MemTotal"))
}

fn estimated_working_set_bytes(
    tuning: &crate::config::Tuning,
    preset: crate::config::Preset,
) -> u64 {
    const MB: u64 = 1_000_000;
    let read_ahead = u64::from(tuning.read_ahead_memory_mb).saturating_mul(MB);
    let mem_cache = if tuning.memory_cache_enabled {
        u64::from(tuning.memory_cache_mb).saturating_mul(MB)
    } else {
        0
    };
    read_ahead
        .saturating_add(mem_cache)
        .saturating_add(preset.meta_cache_bytes())
        .saturating_add(MEMORY_BASELINE_BYTES)
}

/// Checks whether configured read-ahead, memory cache and metadata cache working set exceed
/// 85% of `limit_bytes`, recommending the highest-performance preset that fits.
#[must_use]
pub fn check_memory_budget(
    tuning: &crate::config::Tuning,
    preset: crate::config::Preset,
    limit_bytes: u64,
    container_limited: bool,
) -> Option<MemoryBudgetWarning> {
    if limit_bytes == 0 {
        return None;
    }
    let safe_bytes = (limit_bytes / 100).saturating_mul(MEMORY_WARN_PERCENT);
    let estimated_bytes = estimated_working_set_bytes(tuning, preset);
    if estimated_bytes <= safe_bytes {
        return None;
    }
    let recommended_preset = [
        crate::config::Preset::MaxPlayback,
        crate::config::Preset::Balanced,
        crate::config::Preset::LowResources,
    ]
    .into_iter()
    .find(|&candidate| estimated_working_set_bytes(&candidate.tuning(), candidate) <= safe_bytes);
    Some(MemoryBudgetWarning {
        estimated_bytes,
        limit_bytes,
        container_limited,
        recommended_preset,
    })
}

/// Logs one warning when performance settings exceed 85% of the detected memory limit.
pub fn warn_memory_budget(tuning: &crate::config::Tuning, preset: crate::config::Preset) {
    let Some((limit_bytes, container_limited)) = cgroup_memory_limit() else {
        return;
    };
    let Some(warning) = check_memory_budget(tuning, preset, limit_bytes, container_limited) else {
        return;
    };
    let reason = if warning.container_limited {
        "configured memory settings exceed 85% of the container memory limit"
    } else {
        "configured memory settings exceed 85% of host memory"
    };
    warn!(
        estimated_mb = warning.estimated_bytes / 1_000_000,
        limit_mb = warning.limit_bytes / 1_000_000,
        recommended_preset = warning.recommended_preset.map(crate::config::Preset::label),
        reason,
        "configured memory settings may cause out-of-memory kills; lower read-ahead or memory cache settings or raise the memory limit"
    );
}

/// Checks whether container anonymous memory exceeds 85% of `memory.max`, rate-limited to
/// one warning per [`MEMORY_PRESSURE_WARN_EVERY`].
fn check_anon_pressure(
    resources: &Resources,
    last_warn: &mut Option<Instant>,
    now: Instant,
) -> Option<(u64, u64)> {
    if !resources.memory_limited {
        return None;
    }
    let (anon, limit_bytes) = resources.cgroup_limit_pressure?;
    if limit_bytes == 0 {
        return None;
    }
    let threshold = (limit_bytes / 100).saturating_mul(MEMORY_WARN_PERCENT);
    if anon <= threshold {
        return None;
    }
    if last_warn
        .is_some_and(|prev| now.saturating_duration_since(prev) < MEMORY_PRESSURE_WARN_EVERY)
    {
        return None;
    }
    *last_warn = Some(now);
    Some((anon, limit_bytes))
}

/// Walks `dir` and its visible ancestors up to `root`, returning the tightest finite
/// `memory.max` in bytes.
fn effective_memory_max(dir: &Path, root: &Path) -> Option<u64> {
    let mut best: Option<u64> = None;
    for ancestor in dir.ancestors() {
        if !ancestor.starts_with(root) {
            break;
        }
        if let Some(max) = fs::read_to_string(ancestor.join("memory.max"))
            .ok()
            .as_deref()
            .and_then(limit)
        {
            best = Some(best.map_or(max, |cur| cur.min(max)));
        }
        if ancestor == root {
            break;
        }
    }
    best
}

/// Walks `dir` and its visible ancestors up to `root`, returning the tightest finite
/// `memory.max` and the highest-pressure `(anon, limit)` pair among all visible cgroups
/// enforcing a finite `memory.max` below `host_memory`.
fn read_cgroup_limits(
    dir: &Path,
    root: &Path,
    leaf_max: Option<u64>,
    leaf_anon: Option<u64>,
    host_memory: u64,
) -> (Option<u64>, Option<(u64, u64)>) {
    let mut tightest = leaf_max;
    let mut worst: Option<(u64, u64)> = None;
    let mut consider = |limit_bytes: u64, anon: Option<u64>| {
        if limit_bytes == 0 || limit_bytes >= host_memory {
            return;
        }
        let Some(anon) = anon else {
            return;
        };
        let replace = worst.is_none_or(|(best_anon, best_limit)| {
            u128::from(anon) * u128::from(best_limit)
                > u128::from(best_anon) * u128::from(limit_bytes)
        });
        if replace {
            worst = Some((anon, limit_bytes));
        }
    };
    if let Some(max) = leaf_max {
        consider(max, leaf_anon);
    }
    if dir == root {
        return (tightest, worst);
    }
    for ancestor in dir.ancestors().skip(1) {
        if !ancestor.starts_with(root) {
            break;
        }
        if let Some(max) = fs::read_to_string(ancestor.join("memory.max"))
            .ok()
            .as_deref()
            .and_then(limit)
        {
            tightest = Some(tightest.map_or(max, |cur| cur.min(max)));
            if max > 0 && max < host_memory {
                let anon = fs::read_to_string(ancestor.join("memory.stat"))
                    .ok()
                    .as_deref()
                    .and_then(|s| stat_field(s, "anon"))
                    .or(leaf_anon);
                consider(max, anon);
            }
        }
        if ancestor == root {
            break;
        }
    }
    (tightest, worst)
}

/// infinidysk's cgroup v2 directory, the visible cgroup mount root, and the host's memory.
struct Cgroup {
    root: PathBuf,
    dir: PathBuf,
    host_memory: u64,
}

/// Swap, this process's memory and allocator stats, read once a minute on a blocking thread.
#[derive(Clone, Copy)]
struct SlowRead {
    at: Instant,
    cgroup_swap_bytes: Option<u64>,
    process: ProcessMemory,
    process_readable: bool,
    allocator: Option<AllocatorMemory>,
}

impl Cgroup {
    fn find() -> Result<Self, String> {
        if !cfg!(target_os = "linux") {
            return Err("CPU and memory are reported on Linux only.".to_owned());
        }
        let own = fs::read_to_string("/proc/self/cgroup")
            .map_err(|e| format!("/proc/self/cgroup is unreadable: {e}"))?;
        let path =
            cgroup_path(&own).ok_or("This host uses cgroup v1; CPU and memory need cgroup v2.")?;
        let root = Path::new("/sys/fs/cgroup");
        // Without a private cgroup namespace the path can point outside the mount.
        let dir = [root.join(path.trim_start_matches('/')), root.to_owned()]
            .into_iter()
            .find(|d| d.join("memory.current").is_file())
            .ok_or("The cgroup memory controller is not available to this process.")?;
        let host_memory = host_memory_bytes().ok_or("/proc/meminfo has no MemTotal.")?;
        Ok(Self {
            root: root.to_owned(),
            dir,
            host_memory,
        })
    }

    /// CPU time used so far in microseconds, and resources without `cpu_cores`, the segment
    /// cache, swap and process memory.
    fn read(&self) -> Result<(u64, Resources), String> {
        let read = |name: &str| {
            fs::read_to_string(self.dir.join(name))
                .map_err(|e| format!("cgroup {name} is unreadable: {e}"))
        };
        let usec = stat_field(&read("cpu.stat")?, "usage_usec")
            .ok_or("cgroup cpu.stat has no usage_usec.")?;
        let current =
            limit(&read("memory.current")?).ok_or("cgroup memory.current is not a number.")?;
        let stat = read("memory.stat")?;
        let cache = kernel_cache(&stat).min(current);
        let leaf_max = limit(&read("memory.max")?);
        let leaf_anon = stat_field(&stat, "anon");
        let (effective_max, cgroup_limit_pressure) =
            read_cgroup_limits(&self.dir, &self.root, leaf_max, leaf_anon, self.host_memory);
        // cpu.max is missing when the cpu controller is not delegated.
        let quota = read("cpu.max").ok().as_deref().and_then(cpu_quota);
        let parallel = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let parallel = f64::from(u32::try_from(parallel).unwrap_or(u32::MAX));
        // available_parallelism rounds the quota down; a tighter cpuset still wins.
        let cpu_limit_cores = match quota {
            Some(q) if parallel >= q.floor().max(1.0) => q,
            _ => parallel,
        };
        let (memory_limit_bytes, memory_limited) = memory_limit(self.host_memory, effective_max);
        Ok((
            usec,
            Resources {
                cpu_cores: None,
                cpu_limit_cores,
                memory_process_bytes: current - cache,
                memory_segment_cache_bytes: 0,
                memory_segment_cache_limit_bytes: 0,
                memory_kernel_cache_bytes: cache,
                memory_limit_bytes,
                memory_limited,
                cgroup_memory_max_bytes: leaf_max,
                cgroup_limit_pressure,
                segment_cache_logical_bytes: 0,
                segment_cache_capacity_bytes: 0,
                cgroup_anon_bytes: leaf_anon,
                cgroup_file_bytes: stat_field(&stat, "file"),
                cgroup_kernel_bytes: stat_field(&stat, "kernel"),
                cgroup_sock_bytes: stat_field(&stat, "sock"),
                cgroup_slab_bytes: stat_field(&stat, "slab"),
                cgroup_slab_reclaimable_bytes: stat_field(&stat, "slab_reclaimable"),
                cgroup_anon_thp_bytes: stat_field(&stat, "anon_thp"),
                cgroup_shmem_bytes: stat_field(&stat, "shmem"),
                cgroup_swap_bytes: None,
                memory_events: read("memory.events").ok().map(|t| MemoryEvents::parse(&t)),
                memory_pressure: read("memory.pressure")
                    .ok()
                    .map(|t| MemoryPressure::parse(&t)),
                process_memory: ProcessMemory::default(),
            },
        ))
    }
}

/// Reads swap (when a cgroup swap path is provided), `/proc/self/status`,
/// `/proc/self/smaps_rollup` and optionally glibc `mallinfo2`.
fn read_slow(
    swap_path: Option<&Path>,
    status_path: &Path,
    smaps_rollup_path: &Path,
    now: Instant,
    read_allocator: bool,
) -> SlowRead {
    let cgroup_swap_bytes = swap_path
        .and_then(|path| fs::read_to_string(path).ok())
        .as_deref()
        .and_then(limit);
    let status = fs::read_to_string(status_path).ok();
    let smaps_rollup = fs::read_to_string(smaps_rollup_path).ok();
    let at = now_ms();
    let process_readable = status.is_some();
    let process = process_memory(
        status.as_deref().unwrap_or_default(),
        smaps_rollup.as_deref(),
        at,
        crate::logs::started_ms(),
    );
    let allocator = if read_allocator {
        let start = Instant::now();
        infinidysk_allocator::stats().map(|s| AllocatorMemory {
            at: now_ms(),
            in_use_bytes: s.in_use_bytes,
            arena_bytes: s.arena_bytes,
            mmapped_bytes: s.mmapped_bytes,
            mmapped_blocks: s.mmapped_blocks,
            free_bytes: s.free_bytes,
            sample_ms: ms(start.elapsed()),
        })
    } else {
        None
    };
    SlowRead {
        at: now,
        cgroup_swap_bytes,
        process,
        process_readable,
        allocator,
    }
}

/// Paths read during a once-a-minute slow memory sample.
struct SlowPaths {
    swap: Option<PathBuf>,
    status: PathBuf,
    smaps_rollup: PathBuf,
}

/// Refreshes `state.slow` on a blocking thread at most once every [`SLOW_READ_EVERY`].
async fn refresh_slow_slot(
    state: &Mutex<Sampled>,
    paths: SlowPaths,
    now: Instant,
    read_allocator: bool,
) {
    let last = state.lock().unwrap_or_else(PoisonError::into_inner).slow;
    if last.is_some_and(|prev| now.saturating_duration_since(prev.at) < SLOW_READ_EVERY) {
        return;
    }
    if let Ok(slow) = tokio::task::spawn_blocking(move || {
        read_slow(
            paths.swap.as_deref(),
            &paths.status,
            &paths.smaps_rollup,
            now,
            read_allocator,
        )
    })
    .await
    {
        state.lock().unwrap_or_else(PoisonError::into_inner).slow = Some(slow);
    }
}

/// Signed delta `(rss_anon_bytes + swap_bytes) - allocator.in_use_bytes`, or `None` when
/// either `rss_anon_bytes` or `swap_bytes` was not reported.
fn anon_minus_in_use_bytes(process: ProcessMemory, allocator: AllocatorMemory) -> Option<i64> {
    let anon_plus_swap = i128::from(process.rss_anon_bytes?) + i128::from(process.swap_bytes?);
    i64::try_from(anon_plus_swap - i128::from(allocator.in_use_bytes)).ok()
}

fn read_transparent_hugepage(dir: &Path) -> Option<TransparentHugepage> {
    let read = |name: &str| {
        fs::read_to_string(dir.join(name))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let thp = TransparentHugepage {
        enabled: read("enabled"),
        defrag: read("defrag"),
    };
    (thp.enabled.is_some() || thp.defrag.is_some()).then_some(thp)
}

fn read_thread_counts(task_dir: &Path) -> Option<BTreeMap<String, usize>> {
    let entries = fs::read_dir(task_dir).ok()?;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for entry in entries.flatten() {
        let Ok(comm) = fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        let name = comm.trim();
        if !name.is_empty() {
            *counts.entry(name.to_owned()).or_default() += 1;
        }
    }
    (!counts.is_empty()).then_some(counts)
}

/// The v2 entry of `/proc/self/cgroup`.
fn cgroup_path(text: &str) -> Option<&str> {
    text.lines().find_map(|l| l.strip_prefix("0::"))
}

/// A `key value` line of `cpu.stat` or `memory.stat`.
fn stat_field(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(' ')?.parse().ok())
}

/// Page cache plus reclaimable slab from `memory.stat`, the parts `MemAvailable` also counts.
fn kernel_cache(stat: &str) -> u64 {
    ["file", "slab_reclaimable"]
        .into_iter()
        .filter_map(|key| stat_field(stat, key))
        .fold(0, u64::saturating_add)
}

/// A number, or `None` for `max`.
fn limit(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// Cores from `cpu.max` (`<quota> <period>` or `max <period>`).
fn cpu_quota(text: &str) -> Option<f64> {
    let (quota, period) = text.trim().split_once(' ')?;
    let (quota, period) = (quota.parse::<u32>().ok()?, period.parse::<u32>().ok()?);
    (period > 0).then(|| f64::from(quota) / f64::from(period))
}

/// A `<key>: <n> kB` line of `/proc/meminfo` or `/proc/self/status` in bytes; `kB` is 1024
/// bytes there.
fn kb_field(text: &str, key: &str) -> Option<u64> {
    let kib: u64 = text
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    kib.checked_mul(1024)
}

/// This process's memory from `/proc/self/status` and `/proc/self/smaps_rollup`, read at
/// `at` by a process that started at `started`, both Unix milliseconds.
fn process_memory(
    status: &str,
    smaps_rollup: Option<&str>,
    at: i64,
    started: i64,
) -> ProcessMemory {
    ProcessMemory {
        at,
        uptime_ms: (at - started).max(0).cast_unsigned(),
        rss_bytes: kb_field(status, "VmRSS"),
        rss_anon_bytes: kb_field(status, "RssAnon"),
        rss_file_bytes: kb_field(status, "RssFile"),
        anon_huge_pages_bytes: smaps_rollup.and_then(|s| kb_field(s, "AnonHugePages")),
        rss_peak_bytes: kb_field(status, "VmHWM"),
        swap_bytes: kb_field(status, "VmSwap"),
        threads: status
            .lines()
            .find_map(|l| l.strip_prefix("Threads:")?.trim().parse().ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_counts_toward_the_app_that_started_it() {
        let usage = |program: &str, served| Usage {
            delivery: "fuse".to_owned(),
            program: program.to_owned(),
            reads: 1,
            served,
            open_ms: 0,
        };
        let got: Vec<_> = apps(vec![
            usage("silo", 10),
            usage("silo › ffmpeg", 5),
            usage("other › ffmpeg", 3),
            usage("ffmpeg", 1),
        ])
        .into_iter()
        .map(|a| (a.app, a.reads, a.served))
        .collect();
        assert_eq!(
            got,
            [
                ("silo".to_owned(), 2, 15),
                ("other".to_owned(), 1, 3),
                ("ffmpeg".to_owned(), 1, 1),
            ]
        );
    }

    #[test]
    fn a_stall_is_reported_once_until_it_ends() {
        let read = |id, waiting_ms, oldest_ms: Option<u64>| LiveRead {
            id,
            path: String::new(),
            delivery: "fuse",
            client: String::new(),
            opened_at: 0,
            size: 0,
            position: 0,
            served: 0,
            bps: 0,
            first_byte_ms: None,
            stalls: 0,
            stall_ms: 0,
            seeks: 0,
            traced: false,
            budget_bytes: 0,
            waiting_ms,
            handle: None,
            pending: oldest_ms
                .map(|age_ms| LivePending {
                    request: 0,
                    offset: 0,
                    size: 0,
                    age_ms,
                    stage: "order",
                    stage_ms: age_ms,
                })
                .into_iter()
                .collect(),
            head: None,
            sources: Vec::new(),
            source: "usenet",
            hosted: None,
        };
        let mut stalled = HashMap::new();
        let now = Instant::now();
        // Read 1 waits in its reader, read 2 in FUSE ordering, read 3 is fine.
        let reads = [
            read(1, Some(STALL_WARN_MS), None),
            read(2, None, Some(STALL_WARN_MS + 1)),
            read(3, Some(10), Some(10)),
        ];
        let ids = |started: Vec<&LiveRead>| started.iter().map(|r| r.id).collect::<Vec<_>>();
        let (started, ended) = stall_episodes(&mut stalled, &reads, now);
        assert_eq!(ids(started), [1, 2]);
        let mut hosted = read(4, Some(STALL_WARN_MS), None);
        hosted.hosted = Some(LiveHosted {
            account: Uuid::nil(),
            service: "torbox",
        });
        let reason = stall_reason(&hosted);
        assert_eq!(reason, "the debrid service has not sent the data yet");
        assert_eq!(ended.len(), 0);
        let (started, _) = stall_episodes(&mut stalled, &reads, now + SAMPLE_EVERY);
        assert_eq!(ids(started), [0; 0], "warned once per episode");
        // Read 1 got data, read 2 closed.
        let reads = [read(1, None, None)];
        let (_, mut ended) = stall_episodes(&mut stalled, &reads, now + SAMPLE_EVERY);
        ended.sort_by_key(|e| e.0);
        let ended: Vec<(u64, bool)> = ended.iter().map(|e| (e.0, e.2)).collect();
        assert_eq!(ended, [(1, true), (2, false)]);
        assert_eq!(stalled.len(), 0);
    }

    #[test]
    fn cgroup_files_parse() {
        assert_eq!(
            cgroup_path("0::/system.slice/x.service\n"),
            Some("/system.slice/x.service")
        );
        assert_eq!(cgroup_path("12:memory:/docker/abc\n"), None);
        let stat = "anon 100\nfile 2048\nfile_mapped 7\n";
        assert_eq!(stat_field(stat, "file"), Some(2048));
        let stat = "file 2048\nslab_reclaimable 512\nslab_unreclaimable 64\n";
        assert_eq!(kernel_cache(stat), 2560);
        assert_eq!(kernel_cache("anon 1\n"), 0);
        assert_eq!(
            stat_field("usage_usec 42\nuser_usec 1\n", "usage_usec"),
            Some(42)
        );
        assert_eq!(limit("max\n"), None);
        assert_eq!(limit("4000000000\n"), Some(4_000_000_000));
        assert_eq!(cpu_quota("150000 100000\n"), Some(1.5));
        assert_eq!(cpu_quota("max 100000\n"), None);
        assert_eq!(
            kb_field("MemTotal:       16 kB\nMemFree: 1 kB\n", "MemTotal"),
            Some(16 * 1024)
        );
        // Any order, unknown lines ignored, a missing line is none; kB is 1024 bytes.
        let status = "Name:\tinfinidysk\nVmHWM:\t    3000 kB\nVmRSS:\t    2000 kB\n\
            RssAnon:\t    1500 kB\nRssFile:\t     500 kB\nRssShmem:\t       0 kB\nThreads:\t42\n";
        let rollup = "Rss:\t\t    2000 kB\nAnonHugePages:\t     512 kB\n";
        assert_eq!(
            serde_json::to_value(process_memory(status, Some(rollup), 61_000, 1_000))
                .expect("process memory serializes"),
            serde_json::json!({
                "at": 61_000,
                "uptime_ms": 60_000,
                "rss_bytes": 2000 * 1024,
                "rss_anon_bytes": 1500 * 1024,
                "rss_file_bytes": 500 * 1024,
                "anon_huge_pages_bytes": 512 * 1024,
                "rss_peak_bytes": 3000 * 1024,
                "swap_bytes": null,
                "threads": 42,
            })
        );
        assert_eq!(
            kb_field(&format!("VmSwap:\t{} kB\n", u64::MAX), "VmSwap"),
            None,
            "a value that overflows bytes is unavailable"
        );
    }

    #[test]
    fn cgroup_read_splits_memory_into_app_and_kernel_cache() {
        let dir = std::env::temp_dir().join(format!("infinidysk-cgroup-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir is writable");
        let write = |name: &str, text: &str| {
            fs::write(dir.join(name), text).expect("temp dir is writable");
        };
        write("cpu.stat", "usage_usec 42\n");
        write("cpu.max", "max 100000\n");
        write("memory.max", "max\n");
        write(
            "memory.stat",
            "slab 576\nanon_thp 64\nfile_mapped 7\nanon 100\nshmem 32\nfile 2048\n\
             slab_reclaimable 512\nslab_unreclaimable 64\nsock 16\n",
        );
        let cgroup = Cgroup {
            root: dir.clone(),
            dir: dir.clone(),
            host_memory: 1 << 40,
        };

        write("memory.current", "4096\n");
        let (usec, mut r) = cgroup.read().expect("all cgroup files exist");
        assert_eq!(usec, 42);
        assert_eq!(r.memory_kernel_cache_bytes, 2560);
        assert_eq!(r.memory_process_bytes, 1536);
        assert_eq!(r.memory_limit_bytes, 1 << 40);
        assert!(!r.memory_limited);
        assert_eq!(
            [
                r.cgroup_anon_bytes,
                r.cgroup_file_bytes,
                r.cgroup_kernel_bytes,
                r.cgroup_sock_bytes,
                r.cgroup_slab_bytes,
                r.cgroup_slab_reclaimable_bytes,
                r.cgroup_anon_thp_bytes,
                r.cgroup_shmem_bytes,
            ],
            [
                Some(100),
                Some(2048),
                None,
                Some(16),
                Some(576),
                Some(512),
                Some(64),
                Some(32)
            ]
        );
        let json = serde_json::to_value(r).expect("resources serialize");
        let mut keys: Vec<&str> = json
            .as_object()
            .expect("resources serialize as an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "cgroup_anon_bytes",
                "cgroup_anon_thp_bytes",
                "cgroup_file_bytes",
                "cgroup_kernel_bytes",
                "cgroup_shmem_bytes",
                "cgroup_slab_bytes",
                "cgroup_slab_reclaimable_bytes",
                "cgroup_sock_bytes",
                "cgroup_swap_bytes",
                "cpu_cores",
                "cpu_limit_cores",
                "memory_events",
                "memory_kernel_cache_bytes",
                "memory_limit_bytes",
                "memory_limited",
                "memory_pressure",
                "memory_process_bytes",
                "memory_segment_cache_bytes",
                "memory_segment_cache_limit_bytes",
                "process_memory",
                "segment_cache_capacity_bytes",
                "segment_cache_logical_bytes",
            ]
        );
        // More cached than app memory: the old field stays capped, the new one does not.
        r.set_segment_cache(&CacheStats {
            memory_enabled: true,
            memory_bytes: 4096,
            memory_capacity: 8192,
            ..CacheStats::default()
        });
        assert_eq!(
            (r.memory_segment_cache_bytes, r.segment_cache_logical_bytes),
            (1536, 4096)
        );
        assert_eq!(
            (
                r.memory_segment_cache_limit_bytes,
                r.segment_cache_capacity_bytes
            ),
            (8192, 8192)
        );
        // Turned off: the limit reads 0, the raw capacity stays.
        r.set_segment_cache(&CacheStats {
            memory_capacity: 8192,
            ..CacheStats::default()
        });
        assert_eq!(
            (
                r.memory_segment_cache_limit_bytes,
                r.segment_cache_capacity_bytes
            ),
            (0, 8192)
        );

        // The stat can briefly exceed memory.current; the cache is clamped.
        write("memory.current", "2000\n");
        let (_, r) = cgroup.read().expect("all cgroup files exist");
        assert_eq!(r.memory_kernel_cache_bytes, 2000);
        assert_eq!(r.memory_process_bytes, 0);
        // Without memory.events and memory.pressure (no PSI) they are unavailable.
        assert_eq!((r.memory_events, r.memory_pressure), (None, None));

        write(
            "memory.events",
            "low 0\nhigh 12\nmax 3\noom 1\noom_kill 1\noom_group_kill 0\n",
        );
        write(
            "memory.pressure",
            "some avg10=1.50 avg60=0.25 avg300=0.00 total=123456\n\
             full avg10=0.00 avg60=0.00 avg300=0.00 total=789\n",
        );
        let (_, r) = cgroup.read().expect("all cgroup files exist");
        assert_eq!(
            r.memory_events,
            Some(MemoryEvents {
                low: Some(0),
                high: Some(12),
                max: Some(3),
                oom: Some(1),
                oom_kill: Some(1),
            })
        );
        let pressure = r.memory_pressure.expect("pressure was read");
        assert_eq!(
            pressure.some,
            Some(Psi {
                avg10: 1.5,
                avg60: 0.25,
                avg300: 0.0,
                total_us: 123_456,
            })
        );
        assert_eq!(pressure.full.map(|p| p.total_us), Some(789));
        // An older kernel without the `full` line.
        assert_eq!(
            MemoryPressure::parse("some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n").full,
            None
        );
        let sample = serde_json::to_value(ResourceSample::of(7, &r)).expect("sample serializes");
        assert_eq!(sample["memory_current_bytes"], 2000);
        assert_eq!(sample["events"]["high"], 12);
        assert_eq!(sample["pressure"]["some"]["total_us"], 123_456);

        fs::remove_dir_all(&dir).expect("temp dir is removable");
    }

    #[tokio::test]
    async fn swap_and_process_memory_are_read_once_a_minute() {
        let dir = std::env::temp_dir().join(format!("infinidysk-cgroup-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir is writable");
        let start = Instant::now();
        let swap = dir.join("memory.swap.current");
        let status = dir.join("status");
        let rollup = dir.join("smaps_rollup");
        let state = Mutex::new(Sampled::default());
        let paths = || SlowPaths {
            swap: Some(swap.clone()),
            status: status.clone(),
            smaps_rollup: rollup.clone(),
        };

        // Missing files are unavailable, not 0.
        refresh_slow_slot(&state, paths(), start, false).await;
        let first = state.lock().unwrap().slow.expect("first slow sample");
        assert_eq!(
            (
                first.cgroup_swap_bytes,
                first.process.rss_bytes,
                first.process_readable
            ),
            (None, None, false)
        );
        fs::write(&swap, "4096\n").expect("temp dir is writable");
        fs::write(&status, "VmRSS:\t       2 kB\n").expect("temp dir is writable");
        fs::write(&rollup, "AnonHugePages:\t    2048 kB\n").expect("temp dir is writable");
        refresh_slow_slot(&state, paths(), start + SAMPLE_EVERY, false).await;
        let kept = state.lock().unwrap().slow.expect("kept slow sample");
        assert_eq!(
            (kept.at, kept.cgroup_swap_bytes, kept.process.rss_bytes),
            (start, None, None),
            "a sample 2 s later reuses the last read"
        );
        refresh_slow_slot(&state, paths(), start + SLOW_READ_EVERY, false).await;
        let next = state.lock().unwrap().slow.expect("refreshed slow sample");
        assert_eq!(
            (
                next.at,
                next.cgroup_swap_bytes,
                next.process.rss_bytes,
                next.process.anon_huge_pages_bytes,
                next.process_readable,
            ),
            (
                start + SLOW_READ_EVERY,
                Some(4096),
                Some(2048),
                Some(2048 * 1024),
                true,
            )
        );
        // Process memory still works when cgroup is unavailable (swap = None).
        let no_cgroup = read_slow(None, &status, &rollup, start + SLOW_READ_EVERY, false);
        assert_eq!(
            (
                no_cgroup.cgroup_swap_bytes,
                no_cgroup.process.rss_bytes,
                no_cgroup.process_readable
            ),
            (None, Some(2048), true)
        );
        // Missing or unreadable after a good read: the old values are not kept.
        fs::remove_file(&swap).expect("temp file is removable");
        fs::remove_file(&status).expect("temp file is removable");
        fs::create_dir(&status).expect("temp dir is writable");
        refresh_slow_slot(&state, paths(), start + 2 * SLOW_READ_EVERY, false).await;
        let failed = state.lock().unwrap().slow.expect("failed slow sample");
        assert_eq!(
            (
                failed.cgroup_swap_bytes,
                failed.process.rss_bytes,
                failed.process_readable
            ),
            (None, None, false)
        );

        fs::remove_dir_all(&dir).expect("temp dir is removable");
    }

    #[test]
    fn anon_minus_in_use_preserves_negative_deltas_for_untouched_allocations() {
        let make = |anon: Option<u64>, swap: Option<u64>, in_use: u64| {
            anon_minus_in_use_bytes(
                ProcessMemory {
                    rss_anon_bytes: anon,
                    swap_bytes: swap,
                    ..ProcessMemory::default()
                },
                AllocatorMemory {
                    in_use_bytes: in_use,
                    ..AllocatorMemory::default()
                },
            )
        };
        assert_eq!(make(Some(100_000), Some(10_000), 60_000), Some(50_000));
        assert_eq!(make(Some(60_000), Some(0), 60_000), Some(0));
        // Reserved but untouched decode buffer capacity makes in_use exceed RssAnon.
        assert_eq!(make(Some(20_000), Some(0), 35_000), Some(-15_000));
        // Partial readings without RssAnon or VmSwap return None instead of assuming zero.
        assert_eq!(make(Some(20_000), None, 35_000), None);
        assert_eq!(make(None, Some(10_000), 10_000), None);
    }

    #[tokio::test]
    async fn prometheus_counts_a_read_as_waiting_only_until_its_bytes_arrive() {
        use infinidysk_core::{BlobId, FileMeta, ItemKind, NzbFile, Segment, Segments, blob};
        use infinidysk_db::{Db, Item};
        use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_stream::Budget;
        use infinidysk_testkit::{LoopbackServer, post};
        use infinidysk_vfs::{Node, Origin};
        use tokio::io::AsyncReadExt as _;

        const SIZE: usize = 4096;
        const LIMIT: Duration = Duration::from_secs(5);
        let articles = post("w", "f.bin", &[0x42; SIZE], SIZE);
        let id = articles[0].message_id.clone();
        let server = LoopbackServer::start(articles).await.unwrap();
        let (arrived, release) = server.hold_article(&id);
        let port = server.addr().port();
        let pool = Pool::new(
            Endpoint::new("127.0.0.1", port, TlsMode::Plain, None, LIMIT).unwrap(),
            PoolConfig {
                max_connections: 1,
                pipeline_depth: 1,
                idle_timeout: LIMIT,
                min_connections: 0,
            },
            Downloads::new(1),
        )
        .unwrap();
        let client = Client::new([Provider {
            pool,
            key: String::new(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]);

        let db = Db::connect("sqlite::memory:").await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let meta = FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: vec![Segment {
                    id,
                    size: u32::try_from(SIZE).unwrap(),
                    fallbacks: Vec::new(),
                }],
                sizes_trusted: true,
                ..Segments::default()
            },
            proof: None,
        });
        let blob_id = BlobId::new();
        let mut file = Item::child(&content, "f.bin", ItemKind::NzbFile).unwrap();
        file.size = Some(SIZE as u64);
        file.meta_blob = Some(blob_id);
        let encoded = blob::encode_meta(&meta).unwrap();
        db.insert(std::slice::from_ref(&file), &[(blob_id, &encoded)])
            .await
            .unwrap();
        let vfs = Vfs::new(db, Arc::new(client), Budget::new(1 << 20), 0, "/mnt");
        let node = Node::Item(file);
        let open = async || {
            let origin = Origin {
                delivery: Delivery::WebDav,
                client: "test".into(),
                player: None,
            };
            vfs.open(&node, origin).await.unwrap().unwrap()
        };
        let gauges = || {
            let mut out = String::new();
            write_reads_prometheus(&mut out, &vfs.sessions().open());
            let value = |name: &str| {
                out.lines()
                    .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap()
            };
            (
                value("infinidysk_open_reads"),
                value("infinidysk_waiting_reads"),
            )
        };

        assert_eq!(gauges(), (0, 0));
        let idle = open().await;
        let mut reader = open().await;
        assert_eq!(gauges(), (2, 0), "open, but nobody reads");

        let mut bytes = [0; 64];
        {
            let mut read = std::pin::pin!(reader.read_exact(&mut bytes));
            tokio::select! {
                biased;
                result = &mut read => panic!("read finished while its article was held: {result:?}"),
                arrived = tokio::time::timeout(LIMIT, arrived) => arrived.unwrap().unwrap(),
            }
            assert_eq!(gauges(), (2, 1), "one read waits for its article");
            release.send(()).unwrap();
            tokio::time::timeout(LIMIT, read).await.unwrap().unwrap();
        }
        assert_eq!(bytes, [0x42; 64]);
        assert_eq!(gauges(), (2, 0), "the bytes arrived");

        drop((idle, reader));
        assert_eq!(gauges(), (0, 0));
    }

    #[test]
    fn prometheus_exports_finite_cgroup_memory_max_even_at_or_above_host_ram() {
        let dir = std::env::temp_dir().join(format!("infinidysk-cgmax-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("temp dir is writable");
        fs::write(dir.join("cpu.stat"), "usage_usec 10\n").expect("writable");
        fs::write(dir.join("memory.current"), "1000\n").expect("writable");
        fs::write(dir.join("memory.stat"), "anon 600\nfile 400\n").expect("writable");

        let host_memory = 4_000_000_000_u64;
        let cgroup = Cgroup {
            root: dir.clone(),
            dir: dir.clone(),
            host_memory,
        };
        let render = |resources: Resources| {
            let mut out = String::new();
            let cache = CacheStats::default();
            write_memory_prometheus(
                &mut out,
                &MemoryPrometheus {
                    article_budget_bytes: 0,
                    article_budget_cap: 0,
                    decoding_articles_bytes: 0,
                    cache: &cache,
                    vfs_meta: infinidysk_vfs::MetaCacheStats::default(),
                    process: None,
                    resources: Some(resources),
                    allocator: None,
                    trims: None,
                },
            );
            out
        };

        // Finite memory.max below host RAM: dashboard limited, Prometheus exports raw max.
        fs::write(dir.join("memory.max"), "2000000000\n").expect("writable");
        let (_, half) = cgroup.read().expect("read cgroup");
        assert!(half.memory_limited);
        assert_eq!(half.memory_limit_bytes, 2_000_000_000);
        assert!(render(half).contains("infinidysk_cgroup_memory_limit_bytes 2000000000"));

        // Finite memory.max equal to host RAM: dashboard stays unlimited, Prometheus still exports it.
        fs::write(dir.join("memory.max"), format!("{host_memory}\n")).expect("writable");
        let (_, equal) = cgroup.read().expect("read cgroup");
        assert!(!equal.memory_limited);
        assert_eq!(equal.memory_limit_bytes, host_memory);
        assert!(render(equal).contains("infinidysk_cgroup_memory_limit_bytes 4000000000"));

        // Finite memory.max above host RAM: dashboard caps to host RAM, Prometheus exports raw max.
        fs::write(dir.join("memory.max"), "5000000000\n").expect("writable");
        let (_, above) = cgroup.read().expect("read cgroup");
        assert!(!above.memory_limited);
        assert_eq!(above.memory_limit_bytes, host_memory);
        assert!(render(above).contains("infinidysk_cgroup_memory_limit_bytes 5000000000"));

        // Unset ("max"): omitted from Prometheus.
        fs::write(dir.join("memory.max"), "max\n").expect("writable");
        let (_, unset) = cgroup.read().expect("read cgroup");
        assert!(!unset.memory_limited);
        assert!(!render(unset).contains("infinidysk_cgroup_memory_limit_bytes"));

        fs::remove_dir_all(&dir).expect("temp dir is removable");
    }

    #[test]
    fn memory_prometheus_and_proc_helpers_report_process_allocator_and_thp() {
        let dir = std::env::temp_dir().join(format!("infinidysk-memdiag-{}", Uuid::new_v4()));
        let task = dir.join("task");
        let thp = dir.join("thp");
        fs::create_dir_all(task.join("100")).expect("temp dir is writable");
        fs::create_dir_all(task.join("101")).expect("temp dir is writable");
        fs::create_dir_all(task.join("102")).expect("temp dir is writable");
        fs::create_dir_all(&thp).expect("temp dir is writable");
        fs::write(task.join("100/comm"), "tokio-rt-worker\n").expect("writable");
        fs::write(task.join("101/comm"), "tokio-rt-worker\n").expect("writable");
        fs::write(task.join("102/comm"), "sqlx-sqlite\n").expect("writable");
        fs::write(thp.join("enabled"), "[always] madvise never\n").expect("writable");
        fs::write(thp.join("defrag"), "always defer [madvise] never\n").expect("writable");

        assert_eq!(
            read_thread_counts(&task),
            Some(BTreeMap::from([
                ("sqlx-sqlite".to_owned(), 1),
                ("tokio-rt-worker".to_owned(), 2),
            ]))
        );
        assert_eq!(
            read_transparent_hugepage(&thp),
            Some(TransparentHugepage {
                enabled: Some("[always] madvise never".to_owned()),
                defrag: Some("always defer [madvise] never".to_owned()),
            })
        );
        fs::remove_dir_all(&dir).expect("temp dir is removable");

        let mut out = String::new();
        let cache = CacheStats {
            memory_bytes: 20_000,
            memory_capacity: 500_000,
            ..CacheStats::default()
        };
        write_memory_prometheus(
            &mut out,
            &MemoryPrometheus {
                article_budget_bytes: 10_000,
                article_budget_cap: 600_000,
                decoding_articles_bytes: 1_500,
                cache: &cache,
                vfs_meta: infinidysk_vfs::MetaCacheStats {
                    bytes: 4_000,
                    capacity: 64_000_000,
                    items: 3,
                },
                process: Some(ProcessMemory {
                    rss_bytes: Some(100_000),
                    rss_anon_bytes: Some(80_000),
                    rss_file_bytes: Some(20_000),
                    anon_huge_pages_bytes: Some(4096),
                    swap_bytes: Some(0),
                    threads: Some(12),
                    ..ProcessMemory::default()
                }),
                resources: None,
                allocator: Some(AllocatorMemory {
                    in_use_bytes: 50_000,
                    arena_bytes: 70_000,
                    mmapped_bytes: 10_000,
                    ..AllocatorMemory::default()
                }),
                trims: Some((2, 30_000)),
            },
        );
        for expected in [
            "infinidysk_memory_article_budget_bytes 10000",
            "infinidysk_memory_decoding_articles_bytes 1500",
            "infinidysk_memory_segment_cache_bytes 20000",
            "infinidysk_memory_vfs_meta_bytes 4000",
            "infinidysk_process_resident_memory_bytes 100000",
            "infinidysk_process_anon_memory_bytes 80000",
            "infinidysk_process_anon_huge_pages_bytes 4096",
            "infinidysk_process_threads 12",
            "infinidysk_allocator_in_use_bytes 50000",
            "infinidysk_allocator_arena_bytes 70000",
            "infinidysk_allocator_mmapped_bytes 10000",
            "infinidysk_allocator_trim_total 2",
            "infinidysk_allocator_trim_released_bytes_total 30000",
        ] {
            assert!(out.contains(expected), "missing `{expected}` in:\n{out}");
        }
    }

    #[test]
    fn a_bucket_splits_provider_traffic_by_workload() {
        let (ok, missing) = (Outcome::Retrieved.label(), Outcome::NotFound.label());
        let mut point = Point::default();
        for (key, value) in [
            ("p.a.stream.bytes".to_owned(), 100),
            ("p.b.stream.bytes".to_owned(), 50),
            ("p.a.queue.bytes".to_owned(), 7),
            ("p.a.health.bytes".to_owned(), 3),
            (format!("p.a.queue.{ok}"), 2),
            (format!("p.b.stream.{missing}"), 1),
            ("served.fuse".to_owned(), 90),
        ] {
            tally(&mut point, &key, value);
        }
        let bytes = (point.stream_bytes, point.queue_bytes, point.health_bytes);
        assert_eq!(bytes, (150, 7, 3));
        assert_eq!((point.fetched, point.served), (160, 90));
        assert_eq!(
            (point.stream, point.queue, point.health, point.missing),
            (1, 2, 0, 1)
        );
    }

    #[test]
    fn an_outage_lasts_until_the_breaker_closes_and_keeps_its_key() {
        let mut open = HashMap::new();
        let none: Vec<BreakerEvent> = Vec::new();
        assert_eq!(track_outages(&mut open, [("k1", "Name")], 1_000), none);
        // Failed probes keep it open well past the first cooldown; a rename changes nothing.
        assert_eq!(track_outages(&mut open, [("k1", "Renamed")], 200_000), none);
        let ended = track_outages(&mut open, [], 250_000);
        assert_eq!(
            ended,
            [BreakerEvent {
                at: 1_000,
                provider_key: Some("k1".to_owned()),
                provider: "Name".to_owned(),
                open_ms: 249_000,
            }]
        );
        assert!(open.is_empty());
    }

    #[test]
    fn all_time_history_draws_weeks_once_days_would_crowd_it() {
        assert_eq!(Window::All.shape(0).2, DAY_MS);
        assert_eq!(Window::All.shape(DAILY_BARS * DAY_MS).2, DAY_MS);
        assert_eq!(Window::All.shape(DAILY_BARS * DAY_MS + 1).2, 7 * DAY_MS);
        assert_eq!(Window::Month.shape(400 * DAY_MS).2, 8 * HOUR_MS);
    }

    #[test]
    fn an_import_is_idle_from_its_last_answer_or_step_and_is_forgotten_when_it_ends() {
        let snapshot = |answered, step| Snapshot {
            percent: 99,
            step,
            eta: None,
            answered,
        };
        let (a, b) = (JobId(Uuid::from_u128(1)), JobId(Uuid::from_u128(2)));
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut idle = ImportIdle::default();
        let secs = |idle: Vec<Duration>| idle.iter().map(Duration::as_secs).collect::<Vec<_>>();

        let first = [
            (a, snapshot(10, Step::Checking)),
            (b, snapshot(0, Step::Headers)),
        ];
        assert_eq!(secs(idle.sample(&first, at(0))), [0, 0]);
        // `a` gets an answer, `b` stands still.
        let second = [
            (a, snapshot(11, Step::Checking)),
            (b, snapshot(0, Step::Headers)),
        ];
        assert_eq!(secs(idle.sample(&second, at(2))), [0, 2]);
        assert_eq!(secs(idle.sample(&second, at(90))), [88, 90]);
        // A new step counts as progress, also without an answer.
        let third = [(a, snapshot(11, Step::Verifying))];
        assert_eq!(secs(idle.sample(&third, at(92))), [0]);
        // `b` ended, so a later attempt of the same job starts fresh.
        assert_eq!(secs(idle.sample(&second, at(94))), [0, 0]);
    }

    #[test]
    fn percentile_interpolates_inside_the_bucket() {
        let mut buckets = [0; LATENCY_BUCKETS];
        // 10 requests in [512, 1024) µs, 10 in [1024, 2048) µs.
        buckets[10] = 10;
        buckets[11] = 10;
        assert_eq!(percentile(&buckets, 500), Some(1024));
        assert_eq!(percentile(&buckets, 950), Some(1024 + 1024 * 9 / 10));
        assert_eq!(percentile(&[0; LATENCY_BUCKETS], 500), None);
    }

    #[test]
    fn workloads_split_provider_traffic_by_who_asked() {
        let (ok, missing, cancelled) = (
            Outcome::Retrieved.label(),
            Outcome::NotFound.label(),
            Outcome::Cancelled.label(),
        );
        let sums: HashMap<String, u64> = [
            ("p.a.stream.bytes".to_owned(), 100),
            ("p.b.stream.bytes".to_owned(), 50),
            ("p.a.health.bytes".to_owned(), 7),
            (format!("p.a.stream.{ok}"), 3),
            (format!("p.b.stream.{missing}"), 2),
            (format!("p.a.stream.{cancelled}"), 9),
            ("p.a.trips".to_owned(), 1),
        ]
        .into_iter()
        .collect();
        let split: Vec<_> = workloads(&sums)
            .iter()
            .map(|w| (w.workload, w.bytes, w.requests, w.missing))
            .collect();
        assert_eq!(
            split,
            [
                ("stream", 150, 5, 2),
                ("queue", 0, 0, 0),
                ("health", 7, 0, 0)
            ]
        );
    }

    #[test]
    fn foreground_work_keys_exclude_background_health_traffic() {
        for key in [
            "served.fuse",
            "served.webdav",
            "served.strm",
            "p.news.stream.bytes",
            "p.my.provider.queue.bytes",
            "cache.memory_hits",
            "cache.disk_hits",
            "cache.joined",
        ] {
            assert!(is_foreground_work_key(key), "expected foreground: {key}");
        }
        for key in [
            "p.news.health.bytes",
            "p.my.provider.health.bytes",
            "p.news.health.retrieved",
            "p.news.trips",
            "health.healthy",
            "cache.misses",
        ] {
            assert!(!is_foreground_work_key(key), "expected background: {key}");
        }
    }

    #[test]
    fn slow_allocator_overhead_adds_swap_and_subtracts_live_heap() {
        let now = Instant::now();
        let make =
            |readable: bool, anon: Option<u64>, swap: Option<u64>, in_use: Option<u64>| SlowRead {
                at: now,
                cgroup_swap_bytes: None,
                process: ProcessMemory {
                    rss_anon_bytes: anon,
                    swap_bytes: swap,
                    ..ProcessMemory::default()
                },
                process_readable: readable,
                allocator: in_use.map(|in_use_bytes| AllocatorMemory {
                    at: 1,
                    in_use_bytes,
                    arena_bytes: in_use_bytes,
                    mmapped_bytes: 0,
                    mmapped_blocks: 0,
                    free_bytes: 0,
                    sample_ms: 0,
                }),
            };
        assert_eq!(
            slow_allocator_overhead(make(
                true,
                Some(200_000_000),
                Some(10_000_000),
                Some(120_000_000)
            )),
            Some(90_000_000)
        );
        assert_eq!(
            slow_allocator_overhead(make(true, Some(50_000_000), None, Some(80_000_000))),
            Some(0)
        );
        assert_eq!(
            slow_allocator_overhead(make(false, Some(200_000_000), None, Some(100_000_000))),
            None
        );
        assert_eq!(
            slow_allocator_overhead(make(true, Some(200_000_000), None, None)),
            None
        );
    }

    #[test]
    fn memory_limit_uses_host_memory_without_a_tighter_cgroup_limit() {
        // No cgroup v2 `memory.max` (cgroup v1 or `max`): host memory is the limit.
        assert_eq!(memory_limit(1_000_000_000, None), (1_000_000_000, false));
        assert_eq!(
            memory_limit(4_000_000_000, Some(1_000_000_000)),
            (1_000_000_000, true)
        );
        assert_eq!(
            memory_limit(1_000_000_000, Some(4_000_000_000)),
            (1_000_000_000, false)
        );
    }

    #[test]
    fn memory_budget_check_warns_above_85_percent_and_recommends_fitting_preset() {
        use crate::config::Preset;

        // Balanced default = 600 + 600 + 64 + 150 = 1,414 MB.
        let balanced = Preset::Balanced.tuning();
        assert_eq!(
            check_memory_budget(&balanced, Preset::Balanced, 2_000_000_000, true),
            None
        );
        let warn_1g = check_memory_budget(&balanced, Preset::Balanced, 1_000_000_000, true)
            .expect("balanced exceeds 85% of 1 GB");
        assert_eq!(warn_1g.estimated_bytes, 1_414_000_000);
        assert_eq!(warn_1g.recommended_preset, Some(Preset::LowResources));

        // Disabling memory cache brings Balanced down to 814 MB (<= 850 MB for 1 GB).
        let mut no_mem_cache = balanced;
        no_mem_cache.memory_cache_enabled = false;
        assert_eq!(
            check_memory_budget(&no_mem_cache, Preset::Balanced, 1_000_000_000, true),
            None
        );

        // MaxPlayback default = 2000 + 1250 + 128 + 150 = 3,528 MB -> recommends Balanced on 3 GB.
        let max_pb = Preset::MaxPlayback.tuning();
        let warn_3g = check_memory_budget(&max_pb, Preset::MaxPlayback, 3_000_000_000, true)
            .expect("max_playback exceeds 85% of 3 GB");
        assert_eq!(warn_3g.recommended_preset, Some(Preset::Balanced));

        // Very tight limit where even LowResources (416 MB) cannot fit.
        let low = Preset::LowResources.tuning();
        let warn_tiny = check_memory_budget(&low, Preset::LowResources, 400_000_000, true)
            .expect("low_resources exceeds 85% of 400 MB");
        assert_eq!(warn_tiny.recommended_preset, None);
    }

    #[test]
    fn anon_pressure_warns_only_for_limited_containers_with_cooldown() {
        let start = Instant::now();
        let mut last_warn = None;
        let mut resources = Resources {
            cpu_cores: None,
            cpu_limit_cores: 4.0,
            memory_process_bytes: 0,
            memory_segment_cache_bytes: 0,
            memory_segment_cache_limit_bytes: 0,
            memory_kernel_cache_bytes: 0,
            memory_limit_bytes: 1_000_000_000,
            memory_limited: false,
            cgroup_memory_max_bytes: None,
            cgroup_limit_pressure: Some((900_000_000, 1_000_000_000)),
            segment_cache_logical_bytes: 0,
            segment_cache_capacity_bytes: 0,
            cgroup_anon_bytes: Some(900_000_000),
            cgroup_file_bytes: None,
            cgroup_kernel_bytes: None,
            cgroup_sock_bytes: None,
            cgroup_slab_bytes: None,
            cgroup_slab_reclaimable_bytes: None,
            cgroup_anon_thp_bytes: None,
            cgroup_shmem_bytes: None,
            cgroup_swap_bytes: None,
            memory_events: None,
            memory_pressure: None,
            process_memory: ProcessMemory::default(),
        };
        // Unlimited host: no warning.
        assert_eq!(check_anon_pressure(&resources, &mut last_warn, start), None);

        // Limited container above 85% triggers once, then respects 15-minute cooldown.
        resources.memory_limited = true;
        assert_eq!(
            check_anon_pressure(&resources, &mut last_warn, start),
            Some((900_000_000, 1_000_000_000))
        );
        assert_eq!(
            check_anon_pressure(&resources, &mut last_warn, start + Duration::from_mins(14)),
            None
        );
        assert_eq!(
            check_anon_pressure(&resources, &mut last_warn, start + Duration::from_mins(15)),
            Some((900_000_000, 1_000_000_000))
        );

        // At or below 85% does not warn.
        resources.cgroup_limit_pressure = Some((850_000_000, 1_000_000_000));
        assert_eq!(
            check_anon_pressure(&resources, &mut last_warn, start + Duration::from_mins(35)),
            None
        );
    }

    #[test]
    fn parent_cgroup_memory_limit_drives_startup_budget_and_live_pressure() {
        use crate::config::Preset;

        let root = std::env::temp_dir().join(format!("infinidysk-cgparent-{}", Uuid::new_v4()));
        let slice = root.join("system.slice");
        let leaf = slice.join("infinidysk.service");
        fs::create_dir_all(&leaf).expect("temp dir is writable");
        fs::write(leaf.join("cpu.stat"), "usage_usec 10\n").expect("writable");
        fs::write(leaf.join("memory.current"), "450000000\n").expect("writable");
        fs::write(leaf.join("memory.stat"), "anon 400000000\nfile 50000000\n").expect("writable");
        fs::write(leaf.join("memory.max"), "max\n").expect("writable");
        // Parent slice enforces 1 GB with 900 MB total anonymous usage (self + siblings).
        fs::write(slice.join("memory.max"), "1000000000\n").expect("writable");
        fs::write(slice.join("memory.stat"), "anon 900000000\nfile 50000000\n").expect("writable");

        // Startup budget path walks ancestors up to `root`.
        let effective = effective_memory_max(&leaf, &root);
        assert_eq!(effective, Some(1_000_000_000));
        let (limit_bytes, limited) = memory_limit(16_000_000_000, effective);
        assert_eq!((limit_bytes, limited), (1_000_000_000, true));
        let budget_warn = check_memory_budget(
            &Preset::Balanced.tuning(),
            Preset::Balanced,
            limit_bytes,
            limited,
        )
        .expect("balanced exceeds 1 GB parent slice");
        assert_eq!(budget_warn.recommended_preset, Some(Preset::LowResources));

        // Live sampler uses the parent slice for effective limit and pressure, while keeping
        // the raw leaf `memory.max` (`None`) separate for Prometheus.
        let cgroup = Cgroup {
            root: root.clone(),
            dir: leaf.clone(),
            host_memory: 16_000_000_000,
        };
        let (_, resources) = cgroup.read().expect("read leaf + parent cgroup");
        assert!(resources.memory_limited);
        assert_eq!(resources.memory_limit_bytes, 1_000_000_000);
        assert_eq!(resources.cgroup_memory_max_bytes, None);
        assert_eq!(resources.cgroup_anon_bytes, Some(400_000_000));
        let mut last_warn = None;
        assert_eq!(
            check_anon_pressure(&resources, &mut last_warn, Instant::now()),
            Some((900_000_000, 1_000_000_000))
        );

        // Even with a tighter leaf limit at 80% (400 / 500 MB), live pressure still detects
        // sibling pressure on the 1 GB parent slice at 90% (900 / 1,000 MB), while Prometheus
        // exports the leaf's raw 500 MB limit.
        fs::write(leaf.join("memory.max"), "500000000\n").expect("writable");
        let (_, tight_leaf) = cgroup.read().expect("read tight leaf");
        assert_eq!(tight_leaf.memory_limit_bytes, 500_000_000);
        assert_eq!(tight_leaf.cgroup_memory_max_bytes, Some(500_000_000));
        let mut last_warn = None;
        assert_eq!(
            check_anon_pressure(&tight_leaf, &mut last_warn, Instant::now()),
            Some((900_000_000, 1_000_000_000))
        );

        // Once the parent slice is also under 85% (700 / 1,000 MB), neither cgroup warns.
        fs::write(slice.join("memory.stat"), "anon 700000000\nfile 50000000\n").expect("writable");
        let (_, calm) = cgroup.read().expect("read calm leaf + parent");
        let mut last_warn = None;
        assert_eq!(
            check_anon_pressure(&calm, &mut last_warn, Instant::now()),
            None
        );

        fs::remove_dir_all(&root).expect("temp dir is removable");
    }

    #[test]
    fn server_stats_cache_invalidates_on_epoch_boundary_and_hour_and_rejects_stale_fill() {
        let mut state = Sampled::default();
        let b1 = CalendarBoundaries {
            day: 1_000,
            week: 500,
            month: 0,
        };
        let b2 = CalendarBoundaries {
            day: 87_400,
            week: 500,
            month: 0,
        };
        let data = HashMap::from([(
            "p1".to_owned(),
            ProviderServerStats {
                total: 42,
                ..ProviderServerStats::default()
            },
        )]);

        let epoch = state.write_epoch;
        state.store_server_stats_cache(epoch, b1, 10, data.clone());
        assert_eq!(state.cached_server_stats(b1, 10), Some(data.clone()));
        // Boundary change (midnight) and hour advance both miss.
        assert_eq!(state.cached_server_stats(b2, 10), None);
        assert_eq!(state.cached_server_stats(b1, 11), None);

        // A write/prune invalidates the cache and bumps the epoch.
        state.invalidate_server_stats_cache();
        assert_eq!(state.cached_server_stats(b1, 10), None);

        // A slow read started at the old epoch must not overwrite the cache after invalidation.
        state.store_server_stats_cache(epoch, b1, 10, data);
        assert_eq!(state.cached_server_stats(b1, 10), None);
    }

    #[tokio::test]
    async fn sab_server_stats_preserves_usage_across_concurrent_flush() {
        let path = std::env::temp_dir().join(format!(
            "infinidysk-metrics-flush-{}.sqlite",
            Uuid::new_v4()
        ));
        let store = Arc::new(Store::open(&path).await.expect("open"));
        let tz = TimeZone::UTC;
        let now = "2026-04-15T12:10:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let p = Uuid::now_v7().to_string();
        let key = format!("p.{p}.stream.bytes");

        // Initial persisted row: 1000 bytes.
        store
            .write(now - 2 * MINUTE_MS, &[(key.clone(), 1000)], &[], &[])
            .await
            .expect("write initial");

        let state = Arc::new(Mutex::new(Sampled::default()));
        let store_sync = Arc::new(tokio::sync::RwLock::new(()));

        // Populate cache at epoch 0 (1000 bytes).
        let first = sab_server_stats_with(Some(store.as_ref()), &state, &store_sync, now, &tz)
            .await
            .expect("first read");
        assert_eq!(first[&p].total, 1000);

        // Simulate `Metrics::write()` mid-flush: write lock held, 250 bytes in `flushing`,
        // 50 newer bytes in `pending`, not yet committed to SQLite.
        let write_guard = store_sync.write().await;
        {
            let mut s = state.lock().unwrap();
            s.flushing = Some((now - MINUTE_MS, HashMap::from([(key.clone(), 250)])));
            s.pending_minute = now;
            s.pending.add(&key, 50);
        }

        // Cache-hit reader sees cached (1000) + flushing (250) + pending (50) = 1300 without blocking.
        let during_hit = sab_server_stats_with(Some(store.as_ref()), &state, &store_sync, now, &tz)
            .await
            .expect("hit during flush");
        assert_eq!(during_hit[&p].total, 1300);
        assert_eq!(during_hit[&p].day, 1300);

        // Force a cache miss while the flush is still in flight; reader must wait on `store_sync`
        // rather than reading pre-commit SQLite without the flushing minute.
        state.lock().unwrap().server_stats_cache = None;
        let reader = tokio::spawn({
            let store = Arc::clone(&store);
            let state = Arc::clone(&state);
            let store_sync = Arc::clone(&store_sync);
            let tz = tz.clone();
            async move {
                sab_server_stats_with(Some(store.as_ref()), &state, &store_sync, now, &tz).await
            }
        });
        tokio::task::yield_now().await;
        assert!(!reader.is_finished());

        // Commit the flushed minute and release the write lock.
        store
            .write(now - MINUTE_MS, &[(key, 250)], &[], &[])
            .await
            .expect("commit flush");
        {
            let mut s = state.lock().unwrap();
            s.flushing = None;
            s.invalidate_server_stats_cache();
        }
        drop(write_guard);

        // Cache-miss reader resumes after commit and observes committed 1250 + pending 50 = 1300.
        let after = reader
            .await
            .expect("reader joined")
            .expect("post-flush read");
        assert_eq!(after[&p].total, 1300);
        assert_eq!(after[&p].day, 1300);

        store.close().await;
        for ext in ["", "-wal", "-shm"] {
            let mut p = path.as_os_str().to_owned();
            p.push(ext);
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn sab_server_stats_excludes_future_written_rows_from_total_until_now_catches_up() {
        let path = std::env::temp_dir().join(format!(
            "infinidysk-metrics-future-{}.sqlite",
            Uuid::new_v4()
        ));
        let store = Store::open(&path).await.expect("open");
        let tz = TimeZone::UTC;
        let hour1 = "2026-04-15T10:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let future_hour = hour1 + 2 * HOUR_MS;
        let p = Uuid::now_v7().to_string();
        let key = format!("p.{p}.stream.bytes");

        // Write both a current hour and a future hour through the real SQLite write path
        // (which adds both to `lifetime`).
        store
            .write(hour1, &[(key.clone(), 1000)], &[], &[])
            .await
            .expect("write hour1");
        store
            .write(future_hour, &[(key.clone(), 256)], &[], &[])
            .await
            .expect("write future");

        let state = Mutex::new(Sampled::default());
        let store_sync = tokio::sync::RwLock::new(());

        // Before `future_hour`, both `total` and `day` exclude the future 256 bytes.
        let before =
            sab_server_stats_with(Some(&store), &state, &store_sync, hour1 + MINUTE_MS, &tz)
                .await
                .expect("before future");
        assert_eq!(before[&p].total, 1000);
        assert_eq!(before[&p].day, 1000);

        // Once wall clock passes `future_hour` (new hour bucket invalidates cache), both include it.
        let after = sab_server_stats_with(
            Some(&store),
            &state,
            &store_sync,
            future_hour + MINUTE_MS,
            &tz,
        )
        .await
        .expect("after future");
        assert_eq!(after[&p].total, 1256);
        assert_eq!(after[&p].day, 1256);

        store.close().await;
        for ext in ["", "-wal", "-shm"] {
            let mut p = path.as_os_str().to_owned();
            p.push(ext);
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn sab_server_stats_pending_and_persisted_agree_in_fractional_offset_zone() {
        let path =
            std::env::temp_dir().join(format!("infinidysk-metrics-ist-{}.sqlite", Uuid::new_v4()));
        let store = Store::open(&path).await.expect("open");
        let tz = TimeZone::get("Asia/Kolkata").unwrap(); // UTC+05:30
        // 2026-04-16 00:15 IST = 2026-04-15 18:45 UTC; UTC hour bucket is 18:00 UTC (23:30 IST, Apr 15).
        let minute_ms = "2026-04-15T18:45:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let p = Uuid::now_v7().to_string();
        let key = format!("p.{p}.stream.bytes");

        let state = Mutex::new(Sampled::default());
        let store_sync = tokio::sync::RwLock::new(());
        {
            let mut s = state.lock().unwrap();
            s.pending_minute = minute_ms;
            s.pending.add(&key, 500);
        }
        let while_pending =
            sab_server_stats_with(Some(&store), &state, &store_sync, minute_ms, &tz)
                .await
                .expect("while pending");

        store
            .write(minute_ms, &[(key, 500)], &[], &[])
            .await
            .expect("persist");
        {
            let mut s = state.lock().unwrap();
            s.pending = Pending::default();
            s.invalidate_server_stats_cache();
        }
        let after_flush = sab_server_stats_with(Some(&store), &state, &store_sync, minute_ms, &tz)
            .await
            .expect("after flush");

        assert_eq!(while_pending, after_flush);
        assert_eq!(after_flush[&p].daily.get("2026-04-15").copied(), Some(500));
        assert_eq!(after_flush[&p].day, 0);

        store.close().await;
        for ext in ["", "-wal", "-shm"] {
            let mut p = path.as_os_str().to_owned();
            p.push(ext);
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn sab_server_stats_pending_future_cutoff_uses_normalized_hour() {
        let path = std::env::temp_dir().join(format!(
            "infinidysk-metrics-clock-step-{}.sqlite",
            Uuid::new_v4()
        ));
        let store = Store::open(&path).await.expect("open");
        let tz = TimeZone::UTC;
        let now = "2026-04-15T12:05:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let same_hour_later = "2026-04-15T12:10:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let future_hour = "2026-04-15T13:05:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let p = Uuid::now_v7().to_string();
        let key = format!("p.{p}.stream.bytes");

        let state = Mutex::new(Sampled::default());
        let store_sync = tokio::sync::RwLock::new(());

        // Clock stepped back from 12:10 to 12:05 (same 12:00 UTC hour): included before and after flush.
        {
            let mut s = state.lock().unwrap();
            s.pending_minute = same_hour_later;
            s.pending.add(&key, 10);
        }
        let pending_same_hour = sab_server_stats_with(Some(&store), &state, &store_sync, now, &tz)
            .await
            .expect("pending same hour");
        assert_eq!(pending_same_hour[&p].total, 10);
        assert_eq!(pending_same_hour[&p].day, 10);

        store
            .write(same_hour_later, &[(key.clone(), 10)], &[], &[])
            .await
            .expect("flush same hour");
        {
            let mut s = state.lock().unwrap();
            s.pending = Pending::default();
            s.invalidate_server_stats_cache();
        }
        let flushed_same_hour = sab_server_stats_with(Some(&store), &state, &store_sync, now, &tz)
            .await
            .expect("flushed same hour");
        assert_eq!(pending_same_hour, flushed_same_hour);

        // Genuinely future hour bucket (13:00 UTC > 12:05 UTC): excluded before and after flush.
        {
            let mut s = state.lock().unwrap();
            s.pending_minute = future_hour;
            s.pending.add(&key, 25);
        }
        let pending_future = sab_server_stats_with(Some(&store), &state, &store_sync, now, &tz)
            .await
            .expect("pending future hour");
        assert_eq!(pending_future[&p].total, 10);

        store
            .write(future_hour, &[(key, 25)], &[], &[])
            .await
            .expect("flush future hour");
        {
            let mut s = state.lock().unwrap();
            s.pending = Pending::default();
            s.invalidate_server_stats_cache();
        }
        let flushed_future = sab_server_stats_with(Some(&store), &state, &store_sync, now, &tz)
            .await
            .expect("flushed future hour");
        assert_eq!(pending_future, flushed_future);

        store.close().await;
        for ext in ["", "-wal", "-shm"] {
            let mut p = path.as_os_str().to_owned();
            p.push(ext);
            let _ = std::fs::remove_file(p);
        }
    }
}
