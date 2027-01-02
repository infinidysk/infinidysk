//! Maintenance jobs (`infinidysk-lab:docs/maintenance-policy.md`): each runs by hand, as a dry
//! run, or once per daily window; one runs at a time.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use infinidysk_core::ItemId;
use infinidysk_db::{Db, now_ms};
use infinidysk_queue::Queue;
use infinidysk_vfs::Vfs;
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, info, info_span, warn};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::admin::{Admin, ApiError, Fail};
use crate::arr::Discovery;
use crate::config::{ConfigStore, MaintenanceJob, Settings};
use crate::handoff;
use crate::library::Library;

mod compact;
mod dead_links;
mod pointers;
mod recovery;
mod torrents;
mod unlinked;
mod unread;

pub(crate) use dead_links::DEAD_LINKS_REVIEW_KEY;
pub use dead_links::schedule_dead_links;

/// The tracing target of every maintenance event; the job modules log under it too.
const TARGET: &str = module_path!();
const RUNS_KEY: &str = "maintenance.runs";
const WINDOW_KEY: &str = "maintenance.window";
const RUNS_KEPT: usize = 20;
const TICK: Duration = Duration::from_secs(30);
const PAGE_MAX: usize = 1000;
const NO_LIBRARY: &str = "Set your library folders under Imports first.";
const IMPORTING: &str = "Imports are running; compacting waits until they finish.";

pub struct Parts {
    pub repairs: Arc<crate::repair::Repairs>,
    pub client: Arc<infinidysk_nntp::Client>,
    pub health: Arc<infinidysk_health::Health>,
    pub db: Db,
    pub vfs: Arc<Vfs>,
    pub handoff: Arc<handoff::Writer>,
    pub config: Arc<RwLock<ConfigStore>>,
    pub library: Arc<Library>,
    pub discovery: Arc<Discovery>,
    pub queue: Arc<Queue>,
    pub metrics: Arc<crate::metrics::Metrics>,
    /// The FUSE mount folder; never walked as a library folder.
    pub mount_dir: String,
    pub live: Arc<Tracker>,
    pub backups: Arc<crate::backup::Backups>,
}

pub struct Maintenance {
    parts: Parts,
    state: Mutex<MaintenanceState>,
}

#[derive(Default)]
struct MaintenanceState {
    /// Stops the running job; set while one runs.
    cancel: Option<CancellationToken>,
    /// The latest run of each job.
    reports: HashMap<MaintenanceJob, MaintenanceReport>,
    /// Newest first.
    runs: Vec<MaintenanceRun>,
}

/// The running job, for the live view.
#[derive(Default)]
pub struct Tracker(Mutex<TrackedJob>);

#[derive(Default)]
struct TrackedJob {
    running: Option<LiveMaintenance>,
    generation: u64,
}

impl Tracker {
    #[must_use]
    pub fn get(&self) -> Option<LiveMaintenance> {
        self.lock().running.clone()
    }

    pub(crate) fn sample(&self, previous: &mut u64) -> (Option<LiveMaintenance>, bool) {
        let job = self.lock();
        let started = std::mem::replace(previous, job.generation) != job.generation;
        (job.running.clone(), started)
    }

    fn start(&self, run: &Order) {
        let mut job = self.lock();
        job.generation = job.generation.wrapping_add(1);
        job.running = Some(LiveMaintenance {
            job: run.job,
            dry_run: run.dry_run,
            trigger: run.trigger,
            step: "Starting",
            done: 0,
            total: None,
            started_ms: now_ms(),
        });
    }

    fn lock(&self) -> MutexGuard<'_, TrackedJob> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn step(&self, step: &'static str, total: Option<u64>) {
        if let Some(live) = self.lock().running.as_mut() {
            live.step = step;
            live.done = 0;
            live.total = total;
        }
    }

    pub(crate) fn done(&self, done: u64) {
        if let Some(live) = self.lock().running.as_mut() {
            live.done = done;
        }
    }
}

/// A maintenance job running now.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct LiveMaintenance {
    job: MaintenanceJob,
    dry_run: bool,
    trigger: RunTrigger,
    /// What it is doing, for people.
    step: &'static str,
    done: u64,
    /// Absent while the amount of work is unknown.
    total: Option<u64>,
    /// Unix milliseconds.
    started_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    /// Started from the UI or API.
    Manual,
    /// Started by the daily window.
    Window,
    /// Removes the files of a reviewed report.
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    Finished,
    /// Found more than the job removes on its own; confirm the report to go on.
    Held,
    /// A safety check failed; `reason` says which.
    Stopped,
    Cancelled,
    /// The window ended; the next window runs it again.
    Interrupted,
}

