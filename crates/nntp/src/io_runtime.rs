use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::runtime::{Builder, Handle};
use tokio::sync::oneshot;

use crate::Error;

/// Default busy percentage that triggers spawning an overflow shard or rebalancing a socket.
/// Set high (`90%`) so transient bursts never split sockets off the cache-hot primary
/// thread; overflow shards activate only under genuine sustained single-core saturation.
const DEFAULT_SCALE_UP_BUSY_PCT: u8 = 90;
/// Default measurement window for shard busy ratio (1 s sustained saturation).
const DEFAULT_SCALE_UP_WINDOW: Duration = Duration::from_secs(1);
/// Minimum interval between connection migrations out of one shard so load moves smoothly.
const REBALANCE_COOLDOWN: Duration = Duration::from_millis(50);
/// Minimum interval between busy-ratio checks inside worker loops.
const REBALANCE_CHECK_INTERVAL: Duration = Duration::from_millis(100);
/// Busy percentage below which new connections prefer shard 0 so idle traffic consolidates.
const CONSOLIDATE_BUSY_PCT: u8 = 25;
/// Maximum blocking threads per overflow shard (only used for deduplicated DNS lookups).
const SHARD_MAX_BLOCKING_THREADS: usize = 8;
/// Bound for runtime teardown on overflow shard thread exit.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Configuration for the dedicated / adaptively core-sharded NNTP I/O runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoRuntimeConfig {
    /// Initial number of NNTP I/O shards (clamped to `>= 1`).
    pub min_shards: usize,
    /// Upper bound for adaptive shard scale-up (clamped to `>= min_shards`).
    pub max_shards: usize,
    /// Sustained busy percentage (`1..=100`) on a shard before spinning up another shard.
    pub scale_up_busy_pct: u8,
    /// Minimum measurement window before a shard's busy ratio triggers scale-up.
    pub scale_up_window: Duration,
}

impl Default for IoRuntimeConfig {
    fn default() -> Self {
        let cpus = thread::available_parallelism().map_or(1, NonZeroUsize::get);
        Self {
            min_shards: 1,
            max_shards: (cpus / 2).clamp(1, 4),
            scale_up_busy_pct: DEFAULT_SCALE_UP_BUSY_PCT,
            scale_up_window: DEFAULT_SCALE_UP_WINDOW,
        }
    }
}

impl IoRuntimeConfig {
    /// Fixed number of NNTP I/O shards with adaptive scale-up disabled.
    #[must_use]
    pub fn fixed(shards: usize) -> Self {
        let shards = shards.max(1);
        Self {
            min_shards: shards,
            max_shards: shards,
            ..Self::default()
        }
    }

    fn normalized(self) -> Self {
        let min_shards = self.min_shards.max(1);
        let max_shards = self.max_shards.max(min_shards);
        let scale_up_busy_pct = self.scale_up_busy_pct.clamp(1, 100);
        let scale_up_window = if self.scale_up_window.is_zero() {
            DEFAULT_SCALE_UP_WINDOW
        } else {
            self.scale_up_window
        };
        Self {
            min_shards,
            max_shards,
            scale_up_busy_pct,
            scale_up_window,
        }
    }
}

/// Snapshot of NNTP I/O runtime utilization and sharding activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoRuntimeStats {
    pub active_shards: usize,
    pub max_shards: usize,
    pub migrations: u64,
    pub shard_connections: Vec<usize>,
    pub shard_busy_pct: Vec<u8>,
}

/// Park/unpark hooks for a single-threaded primary Tokio runtime acting as shard 0 of
/// [`IoRuntime`]. Keeps NNTP I/O, `SegmentReader`, cache, and `WebDAV`/`FUSE` on one
/// cache-hot thread under normal load, while measuring busy ratio and spilling overflow
/// NNTP shards (`nntp-io-1..K`) if that single core saturates.
#[derive(Clone)]
pub struct PrimaryHooks {
    metrics: Arc<ShardMetrics>,
    window_ns: u64,
}

impl PrimaryHooks {
    /// Creates park/unpark hooks configured from `config`.
    #[must_use]
    pub fn new(config: IoRuntimeConfig) -> Self {
        let config = config.normalized();
        Self {
            metrics: Arc::new(ShardMetrics::new()),
            window_ns: u64::try_from(config.scale_up_window.as_nanos()).unwrap_or(u64::MAX),
        }
    }

