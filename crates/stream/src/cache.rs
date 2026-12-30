//! Segment cache shared by every reader: decoded bodies by message-id in memory and
//! optionally on disk, and one fetch in flight per article that concurrent readers join
//! instead of repeating. Each body keeps where it is posted, so a reader whose layout
//! puts the article elsewhere asks providers instead of taking it.

use std::collections::HashMap;
use std::hash::RandomState;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::{BoxFuture, FutureExt, Shared, WeakShared};
use infinidysk_core::trace::{Event, Probe, Step, Tier};
use infinidysk_core::wait::Wait;
use infinidysk_nntp::{Body, Client, Demand, Error, Expect, FollowGuard, Progress, Workload};
use quick_cache::sync::{DefaultLifecycle, EntryAction, EntryResult};
use quick_cache::{OptionsBuilder, Weighter};
use sha2::{Digest as _, Sha256};

use crate::disk::{Disk, DiskStats, PinArticle, PinError, PinLease, PinMode, Posted, Replacement};

/// Typical article size, to size the cache's index up front.
const TYPICAL_SEGMENT: u64 = 700 * 1024;

/// Body bytes and whether this call fetched them directly from a provider (not memory,
/// disk or a joined flight).
type Served = Result<(Bytes, bool, Option<u32>), Arc<Error>>;
/// A search result belongs to this flight, never to the cached article itself.
#[derive(Clone)]
struct Hit {
    entry: Entry,
    tier: Option<Tier>,
    exhausted_part: Option<u32>,
}

// A playback miss can hide a skipped provider. Keep the search result with
// the error so a reader with its own cached fallback can tell the difference.
type Landed = Result<Hit, (Arc<Error>, bool)>;
// A reader can join after memory eviction or a disk replacement. Keep
// the leader's candidates in lookup order for the lifetime of the fetch.
type Fetch = BoxFuture<'static, (Landed, [Option<Entry>; 2])>;
type Flight = Shared<Fetch>;

/// Each reader keeps the first playable copy for its own expectation.
#[derive(Default)]
struct Lookup {
    expect: Option<Expect>,
    fallback: Option<(Entry, Tier)>,
    replace: Option<Replacement>,
}

impl Lookup {
    fn retain(&mut self, entry: Entry, tier: Tier) {
        if entry.placed(self.expect) {
            self.fallback.get_or_insert((entry, tier));
            self.replace = Some(Replacement::Upgrade);
        } else {
            // The same bypass can happen in RAM, on disk or in a joined flight.
            self.replace = Some(Replacement::Misplaced);
        }
    }

    /// Only a preferred result displaces an earlier, correctly placed copy.
    fn select(self, result: Landed) -> Landed {
        let Some((entry, tier)) = self.fallback else {
            return result;
        };
        let exhausted = match result {
            Ok(hit) if hit.entry.placed(self.expect) && hit.entry.posted.preferred(self.expect) => {
                return Ok(hit);
            }
            Ok(hit) => hit.exhausted_part.is_some(),
            Err((_, exhausted)) => exhausted,
        };
        Ok(Hit {
            exhausted_part: entry.posted.part.filter(|_| exhausted),
            entry,
            tier: Some(tier),
        })
    }
}

/// A decoded body and where it is posted.
#[derive(Clone, Debug)]
struct Entry {
    data: Bytes,
    posted: Posted,
}

impl Entry {
    fn new(body: &Body) -> Self {
        Self {
            data: body.data.clone(),
            posted: Posted {
                offset: body.offset,
                announced: body.announced,
                part: Some(body.part.unwrap_or(0)),
            },
        }
    }

    /// Check placement against the decoded bytes kept in the cache.
    fn fits(&self, expect: Option<Expect>) -> bool {
        self.placed(expect)
            && (self.posted.preferred(expect)
                || expect.is_some_and(|e| e.searched(self.posted.part)))
    }

    fn placed(&self, expect: Option<Expect>) -> bool {
        expect.is_none_or(|expect| expect.admits(self.posted.offset, self.data.len() as u64))
    }
}

#[derive(Clone)]
struct ByLength;

impl Weighter<Arc<str>, Entry> for ByLength {
    fn weight(&self, _: &Arc<str>, entry: &Entry) -> u64 {
        (entry.data.len() as u64).max(1)
    }
}

type Memory = quick_cache::sync::Cache<
    Arc<str>,
    Entry,
    ByLength,
    RandomState,
    DefaultLifecycle<Arc<str>, Entry>,
>;