/// The latest run of a job.
#[derive(Clone, Serialize, ToSchema)]
pub struct MaintenanceReport {
    job: MaintenanceJob,
    dry_run: bool,
    trigger: RunTrigger,
    /// When the run started, Unix milliseconds; confirming names the report by it.
    at_ms: i64,
    finished_ms: i64,
    outcome: RunOutcome,
    /// Why the run stopped, or why a held run waits for review.
    reason: Option<String>,
    /// Problems a real run would stop on.
    warnings: Vec<String>,
    /// Files outside the download history when the run started; for dead links, the
    /// library links and STRM files read; for unused torrent files, every torrent file.
    checked: u64,
    /// Files no library pointer leads to; for dead links, links whose download is gone.
    unlinked: u64,
    unlinked_bytes: u64,
    /// Unlinked files no earlier run saw unlinked.
    newly_unlinked: u64,
    /// Unlinked files left for a later run because no run saw them unlinked at least 20
    /// hours earlier; each file's `removable_ms` says when it can go.
    deferred: u64,
    removed: u64,
    removed_bytes: u64,
    /// Left for the next run: open by a reader, or for dead links, the Arr searched the
    /// media too often lately.
    skipped_open: u64,
    folders_removed: u64,
    /// Compact database: each database it looked at, in order.
    databases: Vec<DatabaseCompaction>,
    /// Back up database: the copy it wrote.
    backup: Option<crate::backup::BackupReport>,
    /// Fetch recovery data: local inventory and progress under the run budget.
    recovery: Option<recovery::RecoveryReport>,
    #[serde(skip)]
    files: Vec<MaintenanceFile>,
}

impl MaintenanceReport {
    /// Copies report metadata without cloning the file list.
    fn header(&self) -> Self {
        Self {
            job: self.job,
            dry_run: self.dry_run,
            trigger: self.trigger,
            at_ms: self.at_ms,
            finished_ms: self.finished_ms,
            outcome: self.outcome,
            reason: self.reason.clone(),
            warnings: self.warnings.clone(),
            checked: self.checked,
            unlinked: self.unlinked,
            unlinked_bytes: self.unlinked_bytes,
            newly_unlinked: self.newly_unlinked,
            deferred: self.deferred,
            removed: self.removed,
            removed_bytes: self.removed_bytes,
            skipped_open: self.skipped_open,
            folders_removed: self.folders_removed,
            databases: self.databases.clone(),
            backup: self.backup.clone(),
            recovery: self.recovery.clone(),
            files: Vec::new(),
        }
    }

    /// Whether [`post_confirm`] can start a review run from this report.
    const fn reviewable(&self) -> bool {
        !matches!(self.job, MaintenanceJob::FetchRecoveryData)
            && (matches!(self.outcome, RunOutcome::Held)
                || (self.dry_run && matches!(self.outcome, RunOutcome::Finished)))
    }

    /// Releases duplicate filesystem `exact` paths once a report can no longer be confirmed,
    /// keeping the display list intact for the UI.
    fn compact(&mut self) {
        if !self.reviewable() {
            for file in &mut self.files {
                file.exact = PathBuf::new();
            }
        }
        self.files.shrink_to_fit();
    }
}

#[derive(Clone, Serialize, ToSchema)]
pub struct DatabaseCompaction {
    /// `library` or `metrics`.
    name: &'static str,
    size_bytes_before: u64,
    free_bytes_before: u64,
    /// Absent when it was skipped.
    size_bytes_after: Option<u64>,
    /// How long writes waited on it.
    duration_ms: Option<u64>,
    skipped_reason: Option<String>,
}

#[derive(Clone, Serialize, ToSchema)]
pub struct MaintenanceFile {
    /// The download's item; for dead links, the missing item the link names.
    id: Uuid,
    path: String,
    /// `path` as the filesystem has it; `path` may have replaced bytes that are not
    /// UTF-8. Review runs match on this.
    #[serde(skip)]
    exact: PathBuf,
    size_bytes: u64,
    /// Unix milliseconds.
    created_ms: i64,
    removed: bool,
    /// Unlinked files: from when a run can remove it, Unix milliseconds; absent until a
    /// real run sees it unlinked.
    removable_ms: Option<i64>,
    /// Dead links: the Arrs that list the link as a library file.
    arrs: Vec<String>,
}

/// One finished run, kept for the run history.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct MaintenanceRun {
    job: MaintenanceJob,
    dry_run: bool,
    trigger: RunTrigger,
    started_ms: i64,
    finished_ms: i64,
    pub(crate) outcome: RunOutcome,
    pub(crate) reason: Option<String>,
    /// Files removed, or for dry runs and held runs the files found; databases
    /// compacted for compact database, or recovery packets for fetch recovery data.
    files: u64,
    /// Bytes removed, found or reclaimed, or bytes charged to the recovery budget.
    bytes: u64,
    /// Unlinked files left for a later run, see [`MaintenanceReport`].
    #[serde(default)]
    deferred: u64,
}

/// What the window has run so far.
#[derive(Default, Serialize, Deserialize)]
struct WindowRun {
    start_ms: i64,
    done: Vec<MaintenanceJob>,
}

