//! The import queue: stores submitted NZBs and imports a few at a time into
//! `/content/<category>/<job>`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use infinidysk_core::{BlobId, FileMeta, ItemId, ItemKind, JobId, blob, name::fold};
use infinidysk_db::{
    Change, Db, FirstCheck, HistoryEntry, Item, JobStatus, QueueEntry, Rejection, now_ms,
    repair::Committed,
};
use infinidysk_nntp::Client;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::handoff::{Existing, HandoffContent, HandoffFile, HandoffJob, HandoffWriter};
use crate::import::{
    self, FailureKind, Imported, Inspection, Inspector, Level, Output, Progress, Snapshot, Step,
    Verifier,
};
use crate::{names, nzb};

/// Waits after each failed attempt in a row; the last one repeats forever.
const BACKOFF_MINUTES: [u64; 5] = [1, 2, 4, 8, 15];
/// Upper bound on idle sleeps, so jobs waiting to retry start without a wake-up.
const POLL: Duration = Duration::from_secs(5);
const MAX_DUPLICATES: u32 = 99;
/// Less than 1 MB of name text at the maximum component length.
const MAX_REPORT_NAMES: usize = 4096;
const REJECTED: &str =
    "Rejected: this NZB shares an article with a release that health recently replaced.";
/// Jobs importing at once unless configured.
pub const CONCURRENCY: usize = 2;
/// Config key holding the global pause, `true` or absent.
const PAUSED_KEY: &str = "queue.paused";
/// SAB priority meaning "add paused".
const PAUSED_PRIORITY: i16 = -2;
/// An attempt answering no request for this long, while download slots are free, is stuck.
const STALL: Duration = Duration::from_mins(5);
/// The stuck attempt that fails the job.
const STUCK_LIMIT: u32 = 3;
/// NZB files followed from a job's content to its release, as deep as nested archives.
const INNER_NZBS: usize = 3;
const NESTED_TOO_DEEP: &str = "The download contains NZB files nested too deep.";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Nzb(#[from] nzb::Error),
    /// The submission was invalid and is recorded as failed job `job`.
    #[error("{error}")]
    Invalid { job: JobId, error: nzb::Error },
    #[error("NZB blob failed")]
    Blob(#[from] blob::Error),
    #[error(transparent)]
    Db(#[from] infinidysk_db::Error),
    #[error("History item not found.")]
    NotInHistory,
    #[error("Only failed history items can be retried.")]
    NotFailed,
    #[error("The NZB file could not be found.")]
    NoNzb,
    /// Handing a finished job off failed; the job retries with the transient backoff.
    #[error("Could not write the files for the Arr: {0}")]
    Handoff(String),
}

/// A job's submission parameters.
#[derive(Debug, Clone)]
pub struct Submission<'a> {
    pub file_name: &'a str,
    pub category: &'a str,
    pub priority: i16,
    pub post_processing: i16,
}

/// Whether the submitted name is available for an alert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmissionName {
    /// Check the original name for password markers.
    Original,
    /// A generated name, a partial path or a retry from History.
    Unverified,
}

impl SubmissionName {
    fn report_name(self, job: &Submission<'_>) -> Option<String> {
        // WebDAV splits the decoded path into category and file name.
        if self == Self::Unverified || names::has_password_marker(job.category) {
            return None;
        }
        names::report_name(job.file_name)
    }
}

pub struct Queue {
    db: Db,
    client: Arc<Client>,
    wake: Notify,
    /// Jobs importing right now, in start order.
    active: Mutex<Vec<(JobId, Running)>>,
    /// Ended attempts, by job, whose abandoned requests still hold download slots. Nobody
    /// waits for their answers.
    draining: Mutex<Vec<(JobId, Arc<Progress>)>>,
    /// Serializes claiming jobs, publishing results and removing jobs, so two jobs never
    /// claim the same row or folder, a claim never sees a row whose result is being written,
    /// and a removal never falls between a claim's read and its registration.
    pub(crate) serial: tokio::sync::Mutex<()>,
    /// Serializes the duplicate check with the insert, so the same NZB sent twice at once
    /// queues once.
    submit: tokio::sync::Mutex<()>,
    concurrency: AtomicUsize,
    /// No new job starts while set; running ones finish.
    paused: AtomicBool,
    /// A provider diagnostic holds new claims; see [`Queue::try_hold_for_diagnostic`]. Set
    /// under `serial`, cleared by dropping its [`DiagnosticHold`].
    diagnostic: AtomicBool,
    stall: Duration,
    counters: [AtomicU64; 5],
    rules: Mutex<Arc<import::Rules>>,
    handoff: OnceLock<Arc<dyn HandoffWriter>>,
    verifier: OnceLock<Arc<dyn Verifier>>,
    par2: AtomicBool,
    /// An inspection is running; one at a time.
    inspecting: AtomicBool,
    observer: Option<ImportObserver>,
    /// Only fresh submissions have the original spelling. A stored name may
    /// have lost its password markers when an inner NZB replaced the original.
    report_names: Mutex<BTreeMap<JobId, String>>,
    /// Files that took a verified job name during deobfuscation.
    verified_files: Mutex<BTreeSet<ItemId>>,
    metadata_sink: OnceLock<MetadataSink>,
}

type MetadataSink = Box<dyn Fn(BlobId, u64, FileMeta) + Send + Sync>;

/// The name of an import without one that may be told.
pub(crate) const UNNAMED: &str = "Unnamed import";

/// Committed import details for notifications, of an NZB or a torrent. The result carries the
/// number of published files or a short reason without paths, credentials or provider errors.
pub struct ImportReport<'a> {
    /// Of this result: the job of an NZB, which has only one, or a new id for each result of a
    /// torrent.
    pub id: JobId,
    pub name: &'a str,
    pub category: &'a str,
    pub total_bytes: u64,
    pub result: Result<usize, &'static str>,
}

/// Told when a job lands in history; see [`Queue::with_import_observer`].
type ImportObserver = Box<dyn Fn(ImportReport<'_>) + Send + Sync>;

/// The one inspection that may run; dropping it admits the next.
pub struct InspectionSlot<'a>(&'a Queue);

impl Drop for InspectionSlot<'_> {
    fn drop(&mut self) {
        self.0.inspecting.store(false, Ordering::Release);
    }
}

impl InspectionSlot<'_> {
    /// Reports what an import of the NZB `raw` (plain, gzip or bzip2) submitted as `file_name`
    /// would publish, following an NZB file it holds as an import does. Nothing is stored,
    /// queued or published. `password` wins over one in `file_name` or in the NZB, and like
    /// the one in `file_name` opens only what `raw` posts. An NZB that does not parse is
    /// [`Error::Nzb`].
    pub async fn inspect(
        &self,
        file_name: &str,
        raw: &[u8],
        password: Option<&str>,
    ) -> Result<Inspection, Error> {
        let queue = self.0;
        let raw = raw.to_vec();
        let mut parsed =
            blocking(move || nzb::decompress(&raw).and_then(|xml| nzb::parse(&xml))).await?;
        let job_name = names::job_name(file_name);
        let rules = queue.rules();
        let mut inspector = Inspector::default();
        tokio::time::timeout_at(inspector.deadline(), async {
            for level in 0..=INNER_NZBS {
                // A name match alone imports with a full check, which inspection does not run.
                if queue.rejected(&job_name, &parsed).await? == Rejection::Articles {
                    return Ok(inspector.failed(FailureKind::Rejected, REJECTED.to_owned()));
                }
                let named = password
                    .or_else(|| names::password(file_name))
                    .filter(|_| level == 0);
                let opens = named.or_else(|| parsed.meta("password").next());
                let raw = match inspector
                    .inspect(&queue.client, &parsed, &job_name, &rules, opens)
                    .await
                {
                    Level::Report(report) => return Ok(report),
                    Level::Nzb(raw) => raw,
                };
                parsed = match parse_inner(raw).await {
                    Ok((_, next)) => next,
                    Err(message) => return Ok(inspector.failed(FailureKind::Other, message)),
                };
            }
            Ok(inspector.failed(FailureKind::Other, NESTED_TOO_DEEP.to_owned()))
        })
        .await
        .unwrap_or_else(|_| Ok(inspector.timed_out()))
    }
}

/// Keeps the queue from starting jobs while a provider diagnostic runs; see
/// [`Queue::try_hold_for_diagnostic`]. Dropping it lets the queue claim again at once.
#[must_use = "the hold ends when this is dropped"]
pub struct DiagnosticHold<'a>(&'a Queue);

impl Drop for DiagnosticHold<'_> {
    fn drop(&mut self) {
        self.0.diagnostic.store(false, Ordering::Release);
        self.0.wake.notify_one();
    }
}

/// Imports since start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub completed: u64,
    pub failed: u64,
    /// Attempts interrupted and retried later.
    pub retried: u64,
    /// NZB size of completed imports.
    pub bytes: u64,
    /// Time spent on finished imports.
    pub import_ms: u64,
}

const COMPLETED: usize = 0;
const FAILED: usize = 1;
const RETRIED: usize = 2;
const BYTES: usize = 3;
const IMPORT_MS: usize = 4;

