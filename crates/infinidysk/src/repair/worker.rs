//! Separate durable availability and repair workers. Playback keeps priority.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use infinidysk_core::{BlobId, blob, repair::Patch};
use infinidysk_db::{
    now_ms,
    repair::MAX_PATCHES,
    repair_jobs::{Claim, DAMAGED, EXHAUSTED, Job, Settlement},
};
use infinidysk_health::{Availability, AvailabilityOptions, AvailabilityProgress};
use infinidysk_nntp::{Client, patch};
use infinidysk_queue::{
    nzb,
    repair::{self, Limits, Phase, PhaseProgress},
};
use tokio_util::sync::CancellationToken;

use super::{Blocked, Publisher, Repairs};

/// Health policy §7.2: three attempts, six hours apart.
const ATTEMPTS: i32 = 3;
const COOLDOWN_MS: i64 = 6 * 3_600_000;
/// Health policy §7.3: includes staged files awaiting publication.
pub(super) const STORE_BYTES: u64 = patch::CAPACITY_BYTES;
const CHECK_CONCURRENCY: usize = 64;
pub(super) const MEMORY_BYTES: usize = 256_000_000;
/// Fixed framing reserve covering worker tasks, DB handles, and small per-job structures
/// beyond the measured parsed NZB and stored `FileMeta` heap bytes.
const WORKER_RESERVE_BYTES: usize = 8_000_000;
pub(super) const TRANSFER_BYTES: u64 = 100_000_000_000;
const TIMEOUT: Duration = Duration::from_hours(1);
/// A job blocked by storage waits 1, 2, 4, 8 and 16 minutes, then every 30.
const BLOCKED_MS: i64 = 60_000;
const BLOCKED_MAX_MS: i64 = 30 * 60_000;

const AVAILABLE: &str =
    "Articles are available. Body spot checks passed; full byte integrity was not checked.";
const HASH_ONLY: &str =
    "Whole-file hashes matched. Some files have no slice checksums for locating damage.";

const fn hash_reason(hash_only: bool) -> &'static str {
    if hash_only { HASH_ONLY } else { "" }
}

/// Ends the job with no automatic retry: content, metadata, ownership or a fixed limit.
#[derive(Debug, thiserror::Error)]
#[error("repair unavailable: {0}")]
pub(super) struct Unavailable(pub(super) String);

fn unavailable(reason: impl Into<String>) -> Unavailable {
    Unavailable(reason.into())
}

/// A job deferred by storage: its backoff step and, after a batch did not fit a bound
/// store, what must change before the job reads its source again.
#[derive(Default)]
pub(super) struct Deferral {
    step: u32,
    /// The job generation the shortfall was found for.
    space: Option<(i64, Shortfall)>,
}

/// With a bucket bound in any mode, staging removes only unused files, and they cannot
/// make room for the batch. The store must shrink first: uploads and idle eviction free
/// space, and a cleanup pass removes files that became unused.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{}", Blocked::Uploads)]
pub(super) struct Shortfall {
    /// What the whole batch charges, descriptor headers included.
    needed: u64,
    binding: infinidysk_db::repair_bucket::Binding,
}

/// One attempt's result. [`Outcome::finish`] alone decides state, retry and stored outcome.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Available(u64),
    Verified {
        hash_only: bool,
    },
    Repaired {
        hash_only: bool,
    },
    /// Missing or corrupt articles, with no repair requested.
    Damaged(u64),
    /// `escalate_par2` already finished the check and queued its repair.
    Escalated,
    /// Playback preempted a check; the attempt does not count.
    Yielded,
    /// Shutdown stopped the attempt; it resumes at once and does not count.
    Interrupted,
    /// The saved articles or file metadata changed during verification.
    /// The check runs again at once and does not count.
    Restarted,
    /// The files changed during a repair. It runs again at once, and the attempt counts.
    Changed,
    /// A previous publication still holds an item or the last refresh slot.
    RefreshBusy,
    /// Repair storage blocks the attempt; it does not count and retries after the wait.
    Blocked(Blocked, i64),
    Cancelled,
    Unavailable(String),
    /// Provider, storage or time-limit failure, retried after the cooldown.
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Finish {
    pub(super) state: i16,
    pub(super) reason: String,
    pub(super) retry: Option<i64>,
    pub(super) outcome: i16,
    /// Return the claimed attempt.
    pub(super) yielded: bool,
}

impl Outcome {
    pub(super) fn finish(self, attempts: i32, now: i64) -> Option<Finish> {
        let yielded = matches!(
            self,
            Self::Yielded
                | Self::Interrupted
                | Self::Restarted
                | Self::RefreshBusy
                | Self::Blocked(..)
        );
        let hashes = |hash_only| hash_reason(hash_only).to_owned();
        let (state, reason, retry, outcome) = match self {
            Self::Escalated => return None,
            Self::Available(_) => (2, AVAILABLE.to_owned(), None, 0),
            Self::Verified { hash_only } => (2, hashes(hash_only), None, 0),
            Self::Repaired { hash_only } => (3, hashes(hash_only), None, 0),
            Self::Damaged(_) => (
                5,
                "Missing or corrupt articles found.".to_owned(),
                None,
                DAMAGED,
            ),
            Self::Yielded => (
                4,
                "Waiting for playback; availability check will resume.".to_owned(),
                Some(now),
                0,
            ),
            Self::Interrupted => (4, "interrupted; retrying".to_owned(), Some(now), 0),
            Self::Restarted | Self::Changed => (
                4,
                "Saved articles or file metadata changed. Checking again.".to_owned(),
                Some(now),
                0,
            ),
            Self::RefreshBusy => (
                4,
                "Waiting for a previous FUSE refresh.".to_owned(),
                Some(now + 60_000),
                0,
            ),
            Self::Blocked(blocked, wait) => (
                4,
                match blocked {
                    Blocked::Storage => "Waiting for repair storage; retrying later.",
                    Blocked::Uploads => "Waiting for space in the local repair store.",
                }
                .to_owned(),
                Some(now.saturating_add(wait)),
                0,
            ),
            Self::Cancelled => (6, "cancelled".to_owned(), None, 0),
            Self::Unavailable(reason) => (5, reason, None, 0),
            Self::Failed(reason) if attempts < ATTEMPTS => (4, reason, Some(now + COOLDOWN_MS), 0),
            Self::Failed(reason) => (5, format!("Retry limit reached: {reason}"), None, EXHAUSTED),
        };
        Some(Finish {
            state,
            reason,
            retry,
            outcome,
            yielded,
        })
    }
}