struct Order {
    job: MaintenanceJob,
    dry_run: bool,
    trigger: RunTrigger,
    /// Review runs remove only these `(item, path)` pairs, so a file or link the report
    /// did not list stays, even when it shares an item with one it did.
    only: Option<HashSet<(ItemId, PathBuf)>>,
    /// Review runs remove only files that were due at the reviewed report's time, so the
    /// count the review showed is what goes; the rest keep waiting.
    due_by: Option<i64>,
    /// Why the reviewed report waited for a person, who knows of that now.
    reviewed: Option<String>,
}

pub enum Stop {
    Held,
    Cancelled,
    Reason(String),
}

impl From<infinidysk_db::Error> for Stop {
    fn from(error: infinidysk_db::Error) -> Self {
        Self::Reason(format!("database error: {error}"))
    }
}

/// The one running job; dropping it frees the slot.
pub(crate) struct Slot(Arc<Maintenance>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.parts.live.lock().running = None;
        self.0.lock().cancel = None;
    }
}

impl Maintenance {
    pub async fn load(parts: Parts) -> Arc<Self> {
        let this = Self {
            parts,
            state: Mutex::default(),
        };
        let runs = this.stored(RUNS_KEY).await.unwrap_or_default();
        this.lock().runs = runs;
        Arc::new(this)
    }

    fn lock(&self) -> MutexGuard<'_, MaintenanceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs the scheduled jobs in each window; never returns.
    pub async fn run(self: Arc<Self>) {
        loop {
            if let Some((job, start_ms, end_ms)) = self.due().await {
                self.scheduled(job, start_ms, end_ms).await;
            }
            tokio::time::sleep(TICK).await;
        }
    }

    /// The first scheduled job the current window has not run.
    async fn due(&self) -> Option<(MaintenanceJob, i64, i64)> {
        let settings = self.settings().await;
        let minutes = settings.maintenance.window.minutes()?;
        let (start_ms, end_ms, active) = window(Timestamp::now(), &TimeZone::system(), minutes)?;
        if !active {
            return None;
        }
        let done = self
            .stored::<WindowRun>(WINDOW_KEY)
            .await
            .filter(|w| w.start_ms == start_ms)
            .map_or_default(|w| w.done);
        // Compacting blocks writes, so it never starts under an import.
        let importing = !self.parts.queue.active().is_empty();
        let torrents = self.has_torrent_files().await;
        let job = MaintenanceJob::ALL.into_iter().find(|j| {
            (j.always_scheduled() || settings.maintenance.scheduled.contains(j))
                && !done.contains(j)
                && !(*j == MaintenanceJob::FetchRecoveryData
                    && (importing
                        || self.parts.health.playback_active()
                        || recovery::ready(
                            &settings,
                            self.parts.repairs.bucket_session().as_deref(),
                        )
                        .is_err()))
                && !(importing && *j == MaintenanceJob::CompactDatabase)
                && (torrents || *j != MaintenanceJob::RemoveUnusedTorrentFiles)
                && !(*j == MaintenanceJob::BackupDatabase
                    && self.parts.backups.unavailable().is_some())
        })?;
        if job == MaintenanceJob::FetchRecoveryData
            && self.parts.db.par2_due(now_ms()).await.ok()?
        {
            return None;
        }
        Some((job, start_ms, end_ms))
    }

    async fn scheduled(self: &Arc<Self>, job: MaintenanceJob, start_ms: i64, end_ms: i64) {
        let run = Order {
            job,
            dry_run: false,
            trigger: RunTrigger::Window,
            only: None,
            due_by: None,
            reviewed: None,
        };
        // A manual run holds the slot; try again on the next tick.
        let Ok((slot, cancel)) = self.begin(&run) else {
            return;
        };
        let interrupted = Arc::new(AtomicBool::new(false));
        let timer = tokio::spawn({
            let (interrupted, cancel) = (Arc::clone(&interrupted), cancel.clone());
            let left = u64::try_from(end_ms - now_ms()).unwrap_or(0);
            async move {
                tokio::time::sleep(Duration::from_millis(left)).await;
                interrupted.store(true, Ordering::Relaxed);
                cancel.cancel();
            }
        });
        let outcome = self
            .execute(run, &cancel, &interrupted)
            .instrument(info_span!("maintenance", task = job.id()))
            .await;
        timer.abort();
        drop(slot);
        if outcome != RunOutcome::Interrupted {
            let mut done = self
                .stored::<WindowRun>(WINDOW_KEY)
                .await
                .filter(|w| w.start_ms == start_ms)
                .unwrap_or(WindowRun {
                    start_ms,
                    done: Vec::new(),
                });
            done.done.push(job);
            self.store(WINDOW_KEY, &done).await;
        }
    }