    /// Call from [`tokio::runtime::Builder::on_thread_park`].
    pub fn on_park(&self) {
        self.metrics.on_park(self.window_ns);
    }

    /// Call from [`tokio::runtime::Builder::on_thread_unpark`].
    pub fn on_unpark(&self) {
        self.metrics.on_unpark(self.window_ns);
    }
}

/// Dedicated single-thread or adaptively core-sharded Tokio runtime for NNTP sockets.
///
/// Each overflow shard owns one OS thread running a `current_thread` Tokio runtime with
/// its own `epoll`/`kqueue` reactor and timer wheel. Connections stay pinned to one shard
/// thread so TLS decryption, yEnc decoding, and socket buffers stay cache-hot without
/// work-stealing futex contention or CPU migrations.
///
/// When built with [`IoRuntime::with_primary`], shard 0 is the caller's single-threaded
/// primary Tokio runtime (zero cross-runtime hops under normal load) and additional
/// dedicated overflow shards (`nntp-io-1..K`) spawn lazily only when shard 0 saturates.
pub struct IoRuntime {
    config: IoRuntimeConfig,
    shards: RwLock<Vec<Arc<Shard>>>,
    /// Serializes lazy shard creation so concurrent saturation never overshoots `max_shards`.
    scaling: Mutex<()>,
    closed: AtomicBool,
    migrations: AtomicU64,
}

impl IoRuntime {
    /// Starts `config.min_shards` dedicated NNTP I/O shard threads.
    pub fn new(config: IoRuntimeConfig) -> Result<Self, Error> {
        let config = config.normalized();
        let mut shards = Vec::with_capacity(config.max_shards);
        for index in 0..config.min_shards {
            shards.push(Shard::spawn(index, config)?);
        }
        Ok(Self {
            config,
            shards: RwLock::new(shards),
            scaling: Mutex::new(()),
            closed: AtomicBool::new(false),
            migrations: AtomicU64::new(0),
        })
    }

    /// Uses the caller's single-threaded primary Tokio runtime (`handle`, wired with
    /// `primary` park/unpark hooks) as shard 0, spawning any additional shards up to
    /// `config.min_shards` immediately and spilling overflow shards up to
    /// `config.max_shards` lazily under saturation.
    pub fn with_primary(
        primary: &PrimaryHooks,
        handle: Handle,
        config: IoRuntimeConfig,
    ) -> Result<Self, Error> {
        let config = config.normalized();
        let mut shards = Vec::with_capacity(config.max_shards);
        shards.push(Shard::from_primary(primary, handle, config));
        for index in 1..config.min_shards {
            shards.push(Shard::spawn(index, config)?);
        }
        Ok(Self {
            config,
            shards: RwLock::new(shards),
            scaling: Mutex::new(()),
            closed: AtomicBool::new(false),
            migrations: AtomicU64::new(0),
        })
    }

    /// Runtime configuration in effect.
    #[must_use]
    pub const fn config(&self) -> IoRuntimeConfig {
        self.config
    }

    /// Snapshot of live shard counts, busy ratios, and migrations.
    #[must_use]
    pub fn stats(&self) -> IoRuntimeStats {
        let window_ns = self.window_ns();
        let shards = self
            .shards
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let shard_connections = shards.iter().map(|s| s.connections()).collect();
        let shard_busy_pct = shards.iter().map(|s| s.busy_pct(window_ns)).collect();
        IoRuntimeStats {
            active_shards: shards.len(),
            max_shards: self.config.max_shards,
            migrations: self.migrations.load(Ordering::Relaxed),
            shard_connections,
            shard_busy_pct,
        }
    }

    /// Signals every overflow shard runtime to stop accepting work and shut down.
    pub fn shutdown(&self) {
        let _guard = self.scaling.lock().unwrap_or_else(PoisonError::into_inner);
        self.closed.store(true, Ordering::Release);
        let shards = self
            .shards
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for shard in shards {
            shard.stop();
        }
    }

    #[cfg(test)]
    pub(crate) fn shutdown_and_join(&self) {
        self.shutdown();
        let shards = self
            .shards
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for shard in shards {
            shard.join();
        }
    }