/// What an attempt does now. The label is empty between steps. One lock holds both
/// fields, so counts never outlive their step.
#[derive(Clone, Default)]
pub(super) struct LivePhase {
    pub(super) label: &'static str,
    /// The executor's counts; `None` for a step of the worker itself.
    pub(super) step: Option<Arc<PhaseProgress>>,
}

impl From<&'static str> for LivePhase {
    fn from(label: &'static str) -> Self {
        Self { label, step: None }
    }
}

pub(super) struct Progress {
    pub(super) memory: usize,
    pub(super) store_bytes: u64,
    phase: Arc<Mutex<LivePhase>>,
    watch: Arc<infinidysk_core::wait::Watch>,
    verified: AtomicU64,
    /// A publication saved the attempt's result, which stands even after its time limit.
    published: AtomicBool,
    availability: Arc<AvailabilityProgress>,
    requests: Arc<repair::Progress>,
}

impl Default for Progress {
    fn default() -> Self {
        let phase = Arc::new(Mutex::new(LivePhase::default()));
        let slot = Arc::clone(&phase);
        let requests = repair::Progress::with_observer(move |step| {
            let label = match step.phase() {
                Phase::Sources => "Checking source files",
                Phase::Slices => "Checking source slices",
                Phase::Recovery => "Selecting PAR2 recovery rows",
                Phase::Reconstruction => "Reconstructing damaged slices",
                Phase::Verification => "Verifying complete files",
            };
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = LivePhase {
                label,
                step: Some(step),
            };
        });
        Self {
            memory: MEMORY_BYTES,
            store_bytes: STORE_BYTES,
            phase,
            watch: Arc::default(),
            verified: AtomicU64::default(),
            published: AtomicBool::default(),
            availability: Arc::default(),
            requests: Arc::new(requests),
        }
    }
}

impl Progress {
    fn phase(&self, phase: &'static str) {
        *self.phase.lock().unwrap_or_else(PoisonError::into_inner) = phase.into();
    }

    fn live_phase(&self) -> LivePhase {
        self.phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn current_phase(&self) -> &'static str {
        self.live_phase().label
    }

    fn transferred(&self) -> u64 {
        self.watch.supplied().iter().map(|s| s.bytes).sum::<u64>()
            + self.availability.body_bytes.load(Ordering::Relaxed)
    }

    fn counters(&self, job: &Job) -> (i64, i64) {
        (
            job.transferred_bytes
                .saturating_add(i64::try_from(self.transferred()).unwrap_or(i64::MAX)),
            job.stored_bytes,
        )
    }

    fn articles(&self) -> (i64, i64) {
        (
            i64::try_from(self.availability.checked.load(Ordering::Acquire)).unwrap_or(i64::MAX),
            i64::try_from(self.availability.total.load(Ordering::Relaxed)).unwrap_or(i64::MAX),
        )
    }

    fn probe(&self) -> infinidysk_core::trace::Probe {
        infinidysk_core::trace::Probe {
            trace: None,
            wait: None,
            watch: Some(Arc::clone(&self.watch)),
            segment: 0,
            hedge: false,
            size: 0,
            held: None,
        }
    }

    fn requests(&self, job: &Job) -> (i64, i64) {
        let (completed, missing) = self.requests.requests();
        (
            job.completed_requests
                .saturating_add(i64::try_from(completed).unwrap_or(i64::MAX)),
            job.missing_requests
                .saturating_add(i64::try_from(missing).unwrap_or(i64::MAX)),
        )
    }

    /// Persist live counters; a cancelled or finished claim ignores them.
    async fn save(&self, db: &infinidysk_db::Db, job: &Job) {
        let claim = job.claim();
        let (checked, total) = self.articles();
        if let Err(error) = db.update_availability_progress(claim, checked, total).await {
            tracing::warn!(reason = %error, "article progress could not be saved");
        }
        let (completed, missing) = self.requests(job);
        if let Err(error) = db.update_par2_requests(claim, completed, missing).await {
            tracing::warn!(reason = %error, "repair request progress could not be saved");
        }
        let (transferred, stored) = self.counters(job);
        if let Err(error) = db
            .update_par2_progress(claim, transferred, stored, now_ms())
            .await
        {
            tracing::warn!(job = %job.id, reason = %error, "repair progress could not be saved");
        }
    }
}

/// One running attempt. Its phase is live only and never saved.
pub(super) struct Active {
    claim: Claim,
    progress: Progress,
}

impl Repairs {
    /// What the attempt behind `job` does now. `None` unless `job` is running under the
    /// exact claim its lane works on.
    pub(super) fn live_phase(&self, job: &Job) -> Option<LivePhase> {
        if job.state != 1 {
            return None;
        }
        let active = self.active[usize::from(job.verify_only)]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()?;
        (active.claim == job.claim())
            .then(|| active.progress.live_phase())
            .filter(|phase| !phase.label.is_empty())
    }

    pub async fn run(
        self: Arc<Self>,
        client: Arc<Client>,
        publisher: Publisher,
        health: Arc<infinidysk_health::Health>,
        cancel: CancellationToken,
    ) {
        // A dropped worker must also release any pending kernel refreshes.
        let _stop_refresh = publisher.shutdown.clone().drop_guard();
        tokio::join!(
            self.run_lane(&client, &publisher, &health, &cancel, true),
            self.run_lane(&client, &publisher, &health, &cancel, false),
        );
        publisher.shutdown().await;
    }

