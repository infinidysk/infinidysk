//! Read and publish durable repairs. Installing the reader does not start repair jobs.

pub mod api;
pub mod bucket;
mod known;
mod publish;
mod storage;
mod worker;
pub use publish::Publisher;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use infinidysk_core::repair::Patch;
use infinidysk_db::Db;
use infinidysk_nntp::{Body, Client, Error, RepairKey, patch::Store};
use tokio::sync::{Notify, Semaphore};

const READERS: usize = 32;
/// Message IDs per catalog page while the negative lookup is rebuilt.
const PAGE: usize = if cfg!(test) {
    2
} else {
    infinidysk_db::repair_bucket::MAX_MESSAGE_ID_PAGE
};
/// Shortest wait between the end of one rebuild and the start of the next. A rebuild also
/// waits as long as the last one took, so catalog scans use at most half the time.
const REBUILD_GAP: Duration = Duration::from_secs(1);

/// The negative lookup for message IDs with a stored repair. At most one filter lives
/// here, at most `known::MAX_BITS` bits, plus one page of IDs while a rebuild runs.
struct Known {
    /// Every stored message ID as of this repair epoch, inserted while it was current.
    filter: Option<(u64, Arc<known::Filter>)>,
    /// Size the next rebuild starts with, so it does not grow from scratch again.
    bits: usize,
    /// No rebuild starts before this time, so failing or stale rebuilds cannot scan
    /// the catalog on every read.
    retry_at: Option<Instant>,
}

/// Repair storage blocks a job for now. Never a verdict: the worker defers the claim,
/// refunds its attempt and retries with backoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Blocked {
    /// Storage that holds a committed repair cannot be read now.
    #[error("repair storage is unavailable")]
    Storage,
    /// Staging must wait for cleanup or verified copies to free local space.
    #[error("the local repair store is full")]
    Uploads,
}

pub struct Repairs {
    db: Db,
    path: PathBuf,
    store: Mutex<Option<Store>>,
    readers: Arc<Semaphore>,
    /// The single reconstruction lane records its last possibly committed claim
    /// so cancellation cannot override a result awaiting settlement. Staging reads the
    /// bucket binding under this lock, so a binding change that alters eviction must hold it.
    lifecycle: Arc<tokio::sync::Mutex<Option<infinidysk_db::repair_jobs::Claim>>>,
    known: Mutex<Known>,
    refresh: Arc<tokio::sync::Mutex<()>>,
    /// Catalog scans started, so tests can prove reads do not rescan.
    #[cfg(test)]
    scans: std::sync::atomic::AtomicUsize,
    /// Set when repair cleanup or eviction paused to protect an unreadable rollback database.
    cleanup_pause: Mutex<Option<storage::CleanupPause>>,
    /// Set when an operator retires a rollback database so cleanup runs promptly.
    cleanup_due: AtomicBool,
    cleanup_wake: Arc<Notify>,
    /// A publication while copying is busy leaves one wake for the next pass.
    copy_wake: Notify,
    /// Storage deferrals per job: their backoff and any known space shortfall. Lost on restart.
    blocked: Mutex<HashMap<uuid::Uuid, worker::Deferral>>,
    /// Held by tests to stop the worker before its next cancellation poll.
    #[cfg(test)]
    poll_gate: tokio::sync::Mutex<()>,
    /// The bucket connection; does nothing without the `par2-bucket` experiment.
    bucket: Arc<bucket::Runtime>,
    /// Bucket reads of the current binding revision; none while the bucket cannot be read.
    bucket_reads: Mutex<Option<Arc<bucket::read::Reads>>>,
}

/// Install once per client; publishers must retain this same service/store owner.
pub fn install(client: &Client, db: Db, path: PathBuf) -> Arc<Repairs> {
    install_with(
        client,
        db,
        path,
        Arc::new(bucket::Bucket::connect),
        bucket::Experiments::current(),
    )
}