    /// Picks the shard for a new NNTP connection, lazily spawning another shard if all
    /// existing shards are busy above `scale_up_busy_pct`.
    pub(crate) fn pick_shard(&self) -> (Arc<Shard>, ShardLease) {
        let window_ns = self.window_ns();
        let mut shards = self
            .shards
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();

        if shards.len() < self.config.max_shards
            && !self.closed.load(Ordering::Acquire)
            && shards.iter().all(|s| {
                s.connections() > 0 && s.busy_pct(window_ns) >= self.config.scale_up_busy_pct
            })
            && let Some(added) = self.try_grow(shards.len())
        {
            let lease = added.acquire_lease();
            return (added, lease);
        }

        if shards.len() == 1 {
            let shard = Arc::clone(&shards[0]);
            let lease = shard.acquire_lease();
            return (shard, lease);
        }

        // When traffic cools back down and adaptive mode is active, consolidate new
        // connections back onto shard 0 so overflow cores return to sleep.
        let consolidate_pct = self.consolidate_busy_pct();
        if self.config.min_shards == 1
            && consolidate_pct > 0
            && shards
                .iter()
                .all(|s| s.busy_pct(window_ns) < consolidate_pct)
        {
            let shard = Arc::clone(&shards[0]);
            let lease = shard.acquire_lease();
            return (shard, lease);
        }

        // Otherwise assign to the shard with fewest connections, breaking ties by lower busy %.
        shards.sort_by_key(|s| (s.connections(), s.busy_pct(window_ns), s.index));
        let shard = Arc::clone(&shards[0]);
        let lease = shard.acquire_lease();
        (shard, lease)
    }

    /// Checks whether a connection on `current` should migrate to a less-loaded shard
    /// (on saturation) or reconsolidate back onto shard 0 (when load cools down).
    pub(crate) fn select_rebalance_target(
        &self,
        current: &Arc<Shard>,
    ) -> Option<(Arc<Shard>, ShardLease)> {
        if self.config.max_shards <= 1 || self.closed.load(Ordering::Acquire) {
            return None;
        }
        let window_ns = self.window_ns();
        let busy = current.busy_pct(window_ns);
        let now = current.metrics.now_ns();
        let cooldown_ns = u64::try_from(REBALANCE_COOLDOWN.as_nanos()).unwrap_or(u64::MAX);
        let prev = current.metrics.last_migrate_ns.load(Ordering::Acquire);
        if now.saturating_sub(prev) < cooldown_ns {
            return None;
        }

        // When load cools down on an overflow shard and shard 0 is also cool, migrate
        // existing warm connections (including the final one) back onto shard 0.
        let consolidate_pct = self.consolidate_busy_pct();
        if self.config.min_shards == 1
            && current.index > 0
            && consolidate_pct > 0
            && busy < consolidate_pct
        {
            let primary = self
                .shards
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .first()
                .cloned()?;
            if primary.busy_pct(window_ns) < consolidate_pct
                && current
                    .metrics
                    .last_migrate_ns
                    .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                let lease = primary.acquire_lease();
                return Some((primary, lease));
            }
            return None;
        }

        let current_conns = current.connections();
        if current_conns <= 1 || busy < self.config.scale_up_busy_pct {
            return None;
        }

        let shards = self
            .shards
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut target = shards
            .iter()
            .filter(|s| s.index != current.index && s.connections() + 1 < current_conns)
            .min_by_key(|s| (s.connections(), s.busy_pct(window_ns), s.index))
            .cloned();

        if target.is_none() && shards.len() < self.config.max_shards {
            target = self.try_grow(shards.len());
        }

        let target = target?;
        if current
            .metrics
            .last_migrate_ns
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let lease = target.acquire_lease();
        Some((target, lease))
    }

    const fn consolidate_busy_pct(&self) -> u8 {
        let half_scale = self.config.scale_up_busy_pct / 2;
        if CONSOLIDATE_BUSY_PCT < half_scale {
            CONSOLIDATE_BUSY_PCT
        } else {
            half_scale
        }
    }

    pub(crate) fn record_migration(&self) {
        self.migrations.fetch_add(1, Ordering::Relaxed);
    }

    fn try_grow(&self, observed_len: usize) -> Option<Arc<Shard>> {
        let _guard = self.scaling.lock().unwrap_or_else(PoisonError::into_inner);
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let current_len = self
            .shards
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        if current_len >= self.config.max_shards {
            return None;
        }
        if current_len > observed_len {
            return self
                .shards
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .last()
                .cloned();
        }
        match Shard::spawn(current_len, self.config) {
            Ok(shard) => {
                tracing::info!(
                    shard = current_len,
                    active_shards = current_len + 1,
                    max_shards = self.config.max_shards,
                    "scaled up dedicated NNTP I/O shard under load"
                );
                let mut shards = self.shards.write().unwrap_or_else(PoisonError::into_inner);
                shards.push(Arc::clone(&shard));
                drop(shards);
                Some(shard)
            }
            Err(error) => {
                tracing::warn!(
                    shard = current_len,
                    reason = %error,
                    "could not start additional NNTP I/O shard"
                );
                None
            }
        }
    }

    fn window_ns(&self) -> u64 {
        u64::try_from(self.config.scale_up_window.as_nanos()).unwrap_or(u64::MAX)
    }
}