    fn begin(self: &Arc<Self>, run: &Order) -> Result<(Slot, CancellationToken), Fail> {
        let mut state = self.lock();
        if state.cancel.is_some() {
            return Err(Fail::Conflict("a maintenance job is running".to_owned()));
        }
        let cancel = CancellationToken::new();
        state.cancel = Some(cancel.clone());
        drop(state);
        self.parts.live.start(run);
        Ok((Slot(Arc::clone(self)), cancel))
    }

    /// Takes the slot for backup work outside a job run (verify, restore) and for the
    /// install of an update; the live view shows it under the backup job with `step`.
    pub(crate) fn claim(
        self: &Arc<Self>,
        step: &'static str,
    ) -> Result<(Slot, CancellationToken), Fail> {
        let claimed = self.begin(&Order {
            job: MaintenanceJob::BackupDatabase,
            dry_run: false,
            trigger: RunTrigger::Manual,
            only: None,
            due_by: None,
            reviewed: None,
        })?;
        self.parts.live.step(step, None);
        Ok(claimed)
    }

    /// Whether the slot holds backup work now.
    pub(crate) fn backup_busy(&self) -> bool {
        self.parts
            .live
            .get()
            .is_some_and(|l| l.job == MaintenanceJob::BackupDatabase)
    }

    /// The newest finished run of `job`.
    pub fn last_run(&self, job: MaintenanceJob) -> Option<MaintenanceRun> {
        self.lock().runs.iter().find(|r| r.job == job).cloned()
    }

    fn start(self: &Arc<Self>, run: Order) -> Result<(), Fail> {
        let (slot, cancel) = self.begin(&run)?;
        let this = Arc::clone(self);
        let span = info_span!("maintenance", task = run.job.id());
        tokio::spawn(
            async move {
                let _slot = slot;
                this.execute(run, &cancel, &AtomicBool::new(false)).await;
            }
            .instrument(span),
        );
        Ok(())
    }

    async fn execute(
        &self,
        run: Order,
        cancel: &CancellationToken,
        interrupted: &AtomicBool,
    ) -> RunOutcome {
        let mut report = MaintenanceReport {
            job: run.job,
            dry_run: run.dry_run,
            trigger: run.trigger,
            at_ms: now_ms(),
            finished_ms: 0,
            outcome: RunOutcome::Finished,
            reason: None,
            warnings: Vec::new(),
            checked: 0,
            unlinked: 0,
            unlinked_bytes: 0,
            newly_unlinked: 0,
            deferred: 0,
            removed: 0,
            removed_bytes: 0,
            skipped_open: 0,
            folders_removed: 0,
            databases: Vec::new(),
            backup: None,
            recovery: None,
            files: Vec::new(),
        };
        info!(dry_run = run.dry_run, trigger = ?run.trigger, "maintenance job started");
        let result = match run.job {
            MaintenanceJob::BackupDatabase => {
                let kind = if run.trigger == RunTrigger::Window {
                    crate::backup::Kind::Scheduled
                } else {
                    crate::backup::Kind::Manual
                };
                self.parts
                    .backups
                    .create(kind, cancel)
                    .await
                    .map(|backup| report.backup = Some(backup))
            }
            MaintenanceJob::FetchRecoveryData => {
                self.fetch_recovery(&run, cancel, &mut report).await
            }
            MaintenanceJob::RemoveUnlinked => self.remove_unlinked(&run, cancel, &mut report).await,
            MaintenanceJob::RemoveUnusedTorrentFiles => {
                self.remove_unused_torrents(&run, cancel, &mut report).await
            }
            MaintenanceJob::RemoveUnreadDownloads => {
                self.remove_unread_downloads(&run, cancel, &mut report)
                    .await
            }
            MaintenanceJob::RemoveDeadLinks => {
                self.remove_dead_links(&run, cancel, &mut report).await
            }
            MaintenanceJob::CompactDatabase => {
                self.compact_database(&run, cancel, &mut report).await
            }
        };
        report.outcome = match result {
            Ok(()) => RunOutcome::Finished,
            Err(Stop::Held) => RunOutcome::Held,
            Err(Stop::Cancelled) if interrupted.load(Ordering::Relaxed) => RunOutcome::Interrupted,
            Err(Stop::Cancelled) => RunOutcome::Cancelled,
            Err(Stop::Reason(reason)) => {
                report.reason = Some(reason);
                RunOutcome::Stopped
            }
        };
        report.finished_ms = now_ms();
        let duration_ms = report.finished_ms - report.at_ms;
        let (files, bytes) = if let Some(recovery) = &report.recovery {
            if run.dry_run {
                (recovery.packets, recovery.packet_bytes)
            } else {
                (recovery.saved_packets, recovery.used_bytes)
            }
        } else if run.job == MaintenanceJob::BackupDatabase {
            report
                .backup
                .as_ref()
                .map_or((0, 0), |b| (1, b.size_bytes()))
        } else if run.job == MaintenanceJob::CompactDatabase {
            let compacted = report.databases.iter().filter_map(|d| {
                d.size_bytes_after
                    .map(|after| d.size_bytes_before.saturating_sub(after))
            });
            compacted.fold((0, 0), |(n, sum), b| (n + 1, sum + b))
        } else if run.dry_run || report.outcome == RunOutcome::Held {
            (report.unlinked, report.unlinked_bytes)
        } else {
            (report.removed, report.removed_bytes)
        };
        match (&report.outcome, &report.reason) {
            (RunOutcome::Stopped, Some(reason)) => {
                warn!(
                    files,
                    bytes,
                    dry_run = run.dry_run,
                    reason,
                    duration_ms,
                    "maintenance job stopped"
                );
            }
            (RunOutcome::Held, _) => warn!(
                files,
                checked = report.checked,
                "maintenance job found more than it removes on its own; review the list"
            ),
            (outcome, _) => info!(
                outcome = ?outcome,
                files,
                bytes,
                deferred = report.deferred,
                duration_ms,
                "maintenance job ended"
            ),
        }
        let summary = MaintenanceRun {
            job: run.job,
            dry_run: run.dry_run,
            trigger: run.trigger,
            started_ms: report.at_ms,
            finished_ms: report.finished_ms,
            outcome: report.outcome,
            reason: report.reason.clone(),
            files,
            bytes,
            deferred: report.deferred,
        };
        let outcome = report.outcome;
        report.compact();
        let runs = {
            let mut state = self.lock();
            state.reports.insert(run.job, report);
            state.runs.insert(0, summary);
            state.runs.truncate(RUNS_KEPT);
            state.runs.clone()
        };
        self.store(RUNS_KEY, &runs).await;
        outcome
    }