pub struct Cache {
    memory: Memory,
    enabled: AtomicBool,
    /// Held for reading across an insert's enabled check and the insert, and for writing
    /// while the memory tier is switched, so no insert lands after a disable's clear.
    toggle: RwLock<()>,
    /// Stops the next `remember` between its enabled check and its insert.
    #[cfg(test)]
    pause: Mutex<Option<Pause>>,
    disk: RwLock<Option<Arc<Disk>>>,
    /// The directory and reason the configured disk tier did not start.
    disk_failure: Mutex<Option<(PathBuf, String)>>,
    /// A failed startup open must keep eviction gated even if a settings
    /// apply reopens the directory before the pin worker retries.
    retry_restore: AtomicBool,
    inflight: Mutex<Inflight>,
    memory_hits: AtomicU64,
    disk_hits: AtomicU64,
    joined: AtomicU64,
    misses: AtomicU64,
    bypassed: AtomicU64,
    bytes_served: AtomicU64,
}

/// Permit and flight priority for a body fetch.
#[derive(Clone, Debug)]
pub(crate) enum Priority {
    Stream { demand: Demand, ramping: bool },
    Background(Workload),
}

impl Priority {
    pub(crate) const fn workload(&self) -> Workload {
        match self {
            Self::Stream { .. } => Workload::Stream,
            Self::Background(workload) => *workload,
        }
    }

    const fn demand(&self) -> Option<&Demand> {
        match self {
            Self::Stream { demand, .. } => Some(demand),
            Self::Background(_) => None,
        }
    }

    pub(crate) async fn provider_body(
        &self,
        client: &Client,
        message_id: &str,
        probe: Option<&Probe>,
        progress: Option<&Progress>,
        expect: Option<Expect>,
    ) -> Result<(Body, Option<u32>), Error> {
        let (result, exhausted) = self
            .search(client, message_id, probe, progress, expect)
            .await;
        result.map(|body| {
            let part = body.part.filter(|_| exhausted);
            (body, part)
        })
    }

    async fn search(
        &self,
        client: &Client,
        message_id: &str,
        probe: Option<&Probe>,
        progress: Option<&Progress>,
        expect: Option<Expect>,
    ) -> (Result<Body, Error>, bool) {
        match self {
            Self::Stream { demand, ramping } => {
                client
                    .provider_stream_body_ramping(
                        message_id, probe, progress, expect, demand, *ramping,
                    )
                    .await
            }
            Self::Background(workload) => (
                client
                    .provider_body_with(message_id, *workload, probe, progress, expect)
                    .await,
                false,
            ),
        }
    }
}

#[derive(Default)]
struct Inflight {
    generation: u64,
    /// Weak, so a fetch every reader abandoned is dropped (and its request cancelled).
    flights: HashMap<Arc<str>, FlightEntry>,
}

/// A flight's generation, future, leader wait, leader demand, starting workload and the
/// expectation it fetches with.
struct FlightEntry {
    generation: u64,
    future: WeakShared<Fetch>,
    leader: Option<Arc<Wait>>,
    demand: Option<Demand>,
    workload: Workload,
    expect: Option<Expect>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheConfig {
    pub memory_enabled: bool,
    pub memory_bytes: u64,
    pub disk: Option<DiskConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskConfig {
    pub dir: PathBuf,
    /// Lowered to keep 1 GB of the volume free.
    pub max_bytes: u64,
    /// Files unused this long are deleted.
    pub max_age: Duration,
}

/// Counters since start, and what the tiers hold now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub memory_enabled: bool,
    pub memory_bytes: u64,
    pub memory_capacity: u64,
    pub memory_items: u64,
    pub memory_hits: u64,
    /// The disk tier while it runs (configured and its directory writable).
    pub disk: Option<DiskStats>,
    /// The directory and reason the configured disk tier did not start.
    pub disk_failure: Option<(PathBuf, String)>,
    pub disk_hits: u64,
    /// Segments taken from a fetch another reader already had in flight.
    pub joined: u64,
    /// Segments fetched from providers.
    pub misses: u64,
    /// Bodies held for an article but posted elsewhere than a reader's layout expects,
    /// so that reader asked providers.
    pub bypassed: u64,
    /// Bytes served without a provider request of their own.
    pub bytes_served: u64,
}

impl Cache {
    pub async fn reserve_pin(
        &self,
        articles: &[PinArticle],
        mode: PinMode,
    ) -> Result<PinLease, PinError> {
        let Some(disk) = self.disk() else {
            return Err(if self.retrying_restore() {
                PinError::Unavailable
            } else {
                PinError::Disabled
            });
        };
        disk.reserve(articles, mode).await
    }