impl Drop for IoRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// One dedicated `current_thread` NNTP I/O shard (or the co-located primary runtime for
/// shard 0 when built via [`IoRuntime::with_primary`]).
pub(crate) struct Shard {
    index: usize,
    primary: bool,
    handle: Handle,
    adaptive: bool,
    metrics: Arc<ShardMetrics>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    #[cfg(test)]
    join: Mutex<Option<JoinHandle<()>>>,
    #[cfg(not(test))]
    _join: Mutex<Option<JoinHandle<()>>>,
}

impl Shard {
    fn from_primary(primary: &PrimaryHooks, handle: Handle, config: IoRuntimeConfig) -> Arc<Self> {
        Arc::new(Self {
            index: 0,
            primary: true,
            handle,
            adaptive: config.max_shards > 1,
            metrics: Arc::clone(&primary.metrics),
            shutdown: Mutex::new(None),
            #[cfg(test)]
            join: Mutex::new(None),
            #[cfg(not(test))]
            _join: Mutex::new(None),
        })
    }

    fn spawn(index: usize, config: IoRuntimeConfig) -> Result<Arc<Self>, Error> {
        let metrics = Arc::new(ShardMetrics::new());
        let window_ns = u64::try_from(config.scale_up_window.as_nanos()).unwrap_or(u64::MAX);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<Handle, String>>(1);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let thread_metrics = Arc::clone(&metrics);
        let join = thread::Builder::new()
            .name(format!("nntp-io-{index}"))
            .spawn(move || {
                let park_metrics = Arc::clone(&thread_metrics);
                let unpark_metrics = Arc::clone(&thread_metrics);
                let built = Builder::new_current_thread()
                    .enable_all()
                    .max_blocking_threads(SHARD_MAX_BLOCKING_THREADS)
                    .on_thread_park(move || {
                        park_metrics.on_park(window_ns);
                    })
                    .on_thread_unpark(move || {
                        unpark_metrics.on_unpark(window_ns);
                    })
                    .build();
                let rt = match built {
                    Ok(rt) => rt,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                let handle = rt.handle().clone();
                if ready_tx.send(Ok(handle)).is_err() {
                    rt.shutdown_background();
                    return;
                }
                rt.block_on(async {
                    let _ = shutdown_rx.await;
                });
                rt.shutdown_timeout(SHUTDOWN_TIMEOUT);
            })?;

        let handle = match ready_rx.recv() {
            Ok(Ok(handle)) => handle,
            Ok(Err(message)) => {
                return Err(Error::Io(std::io::Error::other(message)));
            }
            Err(_) => {
                return Err(Error::Io(std::io::Error::other(
                    "NNTP I/O shard thread exited before starting",
                )));
            }
        };

        Ok(Arc::new(Self {
            index,
            primary: false,
            handle,
            adaptive: config.max_shards > 1,
            metrics,
            shutdown: Mutex::new(Some(shutdown_tx)),
            #[cfg(test)]
            join: Mutex::new(Some(join)),
            #[cfg(not(test))]
            _join: Mutex::new(Some(join)),
        }))
    }

    pub(crate) const fn is_primary(&self) -> bool {
        self.primary
    }

    pub(crate) const fn handle(&self) -> &Handle {
        &self.handle
    }

    pub(crate) const fn is_adaptive(&self) -> bool {
        self.adaptive
    }

    pub(crate) fn connections(&self) -> usize {
        self.metrics.connections.load(Ordering::Acquire)
    }

    pub(crate) fn busy_pct(&self, window_ns: u64) -> u8 {
        self.metrics.busy_pct(window_ns)
    }

    pub(crate) fn acquire_lease(&self) -> ShardLease {
        self.metrics.connections.fetch_add(1, Ordering::AcqRel);
        ShardLease {
            metrics: Arc::clone(&self.metrics),
        }
    }

    fn stop(&self) {
        let tx = self
            .shutdown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    }

    #[cfg(test)]
    fn join(&self) {
        let handle = self
            .join
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

/// Counts one connection (or in-flight dial) owned by a [`Shard`].
pub(crate) struct ShardLease {
    metrics: Arc<ShardMetrics>,
}

impl Drop for ShardLease {
    fn drop(&mut self) {
        self.metrics.connections.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Per-worker shard handle passed into [`crate::pool::run`] for adaptive rebalancing.
pub(crate) struct ShardContext {
    pub(crate) runtime: Weak<IoRuntime>,
    pub(crate) shard: Arc<Shard>,
    pub(crate) lease: ShardLease,
    last_check: Instant,
}

impl ShardContext {
    pub(crate) fn new(runtime: &Arc<IoRuntime>, shard: Arc<Shard>, lease: ShardLease) -> Self {
        Self {
            runtime: Arc::downgrade(runtime),
            shard,
            lease,
            last_check: Instant::now(),
        }
    }

    /// Checks (rate-limited) whether this connection should migrate to a less-loaded shard.
    pub(crate) fn maybe_rebalance(&mut self) -> Option<(Arc<Shard>, ShardLease)> {
        if !self.shard.is_adaptive() || self.last_check.elapsed() < REBALANCE_CHECK_INTERVAL {
            return None;
        }
        self.last_check = Instant::now();
        let runtime = self.runtime.upgrade()?;
        runtime.select_rebalance_target(&self.shard)
    }

    /// Replaces the current shard/lease after a migration handoff is committed.
    pub(crate) fn swap(&mut self, shard: Arc<Shard>, lease: ShardLease) {
        self.shard = shard;
        self.lease = lease;
        self.last_check = Instant::now();
    }
}

/// Lock-free single-writer busy-ratio tracker for one single-threaded Tokio reactor.
///
/// Only the shard thread itself writes window state inside `on_park` / `on_unpark`, guarded
/// by the `window_seq` seqlock counter. Readers (`busy_pct`) are pure read-only, avoiding
/// cross-window races while still detecting a 100%-pegged thread that has not parked yet.
struct ShardMetrics {
    origin: Instant,
    measure_start_ns: AtomicU64,
    window_seq: AtomicU64,
    window_start_ns: AtomicU64,
    window_busy_ns: AtomicU64,
    last_busy_pct: AtomicU8,
    unparked_at_ns: AtomicU64,
    parked: AtomicBool,
    connections: AtomicUsize,
    last_migrate_ns: AtomicU64,
}

impl ShardMetrics {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            measure_start_ns: AtomicU64::new(0),
            window_seq: AtomicU64::new(0),
            window_start_ns: AtomicU64::new(0),
            window_busy_ns: AtomicU64::new(0),
            last_busy_pct: AtomicU8::new(0),
            unparked_at_ns: AtomicU64::new(0),
            parked: AtomicBool::new(true),
            connections: AtomicUsize::new(0),
            last_migrate_ns: AtomicU64::new(0),
        }
    }

    fn now_ns(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn on_park(&self, window_ns: u64) {
        if self.parked.load(Ordering::Relaxed) {
            return;
        }
        let now = self.now_ns();
        self.window_seq.fetch_add(1, Ordering::AcqRel);
        fence(Ordering::Release);
        self.parked.store(true, Ordering::Relaxed);
        let start = self.window_start_ns.load(Ordering::Relaxed);
        let started = self.unparked_at_ns.load(Ordering::Relaxed);
        let delta = now.saturating_sub(started.max(start));
        let busy = self
            .window_busy_ns
            .load(Ordering::Relaxed)
            .saturating_add(delta);
        let elapsed = now.saturating_sub(start);
        if elapsed >= window_ns {
            let pct =
                u8::try_from((busy.saturating_mul(100) / elapsed.max(1)).min(100)).unwrap_or(100);
            self.last_busy_pct.store(pct, Ordering::Relaxed);
            self.window_busy_ns.store(0, Ordering::Relaxed);
            self.window_start_ns.store(now, Ordering::Relaxed);
        } else {
            self.window_busy_ns.store(busy, Ordering::Relaxed);
        }
        self.window_seq.fetch_add(1, Ordering::Release);
    }

    fn on_unpark(&self, window_ns: u64) {
        let now = self.now_ns();
        self.window_seq.fetch_add(1, Ordering::AcqRel);
        fence(Ordering::Release);
        let start = self.window_start_ns.load(Ordering::Relaxed);
        let elapsed = now.saturating_sub(start);
        if elapsed >= window_ns {
            let long_park = elapsed >= window_ns.saturating_mul(2);
            if long_park {
                self.measure_start_ns.store(now, Ordering::Relaxed);
            }
            let pct = if long_park {
                0
            } else {
                let busy = self.window_busy_ns.load(Ordering::Relaxed);
                u8::try_from((busy.saturating_mul(100) / elapsed.max(1)).min(100)).unwrap_or(100)
            };
            self.last_busy_pct.store(pct, Ordering::Relaxed);
            self.window_busy_ns.store(0, Ordering::Relaxed);
            self.window_start_ns.store(now, Ordering::Relaxed);
        }
        self.unparked_at_ns.store(now, Ordering::Relaxed);
        self.parked.store(false, Ordering::Relaxed);
        self.window_seq.fetch_add(1, Ordering::Release);
    }

    fn busy_pct(&self, window_ns: u64) -> u8 {
        let seq1 = self.window_seq.load(Ordering::Acquire);
        if seq1 & 1 != 0 {
            return self.last_busy_pct.load(Ordering::Acquire);
        }
        let now = self.now_ns();
        let measure_start = self.measure_start_ns.load(Ordering::Relaxed);
        let start = self.window_start_ns.load(Ordering::Relaxed);
        let mut busy = self.window_busy_ns.load(Ordering::Relaxed);
        let parked = self.parked.load(Ordering::Relaxed);
        let unparked = self.unparked_at_ns.load(Ordering::Relaxed);
        let last = self.last_busy_pct.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        if self.window_seq.load(Ordering::Relaxed) != seq1 {
            return self.last_busy_pct.load(Ordering::Acquire);
        }
        if now.saturating_sub(measure_start) < window_ns {
            return 0;
        }
        let elapsed = now.saturating_sub(start);
        if !parked {
            busy = busy.saturating_add(now.saturating_sub(unparked.max(start)));
        }
        if elapsed >= window_ns {
            u8::try_from((busy.saturating_mul(100) / elapsed.max(1)).min(100)).unwrap_or(100)
        } else {
            // Sliding trailing-window estimate: weight the previous completed window only
            // for the portion `(window_ns - elapsed)` still inside the trailing window so
            // an idle shard decays smoothly instead of holding a stale peak for a full window.
            let prev_busy = u128::from(last) * u128::from(window_ns - elapsed) / 100;
            let total_busy = u128::from(busy) + prev_busy;
            let pct = (total_busy * 100 / u128::from(window_ns.max(1))).min(100);
            u8::try_from(pct).unwrap_or(100)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dedicated_shard_runs_tasks_on_its_own_named_thread() {
        let io = Arc::new(IoRuntime::new(IoRuntimeConfig::fixed(1)).expect("start io runtime"));
        let (shard, _lease) = io.pick_shard();
        let name = tokio::time::timeout(
            Duration::from_secs(5),
            shard
                .handle()
                .spawn(async { thread::current().name().unwrap_or_default().to_owned() }),
        )
        .await
        .expect("shard task timed out")
        .expect("shard task panicked");
        assert_eq!(name, "nntp-io-0");
        io.shutdown_and_join();
    }

    #[tokio::test]
    async fn adaptive_runtime_scales_up_when_shard_zero_saturates() {
        let io = Arc::new(
            IoRuntime::new(IoRuntimeConfig {
                min_shards: 1,
                max_shards: 2,
                scale_up_busy_pct: 50,
                scale_up_window: Duration::from_millis(40),
            })
            .expect("start io runtime"),
        );
        let (shard0, _lease0) = io.pick_shard();
        assert_eq!(io.stats().active_shards, 1);

        // Pick while shard 0 is still busy. The test task may resume after
        // the entire busy window has expired.
        let runtime = Arc::clone(&io);
        let metrics = Arc::clone(&shard0.metrics);
        let mut done = shard0.handle().spawn(async move {
            // A task queued before the runtime starts can run before its
            // first unpark hook. Let the reactor wake us in that case.
            let mut ticks = tokio::time::interval(Duration::from_millis(1));
            while metrics.parked.load(Ordering::Relaxed) {
                ticks.tick().await;
            }
            let until = Instant::now() + Duration::from_millis(80);
            while Instant::now() < until {
                std::hint::spin_loop();
            }
            runtime.pick_shard()
        });
        let Ok(result) = tokio::time::timeout(Duration::from_secs(5), &mut done).await else {
            done.abort();
            panic!("burn task timed out");
        };
        let (shard1, _lease1) = result.expect("burn task panicked");

        assert_eq!(io.stats().active_shards, 2);
        assert_ne!(shard0.index, shard1.index);
        io.shutdown_and_join();
    }

    #[test]
    fn primary_overflow_runtime_colocates_until_saturated_then_spills() {
        let config = IoRuntimeConfig {
            min_shards: 1,
            max_shards: 2,
            scale_up_busy_pct: 50,
            scale_up_window: Duration::from_millis(40),
        };
        let hooks = PrimaryHooks::new(config);
        let park = hooks.clone();
        let unpark = hooks.clone();
        let rt = Builder::new_current_thread()
            .enable_all()
            .on_thread_park(move || park.on_park())
            .on_thread_unpark(move || unpark.on_unpark())
            .build()
            .expect("primary runtime");
        let primary_id = thread::current().id();
        rt.block_on(async {
            let io = Arc::new(
                IoRuntime::with_primary(&hooks, Handle::current(), config)
                    .expect("primary io runtime"),
            );
            let (shard0, _lease0) = io.pick_shard();
            assert!(shard0.is_primary());
            let ran_on = tokio::time::timeout(
                Duration::from_secs(5),
                shard0.handle().spawn(async { thread::current().id() }),
            )
            .await
            .expect("primary task timed out")
            .expect("primary task panicked");
            assert_eq!(ran_on, primary_id, "shard 0 runs on the primary thread");
            assert_eq!(io.stats().active_shards, 1);

            // Force one park/unpark turn so `on_unpark` records `unparked_at_ns`, then burn 80 ms.
            tokio::time::sleep(Duration::from_millis(2)).await;
            let until = Instant::now() + Duration::from_millis(80);
            while Instant::now() < until {
                std::hint::spin_loop();
            }

            let (shard1, _lease1) = io.pick_shard();
            assert!(!shard1.is_primary());
            assert_eq!(io.stats().active_shards, 2);
            let overflow_name = tokio::time::timeout(
                Duration::from_secs(5),
                shard1
                    .handle()
                    .spawn(async { thread::current().name().unwrap_or_default().to_owned() }),
            )
            .await
            .expect("overflow task timed out")
            .expect("overflow task panicked");
            assert_eq!(overflow_name, "nntp-io-1");
            io.shutdown_and_join();
        });
    }

    #[test]
    fn primary_current_thread_serves_spawn_blocking_handle_block_on() {
        let config = IoRuntimeConfig::default();
        let hooks = PrimaryHooks::new(config);
        let park = hooks.clone();
        let unpark = hooks;
        let rt = Builder::new_current_thread()
            .enable_all()
            .on_thread_park(move || park.on_park())
            .on_thread_unpark(move || unpark.on_unpark())
            .build()
            .expect("primary runtime");
        rt.block_on(async {
            let handle = Handle::current();
            let value = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::task::spawn_blocking(move || {
                    handle.block_on(async {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        42_u32
                    })
                }),
            )
            .await
            .expect("spawn_blocking Handle::block_on timed out")
            .expect("spawn_blocking panicked");
            assert_eq!(value, 42);
        });
    }

    #[test]
    fn idle_shard_reports_zero_busy_and_does_not_mutate_window() {
        let metrics = ShardMetrics::new();
        let window_ns = u64::try_from(Duration::from_millis(20).as_nanos()).unwrap_or(u64::MAX);
        metrics.on_unpark(window_ns);
        metrics.on_park(window_ns);
        let seq_before = metrics.window_seq.load(Ordering::Acquire);
        let start_before = metrics.window_start_ns.load(Ordering::Acquire);

        let until = Instant::now() + Duration::from_millis(30);
        while Instant::now() < until {
            std::hint::spin_loop();
        }
        assert_eq!(metrics.busy_pct(window_ns), 0);
        assert_eq!(metrics.window_seq.load(Ordering::Acquire), seq_before);
        assert_eq!(
            metrics.window_start_ns.load(Ordering::Acquire),
            start_before
        );
    }

    #[test]
    fn busy_pct_decays_when_shard_goes_idle_mid_window() {
        let metrics = ShardMetrics::new();
        let window_ns = u64::try_from(Duration::from_millis(100).as_nanos()).unwrap_or(u64::MAX);
        // Saturate one full window so `last_busy_pct` rolls to ~100%.
        metrics.on_unpark(window_ns);
        let burn_until = Instant::now() + Duration::from_millis(110);
        while Instant::now() < burn_until {
            std::hint::spin_loop();
        }
        metrics.on_park(window_ns);
        assert!(metrics.last_busy_pct.load(Ordering::Acquire) >= 90);

        // Stay parked for ~60% of the next window: the sliding estimate must drop well below 90%.
        let idle_until = Instant::now() + Duration::from_millis(60);
        while Instant::now() < idle_until {
            std::hint::spin_loop();
        }
        let decayed = metrics.busy_pct(window_ns);
        assert!(
            decayed < 60,
            "expected idle partial window to decay below 60%, got {decayed}%"
        );
    }

    #[test]
    fn busy_pct_returns_zero_before_first_window_elapses() {
        let metrics = ShardMetrics::new();
        let window_ns = u64::try_from(Duration::from_secs(5).as_nanos()).unwrap_or(u64::MAX);
        metrics.on_unpark(window_ns);
        let burn_until = Instant::now() + Duration::from_millis(40);
        while Instant::now() < burn_until {
            std::hint::spin_loop();
        }
        assert_eq!(metrics.busy_pct(window_ns), 0);
    }

    #[test]
    fn busy_pct_gates_partial_window_after_long_park() {
        let metrics = ShardMetrics::new();
        let window_ns = u64::try_from(Duration::from_millis(200).as_nanos()).unwrap_or(u64::MAX);
        // Stay parked for > 2 windows so `on_unpark` resets `measure_start_ns`.
        let idle_until = Instant::now() + Duration::from_millis(450);
        while Instant::now() < idle_until {
            std::hint::spin_loop();
        }
        metrics.on_unpark(window_ns);
        let burn_until = Instant::now() + Duration::from_millis(25);
        while Instant::now() < burn_until {
            std::hint::spin_loop();
        }
        assert_eq!(metrics.busy_pct(window_ns), 0);
    }

    #[test]
    fn busy_pct_rolls_window_on_wake_after_long_park() {
        let metrics = ShardMetrics::new();
        let window_ns = u64::try_from(Duration::from_millis(30).as_nanos()).unwrap_or(u64::MAX);
        // Stay parked across multiple windows before waking into sustained saturation.
        let idle_until = Instant::now() + Duration::from_millis(90);
        while Instant::now() < idle_until {
            std::hint::spin_loop();
        }
        metrics.on_unpark(window_ns);
        let burn_until = Instant::now() + Duration::from_millis(35);
        while Instant::now() < burn_until {
            std::hint::spin_loop();
        }
        let pct = metrics.busy_pct(window_ns);
        assert!(
            pct >= 90,
            "expected wake after long park to report >= 90% after one busy window, got {pct}%"
        );
    }

    #[tokio::test]
    async fn cool_overflow_shard_reconsolidates_final_connection_to_shard_zero() {
        let io = IoRuntime::new(IoRuntimeConfig {
            min_shards: 1,
            max_shards: 2,
            scale_up_busy_pct: 50,
            scale_up_window: Duration::from_millis(40),
        })
        .expect("start io runtime");
        let (shard0, _lease0) = io.pick_shard();
        // Scale-up has its own test. Start with a single idle overflow connection.
        let shard1 = io.try_grow(1).expect("start overflow shard");
        let _lease1 = shard1.acquire_lease();
        assert_eq!(shard1.index, 1);
        assert_eq!(shard1.connections(), 1);

        // The first migration becomes eligible one cooldown after shard creation.
        tokio::time::sleep_until((shard1.metrics.origin + REBALANCE_COOLDOWN).into()).await;
        let (target, _target_lease) = io
            .select_rebalance_target(&shard1)
            .expect("cool overflow shard should consolidate its final connection back to shard 0");
        assert!(Arc::ptr_eq(&target, &shard0));
        io.shutdown_and_join();
    }
}