    async fn run_lane(
        self: &Arc<Self>,
        client: &Arc<Client>,
        publisher: &Publisher,
        health: &Arc<infinidysk_health::Health>,
        cancel: &CancellationToken,
        verify: bool,
    ) {
        let mut cleaned = None;
        loop {
            if cancel.is_cancelled() {
                return;
            }
            if verify && health.playback_active() {
                tokio::select! { () = cancel.cancelled() => return, () = tokio::time::sleep(Duration::from_millis(250)) => {} }
                continue;
            }
            match self.db.claim_par2_lane(now_ms(), verify, false).await {
                Ok(Some(job)) => {
                    self.attempt(client, publisher, health, &job, cancel).await;
                    continue;
                }
                Ok(None) if !verify => {
                    let full_pass = self
                        .db
                        .par2_pending()
                        .await
                        .is_ok_and(|pending| pending == 0);
                    if let Err(error) =
                        infinidysk_import::legacy_repairs::finish_rewrite(&self.db, full_pass).await
                    {
                        tracing::warn!(reason = %error, "legacy repair retirement will retry later");
                    }
                    let interval = if self.cleanup_pause().is_some() {
                        Duration::from_secs(60)
                    } else {
                        Duration::from_secs(3600)
                    };
                    if self.take_cleanup_wake()
                        || cleaned.is_none_or(|last: Instant| last.elapsed() >= interval)
                    {
                        if let Err(error) = publisher.cleanup(cancel).await {
                            tracing::warn!(reason = %error, "unused repair files could not be cleaned up");
                        }
                        cleaned = Some(Instant::now());
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(reason = %error, "repair requests could not be read"),
            }
            if verify {
                tokio::select! { () = cancel.cancelled() => return, () = tokio::time::sleep(Duration::from_secs(5)) => {} }
            } else {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = self.cleanup_wake.notified() => {}
                    () = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        }
    }

    pub(super) async fn attempt(
        self: &Arc<Self>,
        client: &Arc<Client>,
        publisher: &Publisher,
        health: &Arc<infinidysk_health::Health>,
        job: &Job,
        cancel: &CancellationToken,
    ) {
        let stopped = cancel.child_token();
        let active = Arc::new(Active {
            claim: job.claim(),
            progress: Progress::default(),
        });
        *self.active[usize::from(job.verify_only)]
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&active);
        let progress = &active.progress;
        let _stop = stopped.clone().drop_guard();
        let work = self.perform(client, publisher, health, job, &stopped, progress);
        let deadline = tokio::time::sleep(TIMEOUT);
        tokio::pin!(work, deadline);
        // Every stop is cooperative: a publication admitted before it still reports.
        let mut expired = false;
        let result = tokio::select! {
            result = &mut work => result,
            () = &mut deadline => { expired = true; stopped.cancel(); work.await },
            () = async {
                loop {
                    tokio::select! { () = cancel.cancelled() => break, () = tokio::time::sleep(Duration::from_secs(2)) => {} }
                    #[cfg(test)]
                    let _gate = self.poll_gate.lock().await;
                    if self.db.par2_cancelled(job.claim()).await.unwrap_or(false) { break; }
                    progress.save(&self.db, job).await;
                }
            } => { stopped.cancel(); work.await },
        };
        let outcome = match result {
            Ok(outcome)
                if !expired
                    || matches!(outcome, Outcome::Escalated)
                    || progress.published.load(Ordering::Relaxed) =>
            {
                outcome
            }
            _ if stopped.is_cancelled() && cancel.is_cancelled() => Outcome::Interrupted,
            _ if expired => Outcome::Failed("repair time limit reached".to_owned()),
            _ if stopped.is_cancelled() => Outcome::Cancelled,
            Err(error) if error.is::<super::publish::RefreshBusy>() => Outcome::RefreshBusy,
            Err(error) => match (blocked(&error), error.downcast_ref::<Unavailable>()) {
                (Some(blocked), _) => Outcome::Blocked(blocked, 0),
                (None, Some(Unavailable(detail))) => match progress.current_phase() {
                    "" => Outcome::Unavailable(format!("repair unavailable: {detail}")),
                    phase => Outcome::Unavailable(format!("repair unavailable: {phase}: {detail}")),
                },
                (None, None) => Outcome::Failed(format!("{error:#}")),
            },
            // A late result that published nothing is taken by `_ if expired` above.
            Ok(_) => Outcome::Failed("repair time limit reached".to_owned()),
        };
        // The work is over. Saving its result can take a while and is not a phase.
        progress.phase("");
        let failed = matches!(outcome, Outcome::Unavailable(_) | Outcome::Failed(_));
        let verified = if matches!(outcome, Outcome::Verified { .. } | Outcome::Repaired { .. }) {
            i64::try_from(progress.verified.load(Ordering::Relaxed)).unwrap_or(i64::MAX)
        } else {
            0
        };
        let observed = match outcome {
            Outcome::Available(epoch) | Outcome::Damaged(epoch) => Some(epoch),
            _ => None,
        };
        let outcome = match outcome {
            Outcome::Blocked(blocked, _) => Outcome::Blocked(blocked, self.backoff(job, blocked)),
            outcome => {
                self.blocked
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&job.id);
                outcome
            }
        };
        let Some(finish) = outcome.finish(job.attempts, now_ms()) else {
            return;
        };
        if failed {
            tracing::warn!(job = %job.id, reason = %finish.reason, "repair did not finish with a confirmed result");
        }
        if progress.published.load(Ordering::Relaxed) {
            return;
        }
        let claim = job.claim();
        loop {
            let saved = async {
                let (completed, missing) = progress.requests(job);
                self.db
                    .update_par2_requests(claim, completed, missing)
                    .await?;
                self.db.set_par2_verified(claim, verified).await?;
                let (checked, total) = progress.articles();
                self.db
                    .update_availability_progress(claim, checked, total)
                    .await?;
                let (transferred, stored) = progress.counters(job);
                let stable = observed.and_then(|epoch| self.db.repair_observation(epoch));
                let stale = observed.is_some() && stable.is_none();
                if finish.yielded || stale {
                    // One statement, so a failed save cannot defer without the refund.
                    let now = now_ms();
                    return self
                        .db
                        .yield_par2(
                            claim,
                            job.attempts,
                            if stale {
                                "repair catalog changed during check"
                            } else {
                                &finish.reason
                            },
                            transferred,
                            stored,
                            now,
                            finish.retry.unwrap_or(now),
                        )
                        .await;
                }
                let saved = self
                    .db
                    .finish_par2(
                        claim,
                        finish.state,
                        &finish.reason,
                        transferred,
                        stored,
                        now_ms(),
                        finish.retry,
                        finish.outcome,
                    )
                    .await;
                drop(stable);
                saved
            }
            .await;
            match saved {
                Ok(()) => return,
                Err(error) => {
                    tracing::warn!(job = %job.id, reason = %error, "repair result could not be saved; retrying");
                }
            }
            tokio::select! { () = cancel.cancelled() => return, () = tokio::time::sleep(Duration::from_secs(5)) => {} }
        }
    }

    /// The wait before a job blocked by storage runs again. Warns once per blocked job.
    fn backoff(&self, job: &Job, blocked: Blocked) -> i64 {
        let step = {
            let mut waits = self.blocked.lock().unwrap_or_else(PoisonError::into_inner);
            // ponytail: at 1,024 entries discard older waits left by cancellations.
            // Keep this job's newly recorded shortfall. Persist waits if needed later.
            if waits.len() >= 1_024 {
                waits.retain(|id, _| *id == job.id);
            }
            let deferral = waits.entry(job.id).or_default();
            let current = deferral.step;
            deferral.step = current.saturating_add(1);
            drop(waits);
            current
        };
        if step == 0 {
            tracing::warn!(job = %job.id, reason = %blocked, "repair waits for storage");
        } else {
            tracing::debug!(job = %job.id, reason = %blocked, "repair still waits for storage");
        }
        BLOCKED_MS
            .saturating_mul(1 << step.min(5))
            .min(BLOCKED_MAX_MS)
    }

    /// Keeps a staging shortfall so the job's next attempt can skip the source read.
    pub(super) fn remember_shortfall(&self, job: &Job, error: &anyhow::Error) {
        if let Some(short) = error.downcast_ref::<Shortfall>() {
            self.blocked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(job.id)
                .or_default()
                .space = Some((job.generation, short.clone()));
        }
    }

    /// Whether `job` would meet its known shortfall again. Freed bytes, another binding
    /// or revision, or a new source generation each allow a full attempt. So does any
    /// failed lookup, so stale information cannot hold a job.
    ///
    /// ponytail: `used` misses files that became unused since the last cleanup pass.
    /// The shortfall wakes one pass and the idle lane runs one each hour, so such room
    /// waits at most that long. Plan from the directory if that ever matters.
    async fn still_short(self: &Arc<Self>, job: &Job, capacity: u64) -> bool {
        let known = self
            .blocked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&job.id)
            .and_then(|deferral| deferral.space.clone());
        let Some((generation, short)) = known else {
            return false;
        };
        if generation != job.generation
            || !matches!(self.db.repair_bucket().await, Ok(Some(binding)) if binding == short.binding)
        {
            return false;
        }
        self.used_bytes()
            .await
            .is_ok_and(|used| short.needed > capacity.saturating_sub(used))
    }