    #[must_use]
    pub fn retrying_restore(&self) -> bool {
        self.retry_restore.load(Ordering::Acquire)
    }

    pub fn finish_restoring_pins(&self) {
        self.retry_restore.store(false, Ordering::Release);
        if let Some(disk) = self.disk() {
            disk.restoring.store(false, Ordering::Release);
        }
    }

    #[must_use]
    pub fn damage_epoch(&self) -> u64 {
        self.disk().map_or(0, |d| d.damage.load(Ordering::Acquire))
    }

    /// Foreground readers never wait for a pin. A pin may reuse an existing
    /// flight or memory hit but must still wait for the disk acknowledgment.
    pub async fn fill_pin(&self, client: &Client, article: &PinArticle) -> Result<(), PinError> {
        let disk = self.disk().ok_or(PinError::Disabled)?;
        let offline = disk.verify(article).await?;
        if offline && disk.pin_ready(article) {
            return Ok(());
        }
        let fits = |entry: &Entry| entry.fits(Some(article.expect));
        let memory = self.memory.get(&article.id);
        let mut fallback = memory
            .as_ref()
            .filter(|e| e.placed(Some(article.expect)))
            .cloned();
        let mut local = memory.filter(fits);
        if local.is_none() {
            let flight = self
                .inflight
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .flights
                .get(&article.id)
                .and_then(|f| f.future.upgrade());
            if let Some(flight) = flight {
                let (result, candidates) = flight.await;
                for entry in candidates
                    .into_iter()
                    .flatten()
                    .chain(result.map(|hit| hit.entry))
                {
                    if fits(&entry) {
                        local = Some(entry);
                        break;
                    }
                    if entry.placed(Some(article.expect)) {
                        fallback.get_or_insert(entry);
                    }
                }
            }
        }
        let entry = if let Some(entry) = local {
            entry
        } else {
            let body = client
                .provider_body_with(
                    &article.id,
                    Workload::Health,
                    None,
                    None,
                    Some(article.expect),
                )
                .await
                .map_err(|e| {
                    if matches!(e, Error::NotFound) || e.is_bad_copy() {
                        PinError::Missing
                    } else {
                        PinError::Provider
                    }
                });
            match body {
                Ok(body) if article.expect.conflicts(body.part) => {
                    fallback.unwrap_or_else(|| Entry::new(&body))
                }
                Ok(body) => Entry::new(&body),
                Err(_) if offline && disk.verified_pin(article) => return Ok(()),
                Err(error) => fallback.ok_or(error)?,
            }
        };
        match disk.write_pin(article, entry.posted, entry.data).await {
            // An optional upgrade may be longer than the verified offline copy.
            Err(PinError::Capacity { .. } | PinError::Unavailable)
                if offline && disk.verified_pin(article) =>
            {
                Ok(())
            }
            result => result,
        }
    }
}

impl Cache {
    pub fn new(memory_enabled: bool, memory_bytes: u64) -> Self {
        let items = usize::try_from(memory_bytes / TYPICAL_SEGMENT)
            .unwrap_or(usize::MAX)
            .saturating_add(16);
        let mut options = OptionsBuilder::new();
        // quick_cache reduces the shard count below 32 estimated items per
        // shard. Keep the old hot target then. The hot budget per
        // shard also caps article size, and resizing keeps the shard count.
        if items.div_ceil(4) < 32 {
            options.shards(4);
        } else {
            // A scan can fill the hot list with one-off reads. Leave half
            // for recent imports and halve the shards to preserve admission.
            options.shards(2).hot_allocation(0.5);
        }
        let options = options
            .estimated_items_capacity(items)
            .weight_capacity(memory_bytes)
            .build()
            .expect("both required options are set");
        Self {
            memory: Memory::with_options(
                options,
                ByLength,
                RandomState::new(),
                DefaultLifecycle::default(),
            ),
            enabled: AtomicBool::new(memory_enabled),
            toggle: RwLock::new(()),
            #[cfg(test)]
            pause: Mutex::default(),
            disk: RwLock::default(),
            disk_failure: Mutex::default(),
            retry_restore: AtomicBool::new(false),
            inflight: Mutex::default(),
            memory_hits: AtomicU64::new(0),
            disk_hits: AtomicU64::new(0),
            joined: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            bypassed: AtomicU64::new(0),
            bytes_served: AtomicU64::new(0),
        }
    }

    /// Applies new settings to the running cache; disabling a tier drops what it holds
    /// in memory. A new disk directory starts empty; one that cannot be written leaves
    /// the disk tier off with a warning.
    pub async fn configure(&self, config: &CacheConfig) {
        self.configure_for_start(config, self.retrying_restore())
            .await;
    }

