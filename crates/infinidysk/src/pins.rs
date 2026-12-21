//! File requests live in the database. The shared segment cache owns space
//! and coverage. One worker takes a turn per file, including after restart.
pub(crate) mod api;

use infinidysk_core::{BlobId, ItemId};
use infinidysk_db::{CachePin, Item, now_ms};
use infinidysk_stream::{Cache, PinArticle, PinError, PinLease, PinMode};
use infinidysk_vfs::{ReadVersion, Vfs};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::admin::Admin;

type Revision = (BlobId, i64);

const SAVED_FAILURE: &str = "The pin could not finish. Retry to check again.";
type Sources = BTreeMap<String, Option<i64>>;

/// Holds pin admission back while a checked settings change is saved and
/// applied, so no reservation lands between the check and the new limit.
pub(crate) struct SettingsHold<'a> {
    _jobs: tokio::sync::MutexGuard<'a, BTreeMap<ItemId, Job>>,
}

#[derive(Default)]
pub(crate) struct Pins {
    jobs: Arc<Mutex<BTreeMap<ItemId, Job>>>,
    wake: Notify,
}

struct Job {
    path: String,
    sources: Sources,
    revision: Option<Revision>,
    version: Option<ReadVersion>,
    articles: Vec<PinArticle>,
    lease: Option<PinLease>,
    ready: usize,
    reason: Option<&'static str>,
    retry: Option<Instant>,
    attempts: u32,
    cancel: CancellationToken,
    hidden: bool,
    /// A temporary refusal left the job without a lease. The monitor
    /// reserves the current layout again once `retry` has passed.
    readmit: bool,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Job {
    fn new(path: String, sources: Sources, revision: Option<Revision>, hidden: bool) -> Self {
        Self {
            path,
            sources,
            revision,
            version: None,
            articles: Vec::new(),
            lease: None,
            ready: 0,
            reason: None,
            retry: None,
            attempts: 0,
            cancel: CancellationToken::new(),
            hidden,
            readmit: false,
        }
    }

    /// Record a refused reservation of a request that was active. A temporary
    /// refusal (database, indexing, a cache directory that did not open, or
    /// low free space on its volume) stays eligible for a later admission
    /// with backoff. New requests are refused by the API instead.
    fn refuse(&mut self, e: &PinError, attempts: u32) {
        self.reason = Some(api::reason(e));
        if matches!(
            e,
            PinError::Unavailable
                | PinError::Indexing
                | PinError::Disabled
                | PinError::Capacity { disk: true, .. }
        ) {
            self.readmit = true;
            self.attempts = (attempts + 1).min(5);
            self.retry = Some(Instant::now() + Duration::from_secs(1 << self.attempts));
        }
    }

    fn readmit_due(&self) -> bool {
        self.readmit && self.retry.is_none_or(|t| Instant::now() >= t)
    }

    async fn reserve(
        &mut self,
        item: &Item,
        vfs: &Vfs,
        cache: &Cache,
        mode: PinMode,
    ) -> Result<(), PinError> {
        let Some(layout) = vfs
            .pin_layout(item)
            .await
            .map_err(|_| PinError::Unavailable)?
        else {
            return Err(PinError::Missing);
        };
        let revision = (item.meta_blob.ok_or(PinError::Missing)?, layout.generation);
        if self.revision.is_some_and(|v| v != revision) {
            return Err(PinError::Conflict);
        }
        // Failed pins released their missing articles. Wait for the scan
        // before retaining any of them, after all active pins have priority.
        if self.reason.is_none() {
            self.lease = Some(cache.reserve_pin(&layout.articles, mode).await?);
        }
        self.revision = Some(revision);
        self.version = layout.version;
        self.articles = layout.articles;
        Ok(())
    }

    fn current(&self) -> bool {
        self.version.as_ref().is_none_or(ReadVersion::is_current)
    }

    fn active(&self, now: i64) -> bool {
        !self.hidden
            && self.current()
            && self.lease.is_some()
            && self.ready < self.articles.len()
            && self.sources.values().any(|d| d.is_none_or(|end| end > now))
            && (self.reason.is_none() || self.retry.is_some_and(|t| Instant::now() >= t))
    }

    fn expire(&mut self, now: i64) -> bool {
        self.sources
            .retain(|_, deadline| deadline.is_none_or(|d| d > now));
        !self.sources.is_empty()
    }

    fn reset(&mut self) {
        self.ready = 0;
        self.reason = None;
        self.retry = None;
        self.attempts = 0;
    }
}

impl Pins {
    /// Called before the first eviction. The scan may still be populating
    /// the protected entries while ordinary playback starts.
    pub async fn restore(cache: &Cache, vfs: &Vfs, rows: Vec<CachePin>) -> Self {
        Self {
            jobs: Arc::new(Mutex::new(Self::restore_jobs(cache, vfs, rows).await)),
            wake: Notify::new(),
        }
    }