    /// Whether there is anything for [`MaintenanceJob::RemoveUnusedTorrentFiles`]. Without
    /// a torrent file that job does not exist for anybody.
    async fn has_torrent_files(&self) -> bool {
        match self.parts.db.has_hosted_files().await {
            Ok(found) => found,
            Err(error) => {
                warn!(reason = %error, "could not look for torrent files");
                false
            }
        }
    }

    async fn library_settled(&self) -> Result<(), Stop> {
        match self.parts.library.moving().await? {
            Some(why) => Err(Stop::Reason(format!("{why}; run it again once it ends"))),
            None => Ok(()),
        }
    }

    async fn settings(&self) -> Settings {
        self.parts.config.read().await.settings().clone()
    }

    async fn stored<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        match self.parts.db.config().await {
            Ok(config) => config
                .into_iter()
                .find(|(k, _)| k == key)
                .and_then(|(_, v)| serde_json::from_str(&v).ok()),
            Err(error) => {
                warn!(reason = %error, key, "could not read maintenance state");
                None
            }
        }
    }

    async fn store<T: Serialize>(&self, key: &str, value: &T) {
        let value = serde_json::to_string(value).unwrap_or_default();
        if let Err(error) = self.parts.db.write_config(&[(key, &value)], &[]).await {
            warn!(reason = %error, key, "could not save maintenance state");
        }
    }

    async fn view(&self) -> MaintenanceView {
        let settings = self.settings().await;
        let tz = TimeZone::system();
        let now = Timestamp::now();
        let time_zone = zone_label(&tz, now);
        let local = |ms: i64| {
            Timestamp::from_millisecond(ms)
                .map_or_default(|t| t.to_zoned_datetime(tz.clone()).datetime().to_string())
        };
        let window = settings
            .maintenance
            .window
            .minutes()
            .and_then(|m| window(now, &tz, m))
            .map(|(start_ms, end_ms, active)| MaintenanceWindowView {
                start_ms,
                end_ms,
                start_local: local(start_ms),
                end_local: local(end_ms),
                active,
            });
        let session = self.parts.repairs.bucket_session();
        let recovery_blocked = recovery::ready(&settings, session.as_deref()).err();
        let torrents = self.has_torrent_files().await;
        let state = self.lock();
        let jobs = MaintenanceJob::ALL
            .into_iter()
            .filter(|job| match job {
                MaintenanceJob::FetchRecoveryData => {
                    infinidysk_core::experiment(crate::repair::bucket::EXPERIMENT)
                }
                MaintenanceJob::RemoveUnusedTorrentFiles => torrents,
                _ => true,
            })
            .map(|job| {
                let unavailable_reason = match job {
                    MaintenanceJob::BackupDatabase => {
                        self.parts.backups.unavailable().map(str::to_owned)
                    }
                    MaintenanceJob::FetchRecoveryData => recovery_blocked.map(str::to_owned),
                    MaintenanceJob::RemoveUnreadDownloads
                    | MaintenanceJob::RemoveUnusedTorrentFiles => None,
                    MaintenanceJob::RemoveUnlinked | MaintenanceJob::RemoveDeadLinks => settings
                        .imports
                        .library_dirs
                        .is_empty()
                        .then(|| NO_LIBRARY.to_owned()),
                    MaintenanceJob::CompactDatabase => {
                        (!self.parts.queue.active().is_empty()).then(|| IMPORTING.to_owned())
                    }
                };
                MaintenanceJobView {
                    job,
                    scheduled: job.always_scheduled()
                        || settings.maintenance.scheduled.contains(&job),
                    always_scheduled: job.always_scheduled(),
                    has_dry_run: job.has_dry_run(),
                    unavailable_reason,
                    report: state
                        .reports
                        .get(&job)
                        .filter(|r| {
                            r.recovery
                                .as_ref()
                                .is_none_or(|e| e.current(session.as_deref()))
                        })
                        .map(MaintenanceReport::header),
                }
            })
            .collect();
        MaintenanceView {
            time_zone,
            window,
            running: self.parts.live.get(),
            jobs,
            runs: state.runs.clone(),
        }
    }
}