    /// Keep startup eviction behind the restoration of persisted reservations.
    pub async fn configure_for_start(&self, config: &CacheConfig, restoring: bool) {
        self.set_memory(config.memory_enabled, config.memory_bytes);
        let current = self.disk();
        let mut failure = None;
        let next = match (&config.disk, current) {
            (None, _) => None,
            (Some(want), Some(disk)) if disk.dir() == want.dir => {
                disk.set_limits(want.max_bytes, want.max_age.as_secs());
                Some(disk)
            }
            (Some(want), current) => {
                match Disk::open_for_cache(
                    want.dir.clone(),
                    want.max_bytes,
                    want.max_age.as_secs(),
                    restoring,
                )
                .await
                {
                    Ok(disk) => {
                        // A symlinked or relative path reopens the same instance.
                        if current.is_some_and(|current| !Arc::ptr_eq(&current, &disk)) {
                            tracing::warn!(
                                dir = %want.dir.display(),
                                reason = "cache directory changed",
                                "starting an empty disk cache"
                            );
                        }
                        Some(disk)
                    }
                    Err(error) => {
                        if !self.retrying_restore() {
                            tracing::warn!(
                                dir = %want.dir.display(),
                                reason = %error,
                                "disk cache disabled: directory is not writable"
                            );
                        }
                        self.retry_restore.store(restoring, Ordering::Release);
                        failure = Some((want.dir.clone(), error.to_string()));
                        None
                    }
                }
            }
        };
        *self.disk.write().unwrap_or_else(PoisonError::into_inner) = next;
        *self
            .disk_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = failure;
    }

    fn set_memory(&self, enabled: bool, bytes: u64) {
        let _toggle = self.toggle.write().unwrap_or_else(PoisonError::into_inner);
        self.enabled.store(enabled, Ordering::Relaxed);
        self.memory.set_capacity(bytes);
        if !enabled {
            self.memory.clear();
        }
    }