    async fn check(
        &self,
        health: &infinidysk_health::Health,
        job: &Job,
        cancel: &CancellationToken,
        progress: &Progress,
    ) -> Result<Outcome> {
        let id = infinidysk_core::ItemId(job.item_id.context(unavailable("file is missing"))?);
        let owner = infinidysk_db::repair::Owner::Item(id);
        anyhow::ensure!(
            self.claimed(owner, job).await?,
            unavailable("availability source changed")
        );
        progress.phase("Checking article availability");
        let epoch = self.db.repair_epoch();
        let result = health
            .check_availability(
                id,
                cancel,
                AvailabilityOptions {
                    concurrency: CHECK_CONCURRENCY,
                    memory_bytes: progress.memory,
                    decoded_bytes: TRANSFER_BYTES,
                    evidence: None,
                    progress: Arc::clone(&progress.availability),
                },
            )
            .await?;
        // The scan validates against its own snapshot. Generations only grow, so a claim
        // that still matches now also matched what the scan read.
        let current = match result {
            Availability::Available { .. }
            | Availability::Damaged { .. }
            | Availability::Changed => self.claimed(owner, job).await?,
            _ => true,
        };
        match result {
            Availability::Available { .. } | Availability::Damaged { .. } if !current => {
                Err(unavailable("availability source changed").into())
            }
            Availability::Available { .. } => Ok(Outcome::Available(epoch)),
            Availability::Damaged { .. } if job.repair_on_failure && job.nzb_blob.is_some() => {
                progress.phase("Queuing repair");
                progress.save(&self.db, job).await;
                // A deadline or cancel during the save wins; once admitted, the handoff runs.
                anyhow::ensure!(
                    !cancel.is_cancelled(),
                    "repair stopped before repair handoff"
                );
                let Some(observation) = self.db.repair_observation(epoch) else {
                    return Ok(Outcome::Restarted);
                };
                let escalated = self.db.escalate_par2(job.claim(), now_ms()).await?;
                drop(observation);
                anyhow::ensure!(
                    escalated,
                    unavailable("source changed before repair handoff")
                );
                Ok(Outcome::Escalated)
            }
            Availability::Damaged { .. } => Ok(Outcome::Damaged(epoch)),
            Availability::Source(error) => Err(anyhow::Error::new(error)),
            Availability::Unavailable(reason) => Err(unavailable(reason.to_string()).into()),
            // Repair epochs are global; only a change to this file's source ends the check.
            Availability::Changed if current => Ok(Outcome::Restarted),
            Availability::Changed => Err(unavailable("availability source changed").into()),
            Availability::Cancelled => anyhow::bail!("repair cancelled"),
            Availability::Yielded => Ok(Outcome::Yielded),
        }
    }