    async fn restore_jobs(cache: &Cache, vfs: &Vfs, rows: Vec<CachePin>) -> BTreeMap<ItemId, Job> {
        let mut jobs = BTreeMap::new();
        for row in rows {
            let id = ItemId(row.item_id);
            let job = jobs.entry(id).or_insert_with(|| {
                Job::new(
                    row.path,
                    Sources::new(),
                    row.meta_blob.map(BlobId).zip(row.generation),
                    row.hidden,
                )
            });
            job.sources.insert(row.source, row.expires_at);
            if row.failed {
                job.reason = Some(SAVED_FAILURE);
            }
        }
        for (&id, job) in &mut jobs {
            // Only a request that was not already a saved failure retries a
            // temporary error. Saved failures keep only matching copies.
            let failed = job.reason.is_some();
            match vfs.db().item(id).await {
                Ok(Some(item)) if item.meta_blob.is_some() => {
                    if let Err(e) = job.reserve(&item, vfs, cache, PinMode::Restore).await {
                        if failed {
                            job.reason = Some(api::reason(&e));
                        } else {
                            job.refuse(&e, 0);
                        }
                    }
                }
                Err(_) if !failed => job.refuse(&PinError::Unavailable, 0),
                _ => job.reason = Some("File metadata is unavailable."),
            }
        }
        if jobs.values().all(|job| job.reason.is_none()) {
            cache.finish_restoring_pins();
        }
        jobs
    }

    /// Keep the returned hold until the new settings are applied.
    pub async fn check_settings(
        &self,
        old: &crate::config::Tuning,
        new: &crate::config::Tuning,
        cache: &Cache,
    ) -> Result<SettingsHold<'_>, crate::admin::Fail> {
        let mut jobs = self.jobs.lock().await;
        let now = now_ms();
        jobs.retain(|_, job| job.expire(now));
        if !jobs.is_empty()
            && ((old.disk_cache_enabled && !new.disk_cache_enabled)
                || old.disk_cache_dir != new.disk_cache_dir
                || new.disk_cache_gb < old.disk_cache_gb
                    && (cache.retrying_restore()
                        || cache.stats().disk.is_some_and(|d| {
                            u64::from(new.disk_cache_gb) * 1_000_000_000 < d.committed_bytes
                        })))
        {
            return Err(crate::admin::Fail::Conflict("Release disk cache pins before disabling, moving or shrinking the cache below their size.".into()));
        }
        Ok(SettingsHold { _jobs: jobs })
    }