    fn disk(&self) -> Option<Arc<Disk>> {
        self.disk
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// After the benchmark's readers stop, check for detached timestamp updates.
    #[cfg(feature = "bench")]
    pub fn disk_touches_pending(&self) -> bool {
        self.disk()
            .is_some_and(|disk| Arc::strong_count(&disk.touches) > 1)
    }

    /// Share import and drained playback reads. A later whole-file proof
    /// can disprove a cached copy even when it passed the yEnc checks.
    pub fn attach(self: &Arc<Self>, client: &Client) {
        let cache = Arc::clone(self);
        client.set_sink(Box::new(move |id, workload, body, drained| {
            if workload == Workload::Queue || (drained && workload == Workload::Stream) {
                cache.insert(id, body);
            }
        }));
        let cache = Arc::clone(self);
        client.set_cache_check(Box::new(move |id, range, digest| {
            let cache = Arc::clone(&cache);
            Box::pin(async move {
                if let Some(disk) = cache.disk() {
                    disk.check(id, range, digest).await?;
                }
                // Hash outside the shard lock. Remove only the entry checked.
                if let Some(old) = cache.memory.peek(id)
                    && range.admits(old.posted.offset, old.data.len() as u64)
                    && <[u8; 32]>::from(Sha256::digest(&old.data)) != digest
                {
                    cache.memory.remove_if(id, |e| {
                        e.posted == old.posted
                            && e.data.as_ptr() == old.data.as_ptr()
                            && e.data.len() == old.data.len()
                    });
                }
                Ok(())
            })
        }));
    }

    /// Keeps a decoded body for later readers, unless one is held: a body no layout
    /// checked never replaces one.
    pub fn insert(&self, message_id: &str, body: &Body) {
        let entry = Entry::new(body);
        if let Some(disk) = self.disk() {
            disk.offer(message_id, entry.posted, entry.data.clone());
        }
        self.remember(message_id, entry, None);
    }

    fn remember(&self, message_id: &str, entry: Entry, checked: Option<Expect>) {
        self.store_memory(message_id, entry, checked, None);
    }

    /// A backup may improve placement or part number, but the primary can
    /// already have cached a preferred copy when a seek abandons the race.
    fn store_memory(
        &self,
        message_id: &str,
        entry: Entry,
        checked: Option<Expect>,
        replacement: Option<Replacement>,
    ) {
        let _toggle = self.toggle.read().unwrap_or_else(PoisonError::into_inner);
        if self.enabled.load(Ordering::Relaxed) {
            #[cfg(test)]
            self.paused();
            if checked.is_some_and(|e| e.offset.is_some())
                && entry.posted.preferred(checked)
                && !matches!(replacement, Some(Replacement::Backup))
            {
                self.memory.insert(message_id.into(), entry);
            } else {
                let key: Arc<str> = message_id.into();
                // Check and replace under the same shard lock. An unchecked
                // insert has no bounds, so it never displaces an existing copy.
                if let EntryResult::Vacant(slot) = self.memory.entry(&key, None, |_, old| {
                    if checked.is_some_and(|e| {
                        entry
                            .posted
                            .improves(entry.data.len(), old.posted, old.data.len(), e)
                    }) {
                        *old = entry.clone();
                    }
                    EntryAction::Retain(())
                }) {
                    let _ = slot.insert(entry);
                }
            }
        }
    }

    /// Keep a provider copy in memory and replace a bypassed disk entry too.
    fn keep(
        &self,
        message_id: &str,
        entry: &Entry,
        checked: Option<Expect>,
        replacement: Option<Replacement>,
    ) {
        if let Some(disk) = self.disk() {
            // A bypassed RAM entry may still be waiting in the disk writer's
            // queue. Order its replacement behind it even before it is indexed.
            if let Some(expect) = checked
                && let Some(reason) = replacement.or_else(|| {
                    self.memory.peek(message_id).and_then(|old| {
                        if old.placed(checked) {
                            (old.posted != entry.posted || old.data.len() != entry.data.len())
                                .then_some(Replacement::Upgrade)
                        } else {
                            Some(Replacement::Misplaced)
                        }
                    })
                })
            {
                disk.queue(
                    message_id,
                    entry.posted,
                    entry.data.clone(),
                    Some((expect, reason)),
                );
            } else {
                disk.offer(message_id, entry.posted, entry.data.clone());
            }
        }
        self.store_memory(message_id, entry.clone(), checked, replacement);
    }

    /// Counts and traces a held body a reader passed over.
    fn bypass(&self, message_id: &str, entry: &Entry, expect: Option<Expect>, tier: Tier) {
        self.bypassed.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(
            message_id,
            ?tier,
            offset = entry.posted.offset,
            announced = entry.posted.announced,
            len = entry.data.len(),
            ?expect,
            "passing over a cached copy that differs from the requested segment"
        );
    }

    #[cfg(test)]
    fn paused(&self) {
        let pause = self
            .pause
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(Pause { entered, release }) = pause {
            entered.send(()).ok();
            release.recv().ok();
        }
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            memory_enabled: self.enabled.load(Ordering::Relaxed),
            memory_bytes: self.memory.weight(),
            memory_capacity: self.memory.capacity(),
            memory_items: self.memory.len() as u64,
            memory_hits: self.memory_hits.load(Ordering::Relaxed),
            disk: self.disk().map(|disk| disk.stats()),
            disk_failure: self
                .disk_failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            disk_hits: self.disk_hits.load(Ordering::Relaxed),
            joined: self.joined.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            bypassed: self.bypassed.load(Ordering::Relaxed),
            bytes_served: self.bytes_served.load(Ordering::Relaxed),
        }
    }

    /// Side-effect-free check for whether a fitting copy sits in the memory tier right now.
    pub(crate) fn has_memory_hit(&self, message_id: &str, expect: Option<Expect>) -> bool {
        self.enabled.load(Ordering::Relaxed)
            && self
                .memory
                .peek(message_id)
                .is_some_and(|entry| entry.fits(expect))
    }