/// Keep the detailed History message separate from the public reason.
struct ImportFailure {
    message: String,
    reason: &'static str,
}

impl From<&'static str> for ImportFailure {
    fn from(reason: &'static str) -> Self {
        Self {
            message: reason.to_owned(),
            reason,
        }
    }
}

impl From<import::Error> for ImportFailure {
    fn from(error: import::Error) -> Self {
        let reason = match &error {
            import::Error::Missing(_) => "Articles or archive volumes are missing.",
            import::Error::Password(_) => "The archive password is missing or incorrect.",
            import::Error::Unsupported(_) => "The archive format cannot be streamed.",
            import::Error::Unrepairable(_) => "No supported content could be imported.",
            _ => "The import failed. Open History for details.",
        };
        Self {
            message: error.to_string(),
            reason,
        }
    }
}

enum Outcome {
    Done {
        outputs: Vec<Output>,
        /// First health checks by output index.
        checks: Vec<Option<FirstCheck>>,
        /// Posting time, Unix seconds.
        released: Option<i64>,
        nzb: PublishedNzb,
    },
    Failed(ImportFailure),
    /// Failed after the attempt replaced the queued NZB; history names the replacement.
    FailedAs(Box<QueueEntry>, ImportFailure),
    Retry(String),
    /// Waits for PAR2 repair `repair`, which wakes the job when it settles or is cancelled.
    AwaitRepair {
        repair: Uuid,
        reason: String,
    },
    /// The watchdog cancelled it.
    Stuck,
    /// The job was removed from the queue; nothing is recorded.
    Removed,
}

/// What an importing job shares with the rest of the queue.
#[derive(Clone, Default)]
struct Running {
    progress: Arc<Progress>,
    /// Cancelled when the job is removed from the queue, which ends its import.
    removed: CancellationToken,
}

/// An NZB a job held in place of its release.
struct Inner {
    xml: Vec<u8>,
    total_bytes: u64,
}

/// An inner NZB cannot inherit the wrapper's repair identity.
enum PublishedNzb {
    Queued(Option<(BlobId, i64)>),
    Inner(Inner),
}

/// Snapshot of active imports across one watchdog tick for one job.
struct StallWindow<'a> {
    id: JobId,
    progress: &'a Progress,
    before: &'a [(Arc<Progress>, u64)],
    now: &'a [(Arc<Progress>, u64)],
}

/// Download slots held on `providers` by imports in `now` that got no answer since `before`.
fn held_still_on(
    before: &[(Arc<Progress>, u64)],
    now: &[(Arc<Progress>, u64)],
    providers: &[u16],
    shared: bool,
) -> usize {
    now.iter()
        .filter(|(p, answered)| {
            before
                .iter()
                .any(|(b, a)| Arc::ptr_eq(b, p) && a == answered)
        })
        .map(|(p, _)| p.held_on(providers, shared))
        .sum()
}

/// Removes a claimed job from [`Queue::active`] when its attempt ends, however it ends.
struct Claim<'a> {
    queue: &'a Queue,
    id: JobId,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut active = self.queue.lock_active();
        let ended = active
            .iter()
            .position(|(id, _)| *id == self.id)
            .map(|at| active.remove(at).1.progress);
        drop(active);
        // Requests the attempt left behind still hold their download slots.
        let mut draining = self.queue.lock_draining();
        draining.retain(|(_, p)| p.held() > 0);
        draining.extend(ended.filter(|p| p.held() > 0).map(|p| (self.id, p)));
        drop(draining);
        self.queue.db.notify(Change::Queue);
    }
}

impl Queue {
    pub fn new(db: Db, client: Arc<Client>) -> Self {
        Self {
            db,
            client,
            wake: Notify::new(),
            active: Mutex::new(Vec::new()),
            draining: Mutex::new(Vec::new()),
            serial: tokio::sync::Mutex::new(()),
            submit: tokio::sync::Mutex::new(()),
            concurrency: AtomicUsize::new(CONCURRENCY),
            paused: AtomicBool::new(false),
            diagnostic: AtomicBool::new(false),
            stall: STALL,
            counters: Default::default(),
            rules: Mutex::default(),
            handoff: OnceLock::new(),
            verifier: OnceLock::new(),
            par2: AtomicBool::new(false),
            inspecting: AtomicBool::new(false),
            observer: None,
            report_names: Mutex::default(),
            verified_files: Mutex::default(),
            metadata_sink: OnceLock::new(),
        }
    }