    /// Reconcile cascading deletes, changed metadata, repairs and expiry.
    async fn reconcile(
        &self,
        admin: &Admin,
        check_damage: bool,
        purge: bool,
    ) -> Result<(), infinidysk_db::Error> {
        let mut jobs = self.jobs.lock().await;
        let now = now_ms();
        // Release expired reservations even while the database is unavailable.
        jobs.retain(|_, job| job.expire(now));
        let db = admin.vfs.db();
        if purge {
            db.expire_cache_pins(now).await?;
        }
        if jobs.is_empty() {
            return Ok(());
        }
        let rows = db.cache_pins(now).await?;
        let mut current = BTreeMap::new();
        for row in &rows {
            current.insert(ItemId(row.item_id), row);
        }
        jobs.retain(|id, _| current.contains_key(id));
        for (&id, job) in jobs.iter_mut() {
            let row = current[&id];
            job.path.clone_from(&row.path);
            let revision = row.meta_blob.map(BlobId).zip(row.generation);
            if row.failed && job.revision == revision && job.reason.is_some() && job.retry.is_none()
            {
                // The saved failure still applies to this revision. A
                // visibility change alone keeps the job and its matching
                // copies; only a retry or a new revision rebuilds it.
                job.hidden = row.hidden;
            }
            if job.hidden != row.hidden
                || job.revision != revision
                || !job.current()
                || job.readmit_due()
            {
                let Some(item) = db.item(id).await? else {
                    continue;
                };
                // Retire the old reservation before admitting a changed
                // layout so a full cache can exchange its old articles.
                if job.revision != revision {
                    job.lease = None;
                }
                let attempts = if job.readmit && job.revision == revision {
                    job.attempts
                } else {
                    0
                };
                let mut next =
                    Job::new(row.path.clone(), job.sources.clone(), revision, row.hidden);
                // A failure saved for this revision stays, as on restore. A new
                // revision clears it.
                if row.failed {
                    next.reason = Some(SAVED_FAILURE);
                }
                if let Err(e) = next
                    .reserve(&item, &admin.vfs, admin.live.cache(), PinMode::New)
                    .await
                {
                    if row.failed {
                        next.reason = Some(api::reason(&e));
                    } else {
                        next.refuse(&e, attempts);
                    }
                }
                *job = next;
            } else if check_damage
                && job.reason.is_none()
                && job.ready == job.articles.len()
                && job.lease.as_ref().is_some_and(|lease| !lease.intact())
            {
                job.reset();
            } else if check_damage && job.reason.is_some() && job.retry.is_none() {
                // A permanent failure keeps only copies that are still on
                // disk. One discarded since the failure stops charging space.
                if let Some(lease) = &mut job.lease {
                    lease.release_missing();
                }
            }
        }
        drop(jobs);
        Ok(())
    }

    async fn next(&self, after: Option<ItemId>) -> Option<(ItemId, PinArticle, CancellationToken)> {
        let jobs = self.jobs.lock().await;
        let now = now_ms();
        let (&id, job) = jobs
            .iter()
            .filter(|(_, job)| job.active(now))
            .min_by_key(|(id, _)| (Some(**id) <= after, **id))?;
        let mut article = job.articles[job.ready].clone();
        article.expect = job.lease.as_ref()?.required(&article.id)?;
        let work = (id, article, job.cancel.clone());
        drop(jobs);
        Some(work)
    }

    async fn complete(
        &self,
        admin: &Admin,
        id: ItemId,
        token: &CancellationToken,
        article: &PinArticle,
        result: Result<(), PinError>,
    ) {
        let mut jobs = self.jobs.lock().await;
        let now = now_ms();
        if result.is_err() {
            jobs.retain(|_, job| job.expire(now));
        }
        let Some(job) = jobs.get_mut(&id) else { return };
        if token.is_cancelled() || !job.active(now) {
            return;
        }
        let last = job.ready + 1 == job.articles.len();
        let result = if result.is_ok() && last {
            match admin.vfs.db().item_meta_generation(id).await {
                // A rebuilt layout recovers a saved failure. Clear it so a
                // restart restores the request as active.
                Ok(Some(r)) if Some(r) == job.revision => admin
                    .vfs
                    .db()
                    .clear_cache_pin_failure(id, r)
                    .await
                    .map_err(|_| PinError::Unavailable),
                Ok(_) => {
                    job.reason = Some("File metadata changed. Retry the pin.");
                    job.retry = None;
                    return;
                }
                Err(_) => Err(PinError::Unavailable),
            }
        } else {
            result
        };
        match result {
            Ok(()) => {
                job.reason = None;
                job.retry = None;
                job.attempts = 0;
                if last {
                    if !job.lease.as_ref().is_some_and(PinLease::intact) {
                        job.reset();
                        return;
                    }
                    let _lease = if let Some(version) = &job.version {
                        let Some(lease) = version.try_read() else {
                            return;
                        };
                        Some(lease)
                    } else {
                        None
                    };
                    admin.vfs.pin_ready(id);
                }
                job.ready += 1;
            }
            Err(e) => {
                if job
                    .lease
                    .as_ref()
                    .is_none_or(|lease| lease.stale(article, &e))
                {
                    return;
                }
                let reason = api::reason(&e);
                if job.reason != Some(reason) {
                    tracing::warn!(%id,reason,"could not finish disk cache pin");
                }
                job.reason = Some(reason);
                if matches!(
                    e,
                    PinError::Missing
                        | PinError::Unresolved
                        | PinError::Conflict
                        | PinError::Placement(_)
                        | PinError::Capacity { disk: false, .. }
                ) && let Some(revision) = job.revision
                    && admin.vfs.db().fail_cache_pin(id, revision).await.is_ok()
                {
                    if let Some(lease) = &mut job.lease {
                        lease.release_missing();
                    }
                    job.retry = None;
                } else {
                    job.attempts = (job.attempts + 1).min(8);
                    job.retry = Some(Instant::now() + Duration::from_secs(1 << job.attempts));
                }
            }
        }
        drop(jobs);
    }