    /// The article's body from memory, another reader's fetch in flight, or providers.
    /// Only a fetch this call starts sends to `progress`.
    pub(crate) async fn body(
        self: &Arc<Self>,
        client: &Arc<Client>,
        message_id: &str,
        priority: &Priority,
        expect: Option<Expect>,
        probe: Option<&Probe>,
        progress: Option<Progress>,
    ) -> Served {
        let cached = self
            .enabled
            .load(Ordering::Relaxed)
            .then(|| self.memory.get(message_id))
            .flatten();
        let mut lookup = Lookup {
            expect,
            ..Lookup::default()
        };
        if let Some(entry) = cached {
            if entry.fits(expect) {
                self.served(&self.memory_hits, &entry.data, Tier::Memory, probe);
                return Ok((entry.data, false, None));
            }
            self.bypass(message_id, &entry, expect, Tier::Memory);
            lookup.retain(entry, Tier::Memory);
        }
        let (flight, joined) = self.flight(
            client,
            message_id,
            priority,
            lookup,
            probe,
            progress.clone(),
        );
        let (landed, candidates) = flight.await;
        let result = if let Some(Joined {
            expect: theirs,
            follow,
            mut lookup,
        }) = joined
        {
            drop(follow);
            if theirs != expect {
                for entry in candidates.into_iter().flatten() {
                    if entry.fits(expect) {
                        let hit = Hit {
                            entry,
                            tier: Some(Tier::Shared),
                            exhausted_part: None,
                        };
                        return self.serve(lookup.select(Ok(hit)), probe);
                    }
                    if entry.placed(expect) {
                        lookup.retain(entry, Tier::Shared);
                    }
                }
            }
            // Only an identical request can reuse the leader's exhaustive search.
            match landed {
                Ok(mut hit) if theirs == expect || hit.entry.fits(expect) => {
                    if theirs != expect {
                        hit.exhausted_part = None;
                    }
                    hit.tier = Some(Tier::Shared);
                    return self.serve(lookup.select(Ok(hit)), probe);
                }
                Ok(hit) => {
                    self.bypass(message_id, &hit.entry, expect, Tier::Shared);
                    // A fresh provider response may never have made it into
                    // either cache. Only a cached miss proves misplacement.
                    if hit.tier.is_some() || hit.entry.placed(expect) {
                        lookup.retain(hit.entry, Tier::Shared);
                    }
                }
                // Only a definitive miss is independent of the caller's layout.
                Err(error) if theirs == expect || matches!(*error.0, Error::NotFound) => {
                    return self.serve(lookup.select(Err(error)), probe);
                }
                Err(_) => {}
            }
            leave(probe);
            let progress = progress.filter(|_| lookup.fallback.is_none());
            lookup.replace.get_or_insert(Replacement::Upgrade);
            self.provided(
                message_id,
                lookup,
                priority.search(client, message_id, probe, progress.as_ref(), expect),
            )
            .await
        } else {
            landed
        };
        self.serve(result, probe)
    }

    fn serve(&self, result: Landed, probe: Option<&Probe>) -> Served {
        let hit = result.map_err(|(error, _)| error)?;
        if let Some(tier) = hit.tier {
            let counter = match tier {
                Tier::Disk => &self.disk_hits,
                Tier::Memory => &self.memory_hits,
                Tier::Shared => &self.joined,
            };
            self.served(counter, &hit.entry.data, tier, probe);
        }
        Ok((hit.entry.data, hit.tier.is_none(), hit.exhausted_part))
    }

    /// A hedge can finish after the primary, even before the reader polls either.
    pub(super) fn keep_hedge(&self, message_id: &str, body: &Body, expect: Option<Expect>) {
        self.misses.fetch_add(1, Ordering::Relaxed);
        self.keep(
            message_id,
            &Entry::new(body),
            expect,
            Some(Replacement::Backup),
        );
    }

    /// Select the winner before publishing it to either cache tier.
    async fn provided(
        &self,
        message_id: &str,
        lookup: Lookup,
        request: impl Future<Output = (Result<Body, Error>, bool)>,
    ) -> Landed {
        self.misses.fetch_add(1, Ordering::Relaxed);
        let expect = lookup.expect;
        let (result, exhausted) = request.await;
        let body = match result {
            Ok(body) => body,
            Err(error) => return lookup.select(Err((Arc::new(error), exhausted))),
        };
        let entry = Entry::new(&body);
        let replace_disk = lookup.replace;
        let hit = lookup.select(Ok(Hit {
            entry,
            tier: None,
            exhausted_part: body.part.filter(|_| exhausted),
        }))?;
        if hit.tier.is_none() {
            self.keep(message_id, &hit.entry, expect, replace_disk);
        }
        Ok(hit)
    }

    fn served(&self, counter: &AtomicU64, data: &Bytes, tier: Tier, probe: Option<&Probe>) {
        counter.fetch_add(1, Ordering::Relaxed);
        self.bytes_served
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        if let Some(probe) = probe {
            probe.record(Event::Cached {
                segment: probe.segment,
                tier,
            });
        }
    }