/// The zone's IANA name, else `UTC` or `UTC±HH[:MM]`; says so when `TZ` was not detected.
fn zone_label(tz: &TimeZone, now: Timestamp) -> String {
    if tz.is_unknown() {
        return "UTC (TZ not set)".to_owned();
    }
    if let Some(name) = tz.iana_name() {
        return name.to_owned();
    }
    let offset = tz.to_offset(now);
    if offset.seconds() == 0 {
        "UTC".to_owned()
    } else {
        format!("UTC{offset}")
    }
}

/// The window containing `now` (`active`) or else the next one, as Unix milliseconds
/// `(start, end, active)`. `start` and `end` are minutes after midnight in `tz`.
fn window(now: Timestamp, tz: &TimeZone, (start, end): (u16, u16)) -> Option<(i64, i64, bool)> {
    let at = |date: Date, minutes: u16| {
        let (h, m) = (
            i8::try_from(minutes / 60).ok()?,
            i8::try_from(minutes % 60).ok()?,
        );
        let zoned = date.at(h, m, 0, 0).to_zoned_datetime(tz.clone()).ok()?;
        Some(zoned.timestamp().as_millisecond())
    };
    let today = now.to_zoned_datetime(tz.clone()).date();
    let now = now.as_millisecond();
    for day in [today.yesterday().ok()?, today, today.tomorrow().ok()?] {
        let start_ms = at(day, start)?;
        let end_day = if end > start {
            day
        } else {
            day.tomorrow().ok()?
        };
        let end_ms = at(end_day, end)?;
        if now < end_ms {
            return Some((start_ms, end_ms, start_ms <= now));
        }
    }
    None
}

#[derive(Serialize, ToSchema)]
pub struct MaintenanceView {
    /// The server's time zone, which the window follows.
    time_zone: String,
    /// The current window, else the next; absent when the window setting is invalid.
    window: Option<MaintenanceWindowView>,
    running: Option<LiveMaintenance>,
    jobs: Vec<MaintenanceJobView>,
    /// Newest first; the last 20.
    runs: Vec<MaintenanceRun>,
}

#[derive(Serialize, ToSchema)]
struct MaintenanceWindowView {
    start_ms: i64,
    end_ms: i64,
    /// `start_ms` as wall-clock time in the server's zone, `YYYY-MM-DDTHH:MM:SS`.
    start_local: String,
    /// `end_ms` as wall-clock time in the server's zone.
    end_local: String,
    active: bool,
}

#[derive(Serialize, ToSchema)]
struct MaintenanceJobView {
    job: MaintenanceJob,
    /// Runs in the window.
    scheduled: bool,
    /// Runs in every window; `scheduled` cannot be turned off.
    always_scheduled: bool,
    has_dry_run: bool,
    /// Why the job cannot run now.
    unavailable_reason: Option<String>,
    /// The latest run since start; its files come from the report endpoint.
    report: Option<MaintenanceReport>,
}

#[derive(Deserialize, ToSchema)]
pub struct MaintenanceRunRequest {
    /// List what the job would do without changing anything.
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize, ToSchema)]
pub struct MaintenanceConfirm {
    /// The report's `at_ms`.
    at_ms: i64,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PageQuery {
    offset: Option<usize>,
    /// At most 1000; default 100.
    limit: Option<usize>,
}

#[derive(Serialize, ToSchema)]
pub struct MaintenanceReportPage {
    report: MaintenanceReport,
    files: Vec<MaintenanceFile>,
    total: usize,
}

/// Maintenance jobs, the window and recent runs.
#[utoipa::path(get, path = "/api/v1/maintenance", tag = "maintenance",
    responses((status = 200, body = MaintenanceView)))]
pub async fn get_maintenance(State(admin): State<Arc<Admin>>) -> Json<MaintenanceView> {
    Json(admin.maintenance.view().await)
}

/// Starts a job now, outside the window.
#[utoipa::path(post, path = "/api/v1/maintenance/{job}/run", tag = "maintenance",
    params(("job" = MaintenanceJob, Path)), request_body = MaintenanceRunRequest,
    responses((status = 200, body = MaintenanceView),
        (status = 400, body = ApiError, description = "the job cannot run now"),
        (status = 409, body = ApiError, description = "a job is running")))]