    async fn monitor(&self, admin: &Admin) {
        let mut damage = admin.live.cache().damage_epoch();
        let mut warned = false;
        let mut last_purge = Instant::now();
        loop {
            let epoch = admin.live.cache().damage_epoch();
            let purge = last_purge.elapsed() >= Duration::from_secs(60);
            if purge {
                last_purge = Instant::now();
            }
            if let Err(e) = self.reconcile(admin, epoch != damage, purge).await {
                if !warned {
                    tracing::warn!(reason=%e,"could not check disk cache pins");
                }
                warned = true;
            } else {
                damage = epoch;
                warned = false;
            }
            self.wake.notify_one();
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn fill(&self, admin: &Admin) {
        let cache = admin.live.cache();
        let mut delay = Duration::from_secs(2);
        while cache.retrying_restore() {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(32));
            // Take the settings and admission locks in the same order as a
            // settings apply. Reload live requests, including intervening
            // expirations and removals, before enabling eviction.
            let config = admin.config.read().await;
            let mut jobs = self.jobs.lock().await;
            if jobs.is_empty() {
                cache.finish_restoring_pins();
                break;
            }
            if cache.stats().disk.is_none() {
                let tuning = crate::app::effective_tuning(
                    &config.settings().performance,
                    admin.live.default_cache_dir(),
                );
                cache.configure(&crate::app::cache_config(&tuning)).await;
            }
            drop(config);
            if cache.stats().disk.is_some()
                && let Ok(rows) = admin.vfs.db().cache_pins(now_ms()).await
            {
                *jobs = Self::restore_jobs(cache, &admin.vfs, rows).await;
                drop(jobs);
                break;
            }
        }
        while cache.stats().disk.is_some_and(|d| d.indexing) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for job in self
            .jobs
            .lock()
            .await
            .values_mut()
            .filter(|j| j.reason.is_some() && !j.articles.is_empty())
        {
            match cache.reserve_pin(&job.articles, PinMode::CachedOnly).await {
                Ok(lease) => job.lease = Some(lease),
                Err(e) => job.reason = Some(api::reason(&e)),
            }
        }
        cache.finish_restoring_pins();
        let mut last = None;
        loop {
            if let Some((id, article, cancel)) = self.next(last).await {
                last = Some(id);
                tokio::select! {
                    () = cancel.cancelled() => (),
                    result = cache.fill_pin(&admin.client, &article) => {
                        self.complete(admin, id, &cancel, &article, result).await;
                    }
                }
            } else {
                self.wake.notified().await;
            }
        }
    }

    pub async fn run(admin: Arc<Admin>) {
        tokio::select! {
            () = admin.cancel.cancelled() => (),
            () = admin.pins.monitor(&admin) => (),
            () = admin.pins.fill(&admin) => (),
        }
    }
}