    /// The fetch in flight for `message_id`, and the expectation it was started with when
    /// it was already running.
    fn flight(
        self: &Arc<Self>,
        client: &Arc<Client>,
        message_id: &str,
        priority: &Priority,
        mut lookup: Lookup,
        probe: Option<&Probe>,
        progress: Option<Progress>,
    ) -> (Flight, Option<Joined>) {
        let workload = priority.workload();
        let mut inflight = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((generation, flight, leader, leader_demand, theirs)) = inflight
            .flights
            .get(message_id)
            .filter(|entry| workload != Workload::Stream || entry.workload == Workload::Stream)
            .and_then(|entry| {
                Some((
                    entry.generation,
                    entry.future.upgrade()?,
                    entry.leader.clone(),
                    entry.demand.clone(),
                    entry.expect,
                ))
            })
        {
            drop(inflight);
            let follow = match (priority.demand(), leader_demand) {
                (Some(demand), Some(leader_demand)) => Some(demand.follow(&leader_demand)),
                _ => None,
            };
            if let Some(probe) = probe {
                probe.step(Step::Joined { flight: generation });
                if let (Some(wait), Some(leader)) = (&probe.wait, leader) {
                    wait.follow(leader);
                }
            }
            return (
                flight,
                Some(Joined {
                    expect: theirs,
                    follow,
                    lookup,
                }),
            );
        }
        inflight.generation += 1;
        let generation = inflight.generation;
        let leader = probe.and_then(|p| p.wait.clone());
        if let Some(wait) = &leader {
            wait.lead(generation);
        }
        let landing = Landing {
            cache: Arc::downgrade(self),
            key: message_id.into(),
            generation,
        };
        let (cache, client, probe, owned_priority) = (
            Arc::clone(self),
            Arc::clone(client),
            probe.cloned(),
            priority.clone(),
        );
        let expect = lookup.expect;
        let flight = async move {
            let memory = lookup.fallback.as_ref().map(|(entry, _)| entry.clone());
            let mut bypassed = [memory, None];
            if let Some(disk) = cache.disk()
                && let Some((data, posted)) = disk.get(&landing.key, probe.as_ref()).await
            {
                let entry = Entry { data, posted };
                if entry.fits(expect) {
                    // Only a checked hit replaces what a concurrent fetch kept meanwhile.
                    cache.remember(
                        &landing.key,
                        entry.clone(),
                        expect.filter(|e| e.offset.is_some()),
                    );
                    return (
                        Ok(Hit {
                            entry,
                            tier: Some(Tier::Disk),
                            exhausted_part: None,
                        }),
                        bypassed,
                    );
                }
                cache.bypass(&landing.key, &entry, expect, Tier::Disk);
                bypassed[1] = Some(entry.clone());
                lookup.retain(entry, Tier::Disk);
            }
            // A cached fallback also requires validation before any new bytes escape.
            let progress = progress.filter(|_| lookup.fallback.is_none());
            let body = cache
                .provided(&landing.key, lookup, async {
                    owned_priority
                        .search(
                            &client,
                            &landing.key,
                            probe.as_ref(),
                            progress.as_ref(),
                            expect,
                        )
                        .await
                })
                .await;
            drop(landing);
            (body, bypassed)
        }
        .boxed()
        .shared();
        if let Some(weak) = flight.downgrade() {
            inflight.flights.insert(
                message_id.into(),
                FlightEntry {
                    generation,
                    future: weak,
                    leader,
                    demand: priority.demand().cloned(),
                    workload,
                    expect,
                },
            );
        }
        drop(inflight);
        (flight, None)
    }
}

/// A fetch another reader had already started, the expectation it fetches with, and
/// the follow guard that releases our blocking claim on it when this wait ends.
struct Joined {
    lookup: Lookup,
    expect: Option<Expect>,
    follow: Option<FollowGuard>,
}

/// A reader that joined a flight and now fetches on its own waits on its own fetch, so
/// its hedging sees that fetch's stage instead of the finished leader's.
fn leave(probe: Option<&Probe>) {
    if let Some(wait) = probe.and_then(|probe| probe.wait.as_ref()) {
        wait.leave();
    }
}

/// Removes its flight from the in-flight map when the fetch ends or every reader
/// waiting on it has gone.
struct Landing {
    cache: std::sync::Weak<Cache>,
    key: Arc<str>,
    generation: u64,
}

impl Drop for Landing {
    fn drop(&mut self) {
        let Some(cache) = self.cache.upgrade() else {
            return;
        };
        let mut inflight = cache
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if inflight
            .flights
            .get(&self.key)
            .is_some_and(|entry| entry.generation == self.generation)
        {
            inflight.flights.remove(&self.key);
        }
    }
}

#[cfg(test)]
struct Pause {
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
mod tests {
    use std::sync::{TryLockError, mpsc};

    use super::*;

    fn entry(data: Bytes) -> Entry {
        Entry {
            posted: Posted {
                offset: 0,
                announced: data.len() as u64,
                part: Some(0),
            },
            data,
        }
    }

