//! Health monitoring and repair as specified in `infinidysk-lab:docs/health-policy.md`: check
//! stored files on an age-based schedule, confirm misses twice, and get broken files replaced
//! through the Arr that imported them.

mod availability;
mod check;
mod structure;

pub use availability::{Availability, AvailabilityOptions, AvailabilityProgress, Evidence};

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use infinidysk_arr as arr;
use infinidysk_core::{BlobId, FileMeta, ItemId, JobId, blob, media};
use infinidysk_db::{
    Blocklisted, CheckVerdict, Db, Defect, Finish, FirstCheck, HealthCheck, HealthResult,
    HealthState, HealthStatus, Item, MediaProbe, ProbeAttempt, ProbeOutcome, Recheck, Repair,
    Structural, now_ms,
    replacements::{Admission, REPLACEMENT_LIMIT, REPLACEMENT_WINDOW_MS},
};
use infinidysk_nntp::{Articles, Client};
use tokio::sync::{Notify, OwnedRwLockReadGuard, watch};

use check::Outcome;
pub use infinidysk_arr::{Arr, Profile};
use structure::Verdict;

/// Lets the mount and the first streams settle before checks compete for connections.
const STARTUP_DELAY: Duration = Duration::from_secs(20);
const IDLE_POLL: Duration = Duration::from_secs(60);
const MINUTE_MS: i64 = 60 * 1000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;
const SUSPECT_RECHECK_MS: i64 = 15 * MINUTE_MS;
const INCONCLUSIVE_RECHECK_MS: i64 = 30 * MINUTE_MS;
const CADENCE_CAP_MS: i64 = 90 * DAY_MS;
/// Consecutive inconclusive checks of one file before a warning.
const INCONCLUSIVE_WARN: u32 = 3;
/// Probes in flight per file.
const CONCURRENCY_IDLE: usize = 16;
const CONCURRENCY_STREAMING: usize = 4;
const ARR_WAIT: Duration = Duration::from_secs(120);
const HIDDEN_WAIT_MS: i64 = DAY_MS;
/// Slack for the Arr's clock when telling grabs made after a replacement request.
const GRAB_SLACK_MS: i64 = 10 * MINUTE_MS;
const ARR_RETRY_MS: i64 = HOUR_MS;
/// Retry delay for a repair held back by the shared search limit.
const SEARCH_WAIT_MS: i64 = infinidysk_db::SEARCH_WINDOW_MS;
const REPAIR_BUDGET: i16 = 3;
const REJECT_FOR_MS: i64 = 14 * DAY_MS;
const REJECT_IDS: usize = 200;
/// Identical `action_needed` results before checks go weekly.
const ACTION_NEEDED_SETTLE: i64 = 3;
const RETENTION_MS: i64 = 30 * DAY_MS;
/// Tries at recording playback's holes while other writes of the same metadata win.
const REPORT_ATTEMPTS: u32 = 4;
/// Config key set once every enabled Arr was reconciled, so its owner backfill and link
/// adoption ran.
pub const BACKFILLED_KEY: &str = "reconcile.linked_at";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("health storage failed")]
    Db(#[from] infinidysk_db::Error),
    #[error("stored metadata is unreadable")]
    Meta(#[from] infinidysk_core::blob::Error),
    #[error("HTTP client setup failed")]
    Http(#[from] reqwest::Error),
    #[error("verification worker failed")]
    VerificationTask(#[from] tokio::task::JoinError),
}

/// The user-settable choices of §10.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent user toggles, mirrored from settings"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Run routine checks; rechecks and repairs run regardless.
    pub enabled: bool,
    /// Share of segments a check probes, 1 to 100.
    pub sample_percent: u8,
    pub auto_repair: bool,
    pub degraded_tolerance: bool,
    pub unowned_action: UnownedAction,
    /// Analyze good files' media automatically once.
    pub media_probe: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            sample_percent: media::SAMPLE_PERCENT,
            auto_repair: true,
            degraded_tolerance: true,
            unowned_action: UnownedAction::Delete,
            media_probe: true,
        }
    }
}

/// What happens to a broken file no Arr imported.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnownedAction {
    #[default]
    Delete,
    ActionNeeded,
}

type Gate = Box<dyn Fn() -> bool + Send + Sync>;
/// The write permit of one health step; `None` while it waits on an Arr or a provider.
type Writing = Option<OwnedRwLockReadGuard<()>>;

/// What one media analysis of a file found.
#[derive(Debug)]
pub enum Analysis {
    /// Metadata JSON, carrying its own schema version.
    Discovered(String),
    NoStreams,
    /// The analyzer does not read this container; why.
    Unsupported(String),
    /// The attempt proved nothing; why.
    Inconclusive(String),
    /// Foreground work started; the request stays pending.
    Preempted,
}

/// Analyzes one file's media (§5.7).
pub type Analyzer = Arc<dyn Fn(Item) -> BoxFuture<'static, Analysis> + Send + Sync>;

pub struct Health {
    db: Db,
    client: Arc<Client>,
    arr: watch::Receiver<Vec<Arr>>,
    settings: watch::Receiver<Settings>,
    importing: Gate,
    streaming: Arc<dyn Fn() -> bool + Send + Sync>,
    in_use: Box<dyn Fn(ItemId) -> bool + Send + Sync>,
    analyzer: Option<Analyzer>,
    http: reqwest::Client,
    arr_wait: Duration,
    counters: [AtomicU64; 4],
    inconclusive: Mutex<HashMap<ItemId, u32>>,
    wake: Notify,
    par2: bool,
}

/// Checks since start, by result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Healthy or degraded.
    pub healthy: u64,
    pub unhealthy: u64,
    /// A provider failed, so the check proved nothing.
    pub inconclusive: u64,
    /// Replacements requested from an Arr.
    pub repaired: u64,
}

const HEALTHY: usize = 0;
const UNHEALTHY: usize = 1;
const INCONCLUSIVE: usize = 2;
const REPAIRED: usize = 3;

/// Who can replace a broken file.
enum Lookup {
    Found {
        arr: Arr,
        owner: Box<arr::Owner>,
        /// The download it came from, when known.
        job: Option<JobId>,
        job_name: String,
    },
    /// No Arr imported it; the reason why.
    Unowned(String),
    /// An Arr owns it but cannot be asked for a replacement; the reason why.
    Unrepairable(String),
    /// An Arr failed; `transient` when retrying later may work.
    Failed { message: String, transient: bool },
}