pub async fn post_run(
    State(admin): State<Arc<Admin>>,
    UrlPath(job): UrlPath<MaintenanceJob>,
    Json(body): Json<MaintenanceRunRequest>,
) -> Result<Json<MaintenanceView>, Fail> {
    let view = admin.maintenance.view().await;
    let selected = view
        .jobs
        .iter()
        .find(|j| j.job == job)
        .ok_or_else(|| Fail::Bad("This maintenance job is not enabled.".into()))?;
    if let Some(reason) = selected.unavailable_reason.clone() {
        return Err(Fail::Bad(reason));
    }
    if body.dry_run && !job.has_dry_run() {
        return Err(Fail::Bad("this job has no dry run".to_owned()));
    }
    admin.maintenance.start(Order {
        job,
        dry_run: body.dry_run,
        trigger: RunTrigger::Manual,
        only: None,
        due_by: None,
        reviewed: None,
    })?;
    Ok(Json(admin.maintenance.view().await))
}

/// Stops the running job; files it already removed stay removed.
#[utoipa::path(post, path = "/api/v1/maintenance/cancel", tag = "maintenance",
    responses((status = 204), (status = 409, body = ApiError, description = "nothing runs")))]
pub async fn post_cancel(State(admin): State<Arc<Admin>>) -> Result<StatusCode, Fail> {
    match &admin.maintenance.lock().cancel {
        Some(cancel) => {
            cancel.cancel();
            Ok(StatusCode::NO_CONTENT)
        }
        None => Err(Fail::Conflict("no maintenance job is running".to_owned())),
    }
}

/// The latest run's report with a page of its files, in path order.
#[utoipa::path(get, path = "/api/v1/maintenance/{job}/report", tag = "maintenance",
    params(("job" = MaintenanceJob, Path), PageQuery),
    responses((status = 200, body = MaintenanceReportPage), (status = 404, body = ApiError)))]
pub async fn get_report(
    State(admin): State<Arc<Admin>>,
    UrlPath(job): UrlPath<MaintenanceJob>,
    Query(page): Query<PageQuery>,
) -> Result<Json<MaintenanceReportPage>, Fail> {
    let state = admin.maintenance.lock();
    let report = state.reports.get(&job).ok_or(Fail::NotFound)?;
    let offset = page.offset.unwrap_or(0);
    let limit = page.limit.unwrap_or(100).min(PAGE_MAX);
    let files = report
        .files
        .iter()
        .skip(offset)
        .take(limit)
        .cloned()
        .collect();
    let total = report.files.len();
    let head = report.header();
    drop(state);
    Ok(Json(MaintenanceReportPage {
        report: head,
        files,
        total,
    }))
}

/// Removes the files a held run or a dry run listed that are still unlinked.
#[utoipa::path(post, path = "/api/v1/maintenance/{job}/report/confirm", tag = "maintenance",
    params(("job" = MaintenanceJob, Path)), request_body = MaintenanceConfirm,
    responses((status = 200, body = MaintenanceView),
        (status = 404, body = ApiError),
        (status = 409, body = ApiError, description = "a job is running or the report changed")))]
pub async fn post_confirm(
    State(admin): State<Arc<Admin>>,
    UrlPath(job): UrlPath<MaintenanceJob>,
    Json(body): Json<MaintenanceConfirm>,
) -> Result<Json<MaintenanceView>, Fail> {
    let report = admin.maintenance.lock().reports.get(&job).cloned();
    let report = report.ok_or(Fail::NotFound)?;
    if report.at_ms != body.at_ms || !report.reviewable() || report.files.is_empty() {
        return Err(Fail::Conflict(
            "this report changed or has nothing to remove".to_owned(),
        ));
    }
    let only = report
        .files
        .iter()
        .map(|f| (ItemId(f.id), f.exact.clone()))
        .collect();
    admin.maintenance.start(Order {
        job,
        dry_run: false,
        trigger: RunTrigger::Review,
        only: Some(only),
        due_by: Some(report.at_ms),
        reviewed: report.reason,
    })?;
    Ok(Json(admin.maintenance.view().await))
}

/// Forgets the latest report.
#[utoipa::path(delete, path = "/api/v1/maintenance/{job}/report", tag = "maintenance",
    params(("job" = MaintenanceJob, Path)), responses((status = 204)))]