    /// Calls `observer` once a job's final result is committed to history: a submission
    /// refused on arrival, or an import that failed or completed. Duplicates, retries,
    /// requeued stalls and removed jobs call nothing. Nor do refused torrents: a client that
    /// may not start downloads is refused nearly every one. It runs on the queue's task, so it
    /// must return at once and never block.
    #[must_use]
    pub fn with_import_observer(
        mut self,
        observer: impl Fn(ImportReport<'_>) + Send + Sync + 'static,
    ) -> Self {
        self.observer = Some(Box::new(observer));
        self
    }

    fn report_names(&self) -> std::sync::MutexGuard<'_, BTreeMap<JobId, String>> {
        self.report_names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Deobfuscation can copy a job name into the video and its sidecars.
    /// Only report such a name if we saw the original submission.
    pub fn file_report_name<'a>(&self, file: &'a Item) -> &'a str {
        if uses_job_name(file)
            && !self
                .verified_files
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&file.id)
        {
            return "Unnamed file";
        }
        &file.name
    }

    fn observe(
        &self,
        history: &HistoryEntry,
        name: Option<&str>,
        result: Result<usize, &'static str>,
    ) {
        self.report(ImportReport {
            id: history.id,
            name: name.unwrap_or(UNNAMED),
            category: &history.category,
            total_bytes: history.total_bytes,
            result,
        });
    }

    pub(crate) fn report(&self, report: ImportReport<'_>) {
        if let Some(observer) = &self.observer {
            observer(report);
        }
    }

    /// Holds new claims while a provider diagnostic runs, so no import starts during it.
    /// Granted only when the queue is idle: no import is running and, unless the queue is
    /// paused, no job is due. `None` otherwise, and while another hold exists. A job due at
    /// the time wakes the queue to claim it, so successive holds never keep due work waiting.
    /// Requests that ended attempts abandoned may still be draining; checking that the
    /// providers are quiet is the caller's job.
    ///
    /// The check and the hold are one step under the claim lock, so a claim racing it either
    /// lands first and is refused here, or comes after and is held. The lock is released
    /// before this returns. Running imports, their watchdog, the stored pause, enqueue,
    /// removal and pausing are untouched. Cancel-safe: the hold exists only once this
    /// returns it.
    pub async fn try_hold_for_diagnostic(&self) -> Option<DiagnosticHold<'_>> {
        let _serial = self.serial.lock().await;
        if self.diagnostic.load(Ordering::Acquire) || !self.lock_active().is_empty() {
            return None;
        }
        if !self.is_paused() {
            match self.db.next_jobs(now_ms(), 1).await {
                Ok(due) if due.is_empty() => {}
                Ok(_) => {
                    // Due work goes first; the dispatcher may be asleep until its next poll.
                    self.wake.notify_one();
                    return None;
                }
                Err(error) => {
                    tracing::warn!(reason = %error, "could not read the queue");
                    return None;
                }
            }
        }
        self.diagnostic.store(true, Ordering::Release);
        Some(DiagnosticHold(self))
    }

    /// Takes the inspection slot; `None` while another inspection holds it.
    pub fn start_inspection(&self) -> Option<InspectionSlot<'_>> {
        self.inspecting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| InspectionSlot(self))
    }

    /// Hands finished jobs off through `writer`; without one, SAB derives each job's
    /// `storage` from the mount. Set once, before [`Queue::run`].
    pub fn set_handoff(&self, writer: Arc<dyn HandoffWriter>) {
        let _ = self.handoff.set(writer);
    }

    /// Pass each newly committed file's metadata to the reader cache, tagged with
    /// the blob epoch from before publication. Set once before starting the queue.
    pub fn set_metadata_sink(&self, sink: impl Fn(BlobId, u64, FileMeta) + Send + Sync + 'static) {
        let _ = self.metadata_sink.set(Box::new(sink));
    }

    /// Enable parked imports while their original articles are reconstructed.
    pub fn enable_par2(&self) {
        self.par2.store(true, Ordering::Release);
    }

    /// Counts an import at a 100 % sample as each file's first health check, run by
    /// `verifier`. Set once, before [`Queue::run`].
    pub fn set_verifier(&self, verifier: Arc<dyn Verifier>) {
        let _ = self.verifier.set(verifier);
    }

    /// Overrides how long an attempt may go without progress, for tests.
    #[must_use]
    pub const fn with_stall_timeout(mut self, stall: Duration) -> Self {
        self.stall = stall;
        self
    }

    /// Loads the stored global pause and hashes jobs queued before content hashes existed.
    /// Call before [`Queue::run`] and before accepting submissions.
    pub async fn restore(&self) -> Result<(), Error> {
        let paused = self
            .db
            .config()
            .await?
            .iter()
            .any(|(k, v)| k == PAUSED_KEY && v == "true");
        self.paused.store(paused, Ordering::Relaxed);
        for (id, nzb_blob) in self.db.unhashed_jobs().await? {
            let hash = match self.db.blob(nzb_blob).await? {
                Some(raw) => {
                    blocking(move || {
                        let xml = blob::decode_nzb(&raw).ok()?;
                        Some(nzb::parse(&xml).ok()?.content_hash())
                    })
                    .await
                }
                None => None,
            };
            // An unreadable NZB fails when it runs; until then it matches nothing.
            if let Some(hash) = hash {
                self.db.set_content_hash(id, &hash).await?;
            }
        }
        Ok(())
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Stops or restarts starting jobs, stored before it takes effect.
    pub async fn set_paused(&self, paused: bool) -> Result<(), Error> {
        if paused {
            self.db.write_config(&[(PAUSED_KEY, "true")], &[]).await?;
        } else {
            self.db.write_config(&[], &[PAUSED_KEY]).await?;
        }
        self.paused.store(paused, Ordering::Relaxed);
        self.db.notify(Change::Queue);
        self.wake.notify_one();
        Ok(())
    }

    /// Holds or releases queued jobs; a job already importing finishes. Returns how many
    /// were queued.
    pub async fn pause_jobs(&self, ids: &[JobId], paused: bool) -> Result<u64, Error> {
        let changed = self.db.pause_jobs(ids, paused).await?;
        self.wake.notify_one();
        Ok(changed)
    }

    /// Jobs importing at once, at least 1. Lowering it lets running jobs finish.
    pub fn set_concurrency(&self, n: usize) {
        self.concurrency.store(n.max(1), Ordering::Relaxed);
        self.wake.notify_one();
    }

    /// Changes the rules later attempts import with.
    pub fn update_rules(&self, f: impl FnOnce(&mut import::Rules)) {
        let mut rules = self.rules.lock().unwrap_or_else(PoisonError::into_inner);
        f(Arc::make_mut(&mut rules));
    }

    pub fn stats(&self) -> Stats {
        let get = |i: usize| self.counters[i].load(Ordering::Relaxed);
        Stats {
            completed: get(COMPLETED),
            failed: get(FAILED),
            retried: get(RETRIED),
            bytes: get(BYTES),
            import_ms: get(IMPORT_MS),
        }
    }

    fn count(&self, counter: usize, n: u64) {
        self.counters[counter].fetch_add(n, Ordering::Relaxed);
    }

    /// The rules imports use now.
    pub(crate) fn rules(&self) -> Arc<import::Rules> {
        Arc::clone(&self.rules.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn handoff(&self) -> Option<&Arc<dyn HandoffWriter>> {
        self.handoff.get()
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    /// The jobs being imported right now, in start order.
    pub fn active(&self) -> Vec<JobId> {
        self.lock_active().iter().map(|(id, _)| *id).collect()
    }

    /// Removes a queued job; one importing is cancelled at once, dropping its downloads
    /// and freeing its slot. `false` when no such job is queued.
    pub async fn remove_job(&self, id: JobId) -> Result<bool, infinidysk_db::Error> {
        // `serial` keeps the delete out of a claim: a claim that read the row has registered
        // its token by the time the row goes, and a later claim no longer sees the row.
        let _serial = self.serial.lock().await;
        let removed = self.db.remove_job(id).await?;
        if removed {
            self.report_names().remove(&id);
            if let Some((_, running)) = self.lock_active().iter().find(|(j, _)| *j == id) {
                running.removed.cancel();
            }
        }
        Ok(removed)
    }

    /// How far each importing job got, in start order.
    pub fn progress(&self) -> Vec<(JobId, Snapshot)> {
        self.lock_active()
            .iter()
            .map(|(id, running)| (*id, running.progress.snapshot()))
            .collect()
    }

    /// The running jobs that only wait for a download slot which other work holds, such as
    /// playback, a health check or another import. They stand still, but nothing is wrong.
    pub fn waiting_for_slot(&self) -> Vec<JobId> {
        let active: Vec<_> = self
            .lock_active()
            .iter()
            .map(|(id, running)| (*id, Arc::clone(&running.progress)))
            .collect();
        active
            .into_iter()
            .filter(|(id, progress)| self.waits_for_slot(*id, progress))
            .map(|(id, _)| id)
            .collect()
    }

    /// Whether no provider that job `id` asks has a slot for it, and none of the slots taken
    /// there is its own. One that an earlier attempt left hanging is a fault, not a turn to
    /// wait for.
    fn waits_for_slot(&self, id: JobId, progress: &Progress) -> bool {
        if progress.only_waiting_for_check() {
            return true;
        }
        let providers = progress.active_providers();
        progress.held() == 0
            && !providers.is_empty()
            && providers.into_iter().all(|provider| {
                let Some(budget) = self.client.provider_background_budget(provider) else {
                    return false;
                };
                let pool_full = !budget.pool_admits;
                let shared_full = budget.shared.filter(|(admits, ..)| !admits);
                let own =
                    |providers: &[u16], shared| self.abandoned_on(id, providers, shared).1 > 0;
                (pool_full || shared_full.is_some())
                    && !(pool_full && own(&[provider], false))
                    && !shared_full.is_some_and(|(_, _, peers)| own(&peers, true))
            })
    }

    fn lock_active(&self) -> std::sync::MutexGuard<'_, Vec<(JobId, Running)>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_draining(&self) -> std::sync::MutexGuard<'_, Vec<(JobId, Arc<Progress>)>> {
        self.draining.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Like [`enqueue_owned`](Self::enqueue_owned), copying `raw`.
    pub async fn enqueue(&self, job: &Submission<'_>, raw: &[u8]) -> Result<JobId, Error> {
        self.enqueue_owned(job, raw.to_vec()).await
    }

    /// Validates and stores an NZB (plain, gzip or bzip2) and queues it; an identical stored
    /// NZB is reused. The same content already
    /// queued returns that job instead, before any rejection applies. An invalid NZB is
    /// recorded as failed and returns its error. An NZB in which some file's first article id
    /// matches one health remembers is recorded as failed and returns that job; a name-only
    /// match queues for a full availability check on import.
    pub async fn enqueue_owned(&self, job: &Submission<'_>, raw: Vec<u8>) -> Result<JobId, Error> {
        self.enqueue_with_unread_consent(job, raw, false, SubmissionName::Original)
            .await
    }

    /// Records explicit consent for unread cleanup in shared categories. A duplicate
    /// can withdraw consent, but cannot grant it to an existing job. The name
    /// source affects notifications only.
    pub async fn enqueue_with_unread_consent(
        &self,
        job: &Submission<'_>,
        raw: Vec<u8>,
        consent: bool,
        source: SubmissionName,
    ) -> Result<JobId, Error> {
        let report_name = source.report_name(job);
        let checked = blocking(move || -> Result<_, nzb::Error> {
            let decompressed = match nzb::decompress(&raw)? {
                Cow::Owned(xml) => Some(xml),
                Cow::Borrowed(_) => None,
            };
            let xml = decompressed.unwrap_or(raw);
            let parsed = nzb::parse(&xml)?;
            let content_hash = parsed.content_hash();
            Ok((Arc::new(xml), parsed, content_hash))
        })
        .await;
        let (xml, parsed, content_hash) = match checked {
            Ok(valid) => valid,
            Err(error) => {
                let job = self
                    .record_refusal(
                        job,
                        report_name,
                        0,
                        ImportFailure {
                            message: error.to_string(),
                            reason: "The NZB could not be read.",
                        },
                    )
                    .await?;
                return Err(Error::Invalid { job, error });
            }
        };
        let total_bytes = parsed.files.iter().map(nzb::File::bytes).sum();
        let job_name = names::job_name(job.file_name);
        // Keep the batched queries outside the submission lock. A queued duplicate
        // takes precedence over both a rejection and a lookup error.
        let rejection = self.rejected(&job_name, &parsed).await;
        let _submit = self.submit.lock().await;
        if let Some(id) = self.db.duplicate_submission(&content_hash, consent).await? {
            tracing::info!(job = %id, "same NZB already queued; returning that job");
            return Ok(id);
        }
        // A name match alone queues; the import checks every article.
        if rejection? == Rejection::Articles {
            return self
                .record_refusal(job, report_name, total_bytes, REJECTED.into())
                .await;
        }
        let mut nzb_blob = BlobId::new();
        for id in self.db.nzbs_with_content(&content_hash).await? {
            let Some(stored) = self.db.blob(id).await? else {
                continue;
            };
            let xml = Arc::clone(&xml);
            if blocking(move || blob::decode_nzb(&stored).is_ok_and(|s| s == *xml)).await {
                nzb_blob = id;
                break;
            }
        }
        let paused = job.priority == PAUSED_PRIORITY;
        let entry = QueueEntry {
            id: JobId::new(),
            created_at: now_ms(),
            file_name: job.file_name.to_owned(),
            job_name,
            category: job.category.to_owned(),
            priority: if paused { 0 } else { job.priority },
            post_processing: job.post_processing,
            nzb_blob,
            nzb_size: xml.len() as u64,
            total_bytes,
            paused,
            retry_at: None,
            attempts: 0,
            stuck_count: 0,
            last_error: None,
            content_hash: Some(content_hash),
        };
        let encoded = blocking({
            let xml = Arc::clone(&xml);
            move || blob::encode_nzb(&xml)
        })
        .await?;
        // Register before the row becomes claimable. Bound the cache even if
        // a submission is cancelled during the write. A miss only hides a name.
        if self.observer.is_some()
            && let Some(name) = report_name
        {
            let mut names = self.report_names();
            if names.len() >= MAX_REPORT_NAMES {
                names.pop_first();
            }
            names.insert(entry.id, name);
        }
        if let Err(error) = self
            .db
            .enqueue_with_unread_consent(&entry, &encoded, consent)
            .await
        {
            self.report_names().remove(&entry.id);
            return Err(error.into());
        }
        self.wake.notify_one();
        Ok(entry.id)
    }

    /// Records an NZB fetch failure in History without queueing a job.
    pub async fn refuse(
        &self,
        job: &Submission<'_>,
        total_bytes: u64,
        reason: String,
        source: SubmissionName,
    ) -> Result<JobId, Error> {
        self.record_refusal(
            job,
            source.report_name(job),
            total_bytes,
            ImportFailure {
                message: reason,
                reason: "The NZB could not be fetched.",
            },
        )
        .await
    }

    async fn record_refusal(
        &self,
        job: &Submission<'_>,
        report_name: Option<String>,
        total_bytes: u64,
        failure: ImportFailure,
    ) -> Result<JobId, Error> {
        let id = JobId::new();
        tracing::warn!(job = %id, reason = %failure.message, "NZB refused");
        let history = HistoryEntry {
            id,
            created_at: now_ms(),
            file_name: job.file_name.to_owned(),
            job_name: names::job_name(job.file_name),
            category: job.category.to_owned(),
            status: JobStatus::Failed,
            total_bytes,
            download_seconds: 0,
            fail_message: Some(failure.message),
            download_dir: None,
            nzb_blob: None,
            storage: None,
        };
        self.db.add_history(&history, &[], &[]).await?;
        self.count(FAILED, 1);
        self.observe(&history, report_name.as_deref(), Err(failure.reason));
        Ok(id)
    }

    /// How this NZB matches a release health asked an Arr to replace. Called at
    /// submission, at inspection and at each worker attempt, including for inner NZBs.
    async fn rejected(&self, job_name: &str, parsed: &nzb::Nzb) -> Result<Rejection, Error> {
        // Compare just the first id of each file. A late file may be the only match.
        let ids: Vec<&str> = parsed
            .files
            .iter()
            .filter_map(|f| f.segments.first())
            .map(|s| s.id.as_str())
            .collect();
        Ok(self.db.rejection(job_name, &ids, now_ms()).await?)
    }

    /// Queues a failed history job again from its stored NZB, as a new job.
    pub async fn retry(&self, id: JobId) -> Result<JobId, Error> {
        let Some(job) = self.db.history_entry(id).await? else {
            return Err(Error::NotInHistory);
        };
        // A completed job whose folder is gone reports as failed, so it may be retried too.
        if job.status == JobStatus::Completed
            && let Some(dir) = job.download_dir
            && self.db.item(dir).await?.is_some()
        {
            return Err(Error::NotFailed);
        }
        let stored = match job.nzb_blob {
            Some(nzb) => self.db.blob(nzb).await?.ok_or(Error::NoNzb)?,
            None => return Err(Error::NoNzb),
        };
        let xml = blocking(move || blob::decode_nzb(&stored))
            .await
            .map_err(|_| Error::NoNzb)?;
        let resubmit = Submission {
            file_name: &job.file_name,
            category: &job.category,
            priority: 0,
            post_processing: 0,
        };
        // History can hold a rewritten filename, even if it no longer has a marker.
        self.enqueue_with_unread_consent(&resubmit, xml, false, SubmissionName::Unverified)
            .await
    }

    /// Imports jobs as they become due, up to the concurrency limit at once, forever.
    pub async fn run(self: &Arc<Self>) {
        let mut running = JoinSet::new();
        loop {
            while running.len() < self.concurrency.load(Ordering::Relaxed) {
                let Some((job, claimed)) = self.claim().await else {
                    break;
                };
                let queue = Arc::clone(self);
                infinidysk_nntp::spawn_named_in(&mut running, "queue-job", async move {
                    queue.process(job, claimed).await;
                });
            }
            tokio::select! {
                Some(_) = running.join_next() => {}
                () = self.wake.notified() => {}
                () = tokio::time::sleep(POLL) => {}
            }
        }
    }

    /// Imports the next due job; `false` when none is due.
    pub async fn process_next(&self) -> bool {
        match self.claim().await {
            Some((job, running)) => {
                self.process(job, running).await;
                true
            }
            None => false,
        }
    }

    /// The next due job not already importing, marked active; none while paused or held for
    /// a diagnostic.
    async fn claim(&self) -> Option<(QueueEntry, Running)> {
        let _serial = self.serial.lock().await;
        if self.is_paused() || self.diagnostic.load(Ordering::Acquire) {
            return None;
        }
        let active = self.active();
        let jobs = match self.db.next_jobs(now_ms(), active.len() + 1).await {
            Ok(jobs) => jobs,
            Err(error) => {
                tracing::warn!(reason = %error, "could not read the queue");
                return None;
            }
        };
        let job = jobs.into_iter().find(|j| !active.contains(&j.id))?;
        let running = self.activate(job.id);
        Some((job, running))
    }

    /// Marks `id` active; the caller holds `serial` since it read the job's row.
    fn activate(&self, id: JobId) -> Running {
        let running = Running::default();
        self.lock_active().push((id, running.clone()));
        running
    }

    async fn process(&self, job: QueueEntry, running: Running) {
        let claim = Claim {
            queue: self,
            id: job.id,
        };
        let writing = self.db.write_permit().await;
        let started = Instant::now();
        let recorded = match AssertUnwindSafe(self.import(&job, started, running))
            .catch_unwind()
            .await
        {
            Ok(recorded) => recorded,
            Err(panic) => {
                let message = panic
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown");
                tracing::error!(job = %job.id, panic = message, "import crashed");
                let _serial = self.serial.lock().await;
                let reason = ImportFailure {
                    message: "internal error while importing".into(),
                    reason: "Internal error while importing.",
                };
                match self.fail(&job, started, reason).await {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!(job = %job.id, reason = %error, "could not record the import result");
                        false
                    }
                }
            }
        };
        drop(writing);
        if !recorded {
            // No retry time was stored; holding the claim keeps the job from being re-run at once.
            let wait = u64::try_from(backoff(job.attempts)).unwrap_or(0);
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
        drop(claim);
    }

    /// `false` when neither the result nor a retry time could be written.
    async fn import(&self, job: &QueueEntry, started: Instant, running: Running) -> bool {
        self.db.notify(Change::Queue);
        let Running { progress, removed } = running;
        let outcome = match self.attempt(job, &progress, &removed).await {
            // Removed after the attempt ended: the row is gone, so nothing may be recorded.
            _ if removed.is_cancelled() => Outcome::Removed,
            Ok(outcome) => outcome,
            Err(error) => Outcome::Retry(error.to_string()),
        };
        progress.plan(Step::Saving, 0);
        let serial = self.serial.lock().await;
        let result = match outcome {
            Outcome::Retry(reason) => {
                tracing::warn!(job = %job.id, %reason, "import interrupted; retrying later");
                self.count(RETRIED, 1);
                self.db
                    .retry_job(job.id, retry_at(job.attempts), &reason)
                    .await
                    .map_err(Error::from)
            }
            Outcome::AwaitRepair { repair, reason } => {
                tracing::warn!(job = %job.id, %reason, "import interrupted; retrying later");
                self.count(RETRIED, 1);
                self.db
                    .retry_job_after_par2(job.id, repair, retry_at(job.attempts), &reason)
                    .await
                    .map_err(Error::from)
            }
            Outcome::Failed(reason) => self.fail(job, started, reason).await,
            Outcome::FailedAs(failed, reason) => self.fail(&failed, started, reason).await,
            Outcome::Stuck if job.stuck_count.saturating_add(1) >= STUCK_LIMIT => {
                let reason = "Import stalled three times.".into();
                self.fail(job, started, reason).await
            }
            Outcome::Stuck => {
                tracing::warn!(job = %job.id, reason = "no progress", "import stalled; requeued");
                self.count(RETRIED, 1);
                self.db
                    .requeue_stuck(job.id, "Import stalled; requeued.")
                    .await
                    .map_err(Error::from)
            }
            Outcome::Done {
                outputs,
                checks,
                released,
                nzb,
            } => {
                self.publish(job, started, outputs, &checks, released, nzb)
                    .await
            }
            Outcome::Removed => {
                tracing::info!(job = %job.id, "job removed while importing; import cancelled");
                Ok(())
            }
        };
        let result = match result {
            Err(error @ Error::Handoff(_)) => {
                tracing::warn!(job = %job.id, reason = %error, "could not hand off the import; retrying later");
                self.count(RETRIED, 1);
                self.db
                    .retry_job(job.id, retry_at(job.attempts), &error.to_string())
                    .await
                    .map_err(Error::from)
            }
            result => result,
        };
        let recorded = match result {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(job = %job.id, reason = %error, "could not record the import result");
                let reason = format!("Could not record the import result: {error}");
                self.db
                    .retry_job(job.id, retry_at(job.attempts), &reason)
                    .await
                    .is_ok()
            }
        };
        drop(serial);
        recorded
    }

    /// Moves `job` to failed history; the caller holds `serial`.
    async fn fail(
        &self,
        job: &QueueEntry,
        started: Instant,
        failure: ImportFailure,
    ) -> Result<(), Error> {
        tracing::warn!(job = %job.id, reason = %failure.message, "import failed");
        let history = history(job, started, JobStatus::Failed, Some(failure.message), None);
        if self.db.finish_job(&history, &[], &[], &[], &[]).await? {
            self.count(FAILED, 1);
            self.count(IMPORT_MS, elapsed_ms(started));
            let name = self.report_names().remove(&job.id);
            self.observe(&history, name.as_deref(), Err(failure.reason));
        }
        Ok(())
    }

    /// Writes a successful import's folder, files and history; the caller holds `serial`,
    /// so the folder found free stays free until the write.
    async fn publish(
        &self,
        job: &QueueEntry,
        started: Instant,
        outputs: Vec<Output>,
        checks: &[Option<FirstCheck>],
        released: Option<i64>,
        nzb: PublishedNzb,
    ) -> Result<(), Error> {
        let content = self
            .db
            .item(ItemId::CONTENT)
            .await?
            .ok_or(infinidysk_db::Error::Corrupt("/content is missing"))?;
        let category = names::sanitize(&job.category).unwrap_or_else(|| "default".to_owned());
        let category = self.dir(&content, &category).await?;
        let Some(dir) = self.free_dir(&category, &job.job_name, None).await? else {
            let reason = "Duplicate NZB: the download folder for this NZB already exists.";
            return self.fail(job, started, reason.into()).await;
        };
        let (nzb_blob, repair_source) = match &nzb {
            PublishedNzb::Queued(source) => (job.nzb_blob, *source),
            PublishedNzb::Inner(_) => (BlobId::new(), None),
        };
        let (items, mut blobs, files) = tree(dir, nzb_blob, released, outputs)?;
        let count = files.len();
        let mut history = history(job, started, JobStatus::Completed, None, Some(items[0].id));
        if let PublishedNzb::Inner(inner) = nzb {
            // A retry from history must not open the inner NZB's files with the wrapper's password.
            history.file_name = names::without_password(&job.file_name);
            history.nzb_blob = Some(nzb_blob);
            history.total_bytes = inner.total_bytes;
            blobs.push((
                nzb_blob,
                blocking(move || blob::encode_nzb(&inner.xml)).await?,
            ));
        }
        let written = if let Some(writer) = self.handoff.get() {
            let rules = self.rules();
            let kinds = rules.owners.get(&job.category.to_lowercase());
            let request = HandoffJob {
                job: job.id,
                repair_source,
                category: &category.name,
                folder: &items[0].name,
                kinds: kinds.map_or(&[], Vec::as_slice),
                files: files
                    .iter()
                    .map(|file| HandoffFile {
                        item: file.item,
                        path: &file.output.path,
                        content: HandoffContent::Usenet(&file.output.meta),
                    })
                    .collect(),
            };
            let plan = writer.plan(request).await.map_err(Error::Handoff)?;
            let written = writer.write(plan, Existing::Replace).await;
            Some(written.map_err(|e| Error::Handoff(e.to_string()))?)
        } else {
            None
        };
        history.storage = written.as_ref().map(|w| w.storage.clone());
        let handoffs = written.as_ref().map_or(&[][..], |w| w.files.as_slice());
        let blobs: Vec<(BlobId, &[u8])> = blobs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
        let checks: Vec<(ItemId, FirstCheck)> = files
            .iter()
            .filter_map(|file| Some((file.item, checks.get(file.index)?.clone()?)))
            .collect();
        // A health write can replace the blob as soon as finish_job commits.
        // Never tag the original metadata with a later epoch.
        let epoch = self.db.blob_epoch();
        let finished = self
            .db
            .finish_job(&history, &items, &blobs, &checks, handoffs)
            .await;
        // After an unconfirmed commit, history may point to these files.
        if !matches!(
            finished,
            Ok(true) | Err(infinidysk_db::Error::CommitUnconfirmed(_))
        ) && let (Some(writer), Some(written)) = (self.handoff.get(), &written)
        {
            writer.discard(written);
        }
        if finished? {
            if let Some(sink) = self.metadata_sink.get() {
                for file in files {
                    sink(file.blob, epoch, file.output.meta);
                }
            }
            tracing::info!(job = %job.id, files = count, "import completed");
            self.count(COMPLETED, 1);
            self.count(BYTES, history.total_bytes);
            self.count(IMPORT_MS, elapsed_ms(started));
            let name = self.report_names().remove(&job.id);
            if name.as_deref() == Some(job.job_name.as_str()) {
                let mut verified = self
                    .verified_files
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for item in items
                    .iter()
                    .filter(|i| i.kind != ItemKind::Directory && uses_job_name(i))
                {
                    if verified.len() >= MAX_REPORT_NAMES {
                        verified.pop_first();
                    }
                    verified.insert(item.id);
                }
            }
            self.observe(&history, name.as_deref(), Ok(count));
        } else {
            tracing::info!(job = %job.id, "job removed while importing; result discarded");
        }
        Ok(())
    }

    /// Ends with [`Outcome::Removed`] as soon as `removed` is cancelled while importing.
    async fn attempt(
        &self,
        job: &QueueEntry,
        progress: &Arc<Progress>,
        removed: &CancellationToken,
    ) -> Result<Outcome, Error> {
        // Removed right after the claim: nothing is loaded or fetched.
        if removed.is_cancelled() {
            return Ok(Outcome::Removed);
        }
        let repair_owner = infinidysk_db::repair::Owner::Queue(job.id);
        let par2 = self.par2.load(Ordering::Acquire);
        let prior_success = if par2 {
            match self.db.par2_result(repair_owner, false).await? {
                Some(job) if job.pending() => {
                    return Ok(Outcome::AwaitRepair {
                        repair: job.id,
                        reason: "Waiting for PAR2 repair.".to_owned(),
                    });
                }
                Some(job) if matches!(job.state, 2 | 3) => Some(job.claim()),
                _ => None,
            }
        } else {
            None
        };
        // A committed repair still serves its articles once PAR2 is off, so its file still
        // needs the full check. Only new repairs need PAR2.
        let loaded = if par2 || self.db.may_have_repairs() {
            self.db
                .queued_repair_nzb(job.id, job.nzb_blob)
                .await?
                .map(|(source, raw)| (Some(source), raw))
        } else {
            self.db.blob(job.nzb_blob).await?.map(|raw| (None, raw))
        };
        let Some((source, raw)) = loaded else {
            // The row may still be queued under a replacement NZB; only a missing one fails.
            if par2 && self.db.repair_source(repair_owner).await?.is_some() {
                return Ok(Outcome::Retry(
                    "The stored NZB changed before the import.".to_owned(),
                ));
            }
            return Ok(Outcome::Failed("The NZB is missing from storage.".into()));
        };
        let committed = match &source {
            Some(source) if self.db.may_have_repairs() => self.db.committed_repairs(source).await?,
            _ => Committed::default(),
        };
        let decoded =
            blocking(move || -> Result<_, Error> { Ok(nzb::parse(&blob::decode_nzb(&raw)?)?) })
                .await;
        let mut parsed = match decoded {
            Ok(parsed) => parsed,
            Err(error) => {
                return Ok(Outcome::Failed(ImportFailure {
                    message: error.to_string(),
                    reason: "The stored NZB could not be read.",
                }));
            }
        };
        let mut rules = self.rules();
        let mut inner: Option<Inner> = None;
        for _ in 0..=INNER_NZBS {
            // Classified once per attempt and per inner NZB, before its import starts. A
            // rejection health records while the import runs does not stop its publication.
            match self.rejected(&job.job_name, &parsed).await? {
                // A job queued before health rejected its release.
                Rejection::Articles => return Ok(Outcome::Failed(REJECTED.into())),
                // The same name may be a new upload: check every article, for this job only.
                Rejection::Name if rules.check_percent < 100 => {
                    tracing::info!(
                        job = %job.id,
                        "name matches a release health recently replaced; checking every article"
                    );
                    Arc::make_mut(&mut rules).check_percent = 100;
                }
                Rejection::Name | Rejection::None => {}
            }
            // The password in the job's name opens what the job posted, not an inner NZB's files.
            let named = names::password(&job.file_name).filter(|_| inner.is_none());
            let password = named.or_else(|| parsed.meta("password").next());
            let repair_source = source
                .as_ref()
                .filter(|_| inner.is_none())
                .map(|source| (source.nzb(), source.generation()));
            // They belong to the queued NZB, never to one inside it.
            let committed = if inner.is_none() {
                &committed
            } else {
                &Committed::default()
            };
            let imported = tokio::select! {
                // A removal wins before the import sends its first request.
                biased;
                () = removed.cancelled() => return Ok(Outcome::Removed),
                () = self.stalled(job.id, progress) => return Ok(Outcome::Stuck),
                imported = async {
                    // While the repair store cannot be read, a retry would read the whole
                    // file again.
                    let unreadable = |read: Result<_, infinidysk_nntp::Error>| {
                        use infinidysk_nntp::Error as E;
                        let error = read.err()?;
                        matches!(error, E::Repair(_) | E::RepairUnavailable).then_some(error)
                    };
                    if let Some(key) = committed.omitted.first()
                        && let Some(error) = unreadable(self.client.repaired_omitted(key).await)
                    {
                        return Err(import::Error::Retry(error));
                    }
                    // Some can be on disk and others only in a bucket. A provider that lists
                    // such an article again can serve the bad copy that was repaired.
                    if !committed.listed.is_empty() {
                        // Few reads next to the import's own, so they never look like its end.
                        let segments = parsed.files.iter().map(|f| f.segments.len()).sum();
                        progress.plan(Step::Starting, segments);
                    }
                    for id in committed.listed.keys() {
                        progress.request();
                        let stored = self.client.repaired(id, None).await;
                        progress.answer();
                        if let Some(error) = unreadable(stored) {
                            return Err(import::Error::Retry(error));
                        }
                    }
                    Box::pin(import::import(
                        &self.client,
                        &parsed,
                        &job.job_name,
                        &job.category,
                        &rules,
                        password,
                        Arc::clone(progress),
                        self.verifier.get().map(|v| &**v as &dyn Verifier),
                        repair_source,
                        par2,
                        committed,
                    ))
                    .await
                } => imported,
            };
            let raw = match imported {
                Ok(Imported::Files { outputs, checks }) => {
                    if let Some(source) = &source
                        && self.db.repair_source(repair_owner).await?.as_ref() != Some(source)
                    {
                        return Ok(Outcome::Retry(
                            "The stored NZB changed during the import.".to_owned(),
                        ));
                    }
                    // Library files can share this NZB. A repair of one of them may have
                    // served an article to an import that did not check its file in full.
                    if inner.is_none()
                        && self.db.may_have_repairs()
                        && let Some(source) = &source
                    {
                        let now = self.db.committed_repairs(source).await?;
                        if now
                            .listed
                            .keys()
                            .any(|id| !committed.listed.contains_key(id))
                        {
                            return Ok(Outcome::Retry(
                                "PAR2 completed during the import.".to_owned(),
                            ));
                        }
                    }
                    return Ok(Outcome::Done {
                        outputs,
                        checks,
                        released: parsed.files.iter().filter_map(|f| f.date).min(),
                        nzb: inner.map_or(PublishedNzb::Queued(repair_source), PublishedNzb::Inner),
                    });
                }
                Ok(Imported::Nzb(raw)) => raw,
                Err(import::Error::Retry(error)) => return Ok(Outcome::Retry(error.to_string())),
                Err(
                    error @ (import::Error::Unrepairable(_)
                    | import::Error::Password(_)
                    | import::Error::Unsupported(_)),
                ) => return Ok(Outcome::Failed(error.into())),
                Err(error) if par2 && let Some(source) = &source => {
                    let mut failed = job.clone();
                    if let Some(inner) = inner {
                        let nzb_size = inner.xml.len() as u64;
                        let file_name = names::without_password(&job.file_name);
                        let encoded = blocking(move || blob::encode_nzb(&inner.xml)).await?;
                        let Some(promoted) = self
                            .db
                            .replace_queued_repair_nzb(
                                source,
                                &encoded,
                                nzb_size,
                                inner.total_bytes,
                                &file_name,
                            )
                            .await?
                        else {
                            return Ok(Outcome::Retry(
                                "The stored NZB changed during the import.".to_owned(),
                            ));
                        };
                        // Failed history must name the NZB the queue row now holds.
                        failed.nzb_blob = promoted;
                        failed.nzb_size = nzb_size;
                        failed.total_bytes = inner.total_bytes;
                        failed.file_name = file_name;
                    } else if self.db.repair_source(repair_owner).await?.as_ref() != Some(source) {
                        return Ok(Outcome::Retry(
                            "The stored NZB changed during the import.".to_owned(),
                        ));
                    }
                    if let Some(result) = self.db.par2_result(repair_owner, false).await? {
                        if result.pending() {
                            return Ok(Outcome::AwaitRepair {
                                repair: result.id,
                                reason: "Waiting for PAR2 repair.".to_owned(),
                            });
                        }
                        // The repair has ended, so the park makes the job due at once.
                        if matches!(result.state, 2 | 3) && Some(result.claim()) != prior_success {
                            return Ok(Outcome::AwaitRepair {
                                repair: result.id,
                                reason: "PAR2 completed during the import.".to_owned(),
                            });
                        }
                    } else {
                        match self.db.request_par2(repair_owner, false, now_ms()).await {
                            Ok(Some(repair)) => {
                                return Ok(Outcome::AwaitRepair {
                                    repair,
                                    reason: format!("Waiting for PAR2 repair: {error}"),
                                });
                            }
                            Err(infinidysk_db::Error::RepairQueueFull) => {
                                return Ok(Outcome::Retry("The repair queue is full.".to_owned()));
                            }
                            Ok(None) => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                    return Ok(Outcome::FailedAs(Box::new(failed), error.into()));
                }
                Err(error) => return Ok(Outcome::Failed(error.into())),
            };
            let xml = match parse_inner(raw).await {
                Ok((xml, next)) => {
                    parsed = next;
                    xml
                }
                Err(message) => {
                    return Ok(Outcome::Failed(ImportFailure {
                        message,
                        reason: "The nested NZB could not be read.",
                    }));
                }
            };
            tracing::info!(job = %job.id, "the download is an NZB file; importing that NZB");
            inner = Some(Inner {
                xml,
                total_bytes: parsed.files.iter().map(nzb::File::bytes).sum(),
            });
        }
        Ok(Outcome::Failed(NESTED_TOO_DEEP.into()))
    }

    /// Returns once `progress` stood still for the stall timeout. Time with a free
    /// download slot on any provider this job is waiting on or holding counts. Time with
    /// every slot taken on a provider counts only while hung requests hold every slot on
    /// that same pool/budget and some of them are job `id`'s own, from this attempt or
    /// an earlier one. Waiting behind playback, health checks, another job's hung
    /// requests or an import that still gets answers is not a stall.
    async fn stalled(&self, id: JobId, progress: &Progress) {
        let tick = (self.stall / 10).min(Duration::from_secs(5));
        let mut last = progress.answered();
        let mut seen = self.answers();
        let mut idle = Duration::ZERO;
        loop {
            tokio::time::sleep(tick).await;
            let now = progress.answered();
            let before = std::mem::replace(&mut seen, self.answers());
            if now == last {
                let window = StallWindow {
                    id,
                    progress,
                    before: &before,
                    now: &seen,
                };
                if !self.admission_blocked(&window) {
                    idle += tick;
                    if idle >= self.stall {
                        return;
                    }
                }
            } else {
                last = now;
                idle = Duration::ZERO;
            }
        }
    }

    /// Whether every provider this attempt is currently waiting on or holding permits on
    /// is blocked on admission by work other than hung requests including job `id`'s own.
    fn admission_blocked(&self, window: &StallWindow<'_>) -> bool {
        let providers = window.progress.active_providers();
        if providers.is_empty() {
            // The first check slot can be queued before any provider is selected.
            return window.progress.only_waiting_for_check();
        }
        providers.into_iter().all(|provider| {
            let Some(budget) = self.client.provider_background_budget(provider) else {
                return false;
            };
            let pool_blocked = !budget.pool_admits;
            let pool_held_up =
                pool_blocked && self.budget_held_up(window, &[provider], budget.pool_total, false);
            let (shared_blocked, shared_held_up) = match &budget.shared {
                Some((admits, total, peers)) => {
                    let blocked = !*admits;
                    let held_up = blocked && self.budget_held_up(window, peers, *total, true);
                    (blocked, held_up)
                }
                None => (false, false),
            };
            if pool_held_up || shared_held_up {
                return false;
            }
            pool_blocked || shared_blocked
        })
    }

    /// Whether hung requests hold every background slot of one pool/budget (`providers`)
    /// while job `id` waits, and some of those slots are job `id`'s own (from this
    /// attempt or an earlier ended attempt).
    fn budget_held_up(
        &self,
        window: &StallWindow<'_>,
        providers: &[u16],
        total: Option<usize>,
        shared: bool,
    ) -> bool {
        let Some(total) = total else {
            return false;
        };
        let (abandoned, own) = self.abandoned_on(window.id, providers, shared);
        (window.progress.held_on(providers, shared) > 0 || own > 0)
            && abandoned + held_still_on(window.before, window.now, providers, shared) >= total
    }

    /// Download slots held on `providers` by the requests ended attempts left behind: by
    /// every job, and by job `id`'s earlier attempts.
    fn abandoned_on(&self, id: JobId, providers: &[u16], shared: bool) -> (usize, usize) {
        let mut draining = self.lock_draining();
        draining.retain(|(_, p)| p.held() > 0);
        draining.iter().fold((0, 0), |(all, own), (job, p)| {
            let held = p.held_on(providers, shared);
            (all + held, if *job == id { own + held } else { own })
        })
    }

    /// Each importing job's progress with its answers so far.
    fn answers(&self) -> Vec<(Arc<Progress>, u64)> {
        self.lock_active()
            .iter()
            .map(|(_, running)| (Arc::clone(&running.progress), running.progress.answered()))
            .collect()
    }

    /// Creates the missing `/content/<category>` folders, so apps checking the folders SAB
    /// reports find them before the first download lands.
    pub async fn add_categories(&self, categories: &[&str]) -> Result<(), Error> {
        let _serial = self.serial.lock().await;
        let content = self
            .db
            .item(ItemId::CONTENT)
            .await?
            .ok_or(infinidysk_db::Error::Corrupt("/content is missing"))?;
        for category in categories {
            if let Some(category) = names::sanitize(category) {
                self.dir(&content, &category).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn dir(&self, parent: &Item, name: &str) -> Result<Item, Error> {
        let item = Item::child(parent, name, ItemKind::Directory)?;
        if let Some(found) = self.db.item_by_path(&item.path).await? {
            return Ok(found);
        }
        if let Err(error) = self.db.insert(std::slice::from_ref(&item), &[]).await {
            // Created meanwhile by someone else, such as a WebDAV client.
            return self
                .db
                .item_by_path(&item.path)
                .await?
                .ok_or_else(|| error.into());
        }
        Ok(item)
    }

    /// A not yet existing job directory that no torrent job reserved: `name`, then
    /// `name (2)` … `name (99)`, compared case-insensitively as Windows clients do. A
    /// torrent job that chooses again may keep the folder `own` it reserved below `parent`.
    // A WARN span so slow-query warnings name the caller even when logs are filtered to warnings.
    #[tracing::instrument(level = "warn", skip_all)]
    pub(crate) async fn free_dir(
        &self,
        parent: &Item,
        name: &str,
        own: Option<&str>,
    ) -> Result<Option<Item>, Error> {
        let handoff = self.handoff.get();
        for n in 1..=MAX_DUPLICATES {
            let name = if n == 1 {
                name.to_owned()
            } else {
                format!("{name} ({n})")
            };
            let is_own = own.is_some_and(|own| fold(own) == fold(&name));
            if self.db.has_child_named(parent.id, &name).await?
                || (!is_own && self.db.folder_reserved(parent.id, &name).await?)
            {
                continue;
            }
            if let Some(handoff) = handoff
                && handoff
                    .taken(&parent.name, &name)
                    .await
                    .map_err(Error::Handoff)?
            {
                continue;
            }
            return Ok(Some(Item::child(parent, &name, ItemKind::Directory)?));
        }
        Ok(None)
    }
}

type Blobs = Vec<(BlobId, Vec<u8>)>;

struct ImportedFile {
    item: ItemId,
    blob: BlobId,
    index: usize,
    output: Output,
}

/// A job directory with what is below it, parents first. Directories whose names differ
/// only in case are one.
pub(crate) struct Tree {
    pub(crate) items: Vec<Item>,
    /// Places in `items` by folded path.
    dirs: HashMap<Vec<String>, usize>,
}

impl Tree {
    pub(crate) fn new(dir: Item) -> Self {
        Self {
            items: vec![dir],
            dirs: HashMap::new(),
        }
    }

    /// Adds a file at `path` below the job directory, with the directories it needs. `None`
    /// for an empty path.
    pub(crate) fn add(
        &mut self,
        path: &[String],
        kind: ItemKind,
    ) -> Result<Option<&mut Item>, infinidysk_db::Error> {
        let Some((file, parents)) = path.split_last() else {
            return Ok(None);
        };
        let mut parent = 0;
        for depth in 1..=parents.len() {
            let key: Vec<String> = parents[..depth].iter().map(|p| fold(p)).collect();
            parent = if let Some(&at) = self.dirs.get(&key) {
                at
            } else {
                let name = &parents[depth - 1];
                let item = Item::child(&self.items[parent], name, ItemKind::Directory)?;
                self.items.push(item);
                self.dirs.insert(key, self.items.len() - 1);
                self.items.len() - 1
            };
        }
        let item = Item::child(&self.items[parent], file, kind)?;
        self.items.push(item);
        Ok(self.items.last_mut())
    }
}

/// The job directory, its subdirectories and files (parents first), metadata blobs and
/// files; `released` is the posting time in Unix seconds.
fn tree(
    mut dir: Item,
    nzb: BlobId,
    released: Option<i64>,
    outputs: Vec<Output>,
) -> Result<(Vec<Item>, Blobs, Vec<ImportedFile>), Error> {
    dir.nzb_blob = Some(nzb);
    let mut tree = Tree::new(dir);
    let mut blobs = Vec::with_capacity(outputs.len());
    let mut files = Vec::with_capacity(outputs.len());
    for (index, output) in outputs.into_iter().enumerate() {
        let kind = match output.meta {
            infinidysk_core::FileMeta::Nzb(_) => ItemKind::NzbFile,
            infinidysk_core::FileMeta::Multipart(_) | infinidysk_core::FileMeta::Sliced(_) => {
                ItemKind::Multipart
            }
        };
        let Some(item) = tree.add(&output.path, kind)? else {
            continue;
        };
        let id = BlobId::new();
        item.size = Some(output.meta.size());
        item.encrypted = output.meta.encrypted();
        item.meta_blob = Some(id);
        item.nzb_blob = Some(nzb);
        item.release_date = released.map(|s| s.saturating_mul(1000));
        blobs.push((id, blob::encode_meta(&output.meta)?));
        files.push(ImportedFile {
            item: item.id,
            blob: id,
            index,
            output,
        });
    }
    let items = tree.items;
    Ok((items, blobs, files))
}

/// The job folder in `/content/<category>/<job>/…` and the file can each
/// have their own duplicate suffix. Sidecars can have multiple extensions.
fn uses_job_name(file: &Item) -> bool {
    fn without_duplicate(name: &str, max: u32) -> Option<&str> {
        let (stem, digits) = name.strip_suffix(')')?.rsplit_once(" (")?;
        if digits.starts_with(['0', '+']) {
            return None;
        }
        (2..=max).contains(&digits.parse().ok()?).then_some(stem)
    }

    let Some(folder) = file.path.split('/').nth(3) else {
        return false;
    };
    let duplicate = file
        .name
        .rsplit_once('.')
        .and_then(|(stem, _)| without_duplicate(stem, u32::MAX));
    let matches = |job: &str| {
        file.name
            .strip_prefix(job)
            .is_some_and(|s| s.starts_with('.'))
            || duplicate == Some(job)
    };
    matches(folder) || without_duplicate(folder, MAX_DUPLICATES).is_some_and(matches)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// An NZB file found in a download, as XML and parsed; the error is the job's failure.
async fn parse_inner(raw: Vec<u8>) -> Result<(Vec<u8>, nzb::Nzb), String> {
    blocking(move || -> Result<_, nzb::Error> {
        let xml = nzb::decompress(&raw)?.into_owned();
        let parsed = nzb::parse(&xml)?;
        Ok((xml, parsed))
    })
    .await
    .map_err(|error| format!("The NZB file in this download is not usable: {error}"))
}

/// Runs CPU-heavy NZB work (hundreds of ms for a large NZB) off the async runtime.
pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(f).await {
        Ok(value) => value,
        // Cancellation only happens at runtime shutdown.
        Err(error) => std::panic::resume_unwind(
            error
                .try_into_panic()
                .unwrap_or_else(|e| Box::new(e.to_string())),
        ),
    }
}

/// When a job with `attempts` earlier failed attempts may run again after failing once more.
fn retry_at(attempts: u32) -> i64 {
    now_ms().saturating_add(backoff(attempts))
}

/// Milliseconds to wait after the failed attempt following `attempts` earlier ones.
fn backoff(attempts: u32) -> i64 {
    let step = usize::try_from(attempts)
        .unwrap_or(usize::MAX)
        .min(BACKOFF_MINUTES.len() - 1);
    i64::try_from(Duration::from_mins(BACKOFF_MINUTES[step]).as_millis()).unwrap_or(i64::MAX)
}

fn history(
    job: &QueueEntry,
    started: Instant,
    status: JobStatus,
    fail_message: Option<String>,
    download_dir: Option<ItemId>,
) -> HistoryEntry {
    HistoryEntry {
        id: job.id,
        created_at: now_ms(),
        file_name: job.file_name.clone(),
        job_name: job.job_name.clone(),
        category: job.category.clone(),
        status,
        total_bytes: job.total_bytes,
        download_seconds: i32::try_from(started.elapsed().as_secs()).unwrap_or(i32::MAX),
        fail_message,
        download_dir,
        nzb_blob: Some(job.nzb_blob),
        storage: None,
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use infinidysk_db::{Db, now_ms};
    use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
    use infinidysk_testkit::{LoopbackServer, post};

    use super::{Queue, Submission};

    /// A queue importing from a loopback server holding one small posted file, its NZB,
    /// a count of results told to the import observer, and the temp folder holding the
    /// queue's database. Dropping the folder removes the database, also on panic.
    async fn fixture() -> (
        LoopbackServer,
        Arc<Queue>,
        Vec<u8>,
        Arc<AtomicUsize>,
        tempfile::TempDir,
    ) {
        let articles = post("c", "Clip.mkv", &[7; 4000], 1000);
        let mut xml = String::from("<nzb><file poster=\"p\" date=\"0\" subject=\"Clip.mkv\">");
        xml.push_str("<groups><group>a.b</group></groups><segments>");
        for (i, a) in articles.iter().enumerate() {
            let number = i + 1;
            let id = &a.message_id;
            write!(
                xml,
                "<segment bytes=\"1100\" number=\"{number}\">{id}</segment>"
            )
            .unwrap();
        }
        xml.push_str("</segments></file></nzb>");
        let server = LoopbackServer::start(articles).await.unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 5,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Client::new([Provider {
            pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
            key: "p0".to_owned(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]);
        let db_dir = tempfile::Builder::new()
            .prefix("infinidysk-queue-")
            .tempdir()
            .expect("the temp folder is writable");
        let path = db_dir.path().join("queue.sqlite");
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();
        let observed = Arc::new(AtomicUsize::new(0));
        let queue = Arc::new(Queue::new(db, Arc::new(client)).with_import_observer({
            let observed = Arc::clone(&observed);
            move |_| {
                observed.fetch_add(1, Ordering::Relaxed);
            }
        }));
        (server, queue, xml.into_bytes(), observed, db_dir)
    }

    const JOB: Submission<'static> = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn a_removal_between_reading_and_claiming_a_job_fetches_and_records_nothing() {
        let (server, queue, xml, observed, _db_dir) = fixture().await;
        let job = JOB;
        let id = queue.enqueue(&job, &xml).await.unwrap();

        // The steps of `claim`, with the removal sent after its read.
        let serial = queue.serial.lock().await;
        let job = queue.db.next_jobs(now_ms(), 1).await.unwrap().remove(0);
        assert_eq!(job.id, id);
        let removing = tokio::spawn({
            let queue = Arc::clone(&queue);
            async move { queue.remove_job(id).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!removing.is_finished(), "the removal waits for the claim");
        let running = queue.activate(job.id);
        drop(serial);
        assert!(removing.await.unwrap().unwrap());
        assert!(running.removed.is_cancelled());

        queue.process(job, running).await;
        assert!(queue.active().is_empty(), "the slot is free");
        assert_eq!(server.body_commands(), 0, "no article fetched");
        assert_eq!(queue.db.queue().await.unwrap().len(), 0, "not queued");
        assert_eq!(queue.db.history().await.unwrap().len(), 0, "no history");
        assert_eq!(observed.load(Ordering::Relaxed), 0, "nothing to tell");
        assert!(
            queue
                .db
                .item_by_path("/content/tv/job")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_diagnostic_hold_stops_claims_only_until_dropped() {
        let (_server, queue, xml, _, _db_dir) = fixture().await;
        let hold = queue.try_hold_for_diagnostic().await.expect("idle queue");
        assert!(
            queue.try_hold_for_diagnostic().await.is_none(),
            "one hold at a time"
        );

        // Submitting, pausing and resuming work as usual; nothing starts.
        let id = queue.enqueue(&JOB, &xml).await.unwrap();
        queue.set_paused(true).await.unwrap();
        queue.set_paused(false).await.unwrap();
        assert!(!queue.is_paused());
        assert!(!queue.process_next().await, "held");
        assert_eq!(queue.db.queue().await.unwrap()[0].id, id, "still queued");

        drop(hold);
        assert!(queue.process_next().await, "claims again once dropped");
        assert_eq!(queue.db.history().await.unwrap()[0].0.id, id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hold_leaves_the_stored_pause_as_the_user_set_it() {
        let (_server, queue, xml, _, _db_dir) = fixture().await;
        queue.enqueue(&JOB, &xml).await.unwrap();
        queue.set_paused(true).await.unwrap();
        let hold = queue
            .try_hold_for_diagnostic()
            .await
            .expect("due work waits for the pause anyway");
        drop(hold);
        assert!(queue.is_paused());
        let stored = queue.db.config().await.unwrap();
        assert!(
            stored
                .iter()
                .any(|(k, v)| k == super::PAUSED_KEY && v == "true")
        );
        assert!(!queue.process_next().await, "still paused");

        // Resumed during a hold: the job waits for the hold, then starts.
        let hold = queue.try_hold_for_diagnostic().await.unwrap();
        queue.set_paused(false).await.unwrap();
        assert!(!queue.process_next().await);
        drop(hold);
        assert!(queue.process_next().await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn due_work_gets_its_turn_between_holds() {
        let (_server, queue, xml, _, _db_dir) = fixture().await;
        let hold = queue.try_hold_for_diagnostic().await.unwrap();
        queue.enqueue(&JOB, &xml).await.unwrap();
        drop(hold);
        assert!(
            queue.try_hold_for_diagnostic().await.is_none(),
            "the job that came due during the hold goes first"
        );
        assert!(queue.process_next().await);
        assert!(
            queue.try_hold_for_diagnostic().await.is_some(),
            "idle again"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_running_import_refuses_the_hold_and_finishes_unhindered() {
        let (server, queue, xml, observed, _db_dir) = fixture().await;
        let id = queue.enqueue(&JOB, &xml).await.unwrap();
        let (job, running) = queue.claim().await.unwrap();
        assert!(queue.try_hold_for_diagnostic().await.is_none());

        queue.process(job, running).await;
        assert!(server.body_commands() > 0);
        assert_eq!(queue.db.history().await.unwrap()[0].0.id, id);
        assert_eq!(observed.load(Ordering::Relaxed), 1);
        assert!(queue.try_hold_for_diagnostic().await.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_claim_that_read_its_job_first_refuses_the_hold() {
        let (_server, queue, xml, _, _db_dir) = fixture().await;
        queue.enqueue(&JOB, &xml).await.unwrap();

        // The steps of `claim`, with the hold asked for after its read.
        let serial = queue.serial.lock().await;
        let job = queue.db.next_jobs(now_ms(), 1).await.unwrap().remove(0);
        let holding = tokio::spawn({
            let queue = Arc::clone(&queue);
            async move { queue.try_hold_for_diagnostic().await.is_some() }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!holding.is_finished(), "the hold waits for the claim");
        let _running = queue.activate(job.id);
        drop(serial);
        assert!(!holding.await.unwrap(), "refused: an import is active");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hold_taken_first_refuses_a_claim_for_work_queued_after_it() {
        let (_server, queue, xml, _, _db_dir) = fixture().await;
        let hold = queue.try_hold_for_diagnostic().await.unwrap();
        queue.enqueue(&JOB, &xml).await.unwrap();
        assert!(queue.claim().await.is_none());
        assert!(queue.active().is_empty(), "nothing claimed");
        drop(hold);
        assert!(queue.claim().await.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_hold_request_leaves_no_hold() {
        let (_server, queue, xml, _, _db_dir) = fixture().await;
        let serial = queue.serial.lock().await;
        let asked =
            tokio::time::timeout(Duration::from_millis(50), queue.try_hold_for_diagnostic()).await;
        assert!(asked.is_err(), "waits for the claim lock");
        drop(serial);
        queue.enqueue(&JOB, &xml).await.unwrap();
        assert!(queue.claim().await.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_the_hold_wakes_the_dispatcher() {
        let (_server, queue, xml, _, _db_dir) = fixture().await;
        let hold = queue.try_hold_for_diagnostic().await.unwrap();
        let dispatcher = tokio::spawn({
            let queue = Arc::clone(&queue);
            async move { queue.run().await }
        });
        let id = queue.enqueue(&JOB, &xml).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(queue.active().is_empty(), "held");
        assert!(
            queue.db.history().await.unwrap().is_empty(),
            "nothing imported"
        );

        // Well inside the dispatcher's idle poll, so only the wake-up can start it.
        drop(hold);
        let imported = tokio::time::timeout(super::POLL / 2, async {
            loop {
                if queue
                    .db
                    .history()
                    .await
                    .unwrap()
                    .iter()
                    .any(|(h, _)| h.id == id)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        dispatcher.abort();
        assert!(
            imported.is_ok(),
            "the job imported soon after the hold ended"
        );
    }

    #[test]
    fn backoff_doubles_to_fifteen_minutes_then_stays() {
        let minutes: Vec<i64> = [0, 1, 2, 3, 4, 5, u32::MAX]
            .map(|a| super::backoff(a) / 60_000)
            .into();
        assert_eq!(minutes, [1, 2, 4, 8, 15, 15, 15]);
    }
}