    /// Whether `job` is still the current check for the item's metadata and NZB.
    async fn claimed(&self, owner: infinidysk_db::repair::Owner, job: &Job) -> Result<bool> {
        Ok(self
            .db
            .par2_result(owner, true)
            .await?
            .is_some_and(|current| current.id == job.id))
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "the capture permit moves into the background writer after publication"
    )]
    pub(super) async fn perform(
        self: &Arc<Self>,
        client: &Arc<Client>,
        publisher: &Publisher,
        health: &infinidysk_health::Health,
        job: &Job,
        cancel: &CancellationToken,
        progress: &Progress,
    ) -> Result<Outcome> {
        // A claim keeps its attempt when infinidysk crashes or the files change while it runs.
        anyhow::ensure!(job.attempts <= ATTEMPTS, "no attempt could finish");
        if job.verify_only {
            return self.check(health, job, cancel, progress).await;
        }
        // An unusable store fails here, before any provider read.
        let repairs = Arc::clone(self);
        tokio::task::spawn_blocking(move || repairs.store(u64::MAX).map(drop)).await??;
        // Reading the whole source again cannot help while its batch still cannot fit.
        if self.still_short(job, progress.store_bytes).await {
            return Err(Blocked::Uploads.into());
        }
        let legacy = self
            .db
            .config()
            .await?
            .iter()
            .any(|(key, value)| key == "legacy.repair.enabled" && value == "1");
        let nzb = job
            .nzb_blob
            .context(unavailable("original NZB is missing"))?;
        if publisher.vfs.repair_publication_busy(BlobId(nzb)) {
            return Ok(Outcome::RefreshBusy);
        }
        let owner = if let Some(id) = job.item_id {
            infinidysk_db::repair::Owner::Item(infinidysk_core::ItemId(id))
        } else {
            self.db
                .par2_owner(BlobId(nzb))
                .await?
                .context(unavailable("source no longer owned"))?
        };
        let source = self
            .db
            .repair_source(owner)
            .await?
            .context(unavailable("source disappeared"))?;
        // A queue row can be relinked to another NZB; the generation alone cannot tell.
        anyhow::ensure!(
            source.nzb() == BlobId(nzb) && source.generation() == job.generation,
            unavailable("original NZB changed")
        );
        let raw = self
            .db
            .repair_blob(source.nzb(), 16_000_000)
            .await?
            .context(unavailable(
                "original NZB is missing or exceeds the metadata allowance",
            ))?;
        let candidates: Option<Arc<infinidysk_nntp::RepairLookup>> = if legacy {
            let db = self.db.clone();
            let lookup: infinidysk_nntp::RepairLookup = Box::new(move |key| {
                let infinidysk_nntp::RepairKey::Article(id) = key else {
                    return None;
                };
                if id.len() > 8192 {
                    return None;
                }
                let id = id.to_owned();
                let db = db.clone();
                Some(Box::pin(async move {
                    infinidysk_import::legacy_repairs::read(&db, &id).await
                }))
            });
            Some(Arc::new(lookup))
        } else {
            None
        };
        let mut context = repair::Context {
            source: Some((source.nzb(), source.generation())),
            candidates,
            probe: Some(progress.probe()),
            progress: Some(Arc::clone(&progress.requests)),
            metadata: None,
            parity: None,
            run: None,
        };
        let metadata = if let infinidysk_db::repair::Owner::Item(id) = owner
            && let Some(item) = self.db.item(id).await?
            && let Some(meta) = item.meta_blob
        {
            // Skipping the coverage check would let a repair pass without proving this file.
            let raw = self
                .db
                .repair_blob(meta, 16_000_000)
                .await?
                .context(unavailable(
                    "file metadata is missing or exceeds the metadata allowance",
                ))?;
            Some(blob::decode_meta_limited(&raw, 16_000_000)?)
        } else {
            None
        };
        let mut metadata_changed = false;
        let mut meta_bytes = metadata.as_ref().map_or(0, file_meta_heap_bytes);
        context.metadata = metadata.map(Arc::new);
        let mut covered = Vec::new();
        let client_for_discovery = Arc::clone(client);
        let stopped = cancel.clone();
        let runtime = tokio::runtime::Handle::current();
        let discovery_context = context.clone();
        let decoded_bytes = TRANSFER_BYTES.saturating_sub(progress.transferred());
        let total_memory = progress.memory;
        // The store size bounds the output. Staging checks the room actually available.
        let retained_bytes = progress.store_bytes;
        progress.phase("Checking original NZB");
        let phase = Arc::clone(&progress.phase);
        let session = self.bucket_session();
        let storage = self.db.clone();
        let snapshot = source.clone();
        let (nzb, found, nzb_bytes, archive) = tokio::task::spawn_blocking(move || -> Result<_> {
            let (nzb, nzb_bytes, limits) =
                parse_release(raw, meta_bytes, total_memory, decoded_bytes, retained_bytes)?;
            *phase.lock().unwrap_or_else(PoisonError::into_inner) = "Discovering PAR2 files".into();
            let (found, archive) = runtime
                .block_on(super::bucket::kept::discover(
                    &storage,
                    &client_for_discovery,
                    session.as_deref(),
                    &snapshot,
                    &nzb,
                    limits,
                    discovery_context,
                    &stopped,
                ))
                .map_err(classify)?;
            Ok((nzb, found, nzb_bytes, archive))
        })
        .await??;
        let reader = Arc::new(found.reader);
        let parity = Arc::new(found.parity);
        let mut limits = found.limits;
        let parity_bytes = parity.retained_bytes();
        context.parity = Some(parity);
        let mut hash_only = false;
        let mut pending = Vec::new();
        let mut article_hashes = std::collections::HashMap::new();
        let mut verified_sets = Vec::new();
        let sets = reader.sets();
        let mut copies = context
            .parity
            .as_ref()
            .filter(|p| !p.stopped_early())
            .and_then(|_| archive.batch(&self.capture_slot, &sets));
        for set in sets {
            progress.phase("Preparing PAR2 set");
            let supplement = repair::Supplement {
                recovery: archive.recovery(&self.db, &source, set),
                capture: copies
                    .as_ref()
                    .and_then(|batch| batch.capture(set, archive.known(set))),
            };
            let result = repair::execute_with(
                client,
                Arc::clone(&nzb),
                Arc::clone(&reader),
                set,
                limits,
                false,
                context.clone(),
                supplement,
                cancel,
            )
            .await
            .map_err(classify)?;
            progress.phase("Preparing repair results");
            limits = result.remaining;
            if let Some(captured) = result.captured
                && let Some(batch) = copies.as_mut()
            {
                // The separately bounded writer owns the buffers from here. Optional
                // copies cannot consume the next set's reconstruction allowance.
                limits.memory_bytes += batch.push(captured);
            }
            hash_only |= result
                .sources
                .iter()
                .any(|source| source.proof.file_length > 0 && source.proof.slice_md5.is_empty());
            progress
                .verified
                .fetch_add(result.verified_bytes, Ordering::Relaxed);
            if let Some(metadata) = &mut context.metadata {
                let metadata = Arc::get_mut(metadata)
                    .context(unavailable("metadata snapshot is still in use"))?;
                // Execution returns the patch allowance before the worker deduplicates
                // the buffers. They are still live during this refresh.
                let spare = result
                    .patches
                    .iter()
                    .try_fold(limits.memory_bytes, |left, (_, data)| {
                        left.checked_sub(data.capacity())
                    })
                    .context(unavailable(
                        "reconstructed articles exceed the memory allowance",
                    ))?;
                metadata_changed |= repair::refresh_metadata_bounded(
                    metadata,
                    &result.sources,
                    &mut covered,
                    spare,
                )
                .map_err(classify)?;
                let updated = file_meta_heap_bytes(metadata);
                if updated >= meta_bytes {
                    limits.memory_bytes = limits
                        .memory_bytes
                        .checked_sub(updated - meta_bytes)
                        .context(unavailable(
                            "refreshed file metadata exceeds the memory allowance",
                        ))?;
                } else {
                    limits.memory_bytes = limits.memory_bytes.saturating_add(meta_bytes - updated);
                }
                meta_bytes = updated;
            }
            // Published articles are immutable. A slice that spans an already repaired
            // article rebuilds it too; keep the published copy and stage only new articles.
            let patches = self.unpublished(&source, result.patches).await?;
            verified_sets.push(result.sources);
            for (patch, bytes) in patches {
                if let Some(id) = &patch.source.message_id
                    && let Some(previous) = article_hashes.insert(id.clone(), patch.sha256)
                {
                    anyhow::ensure!(
                        previous == patch.sha256,
                        unavailable("PAR2 sets disagree on reconstructed article bytes")
                    );
                    continue;
                }
                anyhow::ensure!(
                    pending.len() < MAX_PATCHES,
                    unavailable(format!("more than {MAX_PATCHES} repaired articles"))
                );
                limits.memory_bytes =
                    limits
                        .memory_bytes
                        .checked_sub(bytes.capacity())
                        .context(unavailable(
                            "reconstructed articles exceed the memory allowance",
                        ))?;
                pending.push((patch, bytes));
            }
        }
        // Discovery state and the parsed NZB are no longer needed once every set has
        // finished; release them before decoding sibling file metadata for publication.
        let released = reader
            .retained_bytes()
            .saturating_add(parity_bytes)
            .saturating_add(nzb_bytes);
        context.parity = None;
        drop((reader, nzb, article_hashes));
        limits.memory_bytes = limits.memory_bytes.saturating_add(released);
        if self.db.repair_source(owner).await?.as_ref() != Some(&source) {
            return Ok(Outcome::Changed);
        }
        if context.metadata.is_some() {
            anyhow::ensure!(
                !covered.is_empty() && covered.iter().all(|covered| *covered),
                unavailable("PAR2 data does not cover every part of this file")
            );
        }
        // The job and its result belong to the whole NZB, so every file needs its proof.
        let mut updates = Vec::new();
        for (item, meta, captured) in self.db.par2_files(&source, job.claim()).await? {
            if matches!(owner, infinidysk_db::repair::Owner::Item(id) if id == item) {
                continue;
            }
            let raw_cap = limits.memory_bytes.min(16_000_000);
            anyhow::ensure!(
                raw_cap > 0,
                unavailable("file metadata exceeds the memory allowance")
            );
            let raw = self
                .db
                .repair_blob(meta, i64::try_from(raw_cap).unwrap_or(16_000_000))
                .await?
                .context(unavailable(if raw_cap < 16_000_000 {
                    "file metadata is missing or exceeds the remaining memory allowance"
                } else {
                    "file metadata is missing or exceeds the metadata allowance"
                }))?;
            let decode_cap = limits
                .memory_bytes
                .checked_sub(raw.capacity())
                .context(unavailable("file metadata exceeds the memory allowance"))?
                .min(16_000_000);
            let mut metadata =
                blob::decode_meta_limited(&raw, decode_cap).map_err(|error| match error {
                    blob::Error::Limit(_) => anyhow::Error::from(unavailable(
                        "file metadata exceeds the memory allowance",
                    )),
                    other => anyhow::Error::new(other),
                })?;
            drop(raw);
            anyhow::ensure!(
                file_meta_heap_bytes(&metadata) <= limits.memory_bytes,
                unavailable("file metadata exceeds the memory allowance")
            );
            let mut covered = Vec::new();
            let mut changed = false;
            for sources in &verified_sets {
                let spare = limits
                    .memory_bytes
                    .checked_sub(file_meta_heap_bytes(&metadata))
                    .context(unavailable("file metadata exceeds the memory allowance"))?;
                changed |=
                    repair::refresh_metadata_bounded(&mut metadata, sources, &mut covered, spare)
                        .map_err(classify)?;
            }
            anyhow::ensure!(
                !covered.is_empty() && covered.iter().all(|covered| *covered),
                unavailable("PAR2 data does not cover every file in this release")
            );
            if changed && let Some(captured) = captured {
                let data = blob::encode_meta(&metadata)?;
                limits.memory_bytes = limits
                    .memory_bytes
                    .checked_sub(
                        data.capacity() + size_of::<(infinidysk_db::repair::Source, Vec<u8>)>(),
                    )
                    .filter(|&left| left >= file_meta_heap_bytes(&metadata))
                    .context(unavailable(
                        "refreshed sibling metadata exceeds the memory allowance",
                    ))?;
                updates.push((captured, data));
            }
        }
        drop(verified_sets);
        if metadata_changed && let Some(metadata) = context.metadata.as_deref() {
            let data = blob::encode_meta(metadata)?;
            anyhow::ensure!(
                data.capacity() <= limits.memory_bytes,
                unavailable("refreshed file metadata exceeds the memory allowance")
            );
            updates.push((source.clone(), data));
        }
        let repaired = !pending.is_empty();
        let stored_bytes: u64 = pending.iter().map(|(_, bytes)| bytes.len() as u64).sum();
        let receipts = if repaired {
            progress.phase("Staging repaired articles");
            self.stage(pending, progress.store_bytes, cancel)
                .await
                .inspect_err(|error| self.remember_shortfall(job, error))?
        } else {
            Vec::new()
        };
        if repaired || !updates.is_empty() {
            anyhow::ensure!(
                !cancel.is_cancelled(),
                "repair cancelled before publication"
            );
            progress.phase(if repaired {
                "Publishing repaired articles"
            } else {
                "Publishing file metadata"
            });
            let mut publisher = publisher.clone();
            // No provider read follows, so these counters are final.
            let (transferred, stored) = progress.counters(job);
            let (completed_requests, missing_requests) = progress.requests(job);
            publisher.settlement = Some(Settlement {
                claim: job.claim(),
                reason: hash_reason(hash_only),
                verified: i64::try_from(progress.verified.load(Ordering::Relaxed))
                    .unwrap_or(i64::MAX),
                transferred,
                stored: stored.saturating_add(i64::try_from(stored_bytes).unwrap_or(i64::MAX)),
                completed_requests,
                missing_requests,
            });
            let published = publisher
                .publish_files(source.clone(), receipts, updates, cancel)
                .await?;
            if !published {
                // No part of the batch committed. A fresh claim must capture
                // the new file generations.
                return Ok(Outcome::Changed);
            }
            progress.published.store(true, Ordering::Relaxed);
        } else if let Err(error) = self.db.wake_par2(source.nzb(), now_ms()).await {
            // The result stands; Health then runs its next check at its scheduled time.
            tracing::warn!(reason = %error, "could not request a health check after this repair");
        }
        progress.phase("Finishing PAR2 job");
        // Only offer packets after every sibling checked out and publication succeeded.
        // The writer checks ownership again, and never holds up the import.
        super::bucket::kept::Batch::offer(copies, &self.db, &source, cancel);
        Ok(if repaired {
            Outcome::Repaired { hash_only }
        } else {
            Outcome::Verified { hash_only }
        })
    }

    /// Drop rebuilt articles that already have an identical readable published repair.
    /// A published copy whose file is missing or damaged is rebuilt under its descriptor.
    pub(super) async fn unpublished(
        self: &Arc<Self>,
        source: &infinidysk_db::repair::Source,
        patches: Vec<(Patch, Vec<u8>)>,
    ) -> Result<Vec<(Patch, Vec<u8>)>> {
        let mut fresh = Vec::with_capacity(patches.len());
        for (patch, bytes) in patches {
            let posted = &patch.source;
            let published = match &posted.message_id {
                Some(id) => self
                    .db
                    .article_patch(source, id)
                    .await?
                    .into_iter()
                    .collect(),
                None => {
                    self.db
                        .range_patches(source, posted.set, posted.file, posted.range)
                        .await?
                }
            };
            let Some(stored) = published
                .into_iter()
                .find(|stored| stored.source == patch.source && stored.sha256 == patch.sha256)
            else {
                fresh.push((patch, bytes));
                continue;
            };
            let repairs = Arc::clone(self);
            let check = stored.clone();
            let readable = tokio::task::spawn_blocking(move || -> Result<bool> {
                Ok(repairs.store(u64::MAX)?.read_untouched(&check).is_ok())
            })
            .await??;
            if !readable {
                fresh.push((stored, bytes));
            }
        }
        Ok(fresh)
    }

    /// Stage the whole batch without dropping any live repair. Only unused files
    /// can make room before publication. A bound store can also wait for idle trim.
    pub(super) async fn stage(
        self: &Arc<Self>,
        patches: Vec<(Patch, Vec<u8>)>,
        capacity: u64,
        cancel: &CancellationToken,
    ) -> Result<Vec<patch::Durable>> {
        #[cfg(test)]
        self.staging.notify_one();
        let staging = tokio::select! {
            staging = Arc::clone(&self.lifecycle).lock_owned() => staging,
            () = cancel.cancelled() => anyhow::bail!("repair stopped before saving articles"),
        };
        let repairs = Arc::clone(self);
        let stopped = cancel.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || -> Result<_> {
            let _staging = staging;
            let store = repairs.store(capacity)?;
            let mut replacements = std::collections::HashSet::new();
            let mut needed = 0u64;
            for (patch, _) in &patches {
                anyhow::ensure!(!stopped.is_cancelled(), "repair stopped before staging");
                if runtime.block_on(repairs.db.patch_nzb(patch.id))?.is_some() {
                    if !store.prepare_replacement(patch)? {
                        continue;
                    }
                    replacements.insert(patch.id);
                }
                needed = needed.saturating_add(patch::Store::charge(patch)?);
            }
            // Staging and cleanup share the lifecycle lock. Only inspect rollback
            // catalogs and the binding when this write actually needs eviction.
            let (retained, binding) = if needed <= capacity
                && store.used_bytes()? > capacity - needed
            {
                let saved = runtime.block_on(repairs.rollback_patches(&stopped)).map_err(|error| {
                    unavailable(format!("repair store full. Eviction paused to protect retained repairs: {error}"))
                })?;
                // Resolve any uncertain publication before treating an absent row as unused.
                runtime
                    .block_on(stopped.run_until_cancelled(repairs.db.drain_repair_writes()))
                    .ok_or(patch::Error::Cancelled)??;
                (saved, runtime.block_on(repairs.db.repair_bucket())?)
            } else {
                (None, None)
            };
            let full = || -> anyhow::Error {
                if let Some(binding) = &binding {
                    // Removing files that became unused may already make room.
                    repairs.wake_cleanup();
                    return Shortfall {
                        needed,
                        binding: binding.clone(),
                    }
                    .into();
                }
                if needed <= capacity {
                    // Only idle cleanup can check delivery pins and remove references
                    // left after deletion.
                    repairs.wake_local_cleanup();
                }
                unavailable(
                    "this batch does not fit within the 4 GB local repair store limit. \
                     Only unused repair files can be removed.",
                )
                .into()
            };
            match store.evict(
                needed,
                |id| {
                    if retained.as_ref().is_some_and(|ids| ids.binary_search(&id).is_ok()) {
                        return Ok(false);
                    }
                    runtime
                        .block_on(repairs.db.patch_nzb(id))
                        .map(|owner| owner.is_none())
                        .map_err(|_| patch::Error::Integrity("repair references cannot be read"))
                },
                |id| runtime.block_on(repairs.guard_unused_patch(id, &stopped)),
                || stopped.is_cancelled(),
            ) {
                Err(patch::Error::Capacity) => return Err(full()),
                result => result?,
            };
            // Eviction stops short when a planned file is in use by then. A write needs
            // no room beyond its charge: `linkat` publishes the temporary file in place.
            // Refuse the whole batch before writing any of it.
            if needed > capacity.saturating_sub(store.used_bytes()?) {
                return Err(full());
            }
            patches
                .into_iter()
                .map(|(patch, bytes)| {
                    let write = if replacements.contains(&patch.id) {
                        store.write_replacement(&patch, &bytes, || stopped.is_cancelled())
                    } else {
                        store.write(&patch, &bytes, || stopped.is_cancelled())
                    };
                    write.map_err(|error| match error {
                        patch::Error::Capacity => full(),
                        error => error.into(),
                    })
                })
                .collect()
        })
        .await?
    }
}