/// [`install`] with a bucket client builder and experiments of the caller's choice.
fn install_with(
    client: &Client,
    db: Db,
    path: PathBuf,
    connect: bucket::Connect,
    experiments: bucket::Experiments,
) -> Arc<Repairs> {
    let lifecycle = Arc::new(tokio::sync::Mutex::new(None));
    let bucket = Arc::new(bucket::Runtime::new(
        db.clone(),
        Arc::clone(&lifecycle),
        connect,
        experiments,
    ));
    let repairs = Arc::new(Repairs {
        db,
        path,
        store: Mutex::new(None),
        readers: Arc::new(Semaphore::new(READERS)),
        lifecycle,
        known: Mutex::new(Known {
            filter: None,
            bits: known::MIN_BITS,
            retry_at: None,
        }),
        refresh: Arc::new(tokio::sync::Mutex::new(())),
        #[cfg(test)]
        scans: std::sync::atomic::AtomicUsize::new(0),
        cleanup_pause: Mutex::new(None),
        cleanup_due: AtomicBool::new(false),
        cleanup_wake: Arc::new(Notify::new()),
        copy_wake: Notify::new(),
        blocked: Mutex::new(HashMap::new()),
        #[cfg(test)]
        poll_gate: tokio::sync::Mutex::new(()),
        bucket,
        bucket_reads: Mutex::new(None),
    });
    client.set_repairs(Box::new({
        let repairs = Arc::clone(&repairs);
        move |key| {
            if !repairs.db.may_have_repairs()
                || matches!(key, RepairKey::Article(id) if repairs.cached(id) == Some(false))
            {
                return None;
            }
            let repairs = Arc::clone(&repairs);
            Some(Box::pin(async move { repairs.read(key).await }))
        }
    }));
    repairs
}

fn same_body(a: &Patch, b: &Patch) -> bool {
    a.sha256 == b.sha256
        && a.source.message_id == b.source.message_id
        && a.source.range == b.source.range
        && a.source.file_length == b.source.file_length
        && a.source.part == b.source.part
        && a.source.total == b.source.total
}

impl Repairs {
    /// The current bucket session; `None` while the bucket may not be used.
    pub(crate) fn bucket_session(&self) -> Option<Arc<bucket::Session>> {
        self.bucket.session()
    }