pub async fn delete_report(
    State(admin): State<Arc<Admin>>,
    UrlPath(job): UrlPath<MaintenanceJob>,
) -> StatusCode {
    admin.maintenance.lock().reports.remove(&job);
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    #[test]
    fn completed_maintenance_is_seen_once_between_samples() {
        let tracker = super::Tracker::default();
        let mut generation = 0;
        let sample = |previous: &mut u64| {
            let (running, started) = tracker.sample(previous);
            (running.is_some(), started)
        };
        let dry_run = super::Order {
            job: super::MaintenanceJob::RemoveUnlinked,
            dry_run: true,
            trigger: super::RunTrigger::Manual,
            only: None,
            due_by: None,
            reviewed: None,
        };
        assert_eq!(sample(&mut generation), (false, false));
        tracker.start(&dry_run);
        tracker.lock().running = None;
        assert!(tracker.get().is_none());
        assert_eq!(sample(&mut generation), (false, true));
        assert_eq!(sample(&mut generation), (false, false));
        tracker.start(&dry_run);
        assert_eq!(sample(&mut generation), (true, true));
        assert_eq!(sample(&mut generation), (true, false));
    }

    use super::*;

    #[tokio::test]
    async fn a_database_stop_says_what_the_database_reported() {
        let reason = |e: sqlx::Error| match Stop::from(infinidysk_db::Error::from(e)) {
            Stop::Reason(r) => r,
            _ => unreachable!("a database error is a reason"),
        };
        let timeout = reason(sqlx::Error::PoolTimedOut);
        let closed = reason(sqlx::Error::PoolClosed);
        assert!(timeout.contains("pool timed out"), "{timeout}");
        assert!(closed.contains("closed pool"), "{closed}");

        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("open");
        let missing = sqlx::query("SELECT * FROM missing")
            .execute(&pool)
            .await
            .expect_err("no such table");
        let missing = reason(missing);
        assert!(missing.contains("(code: 1)"), "{missing}");
        assert!(missing.contains("no such table"), "{missing}");
    }

    #[test]
    fn windows_cross_midnight_and_find_the_next() {
        let tz = TimeZone::UTC;
        let at = |s: &str| s.parse::<Timestamp>().unwrap().as_millisecond();
        let now = |s: &str| s.parse::<Timestamp>().unwrap();
        assert_eq!(
            window(now("2026-01-02T04:00:00Z"), &tz, (180, 360)),
            Some((at("2026-01-02T03:00:00Z"), at("2026-01-02T06:00:00Z"), true))
        );
        assert_eq!(
            window(now("2026-01-02T07:00:00Z"), &tz, (180, 360)),
            Some((
                at("2026-01-03T03:00:00Z"),
                at("2026-01-03T06:00:00Z"),
                false
            ))
        );
        assert_eq!(
            window(now("2026-01-02T01:00:00Z"), &tz, (22 * 60, 120)),
            Some((at("2026-01-01T22:00:00Z"), at("2026-01-02T02:00:00Z"), true))
        );
    }

    #[test]
    fn zone_labels_never_show_a_bare_offset() {
        let now = Timestamp::UNIX_EPOCH;
        let fixed = |s| TimeZone::fixed(jiff::tz::Offset::from_seconds(s).unwrap());
        assert_eq!(zone_label(&TimeZone::unknown(), now), "UTC (TZ not set)");
        assert_eq!(zone_label(&TimeZone::UTC, now), "UTC");
        assert_eq!(zone_label(&fixed(0), now), "UTC");
        assert_eq!(zone_label(&fixed(5 * 3600 + 1800), now), "UTC+05:30");
    }

    #[test]
    fn report_header_omits_files_and_compact_clears_exact_only_when_not_reviewable() {
        let make = |dry_run: bool, outcome: RunOutcome| MaintenanceReport {
            job: MaintenanceJob::RemoveUnlinked,
            dry_run,
            trigger: RunTrigger::Window,
            at_ms: 1,
            finished_ms: 2,
            outcome,
            reason: None,
            warnings: Vec::new(),
            checked: 1,
            unlinked: 1,
            unlinked_bytes: 10,
            newly_unlinked: 1,
            deferred: 0,
            removed: 1,
            removed_bytes: 10,
            skipped_open: 0,
            folders_removed: 0,
            databases: Vec::new(),
            backup: None,
            recovery: None,
            files: vec![MaintenanceFile {
                id: Uuid::nil(),
                path: "/content/tv/a.mkv".to_owned(),
                exact: PathBuf::from("/content/tv/a.mkv"),
                size_bytes: 10,
                created_ms: 1,
                removed: !dry_run,
                removable_ms: None,
                arrs: Vec::new(),
            }],
        };

        let mut finished = make(false, RunOutcome::Finished);
        assert!(finished.header().files.is_empty());
        assert_eq!(finished.header().checked, 1);
        finished.compact();
        assert_eq!(finished.files.len(), 1);
        assert_eq!(finished.files[0].path, "/content/tv/a.mkv");
        assert!(finished.files[0].exact.as_os_str().is_empty());

        let mut held = make(false, RunOutcome::Held);
        held.compact();
        assert_eq!(held.files[0].exact, PathBuf::from("/content/tv/a.mkv"));

        let mut dry = make(true, RunOutcome::Finished);
        dry.compact();
        assert_eq!(dry.files[0].exact, PathBuf::from("/content/tv/a.mkv"));
    }
}