/// Parse and bound a release before either repair or optional collection spends
/// provider quota. Called on a blocking thread.
pub(super) fn parse_release(
    raw: Vec<u8>,
    meta_bytes: usize,
    total_memory: usize,
    decoded_bytes: u64,
    retained_bytes: u64,
) -> Result<(Arc<nzb::Nzb>, usize, Limits)> {
    let decoded = blob::decode_nzb_limited(&raw, 16_000_000).context(unavailable(
        "original NZB exceeds its allowance or is unreadable",
    ))?;
    let nzb = Arc::new(nzb::parse(&decoded).context(unavailable("original NZB is invalid"))?);
    drop((raw, decoded));
    // An oversized release fails before discovery reads any PAR2 article.
    repair::check_release_size(&nzb).map_err(classify)?;
    // Charge the live parsed NZB, stored `FileMeta`, and worker framing reserve.
    let nzb_bytes = nzb_heap_bytes(&nzb);
    let overhead = WORKER_RESERVE_BYTES
        .saturating_add(nzb_bytes)
        .saturating_add(meta_bytes);
    let memory_bytes = total_memory.checked_sub(overhead).ok_or_else(|| {
        classify(repair::Error::Memory {
            required: overhead,
            available: total_memory,
        })
    })?;
    let limits = Limits {
        requests: 100_000,
        decoded_bytes,
        memory_bytes,
        comparisons: 10_000_000,
        retained_bytes,
    };
    Ok((nzb, nzb_bytes, limits))
}