    /// Wakes when [`Self::bucket_session`] changes.
    pub(crate) fn bucket_changes(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<Arc<bucket::Session>>> {
        self.bucket.changes()
    }

    /// Activation, pause and status of the bucket.
    pub(crate) const fn bucket(&self) -> &Arc<bucket::Runtime> {
        &self.bucket
    }

    pub async fn used_bytes(self: &Arc<Self>) -> anyhow::Result<u64> {
        let repairs = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            if !repairs.path.try_exists()? {
                return Ok(0);
            }
            Ok(repairs.store(u64::MAX)?.used_bytes()?)
        })
        .await?
    }

    pub(crate) fn cleanup_pause(&self) -> Option<storage::CleanupPause> {
        self.cleanup_pause
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn set_cleanup_pause(&self, next: Option<storage::CleanupPause>) {
        let mut slot = self
            .cleanup_pause
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *slot == next {
            return;
        }
        if let Some(pause) = &next {
            tracing::warn!(
                database = pause.database.label(),
                path = %pause.path.display(),
                reason = %pause.reason,
                "repair cleanup paused to protect rollback files"
            );
        } else {
            tracing::info!("repair cleanup resumed");
        }
        *slot = next;
        drop(slot);
        // Health does not poll while idle; tell it the pause changed.
        self.db.notify(infinidysk_db::Change::Health);
    }

    /// Asks the repair worker to recheck rollback copies and clean up unused repairs soon.
    pub fn wake_cleanup(&self) {
        self.cleanup_due.store(true, Ordering::Release);
        self.cleanup_wake.notify_one();
    }

    pub(super) fn take_cleanup_wake(&self) -> bool {
        self.cleanup_due.swap(false, Ordering::AcqRel)
    }

    /// Blocking: obtain a writer without opening a second directory lease.
    pub fn store(&self, capacity: u64) -> Result<Store, infinidysk_nntp::patch::Error> {
        let mut opened = self
            .store
            .lock()
            .map_err(|_| infinidysk_nntp::patch::Error::Recovery)?;
        if opened.is_none() {
            // Writers receive a per-attempt quota; keep the shared lease free of stale limits.
            *opened = Some(Store::open(&self.path, u64::MAX)?);
        }
        opened.as_ref().expect("opened above").limited(capacity)
    }

    /// Attaches the bucket reads of the current binding revision, or `None` while the
    /// bucket cannot be read. Cancelling a replaced value's token is the caller's job.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "bucket activation of #2236 lands later")
    )]
    pub(crate) fn set_bucket_reads(&self, reads: Option<Arc<bucket::read::Reads>>) {
        *self
            .bucket_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = reads;
    }

    /// After every local copy failed: the bucket copies of the same candidates. A copy
    /// the bucket cannot answer for now gives [`Error::RepairUnavailable`], never the local
    /// failure, so no caller takes an outage for a missing repair. Holds no local permit.
    async fn read_bucket(
        &self,
        patches: Vec<Patch>,
        local: Error,
    ) -> Result<(Body, Patch, Arc<bucket::read::Reads>), Error> {
        use bucket::read::Failure;
        let deadline = tokio::time::Instant::now() + bucket::Lane::Playback.total();
        let reads = self
            .bucket_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut unavailable = false;
        // Equivalent copies often name the same object: one answer serves them all.
        let mut tried: Vec<(String, Failure)> = Vec::new();
        for patch in patches {
            let copy = self
                .db
                .patch_copy(patch.id)
                .await
                .map_err(|_| Error::Repair("repair catalog cannot be read"))?;
            // A copy still on disk and not yet confirmed in the bucket is local only.
            let Some(copy) = copy.filter(|copy| !copy.on_disk || copy.verified_at.is_some()) else {
                continue;
            };
            let Some(reads) = &reads else {
                unavailable = true;
                continue;
            };
            let failure = match tried.iter().find(|(key, _)| *key == copy.object.key) {
                Some((_, failure)) => {
                    reads.record_loss(&self.db, &patch, *failure).await;
                    *failure
                }
                None => match reads.read(&self.db, &patch, &copy, deadline).await {
                    Ok(body) => return Ok((body, patch, Arc::clone(reads))),
                    Err(failure) => {
                        tried.push((copy.object.key, failure));
                        failure
                    }
                },
            };
            unavailable |= !matches!(failure, Failure::Missing | Failure::Corrupt);
        }
        Err(if unavailable {
            Error::RepairUnavailable
        } else {
            local
        })
    }

    /// `Some(false)` is a known miss: no stored repair names `id` in the current epoch.
    fn cached(&self, id: &str) -> Option<bool> {
        let (epoch, filter) = self
            .known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .filter
            .clone()?;
        let _stable = self.db.repair_observation(epoch)?;
        Some(filter.may_contain(id))
    }

    /// A missing article must not wait for a reader permit or a full catalog read.
    async fn stored(self: &Arc<Self>, id: &str) -> Result<bool, Error> {
        match self.cached(id) {
            Some(false) => return Ok(false),
            // The filter can name a repair that is no longer eligible, or match by chance;
            // ask SQL before a permit.
            Some(true) => {}
            // One background task rebuilds the filter; this read asks for its own ID only.
            None => {
                let due = self
                    .known
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .retry_at
                    .is_none_or(|at| Instant::now() >= at);
                if due && let Ok(refresh) = Arc::clone(&self.refresh).try_lock_owned() {
                    let repairs = Arc::clone(self);
                    tokio::spawn(async move {
                        let _refresh = refresh;
                        repairs.refresh_known().await;
                    });
                }
            }
        }
        Ok(!self.candidates(RepairKey::Article(id)).await?.is_empty())
    }

    async fn refresh_known(&self) {
        // Read the epoch first: a later publication or eviction makes this filter stale.
        let epoch = self.db.repair_epoch();
        let bits = {
            let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
            if known.filter.as_ref().is_some_and(|(at, _)| *at == epoch) {
                return;
            }
            // A stale filter answers nothing; free it before the next one is allocated.
            known.filter = None;
            known.bits
        };
        #[cfg(test)]
        self.scans.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        // `None` after a publication or eviction during the scan: reads ask SQL until the
        // next rebuild.
        let filter = self.scan_known(epoch, bits).await.unwrap_or_else(|error| {
            // Reads keep asking per ID until a later rebuild succeeds.
            tracing::debug!(reason = %error, "repair catalog could not be cached");
            None
        });
        let retry_at = Instant::now() + started.elapsed().max(REBUILD_GAP);
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        known.retry_at = Some(retry_at);
        // `cached` still compares the epoch, so a publication after the last page only
        // makes this filter unused.
        if let Some(filter) = filter {
            known.bits = filter.bits();
            known.filter = Some((epoch, Arc::new(filter)));
        }
    }

    /// Pages through every stored message ID. `None` when the epoch moved on, so the
    /// pages could have missed a published ID.
    async fn scan_known(
        &self,
        epoch: u64,
        bits: usize,
    ) -> Result<Option<known::Filter>, infinidysk_db::Error> {
        let mut filter = known::Filter::new(bits);
        let mut after: Option<String> = None;
        loop {
            let mut page = self
                .db
                .repair_message_id_page(after.as_deref(), PAGE)
                .await?;
            if self.db.repair_epoch() != epoch {
                return Ok(None);
            }
            let Some(last) = page.pop() else {
                return Ok(Some(filter));
            };
            for id in page.iter().chain([&last]) {
                filter.insert(id);
            }
            if filter.overfull() {
                // Hashes depend on the size, so a larger filter starts over.
                filter.grow();
                after = None;
            } else {
                after = Some(last);
            }
        }
    }

    async fn candidates(&self, key: RepairKey<'_>) -> Result<Vec<Patch>, Error> {
        match key {
            RepairKey::Article(id) => self.db.article_repairs(id).await,
            RepairKey::Omitted(key) => self
                .db
                .omitted_patch(key)
                .await
                .map(|patch| patch.into_iter().collect()),
        }
        .map_err(|_| Error::Repair("repair catalog cannot be read"))
    }

    async fn read(self: &Arc<Self>, key: RepairKey<'_>) -> Result<Option<Body>, Error> {
        if let RepairKey::Article(id) = key
            && !self.stored(id).await?
        {
            return Ok(None);
        }
        let permit = Arc::clone(&self.readers)
            .acquire_owned()
            .await
            .map_err(|_| Error::Repair("local reader admission closed"))?;
        let patches = self.candidates(key).await?;
        let Some(first) = patches.first() else {
            return Ok(None);
        };
        if patches.iter().any(|p| !same_body(first, p)) {
            return Err(Error::Repair("committed article identities conflict"));
        }
        let repairs = Arc::clone(self);
        let equivalent = patches.clone();
        let local = tokio::task::spawn_blocking(move || {
            // Keep admission inside the blocking task if its async caller is cancelled.
            let store = {
                let mut opened = repairs
                    .store
                    .lock()
                    .map_err(|_| Error::Repair("local store must be reopened"))?;
                if opened.is_none() {
                    if !repairs
                        .path
                        .try_exists()
                        .map_err(|_| Error::Repair("repair directory cannot be inspected"))?
                    {
                        return Err(Error::Repair("repair directory is missing"));
                    }
                    // This adapter never writes; worker integration must supply write admission.
                    *opened = Some(
                        Store::open(&repairs.path, u64::MAX)
                            .map_err(|_| Error::Repair("repair directory cannot be opened"))?,
                    );
                }
                opened.as_ref().expect("opened above").clone()
            };
            let mut failure = None;
            let mut consumed = 0;
            for patch in patches {
                match store.read_counted(&patch, &mut consumed) {
                    Ok(body) => return Ok((body, patch, permit)),
                    Err(
                        infinidysk_nntp::patch::Error::Integrity(_)
                        | infinidysk_nntp::patch::Error::Descriptor(_),
                    ) => {}
                    Err(infinidysk_nntp::patch::Error::Io(error))
                        if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => failure = Some(Error::Repair("stored article cannot be read")),
                }
            }
            // The reader permit is released here, before any bucket request.
            Err(failure.unwrap_or(Error::DamagedRepair(consumed)))
        })
        .await
        .map_err(|_| Error::Repair("local reader stopped unexpectedly"))
        .flatten();
        let (body, selected, _permit, remote) = match local {
            Ok((body, selected, permit)) => (body, selected, Some(permit), None),
            Err(local) => {
                let (body, selected, reads) = self.read_bucket(equivalent, local).await?;
                (body, selected, None, Some(reads))
            }
        };
        // Ownership or NZB bytes may have changed while the file was read and hashed.
        let current = self.candidates(key).await?;
        if current.iter().any(|patch| !same_body(patch, &selected)) {
            return Err(Error::Repair("committed article identities changed"));
        }
        // Bucket bytes are delivered only while the revision that read them is current.
        if let Some(reads) = remote
            && !reads.current(&self.db).await
        {
            return Err(Error::RepairUnavailable);
        }
        // Every current copy has the selected body, so a replaced copy still serves it.
        // Revocation of every copy still reports a miss.
        Ok((!current.is_empty()).then_some(body))
    }
}

#[cfg(test)]
mod tests;