    #[test]
    fn small_caches_still_admit_large_articles_after_resize() {
        // The shard count is fixed at creation, even when the budget shrinks.
        for (initial_mb, article_mb) in [(64, 6), (16, 12)] {
            let cache = Cache::new(true, initial_mb * 1_000_000);
            if initial_mb > 16 {
                cache.set_memory(true, 16_000_000);
            }
            let body = entry(vec![0; article_mb * 1_000_000].into());
            cache.remember("large", body, None);
            assert!(
                cache.has_memory_hit("large", None),
                "initial {initial_mb} MB"
            );
        }
    }

    #[test]
    fn a_scan_leaves_room_for_the_next_import() {
        let cache = Cache::new(true, 128_000_000);
        let body = entry(vec![0; 1_000_000].into());
        for i in 0..512 {
            cache.remember(&format!("scan-{i}"), body.clone(), Some(Expect::at(0)));
        }
        // Even if they all land in the same shard, the recent articles must fit.
        for i in 0..32 {
            cache.remember(&format!("import-{i}"), body.clone(), None);
        }
        for i in 0..32 {
            assert!(cache.has_memory_hit(&format!("import-{i}"), None));
        }
    }

    #[test]
    fn replacing_background_flights_preserves_sharing_and_cleanup() {
        for background in [Workload::Health, Workload::Queue] {
            let client = Arc::new(Client::new([]));
            let cache = Arc::new(Cache::new(true, 1 << 20));
            let flight = |priority: &Priority| {
                cache.flight(
                    &client,
                    "priority@test",
                    priority,
                    Lookup::default(),
                    None,
                    None,
                )
            };
            let bg = Priority::Background(background);
            let stream = Priority::Stream {
                demand: Demand::read_ahead(),
                ramping: false,
            };
            let (original, joined) = flight(&bg);
            assert!(joined.is_none());
            let (follower, joined) = flight(&bg);
            assert!(joined.is_some(), "background readers still share");
            let (playback, joined) = flight(&stream);
            assert!(joined.is_none(), "playback replaces the background flight");
            drop((original, follower));
            assert!(
                flight(&stream).1.is_some(),
                "old cleanup preserves playback"
            );
            assert!(flight(&bg).1.is_some(), "background can join playback");
            drop(playback);
            assert!(cache.inflight.lock().unwrap().flights.is_empty());
        }
    }

    #[test]
    fn disable_clears_an_insertion_paused_after_its_enabled_check() {
        let cache = Arc::new(Cache::new(true, 1 << 20));
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *cache.pause.lock().unwrap() = Some(Pause {
            entered: entered_tx,
            release: release_rx,
        });
        let inserting = std::thread::spawn({
            let cache = Arc::clone(&cache);
            move || cache.remember("<old@test>", entry("old".into()), None)
        });
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            matches!(cache.toggle.try_write(), Err(TryLockError::WouldBlock)),
            "disable must wait for the paused insertion"
        );
        release.send(()).unwrap();
        inserting.join().unwrap();
        cache.set_memory(false, 1 << 20);

        assert_eq!(cache.memory.weight(), 0);
        assert_eq!(cache.memory.len(), 0);

        cache.set_memory(true, 1 << 20);
        assert!(cache.memory.get("<old@test>").is_none());
        cache.remember("<new@test>", entry("new".into()), None);
        assert!(cache.memory.get("<new@test>").is_some());
    }

    #[tokio::test]
    async fn switching_the_disk_cache_keeps_live_writes() {
        let base =
            std::env::temp_dir().join(format!("infinidysk-cache-switch-{}", std::process::id()));
        let config = |dir: Option<&str>| CacheConfig {
            memory_enabled: true,
            memory_bytes: 1 << 20,
            disk: dir.map(|dir| DiskConfig {
                dir: base.join(dir),
                max_bytes: 1 << 30,
                max_age: Duration::from_secs(3600),
            }),
        };
        let cache = Cache::new(true, 1 << 20);
        cache.configure(&config(Some("a"))).await;
        // A write the first instance is still finishing through every switch below.
        let writer = cache.disk().unwrap();
        let writing = writer.tmp_path(1);
        std::fs::create_dir_all(writing.parent().unwrap()).unwrap();
        std::fs::write(&writing, b"").unwrap();

        for step in [None, Some("a"), Some("b"), Some("a")] {
            cache.configure(&config(step)).await;
            for _ in 0..500 {
                if cache.stats().disk.is_none_or(|disk| !disk.indexing) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                writing.exists(),
                "switching to {step:?} removed a live write"
            );
        }
        std::fs::remove_dir_all(base).unwrap();
    }
}