fn nzb_heap_bytes(nzb: &nzb::Nzb) -> usize {
    let mut total = nzb.files.capacity().saturating_mul(size_of::<nzb::File>());
    for file in &nzb.files {
        total = total
            .saturating_add(file.subject.capacity())
            .saturating_add(
                file.segments
                    .capacity()
                    .saturating_mul(size_of::<nzb::Segment>()),
            );
        for segment in &file.segments {
            total = total.saturating_add(segment.id.capacity());
        }
    }
    total = total.saturating_add(
        nzb.meta
            .capacity()
            .saturating_mul(size_of::<(String, String)>()),
    );
    for (key, value) in &nzb.meta {
        total = total
            .saturating_add(key.capacity())
            .saturating_add(value.capacity());
    }
    total
}

fn segments_heap_bytes(
    segments: &infinidysk_core::Segments,
    proof: Option<&infinidysk_core::Par2Proof>,
) -> usize {
    let mut total = segments
        .items
        .capacity()
        .saturating_mul(size_of::<infinidysk_core::Segment>())
        .saturating_add(segments.missing.capacity().saturating_mul(size_of::<u32>()))
        .saturating_add(segments.corrupt.capacity().saturating_mul(size_of::<u32>()));
    for segment in &segments.items {
        total = total.saturating_add(segment.id.capacity()).saturating_add(
            segment
                .fallbacks
                .capacity()
                .saturating_mul(size_of::<String>()),
        );
        for fallback in &segment.fallbacks {
            total = total.saturating_add(fallback.capacity());
        }
    }
    if let Some(proof) = proof {
        total = total
            .saturating_add(
                proof
                    .slice_md5
                    .capacity()
                    .saturating_mul(size_of::<[u8; 16]>()),
            )
            .saturating_add(
                proof
                    .slice_crc32
                    .capacity()
                    .saturating_mul(size_of::<u32>()),
            );
    }
    total
}