impl Health {
    /// `arr` carries the enabled Arr instances and `settings` the §10 choices; both follow
    /// settings edits.
    pub fn new(
        db: Db,
        client: Arc<Client>,
        arr: watch::Receiver<Vec<Arr>>,
        settings: watch::Receiver<Settings>,
    ) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            db,
            client,
            arr,
            settings,
            importing: Box::new(|| false),
            streaming: Arc::new(|| false),
            in_use: Box::new(|_| false),
            analyzer: None,
            http,
            arr_wait: ARR_WAIT,
            counters: Default::default(),
            inconclusive: Mutex::default(),
            wake: Notify::new(),
            par2: false,
        })
    }

    /// Pauses health work while `importing` and lowers probe concurrency while
    /// `streaming`.
    #[must_use]
    pub fn with_gates(
        mut self,
        importing: impl Fn() -> bool + Send + Sync + 'static,
        streaming: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.importing = Box::new(importing);
        self.streaming = Arc::new(streaming);
        self
    }

    pub fn playback_active(&self) -> bool {
        (self.streaming)()
    }

    /// Holds back the repair of a file while `in_use` says it is open.
    #[must_use]
    pub fn with_in_use(mut self, in_use: impl Fn(ItemId) -> bool + Send + Sync + 'static) -> Self {
        self.in_use = Box::new(in_use);
        self
    }

    /// Try PAR2 for degraded files and when Arr cannot replace a broken file or has exhausted its attempts.
    #[must_use]
    pub const fn with_par2(mut self) -> Self {
        self.par2 = true;
        self
    }

    /// How long an Arr gets to queue a replacement on its own after a blocklist.
    #[must_use]
    pub const fn with_arr_wait(mut self, wait: Duration) -> Self {
        self.arr_wait = wait;
        self
    }

    /// Runs pending media analyses with `analyzer` while nothing is importing or
    /// streaming.
    #[must_use]
    pub fn with_analyzer(mut self, analyzer: Analyzer) -> Self {
        self.analyzer = Some(analyzer);
        self
    }

    /// Whether media analysis is available.
    pub const fn analyzes(&self) -> bool {
        self.analyzer.is_some()
    }

    pub fn stats(&self) -> Stats {
        let get = |i: usize| self.counters[i].load(Ordering::Relaxed);
        Stats {
            healthy: get(HEALTHY),
            unhealthy: get(UNHEALTHY),
            inconclusive: get(INCONCLUSIVE),
            repaired: get(REPAIRED),
        }
    }

    fn count(&self, counter: usize) {
        self.counters[counter].fetch_add(1, Ordering::Relaxed);
    }

    /// Awaits Arr or provider `work` with the step's write permit released, so a database
    /// compaction need not wait for it, then takes the permit back for the writes after.
    async fn released<T>(&self, writing: &mut Writing, work: impl Future<Output = T>) -> T {
        *writing = None;
        let output = work.await;
        *writing = Some(self.db.write_permit().await);
        output
    }

    pub async fn run(&self) {
        tokio::time::sleep(STARTUP_DELAY).await;
        // Checked every turn, so a steady stream of due work cannot hold it off.
        let mut reconcile_at = tokio::time::Instant::now();
        loop {
            if tokio::time::Instant::now() >= reconcile_at {
                self.forget_deleted().await;
                reconcile_at = tokio::time::Instant::now() + IDLE_POLL;
            }
            match self.step().await {
                Ok(true) => {}
                Ok(false) => {
                    self.housekeep().await;
                    let woken = self.wake.notified();
                    let _ = tokio::time::timeout(IDLE_POLL, woken).await;
                }
                Err(error) => {
                    tracing::warn!(reason = %error, "health work failed");
                    tokio::time::sleep(IDLE_POLL).await;
                }
            }
        }
    }

    /// Drops the inconclusive streaks of items deleted since they were recorded. Item ids
    /// are never reused, so a missing item is gone for good.
    async fn forget_deleted(&self) {
        let ids: Vec<ItemId> = self
            .inconclusive
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect();
        let mut gone = Vec::new();
        for id in ids {
            match self.db.item(id).await {
                Ok(Some(_)) => {}
                Ok(None) => gone.push(id),
                Err(error) => {
                    tracing::warn!(reason = %error, "could not check health bookkeeping against the library");
                    return;
                }
            }
        }
        if gone.is_empty() {
            return;
        }
        let mut inconclusive = self
            .inconclusive
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for id in &gone {
            inconclusive.remove(id);
        }
    }

    async fn housekeep(&self) {
        let _writing = self.db.write_permit().await;
        let now = now_ms();
        if let Err(error) = self.db.prune_health_checks(now - RETENTION_MS).await {
            tracing::warn!(reason = %error, "could not prune health check results");
        }
        if let Err(error) = self.db.prune_rejected_releases(now).await {
            tracing::warn!(reason = %error, "could not prune rejected releases");
        }
        let kept = RETENTION_MS.max(REPLACEMENT_WINDOW_MS);
        if let Err(error) = self.db.prune_replacements(now - kept).await {
            tracing::warn!(reason = %error, "could not prune replacement attempts");
        }
    }

    /// Does the most urgent due piece of health work; `false` when none is due or an
    /// import is running, which gets the connections first.
    pub async fn step(&self) -> Result<bool, Error> {
        if (self.importing)() {
            return Ok(false);
        }
        let mut writing = Some(self.db.write_permit().await);
        if let Some(analyzer) = &self.analyzer
            && !(self.streaming)()
            && let Some((item, requested)) = self.db.next_media_probe().await?
        {
            self.analyze(analyzer, item, requested, &mut writing)
                .await?;
            return Ok(true);
        }
        let settings = *self.settings.borrow();
        let Some((item, status)) = self
            .db
            .due_health_work(now_ms(), settings.enabled, 1)
            .await?
            .pop()
        else {
            return Ok(false);
        };
        let request = status.repair_request;
        let work = async {
            match status.state {
                HealthState::Repairing => self.repair(&item, status, &settings, &mut writing).await,
                HealthState::Hidden => self.reconcile(&item, status, &settings, &mut writing).await,
                _ if !media::is_checkable(&item.name) => {
                    let ignored = HealthStatus {
                        state: HealthState::Ignored,
                        next_check: None,
                        ..status
                    };
                    // Not written when the user asked for a repair meanwhile; it runs next.
                    self.db
                        .set_health(item.id, &ignored, status.recheck)
                        .await?;
                    Ok(())
                }
                _ => self.check(&item, status, &settings, &mut writing).await,
            }
        };
        // One file's failure must not keep it first in line and starve the rest.
        let reason = match AssertUnwindSafe(work).catch_unwind().await {
            Ok(Ok(())) => return Ok(true),
            Ok(Err(error)) => {
                std::iter::successors(Some(&error as &dyn std::error::Error), |e| e.source())
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(": ")
            }
            Err(panic) => panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_owned()),
        };
        tracing::warn!(item = %item.id, path = %item.path, reason = %reason, "health work on a file failed; retrying in an hour");
        // A panic during network work leaves `writing` released.
        drop(writing);
        let _writing = self.db.write_permit().await;
        // A repair the user asked for since the step read the file stays due.
        self.db
            .postpone_health(item.id, now_ms() + HOUR_MS, request)
            .await?;
        Ok(true)
    }

    /// The next `limit` files with health work, in the order [`Self::step`] takes them.
    pub async fn schedule(
        &self,
        limit: i64,
    ) -> Result<Vec<(Item, HealthStatus)>, infinidysk_db::Error> {
        let routine = self.settings.borrow().enabled;
        self.db.health_schedule(now_ms(), routine, limit).await
    }

    /// Asks for a check of `id` soon; an `action_needed` file starts over as unchecked.
    /// `false` if there is no such file.
    pub async fn request_check(&self, id: ItemId) -> Result<bool, Error> {
        let Some((_, mut status)) = self.db.health(id).await? else {
            return Ok(false);
        };
        if status.state == HealthState::ActionNeeded {
            status.state = HealthState::Unchecked;
            status.repair_attempts = 0;
            self.db.set_health(id, &status, Recheck::None).await?;
        }
        self.db.request_recheck(id, Recheck::User).await?;
        self.wake.notify_one();
        Ok(true)
    }

    /// Starts a repair of `id` now, whatever its checks found. It may ask the Arr for one
    /// replacement past the per-media limit (§7.4); the file's repair budget still
    /// applies. `false` if there is no such file.
    pub async fn request_repair(&self, id: ItemId) -> Result<bool, Error> {
        let found = self.db.request_repair(id, now_ms()).await?;
        if found {
            self.wake.notify_one();
        }
        Ok(found)
    }

    /// Asks for a media analysis of `id` soon. `false` if there is no such file.
    pub async fn request_analysis(&self, id: ItemId) -> Result<bool, Error> {
        let accepted = self.db.request_media_probe(id, now_ms()).await?;
        if accepted {
            self.wake.notify_one();
        }
        Ok(accepted)
    }

    async fn analyze(
        &self,
        analyzer: &Analyzer,
        item: Item,
        requested: i64,
        writing: &mut Writing,
    ) -> Result<(), Error> {
        let (id, path) = (item.id, item.path.clone());
        let (outcome, reason, info) = match self.released(writing, analyzer(item)).await {
            Analysis::Preempted => {
                tracing::debug!(path = %path, "media analysis yielded to foreground work");
                return Ok(());
            }
            Analysis::Discovered(info) => (ProbeOutcome::Discovered, None, Some(info)),
            Analysis::NoStreams => (
                ProbeOutcome::NoStreams,
                Some("no audio or video stream".to_owned()),
                None,
            ),
            Analysis::Unsupported(reason) => (ProbeOutcome::Unsupported, Some(reason), None),
            Analysis::Inconclusive(reason) => {
                tracing::debug!(path = %path, reason = %reason, "media analysis inconclusive");
                (ProbeOutcome::Inconclusive, Some(reason), None)
            }
        };
        let attempt = ProbeAttempt {
            at: now_ms(),
            outcome,
            reason: reason.as_deref(),
            info: info.as_deref(),
        };
        Ok(self.db.finish_media_probe(id, requested, &attempt).await?)
    }

    /// Records segments playback found `missing` or `corrupt` (flat indices across parts)
    /// as the first confirmed miss of `id`, and checks it next.
    ///
    /// The holes are merged into the metadata and never replace a newer write of it. If
    /// other writes win every attempt, the miss still counts without them: the check may
    /// then not probe those segments, and the next playback reports them again.
    pub async fn report(
        &self,
        id: ItemId,
        missing: &[usize],
        corrupt: &[usize],
    ) -> Result<(), Error> {
        let Some((item, _)) = self.db.health(id).await? else {
            return Ok(());
        };
        let read = self.meta_generation(&item).await?;
        if !self.save_holes(&item, read, missing, corrupt).await? {
            // ponytail: after REPORT_ATTEMPTS lost writes the holes are dropped and the item
            // is still marked suspect. Upgrade: retry later from a fresh read, or keep holes
            // outside the metadata blob so they need no generation-checked write.
            tracing::warn!(item = %item.id, path = %item.path, reason = "its stored metadata kept changing", "could not record the segments playback found damaged");
        }
        // Read after the holes are saved, which a check may have delayed.
        let Some((_, mut status)) = self.db.health(id).await? else {
            return Ok(());
        };
        if matches!(
            status.state,
            HealthState::Unchecked | HealthState::Healthy | HealthState::Degraded
        ) {
            status.state = HealthState::Suspect;
            status.suspect_since = Some(now_ms());
            self.db.set_health(id, &status, Recheck::None).await?;
        }
        if status.state == HealthState::Suspect {
            // A file suspect only for its container now has its first article miss.
            let probe = self.db.media_probe(id).await?;
            if probe.structural_hold {
                self.db
                    .set_structural(id, probe.defect.as_ref(), false)
                    .await?;
                status.suspect_since = Some(now_ms());
                self.db.set_health(id, &status, Recheck::None).await?;
            }
            self.db.request_recheck(id, Recheck::Playback).await?;
            self.wake.notify_one();
        }
        Ok(())
    }

    /// Adds holes to the metadata `read` from `item`, writing only over the bytes they
    /// were added to and reading again when another write got there first. `false` when
    /// every attempt lost.
    async fn save_holes(
        &self,
        item: &Item,
        mut read: Option<(BlobId, i64, FileMeta)>,
        missing: &[usize],
        corrupt: &[usize],
    ) -> Result<bool, Error> {
        for attempt in 1..=REPORT_ATTEMPTS {
            let Some((blob_id, generation, mut meta)) = read else {
                return Ok(true);
            };
            if !check::mark(&mut meta, missing, corrupt)
                || self
                    .db
                    .update_blob_if(blob_id, generation, &blob::encode_meta(&meta)?)
                    .await?
            {
                return Ok(true);
            }
            // A failed read after the last lost write must not skip the caller's fallback.
            if attempt == REPORT_ATTEMPTS {
                break;
            }
            read = self.meta_generation(item).await?;
        }
        Ok(false)
    }

    async fn check(
        &self,
        item: &Item,
        status: HealthStatus,
        settings: &Settings,
        writing: &mut Writing,
    ) -> Result<(), Error> {
        let Some((blob_id, generation, mut meta)) = self.meta_generation(item).await? else {
            tracing::warn!(item = %item.id, path = %item.path, reason = "its stored metadata is gone", "cannot check a file; retrying tomorrow");
            self.db
                .postpone_health(item.id, now_ms() + DAY_MS, status.repair_request)
                .await?;
            return Ok(());
        };
        let opts = check::Options {
            percent: settings.sample_percent,
            tolerant: settings.degraded_tolerance,
            concurrency: if (self.streaming)() {
                CONCURRENCY_STREAMING
            } else {
                CONCURRENCY_IDLE
            },
            proven: false,
        };
        let repair_epoch = self.db.repair_epoch();
        // Replaced metadata is stale work: the pending recheck stays for the next step.
        let Some(source) = self.omitted_source(item, blob_id, &meta).await? else {
            return Ok(());
        };
        let original = source.map(|source| (source, meta.clone()));
        let client = check::Direct {
            client: &self.client,
            source,
            meter: None,
        };
        let started = now_ms();
        let (outcome, changed, head) = self
            .released(writing, check::run(&client, &mut meta, &item.name, &opts))
            .await;
        // Only this item's metadata and published repairs change what the check read.
        // Without PAR2 nothing publishes, and the hole write below stays conditional.
        if self.par2
            && (self.db.item_meta_generation(item.id).await? != Some((blob_id, generation))
                || self.db.repair_epoch() != repair_epoch)
        {
            return Ok(());
        }
        if let Some((source, original)) = original {
            let current = self.meta(item).await?;
            if current
                .as_ref()
                .is_none_or(|(id, meta)| *id != blob_id || *meta != original)
                || self.omitted_source(item, blob_id, &original).await? != Some(Some(source))
            {
                return Ok(());
            }
        }
        // The check's own hole write is part of its observation; any other write is not.
        // It applies only to the bytes this check read, so a newer write is left in place
        // and the next step checks again.
        let generation = if changed {
            if !self
                .db
                .update_blob_if(blob_id, generation, &blob::encode_meta(&meta)?)
                .await?
            {
                return Ok(());
            }
            generation + 1
        } else {
            generation
        };
        let probe = self.db.media_probe(item.id).await?;
        let mut pending = Recheck::None;
        // The conclusive result, kept and reported to the files this one replaced in the
        // step's write.
        let mut kept = None;
        let mut passed = false;
        let mut history = None;
        // The container evidence the step leaves, written with its state.
        let mut structural = None;
        let now = now_ms();
        let mut next = HealthStatus {
            last_check: Some(now),
            ..status
        };
        let streak = {
            let mut map = self
                .inconclusive
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if matches!(outcome, Outcome::Inconclusive(_)) {
                let n = map.entry(item.id).or_default();
                *n += 1;
                *n
            } else {
                map.remove(&item.id);
                0
            }
        };
        match outcome {
            Outcome::Inconclusive(error) => {
                self.count(INCONCLUSIVE);
                if streak == INCONCLUSIVE_WARN {
                    tracing::warn!(path = %item.path, reason = %error, "cannot confirm file availability; retrying every 30 minutes");
                } else {
                    tracing::debug!(path = %item.path, reason = %error, "health check inconclusive");
                }
                next.next_check = Some(now + INCONCLUSIVE_RECHECK_MS);
                // A request stays until a check answers it, even with routine checks off.
                if status.recheck != Recheck::None {
                    pending = Recheck::Deferred;
                }
            }
            Outcome::Missing(message) => {
                self.count(UNHEALTHY);
                // The second miss counts only 15 minutes after the first; `None` predates
                // the record and is old enough.
                let confirm_at = status.suspect_since.unwrap_or(0) + SUSPECT_RECHECK_MS;
                let message = match status.state {
                    HealthState::ActionNeeded => {
                        next.next_check = Some(now + self.action_needed_interval(item).await?);
                        Some(message)
                    }
                    HealthState::Suspect if !probe.structural_hold && now < confirm_at => {
                        tracing::debug!(path = %item.path, "miss confirmed too soon after the first; confirming again later");
                        next.next_check = Some(confirm_at);
                        None
                    }
                    HealthState::Suspect if !probe.structural_hold => {
                        kept = Some(HealthResult::Missing);
                        next.state = HealthState::Repairing;
                        next.next_check = Some(now);
                        Some(format!("{message}; confirmed, repairing"))
                    }
                    _ => {
                        if probe.structural_hold {
                            structural = Some(Structural {
                                defect: probe.defect,
                                hold: false,
                            });
                        }
                        tracing::warn!(path = %item.path, reason = %message, "file has missing articles; re-checking in 15 minutes");
                        next.state = HealthState::Suspect;
                        next.suspect_since = Some(now);
                        next.next_check = Some(now + SUSPECT_RECHECK_MS);
                        Some(format!("{message}; re-checking in 15 minutes"))
                    }
                };
                // Written with the state, so a superseded step publishes no message.
                history =
                    message.map(|m| history_row(item, HealthResult::Missing, Repair::None, &m));
            }
            Outcome::Healthy | Outcome::Degraded(_) => {
                let found = self
                    .released(writing, structure::walk(&client, &meta, &item.name, head))
                    .await;
                if self.par2
                    && (self.db.item_meta_generation(item.id).await? != Some((blob_id, generation))
                        || self.db.repair_epoch() != repair_epoch)
                {
                    return Ok(());
                }
                let source = structure::source(&meta);
                let verdict =
                    match structure::judge(probe.defect, &found, source, now, SUSPECT_RECHECK_MS) {
                        // Repair publication forgets the defect but leaves its hold.
                        Verdict::Nothing
                            if probe.structural_hold
                                && matches!(found, structure::Structure::Sound) =>
                        {
                            Verdict::Clear
                        }
                        verdict => verdict,
                    };
                if verdict == Verdict::Clear {
                    structural = Some(Structural {
                        defect: None,
                        hold: false,
                    });
                }
                if let Some(decided) = self
                    .structural(item, status, &mut next, verdict, now)
                    .await?
                {
                    let finish = Finish {
                        check: decided.check.as_ref(),
                        verdict: decided.verdict.map(check_verdict),
                        structural: decided.structural,
                        ..Finish::default()
                    };
                    self.finish(item, &next, status.recheck, Recheck::None, finish)
                        .await?;
                    return Ok(());
                }
                self.count(HEALTHY);
                let (state, result, message) = match outcome {
                    Outcome::Degraded(m) => (HealthState::Degraded, HealthResult::Degraded, m),
                    _ => (HealthState::Healthy, HealthResult::Healthy, String::new()),
                };
                next.state = state;
                next.repair_attempts = 0;
                next.next_check = Some(cadence(item.release_date.unwrap_or(item.created_at), now));
                // Pending work absorbs new damage. A job that found the release whole or
                // repaired it before this check began cannot have covered what it found.
                if state == HealthState::Degraded && self.par2 && settings.auto_repair {
                    let owner = infinidysk_db::repair::Owner::Item(item.id);
                    let requested = match self.db.par2_result(owner, false).await? {
                        Some(job) if matches!(job.state, 2 | 3) && job.updated_at < started => {
                            self.db.retry_par2(job.claim(), now).await.map(drop)
                        }
                        Some(_) => Ok(()),
                        None => self.db.request_par2(owner, false, now).await.map(drop),
                    };
                    match requested {
                        Ok(()) => {}
                        Err(infinidysk_db::Error::RepairQueueFull) => {
                            next.next_check = Some(now + MINUTE_MS);
                            pending = Recheck::Deferred;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                history = Some(history_row(item, result, Repair::None, &message));
                kept = Some(result);
                passed = true;
                if settings.media_probe
                    && self.analyzer.is_some()
                    && media::is_analyzable(&item.name)
                    && wants_analysis(&probe)
                {
                    self.db.request_media_probe(item.id, now).await?;
                }
            }
        }
        // A file that passes needs no repair, so the repair it had (none was asked for
        // since this check read the file) has ended.
        let finish = Finish {
            check: history.as_ref(),
            ends_repair: passed,
            verdict: kept.map(check_verdict),
            replaced: None,
            structural,
        };
        self.finish(item, &next, status.recheck, pending, finish)
            .await?;
        Ok(())
    }

    /// Stores a step's result `next` with what `finish` names unless the user asked for a
    /// repair since the step read the file; see [`Db::finish_health`]. `false` when they
    /// did, and the requested repair runs instead. A verdict kept with it is reported to
    /// the files this one replaced in the same write. A successor linked after this reads
    /// the kept verdict in [`replacement_imported`].
    async fn finish(
        &self,
        item: &Item,
        next: &HealthStatus,
        handled: Recheck,
        pending: Recheck,
        finish: Finish<'_>,
    ) -> Result<bool, Error> {
        let written = self
            .db
            .finish_health(item.id, next, handled, pending, finish)
            .await?;
        if !written {
            tracing::debug!(path = %item.path, "a repair was requested during the step; it runs next");
        }
        Ok(written)
    }

    /// Applies container evidence to a file whose articles are fine; `Some` when the
    /// evidence decided `next`, with what to write with it. A cleared defect decides
    /// nothing; the caller writes it with the state. A confirmed defect is a conclusive
    /// result in every state, also in `action_needed`, where it changes neither the state
    /// nor its cadence.
    async fn structural(
        &self,
        item: &Item,
        status: HealthStatus,
        next: &mut HealthStatus,
        verdict: Verdict,
        now: i64,
    ) -> Result<Option<Decided>, Error> {
        let defect = match verdict {
            Verdict::Nothing | Verdict::Clear => return Ok(None),
            Verdict::Keep(_) => {
                self.count(INCONCLUSIVE);
                next.next_check = Some(now + INCONCLUSIVE_RECHECK_MS);
                return Ok(Some(Decided::default()));
            }
            Verdict::First(d) | Verdict::Wait(d) | Verdict::Confirm(d) => d,
        };
        self.count(UNHEALTHY);
        let message = broken(&defect);
        let mut decided = Decided::default();
        if matches!(verdict, Verdict::Confirm(_)) {
            decided.verdict = Some(HealthResult::Damaged);
        }
        let (hold, message) = match (status.state, &verdict) {
            (HealthState::ActionNeeded, _) => {
                next.next_check = Some(now + self.action_needed_interval(item).await?);
                (false, Some(message))
            }
            (_, Verdict::Confirm(_)) => {
                next.state = HealthState::Repairing;
                next.next_check = Some(now);
                (false, Some(format!("{message}; confirmed, repairing")))
            }
            _ => {
                next.state = HealthState::Suspect;
                next.next_check = Some(defect.seen_at + SUSPECT_RECHECK_MS);
                let first = matches!(verdict, Verdict::First(_));
                if first {
                    tracing::warn!(path = %item.path, reason = %message, "file has a broken container; re-checking in 15 minutes");
                }
                (
                    true,
                    first.then(|| format!("{message}; re-checking in 15 minutes")),
                )
            }
        };
        decided.structural = Some(Structural {
            defect: Some(defect),
            hold,
        });
        decided.check = message.map(|m| history_row(item, HealthResult::Damaged, Repair::None, &m));
        Ok(Some(decided))
    }

    /// Daily, weekly once the last few results were identical.
    async fn action_needed_interval(&self, item: &Item) -> Result<i64, Error> {
        let recent = self.db.item_checks(item.id, ACTION_NEEDED_SETTLE).await?;
        let settled = i64::try_from(recent.len()) == Ok(ACTION_NEEDED_SETTLE)
            && recent
                .windows(2)
                .all(|w| (w[0].result, &w[0].message) == (w[1].result, &w[1].message));
        Ok(if settled { 7 * DAY_MS } else { DAY_MS })
    }

    /// One step of §7.1 for a `repairing` file. `status` may be older than a reset of the
    /// file, so its blocklist marker is never written back; see [`Db::set_blocklisted`].
    async fn repair(
        &self,
        item: &Item,
        status: HealthStatus,
        settings: &Settings,
        writing: &mut Writing,
    ) -> Result<(), Error> {
        if !settings.auto_repair {
            return self.give_up(item, status, "automatic repair is off").await;
        }
        if !self.par2 && status.repair_attempts >= REPAIR_BUDGET {
            let reason = "repeated replacements brought no working copy";
            return self.give_up(item, status, reason).await;
        }
        let now = now_ms();
        if (self.in_use)(item.id) {
            tracing::debug!(path = %item.path, "file is open; repair waits");
            let next = HealthStatus {
                next_check: Some(now + SUSPECT_RECHECK_MS),
                ..status
            };
            self.wait(item, &next, status.recheck).await?;
            return Ok(());
        }
        if self.db.item_remap_pending(item.id).await? {
            let reason = "its Arr is rescanning a converted library file";
            return self.retry(item, status, reason, true).await;
        }
        let lookup = if status.repair_attempts >= REPAIR_BUDGET {
            Lookup::Unrepairable("repeated replacements brought no working copy".to_owned())
        } else {
            self.released(writing, self.owner(item)).await?
        };
        if self.par2 && matches!(lookup, Lookup::Unowned(_) | Lookup::Unrepairable(_)) {
            let owner = infinidysk_db::repair::Owner::Item(item.id);
            let result = self.db.par2_result(owner, false).await?;
            let pending = match result {
                Some(job) if job.pending() => true,
                Some(job)
                    if matches!(job.state, 2 | 3 | 5 | 6)
                        && status.last_check.unwrap_or(0) <= job.updated_at =>
                {
                    let next = HealthStatus {
                        state: HealthState::Unchecked,
                        next_check: Some(now),
                        ..status
                    };
                    let finish = Finish::default();
                    self.finish(item, &next, status.recheck, Recheck::User, finish)
                        .await?;
                    return Ok(());
                }
                // A loss confirmed after a success is new damage; failures and cancels stand.
                Some(job) if matches!(job.state, 2 | 3) => {
                    match self.db.retry_par2(job.claim(), now).await {
                        Ok(_) | Err(infinidysk_db::Error::RepairQueueFull) => true,
                        Err(error) => return Err(error.into()),
                    }
                }
                Some(_) => false,
                None => match self.db.request_par2(owner, false, now).await {
                    Ok(job) => job.is_some(),
                    Err(infinidysk_db::Error::RepairQueueFull) => true,
                    Err(error) => return Err(error.into()),
                },
            };
            if pending {
                let next = HealthStatus {
                    next_check: Some(now + MINUTE_MS),
                    ..status
                };
                self.wait(item, &next, status.recheck).await?;
                return Ok(());
            }
        }
        let (arr, owner, job, job_name) = match lookup {
            Lookup::Found {
                arr,
                owner,
                job,
                job_name,
            } => (arr, owner, job, job_name),
            Lookup::Unowned(reason) => {
                return match settings.unowned_action {
                    UnownedAction::Delete => {
                        tracing::warn!(path = %item.path, reason = %reason, "deleted a broken file no Arr can replace");
                        self.record(
                            item,
                            HealthResult::Missing,
                            Repair::Deleted,
                            &format!("{reason}; deleted"),
                        )
                        .await?;
                        Ok(self.db.delete_item(item.id).await?)
                    }
                    UnownedAction::ActionNeeded => self.give_up(item, status, &reason).await,
                };
            }
            Lookup::Unrepairable(reason) => {
                return self.give_up(item, status, &reason).await;
            }
            Lookup::Failed { message, transient } => {
                return self.retry(item, status, &message, transient).await;
            }
        };
        let (kind, ids) = owner.searches();
        let job_id = job.map(|j| j.to_string());
        let resume = status
            .blocklisted
            .and_then(|b| (b.arr == arr.id).then_some(b.since));
        // A file the Arr already replaced asks for nothing and counts against no limit.
        if owner.replaced() {
            // An unread history leaves the attempt waiting; the hourly look reads it again.
            let attempt = self
                .end_grab_wait(item, &arr, &owner, writing)
                .await?
                .linked();
            self.hide(item, status, &arr, &job_name, attempt, now)
                .await?;
            return match attempt {
                Some(attempt) => self.report_linked(attempt).await,
                None => Ok(()),
            };
        }
        // A fallback whose search may not have reached the Arr is finished on the attempt
        // that paid for it; it is not a new replacement.
        if let Some(attempt) = self.db.pending_fallback(item.id, arr.id).await? {
            let finished = self
                .finish_fallback(item, &arr, &owner, job_id.as_deref(), attempt, writing)
                .await?;
            return match finished {
                Fallback::Sent(attempt) => {
                    self.hide(item, status, &arr, &job_name, Some(attempt), now_ms())
                        .await
                }
                Fallback::Capped(until) => self.give_up(item, status, &capped(until)).await,
                Fallback::SearchLimited => self.search_limited(item, &arr, status).await,
                Fallback::Failed(error) => {
                    let message = format!("{}: {error}", arr.name);
                    self.retry(item, status, &message, error.is_transient())
                        .await
                }
            };
        }
        // What the Arr already has and what a request would send are read before anything
        // is charged, so a failed read costs no slot. Neither limit keeps the file visible
        // while a replacement the Arr already has arrives (health policy §7.1 step 1).
        let checked = self
            .released(writing, async {
                let replacement = arr::Replacement::open(
                    &self.http,
                    &arr,
                    job_id.as_deref(),
                    &owner,
                    self.arr_wait,
                )
                .await?;
                let next = match replacement.underway().await? {
                    Some(underway) => Next::Underway(underway),
                    None => Next::Ask(replacement.plan(resume).await?),
                };
                Ok::<_, arr::Error>((replacement, next))
            })
            .await;
        let (replacement, plan) = match checked {
            Ok((replacement, Next::Ask(plan))) => (replacement, plan),
            Ok((_, Next::Underway(underway))) => {
                let download = match &underway {
                    arr::Underway::Queued { download } => download.as_deref(),
                    arr::Underway::Imported => None,
                };
                let attempt = self.awaiting(item, &arr, kind, ids, download, now).await?;
                self.hide(item, status, &arr, &job_name, Some(attempt), now)
                    .await?;
                return self.report_linked(attempt).await;
            }
            Err(error) => {
                let message = format!("{}: {error}", arr.name);
                return self
                    .retry(item, status, &message, error.is_transient())
                    .await;
            }
        };
        // A blocklist or delete counts against the replacement limit; either makes the Arr
        // search, so the shared search limit applies in the same decision. A resumed
        // blocklist sends nothing until its wait ends without a grab, so it is admitted
        // only then: media the file newly covers is charged only by a call that covers it.
        let attempt = if matches!(plan, arr::Plan::Resume { .. }) {
            None
        } else {
            let (now, path, id) = (now_ms(), &item.path, item.id);
            // The Arr's own search after the blocklist may grab a replacement. Until the
            // wait tells which download that is, no import links the attempt, so the
            // wait starts with the admission.
            let admission = if matches!(plan, arr::Plan::Blocklist { since: Some(_), .. }) {
                self.db
                    .begin_waiting_replacement(id, path, arr.id, kind, ids, now)
                    .await?
            } else {
                self.db
                    .begin_replacement(id, path, arr.id, kind, ids, true, now)
                    .await?
            };
            match admission {
                Admission::Allowed { attempt, .. } => Some(attempt),
                limited => return self.limited(item, status, &arr, limited).await,
            }
        };
        let mut stored = Ok(false);
        let mut admitted = Ok(None);
        let mut ended = Ok(());
        let asked: Result<Asked, arr::Error> = self
            .released(writing, async {
                let since = replacement.blocklist(plan).await?;
                if since != resume {
                    // Stored before the wait, so a restart during it does not blocklist again.
                    // The permit is held for this write only. A publish or patch eviction
                    // since `status` was read has reset the repair; the write then stores
                    // nothing, so the reset stands.
                    let marker = since.map(|since| Blocklisted { arr: arr.id, since });
                    let _writing = self.db.write_permit().await;
                    stored = self.db.set_blocklisted(item.id, marker).await;
                    if stored.is_err() {
                        // Returned below, before the result counts.
                        return Ok(Asked::Stopped);
                    }
                }
                if let Some(grabbed) = replacement.grabbed(since).await? {
                    return Ok(Asked::Grabbed(grabbed));
                }
                let attempt = if let Some(attempt) = attempt {
                    attempt
                } else {
                    // The delete is the resumed repair's first call; the permit is held for
                    // its admission only.
                    let _writing = self.db.write_permit().await;
                    let now = now_ms();
                    admitted = self
                        .db
                        .begin_replacement(item.id, &item.path, arr.id, kind, ids, true, now)
                        .await
                        .map(Some);
                    let Ok(Some(Admission::Allowed { attempt, .. })) = admitted else {
                        return Ok(Asked::Stopped);
                    };
                    attempt
                };
                if since.is_some() {
                    // The wait found no grab; only a file the delete's search brings
                    // replaces this one. The permit is held for this write only.
                    let _writing = self.db.write_permit().await;
                    ended = self.db.found_no_grab(attempt, now_ms()).await;
                    if ended.is_err() {
                        // Returned below, before the result counts.
                        return Ok(Asked::Stopped);
                    }
                }
                replacement.delete_and_search().await?;
                Ok(Asked::Deleted(attempt))
            })
            .await;
        stored?;
        let admitted = admitted?;
        ended?;
        let asked = match asked {
            Ok(asked) => asked,
            Err(error) => {
                let message = format!("{}: {error}", arr.name);
                return self
                    .retry(item, status, &message, error.is_transient())
                    .await;
            }
        };
        let now = now_ms();
        match asked {
            Asked::Grabbed(grabbed) => {
                // The Arr's own search brought a replacement, so nothing more is sent. Only
                // a file from the download it grabbed replaces this one, when that is known.
                let download = grabbed.download.as_deref();
                let attempt = match attempt {
                    Some(attempt) => {
                        self.db.await_download(attempt, download).await?;
                        attempt
                    }
                    None => self.awaiting(item, &arr, kind, ids, download, now).await?,
                };
                self.hide(item, status, &arr, &job_name, Some(attempt), now)
                    .await?;
                self.report_linked(attempt).await
            }
            Asked::Deleted(attempt) => {
                self.hide(item, status, &arr, &job_name, Some(attempt), now)
                    .await
            }
            Asked::Stopped => match admitted {
                Some(limited) => self.limited(item, status, &arr, limited).await,
                // Only a failed write stops without an admission; returned above.
                None => Ok(()),
            },
        }
    }

    /// Ends a repair step that a limit stopped: `action_needed` at the replacement limit,
    /// a wait at the search limit.
    async fn limited(
        &self,
        item: &Item,
        status: HealthStatus,
        arr: &Arr,
        admission: Admission,
    ) -> Result<(), Error> {
        match admission {
            Admission::Allowed { .. } => Ok(()),
            Admission::Capped { until } => self.give_up(item, status, &capped(until)).await,
            Admission::SearchLimited => self.search_limited(item, arr, status).await,
        }
    }

    /// The repair waits for the search limit.
    async fn search_limited(
        &self,
        item: &Item,
        arr: &Arr,
        status: HealthStatus,
    ) -> Result<(), Error> {
        tracing::info!(path = %item.path, arr = %arr.name, "search limit reached; repair waits");
        let next = HealthStatus {
            next_check: Some(now_ms() + SEARCH_WAIT_MS),
            ..status
        };
        self.wait(item, &next, status.recheck).await
    }

    /// Finishes the fallback of `attempt`, whose search may not have reached the Arr
    /// ([`infinidysk_db::Db::pending_fallback`]): deletes the file if the Arr still holds
    /// it, then searches. A search alone is not destructive, so it charges nothing and
    /// needs only the search limit; a delete needs room for media the attempt has not
    /// charged, as any continued attempt does. Every read, the session's included, is done
    /// before anything is charged, so a failed read costs no slot, and nothing is charged
    /// while the Arr already searches the media or has a replacement queued.
    async fn finish_fallback(
        &self,
        item: &Item,
        arr: &Arr,
        owner: &arr::Owner,
        job: Option<&str>,
        attempt: uuid::Uuid,
        writing: &mut Writing,
    ) -> Result<Fallback, Error> {
        let read = arr::resume_search(&self.http, arr, job, owner);
        let pending = match self.released(writing, read).await {
            Ok(Some(pending)) => pending,
            Ok(None) => {
                tracing::info!(path = %item.path, arr = %arr.name, "the Arr already searches for a fallback that had not reached it");
                return Ok(Fallback::Sent(attempt));
            }
            Err(error) => return Ok(Fallback::Failed(error)),
        };
        let (kind, ids) = owner.searches();
        let now = now_ms();
        let attempt = if owner.holds_file() {
            let (path, id) = (&item.path, item.id);
            match self
                .db
                .charge_replacement(attempt, id, path, arr.id, kind, ids, true, now)
                .await?
            {
                Admission::Allowed { attempt, .. } => attempt,
                Admission::Capped { until } => return Ok(Fallback::Capped(until)),
                Admission::SearchLimited => return Ok(Fallback::SearchLimited),
            }
        } else if self.db.reserve_searches(arr.id, kind, ids, now).await? {
            attempt
        } else {
            return Ok(Fallback::SearchLimited);
        };
        let sent = async {
            pending.delete().await?;
            pending.search().await
        };
        Ok(match self.released(writing, sent).await {
            Ok(()) => {
                tracing::info!(path = %item.path, arr = %arr.name, "finished a fallback search that had not reached the Arr");
                Fallback::Sent(attempt)
            }
            Err(error) => Fallback::Failed(error),
        })
    }

    /// The attempt that waits for the replacement Arr `arr` already has for `item`. A
    /// request this repair sent earlier may have caused it, even one whose reply was lost
    /// before its blocklist marker was stored, so the repair's unfinished attempt is
    /// finished: its charge is spent, and no later repair continues it. Media the file
    /// covers since is added uncharged, as no call covered it. Otherwise the replacement
    /// is tracked without a charge, so the file it brings still reports to `item`.
    /// Neither charges anything. `download` is the replacement's download, when known.
    #[allow(clippy::too_many_arguments)] // One decision; the arguments name what it covers.
    async fn awaiting(
        &self,
        item: &Item,
        arr: &Arr,
        kind: &str,
        ids: &[i64],
        download: Option<&str>,
        now: i64,
    ) -> Result<uuid::Uuid, Error> {
        if let Some(attempt) = self
            .db
            .resume_replacement(item.id, arr.id, kind, ids, download, now)
            .await?
        {
            return Ok(attempt);
        }
        Ok(self
            .db
            .track_replacement(item.id, &item.path, arr.id, kind, ids, download, now)
            .await?)
    }

    /// Hides `item` while `arr` brings its replacement, and finishes `attempt`, the
    /// replacement attempt that asked for it, if one did.
    ///
    /// The state is not written when the user asked for a repair since `status` was read,
    /// which the Arr calls before this can outlast: the request keeps its state and due
    /// time, and its repair runs next. That repair finds what this step left at the Arr
    /// (a queued or imported replacement, a deleted file) and goes on from there;
    /// `attempt` stays unfinished for it, as after a restart. The history row commits
    /// with the state, so it is written once, and the release is remembered once however
    /// often it is rejected ([`Db::reject_release`]).
    async fn hide(
        &self,
        item: &Item,
        status: HealthStatus,
        arr: &Arr,
        job_name: &str,
        attempt: Option<uuid::Uuid>,
        now: i64,
    ) -> Result<(), Error> {
        // The Arr was asked, so the release is refused from now on, whoever hides the file.
        self.reject(item, job_name).await?;
        let message = format!("{} is searching for a replacement", arr.name);
        let check = history_row(
            item,
            HealthResult::Missing,
            Repair::ReplacementRequested,
            &message,
        );
        let next = HealthStatus {
            state: HealthState::Hidden,
            next_check: Some(now + HOUR_MS),
            repair_attempts: status.repair_attempts + 1,
            hidden_until: Some(now + HIDDEN_WAIT_MS),
            ..status
        };
        let finish = Finish {
            check: Some(&check),
            replaced: attempt.map(|attempt| (attempt, now)),
            ..Finish::default()
        };
        if self
            .finish(item, &next, status.recheck, Recheck::None, finish)
            .await?
        {
            self.count(REPAIRED);
            tracing::info!(path = %item.path, arr = %arr.name, "replacement requested; hiding the file");
        } else {
            tracing::info!(path = %item.path, arr = %arr.name, "a repair was requested while the Arr was asked for a replacement; it runs next");
        }
        Ok(())
    }

    /// Ends the grab wait of the attempt to replace `item` through `arr`, whose owner now
    /// holds another file. A repair that stopped after its blocklist (a search that
    /// outlasted the wait, a restart) left the attempt waiting, so the import of the file
    /// the Arr holds now was recorded but not linked. The Arr's history names the download
    /// that file came from, and only a file from that download is linked. When no attempt
    /// waits, or the Arr does not name the download, no other import of the media is
    /// accepted in its place, and the outcome stays unknown. A history that could not be
    /// read leaves the attempt waiting.
    async fn end_grab_wait(
        &self,
        item: &Item,
        arr: &Arr,
        owner: &arr::Owner,
        writing: &mut Writing,
    ) -> Result<GrabWait, Error> {
        let Some(attempt) = self.db.waiting_replacement(item.id, arr.id).await? else {
            return Ok(GrabWait::Unknown);
        };
        let read = arr::current_download(&self.http, arr, owner);
        let download = match self.released(writing, read).await {
            Ok(Some(download)) => download,
            Ok(None) => {
                tracing::debug!(path = %item.path, arr = %arr.name, "the Arr does not name the download of its replacement; its health stays unknown");
                return Ok(GrabWait::Unknown);
            }
            Err(error) => {
                tracing::debug!(path = %item.path, arr = %arr.name, reason = %error, "could not read the download of the Arr's replacement");
                return Ok(GrabWait::Unread(error));
            }
        };
        self.db.await_download(attempt, Some(&download)).await?;
        Ok(GrabWait::Linked(attempt))
    }

    /// Reports the first check of the file linked as `attempt`'s successor, if one is
    /// linked and its check ran: it may have been imported before `attempt` was recorded.
    async fn report_linked(&self, attempt: uuid::Uuid) -> Result<(), Error> {
        let Some(successor) = self.db.replacement_successor(attempt).await? else {
            return Ok(());
        };
        if let Some(result) = self.db.replacement_result(successor).await?
            && let Some(file) = self.db.item(successor).await?
        {
            report_replacement(&self.db, &file, result).await?;
        }
        Ok(())
    }

    /// Reports to `item` the first check of every file linked as its successor whose
    /// outcome it has not got yet, where that check ran. Safe to repeat: each outcome is
    /// claimed once.
    async fn report_successors(&self, item: &Item) -> Result<(), Error> {
        for successor in self.db.unreported_successors(item.id).await? {
            if let Some(result) = self.db.replacement_result(successor).await?
                && let Some(file) = self.db.item(successor).await?
            {
                report_replacement(&self.db, &file, result).await?;
            }
        }
        Ok(())
    }

    /// Stores repair step result `next` without a history row, unless the user asked for
    /// a repair since the step read the file; see [`Self::finish`].
    async fn wait(&self, item: &Item, next: &HealthStatus, handled: Recheck) -> Result<(), Error> {
        let finish = Finish::default();
        self.finish(item, next, handled, Recheck::None, finish)
            .await?;
        Ok(())
    }

    /// After an Arr failure: a transient one retries in an hour for free, others spend
    /// budget and back off. Nothing is written if the user asked for a repair since
    /// `status` was read; that repair runs next instead.
    async fn retry(
        &self,
        item: &Item,
        status: HealthStatus,
        message: &str,
        transient: bool,
    ) -> Result<(), Error> {
        let now = now_ms();
        let mut next = status;
        let mut check = None;
        if transient {
            tracing::warn!(path = %item.path, reason = %message, "Arr unavailable for repair; retrying in an hour");
            next.next_check = Some(now + ARR_RETRY_MS);
        } else {
            next.repair_attempts += 1;
            if next.repair_attempts >= REPAIR_BUDGET && !self.par2 {
                return self.give_up(item, next, message).await;
            }
            if next.repair_attempts >= REPAIR_BUDGET {
                // Kept in history; the PAR2 fallback may replace the current reason.
                tracing::warn!(path = %item.path, reason = %message, "repair request failed; trying PAR2");
                next.next_check = Some(now);
            } else {
                let backoff = (HOUR_MS << (next.repair_attempts - 1)).min(DAY_MS);
                tracing::warn!(path = %item.path, reason = %message, "repair request failed");
                next.next_check = Some(now + backoff);
            }
            check = Some(history_row(
                item,
                HealthResult::Missing,
                Repair::None,
                message,
            ));
        }
        let finish = Finish {
            check: check.as_ref(),
            ..Finish::default()
        };
        self.finish(item, &next, status.recheck, Recheck::None, finish)
            .await?;
        Ok(())
    }

    /// Moves `item` to `action_needed`, ending its repair, unless the user asked for a
    /// repair since `status` was read; see [`Db::finish_health`].
    async fn give_up(&self, item: &Item, status: HealthStatus, reason: &str) -> Result<(), Error> {
        let next = HealthStatus {
            state: HealthState::ActionNeeded,
            next_check: Some(now_ms() + DAY_MS),
            hidden_until: None,
            ..status
        };
        let check = history_row(item, HealthResult::Missing, Repair::ActionNeeded, reason);
        let finish = Finish {
            check: Some(&check),
            ends_repair: true,
            ..Finish::default()
        };
        if self
            .finish(item, &next, status.recheck, Recheck::None, finish)
            .await?
        {
            tracing::warn!(path = %item.path, reason = %reason, "broken file needs attention");
        }
        Ok(())
    }

    /// Hourly look at a `hidden` file: gone once the Arr has its replacement, searched
    /// again once that replacement failed, back to repairing (or `action_needed`) when the
    /// wait runs out.
    async fn reconcile(
        &self,
        item: &Item,
        status: HealthStatus,
        settings: &Settings,
        writing: &mut Writing,
    ) -> Result<(), Error> {
        let now = now_ms();
        let mut next = HealthStatus {
            next_check: Some(now + HOUR_MS),
            ..status
        };
        let lookup = self.released(writing, self.owner(item)).await?;
        let again = match &lookup {
            Lookup::Found {
                arr, owner, job, ..
            } if !owner.replaced() && settings.auto_repair => {
                self.search_again(item, status, arr, owner, *job, writing)
                    .await?
            }
            _ => Again::No,
        };
        match (again, lookup) {
            (Again::Searched, _) => return Ok(()),
            (_, Lookup::Found { arr, owner, .. }) if owner.replaced() => {
                // A file imported while the attempt still waited for the Arr's grab is
                // linked now, so its outcome is known. A history the Arr could not give
                // now is read again in an hour; until then the file stays hidden, so its
                // outcome is not lost with it.
                match self.end_grab_wait(item, &arr, &owner, writing).await? {
                    GrabWait::Linked(attempt) => {
                        self.db.requested_replacement(attempt, now).await?;
                    }
                    GrabWait::Unread(error) if error.is_transient() => {
                        tracing::debug!(path = %item.path, arr = %arr.name, "deleting the replaced file waits for the Arr's history");
                        self.db.set_health(item.id, &next, Recheck::None).await?;
                        return Ok(());
                    }
                    GrabWait::Unread(_) | GrabWait::Unknown => {}
                }
                // Every linked successor reports before the file goes, also one whose
                // report an earlier step or its webhook did not finish after the link.
                self.report_successors(item).await?;
                tracing::info!(path = %item.path, arr = %arr.name, "replacement imported; deleting the broken file");
                let message = if self.db.replacement_linked(item.id).await? {
                    format!("{} imported a replacement", arr.name)
                } else {
                    format!("{} imported a replacement; its health is unknown", arr.name)
                };
                self.record(item, HealthResult::Missing, Repair::Replaced, &message)
                    .await?;
                return Ok(self.db.delete_item(item.id).await?);
            }
            // An Arr that could not be asked is asked again in an hour, whichever call
            // failed. So is a fallback that started: the wait running out does not end
            // the repair under it, as its delete may have gone through, and giving up
            // would leave the Arr without the file and without a search.
            (Again::Pending, _)
            | (
                _,
                Lookup::Failed {
                    transient: true, ..
                },
            ) => {}
            _ if status.hidden_until.is_some_and(|t| now >= t) => {
                let exhausted = status.repair_attempts >= REPAIR_BUDGET;
                if exhausted && !(self.par2 && settings.auto_repair) {
                    return self
                        .give_up(
                            item,
                            status,
                            "no replacement arrived after repeated requests",
                        )
                        .await;
                }
                self.record(
                    item,
                    HealthResult::Missing,
                    Repair::None,
                    if exhausted {
                        "no replacement arrived after repeated requests; checking PAR2 repair"
                    } else {
                        "no replacement arrived in time; asking again"
                    },
                )
                .await?;
                next.state = HealthState::Repairing;
                next.next_check = Some(now);
                next.hidden_until = None;
            }
            _ => {}
        }
        // Rechecks wait until the file is visible again.
        self.db.set_health(item.id, &next, Recheck::None).await?;
        Ok(())
    }

    /// When the replacement the Arr accepted for hidden `item` has since failed, deletes
    /// the file in the Arr and searches, the fallback the request would have taken had the
    /// Arr found nothing. The same attempt, so it spends no budget. A fallback whose search
    /// may not have reached the Arr is finished first, and stays pending while the search
    /// limit holds it. An Arr call that fails for now is tried again at the next look.
    async fn search_again(
        &self,
        item: &Item,
        status: HealthStatus,
        arr: &Arr,
        owner: &arr::Owner,
        job: Option<JobId>,
        writing: &mut Writing,
    ) -> Result<Again, Error> {
        let Some(hidden_until) = status.hidden_until else {
            return Ok(Again::No);
        };
        let pending = self.db.pending_fallback(item.id, arr.id).await?;
        if (self.in_use)(item.id) || self.db.item_remap_pending(item.id).await? {
            return Ok(if pending.is_some() {
                Again::Pending
            } else {
                Again::No
            });
        }
        let job = job.map(|j| j.to_string());
        if let Some(attempt) = pending {
            let finished = self
                .finish_fallback(item, arr, owner, job.as_deref(), attempt, writing)
                .await?;
            return match finished {
                Fallback::Sent(attempt) => {
                    self.searched_again(item, status, arr, attempt).await?;
                    Ok(Again::Searched)
                }
                // Its delete needs room, so nothing was sent; the file waits (§7.1).
                Fallback::Capped(_) => {
                    tracing::info!(path = %item.path, arr = %arr.name, "replacement limit reached; not searching again");
                    Ok(Again::No)
                }
                Fallback::SearchLimited => {
                    tracing::info!(path = %item.path, arr = %arr.name, "search limit reached; searching again waits");
                    Ok(Again::Pending)
                }
                Fallback::Failed(error) => {
                    tracing::warn!(path = %item.path, arr = %arr.name, reason = %error, "could not search again after a failed replacement");
                    Ok(Again::retry(&error))
                }
            };
        }
        // The Arr's search may grab during the wait before hiding; its clock may drift.
        let wait_ms = i64::try_from(self.arr_wait.as_millis()).unwrap_or(i64::MAX);
        let since = hidden_until
            .saturating_sub(HIDDEN_WAIT_MS)
            .saturating_sub(wait_ms)
            .saturating_sub(GRAB_SLACK_MS);
        // Every read, the session's included, is done before anything is charged.
        let failed = arr::replacement_failed(&self.http, arr, job.as_deref(), owner, since);
        let failed = match self.released(writing, failed).await {
            Ok(Some(failed)) => failed,
            Ok(None) => return Ok(Again::No),
            Err(error) => {
                tracing::debug!(path = %item.path, arr = %arr.name, reason = %error, "could not tell whether the replacement failed");
                return Ok(Again::retry(&error));
            }
        };
        let now = now_ms();
        let (kind, ids) = owner.searches();
        // Deleting is destructive. It continues the attempt that hid the file, which
        // charged nothing when the Arr had queued that replacement by itself; media the
        // file covers that the attempt has not charged needs room first (§7.4), or the
        // user's unused grant.
        let requested = hidden_until.saturating_sub(HIDDEN_WAIT_MS);
        // The search limit is part of the same decision.
        let (path, id) = (&item.path, item.id);
        let admission = match self.db.hiding_replacement(id, arr.id, requested).await? {
            Some(attempt) => {
                self.db
                    .charge_replacement(attempt, id, path, arr.id, kind, ids, true, now)
                    .await?
            }
            None => {
                self.db
                    .begin_replacement(id, path, arr.id, kind, ids, true, now)
                    .await?
            }
        };
        let attempt = match admission {
            Admission::Allowed { attempt, .. } => attempt,
            Admission::Capped { .. } => {
                tracing::info!(path = %item.path, arr = %arr.name, "replacement limit reached; not searching again");
                return Ok(Again::No);
            }
            Admission::SearchLimited => {
                tracing::info!(path = %item.path, arr = %arr.name, "search limit reached; searching again waits");
                return Ok(Again::No);
            }
        };
        // Both limits admitted it: the fallback starts before its first call, and stays
        // pending until its search reached the Arr. A delete that went through before the
        // search failed is then not mistaken for a new replacement.
        self.db.start_fallback(attempt, now).await?;
        let sent = async {
            failed.delete().await?;
            failed.search().await
        };
        if let Err(error) = self.released(writing, sent).await {
            tracing::warn!(path = %item.path, arr = %arr.name, reason = %error, "could not search again after a failed replacement");
            return Ok(Again::retry(&error));
        }
        tracing::info!(path = %item.path, arr = %arr.name, "replacement failed; deleted the file in the Arr and searching again");
        self.searched_again(item, status, arr, attempt).await?;
        Ok(Again::Searched)
    }

    /// Records that hidden `item` is searched again through `arr` as `attempt`, and
    /// restarts its wait.
    async fn searched_again(
        &self,
        item: &Item,
        status: HealthStatus,
        arr: &Arr,
        attempt: uuid::Uuid,
    ) -> Result<(), Error> {
        let now = now_ms();
        let message = format!("{}'s replacement failed; searching again", arr.name);
        let check = history_row(
            item,
            HealthResult::Missing,
            Repair::ReplacementRequested,
            &message,
        );
        let next = HealthStatus {
            next_check: Some(now + HOUR_MS),
            hidden_until: Some(now + HIDDEN_WAIT_MS),
            ..status
        };
        let finish = Finish {
            check: Some(&check),
            replaced: Some((attempt, now)),
            ..Finish::default()
        };
        // Rechecks wait until the file is visible again.
        self.finish(item, &next, Recheck::None, Recheck::None, finish)
            .await?;
        Ok(())
    }

    /// Finds the Arr instance and media that imported `item`.
    async fn owner(&self, item: &Item) -> Result<Lookup, Error> {
        // `/content/<category>/<job>/<file…>`; the Arr saw it under `<category>/<job>/<file…>`.
        let Some(dropped) = item.path.strip_prefix("/content") else {
            return Ok(Lookup::Unowned("not part of a download".to_owned()));
        };
        // A video handed off as a STRM was imported under `<stem>.strm` or `<name>.strm`.
        let mut dropped = vec![dropped.to_owned()];
        if media::is_video(&item.name) {
            if let Some((stem, _)) = dropped[0].rsplit_once('.') {
                dropped.push(format!("{stem}.strm"));
            }
            dropped.push(format!("{}.strm", dropped[0]));
        }
        let job_dir: String = item.path.split_inclusive('/').take(4).collect();
        let job_dir = job_dir.trim_end_matches('/');
        let stamped = self.db.job_at(job_dir).await?;
        // Files carried over from another install may know their download only from an Arr.
        let recorded_jobs = match stamped {
            Some(_) => Vec::new(),
            None => self.db.owner_jobs(item.id).await?,
        };
        let recorded = self.db.owner_instances(item.id).await?;
        let (mut instances, unrepairable): (Vec<Arr>, Vec<Arr>) = self
            .arr
            .borrow()
            .iter()
            .filter(|a| a.profile.repairs() || recorded.contains(&a.id))
            .cloned()
            .partition(|a| a.profile.repairs());
        // A recorded owner that cannot repair still owns it, so it is never unowned.
        let unrepairable = unrepairable.first().map(|a| {
            Lookup::Unrepairable(format!(
                "{} owns it but cannot be asked for a replacement",
                a.name
            ))
        });
        if instances.is_empty() {
            return Ok(unrepairable.unwrap_or_else(|| {
                Lookup::Unowned("no Arr instance is configured to replace it".to_owned())
            }));
        }
        let dir_name = job_dir.rsplit('/').next().unwrap_or_default();
        // Instances whose webhook told us they own it go first.
        instances.sort_by_key(|a| !recorded.contains(&a.id));
        let (mut failures, mut transient) = (Vec::new(), true);
        for instance in instances {
            let job = stamped.clone().or_else(|| {
                let own = recorded_jobs.iter().find(|(i, _)| *i == instance.id);
                own.or_else(|| recorded_jobs.first())
                    .map(|&(_, job)| (job, dir_name.to_owned()))
            });
            let recorded_file = self.db.owner_file(instance.id, item.id).await?;
            let found = match &job {
                Some((job, _)) => {
                    let job_id = job.to_string();
                    arr::owner(&self.http, &instance, &job_id, &dropped, recorded_file).await
                }
                None => Ok(None),
            };
            // Without the download in its history, the file id we recorded names the media.
            let found = match (found, recorded_file) {
                (Ok(None), Some(file)) => arr::owner_of_file(&self.http, &instance, file).await,
                (found, _) => found,
            };
            match found {
                Ok(Some(owner)) => {
                    let (job, job_name) = job.unzip();
                    return Ok(Lookup::Found {
                        arr: instance,
                        owner: Box::new(owner),
                        job,
                        job_name: job_name.unwrap_or_else(|| dir_name.to_owned()),
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    transient &= error.is_transient();
                    failures.push(format!("{}: {error}", instance.name));
                }
            }
        }
        if !failures.is_empty() {
            return Ok(Lookup::Failed {
                message: failures.join("; "),
                transient,
            });
        }
        if let Some(unrepairable) = unrepairable {
            return Ok(unrepairable);
        }
        if stamped.is_none() && recorded_jobs.is_empty() {
            // The owner backfill may still adopt it.
            let backfilled = self.db.config().await?;
            if !backfilled.iter().any(|(k, _)| k == BACKFILLED_KEY) {
                return Ok(Lookup::Failed {
                    message: "waiting for the Arrs to report which files they imported".to_owned(),
                    transient: true,
                });
            }
            return Ok(Lookup::Unowned(
                "the download it came from is unknown".to_owned(),
            ));
        }
        Ok(Lookup::Unowned(
            "no Arr instance imported this file".to_owned(),
        ))
    }

    /// Remembers the release so the queue refuses it if the Arr grabs it again.
    async fn reject(&self, item: &Item, job_name: &str) -> Result<(), Error> {
        let ids: Vec<String> = match self.meta(item).await? {
            Some((_, FileMeta::Nzb(f))) => f
                .segments
                .items
                .into_iter()
                .take(REJECT_IDS)
                .map(|s| s.id)
                .collect(),
            Some((_, meta @ (FileMeta::Multipart(_) | FileMeta::Sliced(_)))) => {
                // Each volume's first article, which the queue compares.
                let parts = meta.file_parts();
                let firsts = parts.iter().filter_map(|p| p.segments.items.first());
                let rest = parts.iter().flat_map(|p| &p.segments.items);
                firsts
                    .chain(rest)
                    .take(REJECT_IDS)
                    .map(|s| s.id.clone())
                    .collect()
            }
            None => Vec::new(),
        };
        let ids: Vec<&str> = ids
            .iter()
            .map(String::as_str)
            .filter(|id| !id.is_empty())
            .collect();
        let now = now_ms();
        self.db
            .reject_release(job_name, &ids, now, now + REJECT_FOR_MS)
            .await?;
        Ok(())
    }

    /// The NZB and generation that omitted placeholders in `meta` read from; `None` when
    /// the item's metadata or NZB was replaced while reading.
    async fn omitted_source(
        &self,
        item: &Item,
        metadata: BlobId,
        meta: &FileMeta,
    ) -> Result<Option<Option<(BlobId, i64)>>, Error> {
        if !self.db.may_have_repairs() || !meta.has_placeholders() {
            return Ok(Some(None));
        }
        let Some(nzb) = item.nzb_blob else {
            return Ok(Some(None));
        };
        let Some((generation, raw)) = self.db.repair_metadata(item.id, metadata, nzb).await? else {
            return Ok(None);
        };
        if blob::decode_meta(&raw)? != *meta {
            return Ok(None);
        }
        Ok(Some(Some((nzb, generation))))
    }

    /// Like [`Self::meta`], with the blob generation its bytes were read at.
    async fn meta_generation(&self, item: &Item) -> Result<Option<(BlobId, i64, FileMeta)>, Error> {
        let Some(id) = item.meta_blob else {
            return Ok(None);
        };
        let Some((generation, bytes)) = self.db.blob_with_generation(id).await? else {
            return Ok(None);
        };
        Ok(Some((id, generation, blob::decode_meta(&bytes)?)))
    }

    async fn meta(&self, item: &Item) -> Result<Option<(BlobId, FileMeta)>, Error> {
        let Some(id) = item.meta_blob else {
            return Ok(None);
        };
        // `None` when deleted between the query and the read.
        let Some(bytes) = self.db.blob(id).await? else {
            return Ok(None);
        };
        Ok(Some((id, blob::decode_meta(&bytes)?)))
    }

    async fn record(
        &self,
        item: &Item,
        result: HealthResult,
        repair: Repair,
        message: &str,
    ) -> Result<(), Error> {
        let check = history_row(item, result, repair, message);
        Ok(self.db.record_health_check(&check).await?)
    }
}

/// The history row of a health result for `item`, now.
fn history_row(item: &Item, result: HealthResult, repair: Repair, message: &str) -> HealthCheck {
    HealthCheck {
        created_at: now_ms(),
        item_id: item.id,
        path: item.path.clone(),
        result,
        repair,
        message: (!message.is_empty()).then(|| message.to_owned()),
    }
}

/// What container evidence decided, to write with the file's state.
#[derive(Default)]
struct Decided {
    check: Option<HealthCheck>,
    verdict: Option<HealthResult>,
    structural: Option<Structural>,
}

/// How [`Health::end_grab_wait`] ended.
enum GrabWait {
    /// The waiting attempt is linked to the file of the download the Arr names.
    Linked(uuid::Uuid),
    /// No attempt waits, or the Arr does not name the download.
    Unknown,
    /// The Arr's history could not be read; the attempt still waits.
    Unread(arr::Error),
}

impl GrabWait {
    /// The attempt the wait linked, if it did.
    const fn linked(&self) -> Option<uuid::Uuid> {
        match self {
            Self::Linked(attempt) => Some(*attempt),
            Self::Unknown | Self::Unread(_) => None,
        }
    }
}

/// What a repair does after its reads: ask the Arr as planned, or wait for the
/// replacement it already has.
enum Next {
    Ask(arr::Plan),
    Underway(arr::Underway),
}

/// How a repair's calls after its admission ended.
enum Asked {
    /// The Arr's own search grabbed or queued a replacement.
    Grabbed(arr::Grabbed),
    /// The file was deleted in the Arr and searched, as this attempt.
    Deleted(uuid::Uuid),
    /// A failed write or a limit stopped the repair before its delete.
    Stopped,
}

/// What [`Health::search_again`] did for a hidden file.
enum Again {
    /// It searched again, and wrote the file's state.
    Searched,
    /// It could not tell or could not finish, and looks again in an hour: the Arr was
    /// unavailable for one of its calls, or a fallback that started waits for the search
    /// limit or for the file to close. The file's wait running out does not end the
    /// repair meanwhile: the replacement may have failed, or the fallback's delete may
    /// have gone through.
    Pending,
    /// Nothing to do.
    No,
}

impl Again {
    /// After a failed Arr call: pending while a retry can help.
    fn retry(error: &arr::Error) -> Self {
        if error.is_transient() {
            Self::Pending
        } else {
            Self::No
        }
    }
}

/// How [`Health::finish_fallback`] ended.
enum Fallback {
    /// The search reached the Arr, or the Arr already searches; as this attempt.
    Sent(uuid::Uuid),
    /// Its delete needed room past the replacement limit; allowed from this time on.
    Capped(i64),
    SearchLimited,
    Failed(arr::Error),
}

/// Why a repair stopped at the per-media replacement limit; `until` is when the next
/// automatic attempt is allowed (Unix ms).
fn capped(until: i64) -> String {
    let days = REPLACEMENT_WINDOW_MS / DAY_MS;
    let when = jiff::Timestamp::from_millisecond(until).map_or_else(
        |_| until.to_string(),
        |t| t.strftime("%Y-%m-%d %H:%M UTC").to_string(),
    );
    format!(
        "{REPLACEMENT_LIMIT} automatic replacements in {days} days; the next automatic one \
         is allowed after {when}. Try another replacement allows one more now"
    )
}

/// Adds the outcome of `successor`'s health check to the history of each file it replaced
/// that has none yet. `result` is `Missing` or `Damaged` once its damage is confirmed.
async fn report_replacement(db: &Db, successor: &Item, result: HealthResult) -> Result<(), Error> {
    let message = |result| replacement_message(&successor.path, result);
    db.report_replacement(successor.id, result, message, now_ms())
        .await?;
    Ok(())
}

/// The history message of replacement `path`'s check outcome `result`.
fn replacement_message(path: &str, result: HealthResult) -> String {
    let outcome = match result {
        HealthResult::Healthy => "passed its sampled health check",
        HealthResult::Degraded => "passed its sampled health check with playable damage",
        _ => "failed its health check",
    };
    format!("The replacement {path} {outcome}")
}

/// Conclusive check result `result`, to keep and report with the step's write.
fn check_verdict(result: HealthResult) -> CheckVerdict {
    CheckVerdict {
        result,
        message: replacement_message,
    }
}

/// Links `successor`, which Arr `instance` imported from `download` for media `ids` of
/// `kind`, to the files recent automatic replacements of that media removed, and reports
/// its first conclusive health check if one already ran. Safe to repeat: a retried
/// delivery finishes a report an earlier one did not.
pub async fn replacement_imported(
    db: &Db,
    instance: uuid::Uuid,
    kind: &str,
    ids: &[i64],
    successor: ItemId,
    download: &str,
) -> Result<(), Error> {
    // ponytail: an album or book has several files and repairs are counted per album or
    // book, so its id cannot tell which file replaced which; their outcome stays unknown.
    // Linking them needs the replaced file's track or part recorded with the attempt.
    if matches!(kind, "album" | "book") {
        return Ok(());
    }
    let Some(item) = db.item(successor).await? else {
        return Ok(());
    };
    // The file's own creation time, not this delivery's: a webhook delivered again later
    // must not link attempts that started after the file arrived.
    db.link_replacement(instance, kind, ids, successor, item.created_at, download)
        .await?;
    // Read after the link commits: a check that ran before it found nothing to report to.
    // The kept result is the check's own, never a state the user caused, and each outcome
    // is claimed once, so both may report.
    match db.replacement_result(successor).await? {
        Some(result) => report_replacement(db, &item, result).await,
        None => Ok(()),
    }
}

/// Whether a good file should be analyzed: metadata is missing and no attempt is pending
/// or found a lasting answer.
// ponytail: analysis runs once per file; re-analysis is a user action.
const fn wants_analysis(probe: &MediaProbe) -> bool {
    probe.info.is_none()
        && probe.requested_at.is_none()
        && !matches!(
            probe.outcome,
            Some(ProbeOutcome::NoStreams | ProbeOutcome::Unsupported)
        )
}

/// When a good file is next checked: after as long again as it has been posted (Unix ms),
/// at least an hour and at most 90 days, ±10 %.
fn cadence(posted: i64, now: i64) -> i64 {
    let age = (now - posted).clamp(HOUR_MS, CADENCE_CAP_MS);
    let jitter = check::random_below((age / 5).cast_unsigned()).cast_signed() - age / 10;
    now + age + jitter
}

fn broken(defect: &Defect) -> String {
    format!(
        "the container is broken: the box at byte {} claims {} bytes",
        defect.offset, defect.size
    )
}

/// Why an import's check of a file cannot count as its first health check.
#[derive(Debug)]
pub enum Unverified {
    /// Confirmed missing or corrupt articles; what was found.
    Damaged(String),
    /// A provider failed, so the check proved nothing.
    Inconclusive(infinidysk_nntp::Error),
}

/// The first health check of file `name`, run by its import right after every article
/// answered STAT (a 100 % sample): the routine check's BODY reads and container walk,
/// through the import's `articles`. `posted` is when it was posted (Unix ms), and
/// `analyze` asks for a media analysis of a good file. `None` for files health never
/// checks.
pub async fn first_check(
    articles: &dyn Articles,
    meta: &FileMeta,
    name: &str,
    posted: Option<i64>,
    analyze: bool,
) -> Result<Option<FirstCheck>, Unverified> {
    if !media::is_checkable(name) {
        return Ok(None);
    }
    let opts = check::Options {
        percent: 100,
        tolerant: false,
        concurrency: CONCURRENCY_IDLE,
        proven: true,
    };
    let (outcome, _, head) = check::run(articles, &mut meta.clone(), name, &opts).await;
    match outcome {
        Outcome::Healthy => {}
        Outcome::Degraded(message) | Outcome::Missing(message) => {
            return Err(Unverified::Damaged(message));
        }
        Outcome::Inconclusive(error) => return Err(Unverified::Inconclusive(error)),
    }
    let found = structure::walk(articles, meta, name, head).await;
    let now = now_ms();
    let verdict = structure::judge(
        None,
        &found,
        structure::source(meta),
        now,
        SUSPECT_RECHECK_MS,
    );
    let mut status = HealthStatus {
        last_check: Some(now),
        ..HealthStatus::default()
    };
    Ok(Some(if let Verdict::First(defect) = verdict {
        let message = broken(&defect);
        tracing::warn!(file = %name, reason = %message, "imported file has a broken container; re-checking in 15 minutes");
        status.state = HealthState::Suspect;
        status.next_check = Some(defect.seen_at + SUSPECT_RECHECK_MS);
        FirstCheck {
            status,
            result: HealthResult::Damaged,
            message: Some(format!("{message}; re-checking in 15 minutes")),
            defect: Some(defect),
            analyze: false,
        }
    } else {
        status.state = HealthState::Healthy;
        status.next_check = Some(cadence(posted.unwrap_or(now), now));
        FirstCheck {
            status,
            result: HealthResult::Healthy,
            message: None,
            defect: None,
            analyze: analyze && media::is_analyzable(name),
        }
    }))
}

#[cfg(test)]
mod tests {
    use infinidysk_core::ItemKind;

    use super::*;

    // Compile-time guard: borrowed iterators in `stream::iter` once made this future `!Send`.
    #[allow(dead_code, reason = "only needs to type-check")]
    fn run_is_spawnable(health: Arc<Health>) {
        tokio::spawn(async move { health.run().await });
    }

    #[tokio::test]
    async fn deleted_items_leave_no_health_bookkeeping() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let kept = Item::child(&content, "kept.mkv", ItemKind::NzbFile).unwrap();
        let gone = Item::child(&content, "gone.mkv", ItemKind::NzbFile).unwrap();
        db.insert(&[kept.clone(), gone.clone()], &[]).await.unwrap();
        db.delete_item(gone.id).await.unwrap();
        let (_arr, arr) = watch::channel(Vec::new());
        let (_settings, settings) = watch::channel(Settings::default());
        let health = Health::new(db, Arc::new(Client::new([])), arr, settings).unwrap();
        for id in [kept.id, gone.id] {
            health.inconclusive.lock().unwrap().insert(id, 1);
        }

        health.forget_deleted().await;

        let inconclusive: Vec<ItemId> = health
            .inconclusive
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();
        assert_eq!(inconclusive, [kept.id]);
        assert!(!health.request_analysis(gone.id).await.unwrap());
        assert!(health.request_analysis(kept.id).await.unwrap());
    }

    #[test]
    fn cadence_follows_age_within_jitter() {
        let now = 400 * DAY_MS;
        let next = cadence(now - 10 * DAY_MS, now) - now;
        assert!((9 * DAY_MS..=11 * DAY_MS).contains(&next));
        assert!(cadence(0, now) - now <= CADENCE_CAP_MS * 11 / 10);
        assert!(cadence(now, now) - now >= HOUR_MS * 9 / 10);
    }

    #[tokio::test]
    async fn a_playback_report_keeps_holes_a_check_saved_after_the_report_read() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let mut item = Item::child(&content, "a.mkv", ItemKind::NzbFile).unwrap();
        let blob_id = BlobId::new();
        item.meta_blob = Some(blob_id);
        let segment = infinidysk_core::Segment {
            id: "a@loopback".into(),
            size: 1,
            fallbacks: Vec::new(),
        };
        let meta = FileMeta::Nzb(infinidysk_core::NzbFile {
            segments: infinidysk_core::Segments {
                items: vec![segment; 3],
                sizes_trusted: true,
                missing: Vec::new(),
                corrupt: Vec::new(),
            },
            proof: None,
        });
        let encoded = blob::encode_meta(&meta).unwrap();
        db.insert(std::slice::from_ref(&item), &[(blob_id, &encoded)])
            .await
            .unwrap();
        let (_arr, arr) = watch::channel(Vec::new());
        let (_settings, settings) = watch::channel(Settings::default());
        let health = Health::new(db.clone(), Arc::new(Client::new([])), arr, settings).unwrap();

        let report_read = health.meta_generation(&item).await.unwrap();
        // A check saves its own hole between the report's read and its write.
        let (_, generation, mut checked) = health.meta_generation(&item).await.unwrap().unwrap();
        assert!(check::mark(&mut checked, &[0], &[]));
        let checked = blob::encode_meta(&checked).unwrap();
        assert!(
            db.update_blob_if(blob_id, generation, &checked)
                .await
                .unwrap()
        );
        assert!(
            health
                .save_holes(&item, report_read, &[1], &[2])
                .await
                .unwrap()
        );

        let (_, _, FileMeta::Nzb(saved)) = health.meta_generation(&item).await.unwrap().unwrap()
        else {
            panic!("a plain file")
        };
        assert_eq!(saved.segments.missing, [0, 1]);
        assert_eq!(saved.segments.corrupt, [2]);
    }
}