pub(super) fn file_meta_heap_bytes(meta: &infinidysk_core::FileMeta) -> usize {
    match meta {
        infinidysk_core::FileMeta::Nzb(file) => {
            segments_heap_bytes(&file.segments, file.proof.as_ref())
        }
        infinidysk_core::FileMeta::Multipart(file) => file
            .parts
            .capacity()
            .saturating_mul(size_of::<infinidysk_core::FilePart>())
            .saturating_add(file.parts.iter().fold(0usize, |total, part| {
                total.saturating_add(segments_heap_bytes(&part.segments, part.proof.as_ref()))
            })),
        infinidysk_core::FileMeta::Sliced(file) => file
            .slices
            .capacity()
            .saturating_mul(size_of::<infinidysk_core::Slice>())
            .saturating_add(file.slices.iter().fold(0usize, |total, slice| {
                total
                    .saturating_add(
                        slice
                            .parts
                            .capacity()
                            .saturating_mul(size_of::<infinidysk_core::FilePart>()),
                    )
                    .saturating_add(slice.parts.iter().fold(0usize, |part_total, part| {
                        part_total.saturating_add(segments_heap_bytes(
                            &part.segments,
                            part.proof.as_ref(),
                        ))
                    }))
            })),
    }
}

/// The storage deferral `error` carries: a [`Blocked`] signal, or a repair read that
/// storage could not serve, at any depth of the chain.
pub(super) fn blocked(error: &anyhow::Error) -> Option<Blocked> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<Blocked>()
            .copied()
            .or_else(|| cause.is::<Shortfall>().then_some(Blocked::Uploads))
            .or_else(|| {
                matches!(
                    cause.downcast_ref::<infinidysk_nntp::Error>(),
                    Some(infinidysk_nntp::Error::RepairUnavailable)
                )
                .then_some(Blocked::Storage)
            })
    })
}

fn classify(error: repair::Error) -> anyhow::Error {
    match error {
        repair::Error::Archive(_) => Blocked::Storage.into(),
        repair::Error::Source(_)
        | repair::Error::Changed(_)
        | repair::Error::Lost(_)
        | repair::Error::Worker(_)
        | repair::Error::Cancelled => anyhow::Error::new(error),
        error => unavailable(error.to_string()).into(),
    }
}

#[cfg(test)]
mod tests {
    use sqlx::Connection as _;
    use tokio::sync::watch;

    use super::*;
    use crate::repair::{install, tests::Fixture};

    /// Health policy §7.2 and restart behaviour §2: found damage queues a repair only while
    /// the check may still run.
    #[tokio::test]
    async fn a_stop_during_the_progress_save_prevents_the_repair_handoff() {
        for stopping in [true, false] {
            tokio::time::timeout(Duration::from_secs(30), damaged_check(stopping))
                .await
                .expect("the check settles");
        }
    }

    async fn damaged_check(stopping: bool) {
        let fixture = Fixture::seed(true).await;
        let db = &fixture.db;
        let client = Arc::new(Client::new([]));
        let repairs = install(&client, db.clone(), fixture.root.join("repairs"));
        let (_arr, arr) = watch::channel(vec![]);
        let (_settings, settings) = watch::channel(infinidysk_health::Settings::default());
        let health = infinidysk_health::Health::new(db.clone(), client, arr, settings).unwrap();
        let item = db.item_by_path("/content/source.bin").await.unwrap();
        let now = now_ms();
        db.request_par2_scan(item.unwrap().id, now, now, true)
            .await
            .unwrap()
            .unwrap();
        let job = db.claim_par2_lane(now, true, true).await.unwrap().unwrap();

        // Reads continue, but the progress save waits for this lock.
        let url = crate::app::sqlite_url(&fixture.root.join("data.sqlite"));
        let mut writer = sqlx::SqliteConnection::connect(&url).await.unwrap();
        let lock = writer.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let (stop, progress) = (CancellationToken::new(), Progress::default());
        let mut check = std::pin::pin!(repairs.check(&health, &job, &stop, &progress));
        std::future::poll_fn(|cx| {
            let poll = check.as_mut().poll(cx);
            assert!(poll.is_pending(), "ended before the save: {poll:?}");
            if progress.current_phase() == "Queuing repair" {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        if stopping {
            stop.cancel();
        }
        lock.rollback().await.unwrap();
        let result = check.await;

        let jobs = db.par2_jobs().await.unwrap();
        let (checks, queued): (Vec<_>, Vec<_>) = jobs.iter().partition(|job| job.verify_only);
        let [saved] = checks[..] else {
            panic!("one check: {checks:?}");
        };
        assert_eq!(saved.id, job.id);
        assert_eq!((saved.checked_articles, saved.total_articles), (1, 1));
        if stopping {
            let error = result.unwrap_err().to_string();
            assert_eq!(error, "repair stopped before repair handoff");
            // The caller settles the claim.
            assert_eq!((saved.state, saved.outcome), (1, 0));
            assert!(queued.is_empty(), "{queued:?}");
        } else {
            assert_eq!(result.unwrap(), Outcome::Escalated);
            assert_eq!((saved.state, saved.outcome), (5, DAMAGED));
            let [repair] = queued[..] else {
                panic!("one repair: {queued:?}");
            };
            assert_ne!(repair.id, job.id);
            assert_eq!(repair.state, 0);
            assert_eq!(
                (repair.nzb_blob, repair.generation, repair.scan_at),
                (job.nzb_blob, job.generation, job.scan_at)
            );
        }
        writer.close().await.unwrap();
        fixture.close().await;
    }
}
