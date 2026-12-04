//! The admin API of the update, and the state behind it.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use infinidysk_db::now_ms;
use semver::Version;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::install::{Install, Method, Reason};
use super::stage::{self, About, FILES, Progress, Schema, Source, Staged};
use super::swap::{self, Marker, Rollback};
use super::{Failure, Update};
use crate::admin::{Admin, ApiError, Fail};
use crate::maintenance::Slot;

/// The update of this process: what the install is, and the download in progress.
pub struct Updater {
    pub install: Install,
    source: Source,
    /// Where the marker is kept.
    config: PathBuf,
    /// The database in use; decides which schema number counts.
    postgres: bool,
    state: Mutex<Downloads>,
    /// Set by the install call. `serve` then ends with `Exit::Update`.
    installing: AtomicBool,
}

#[derive(Default)]
struct Downloads {
    job: Option<Job>,
    failure: Option<FailureView>,
    /// Held from the install call until the process ends, so that no restore, undo or
    /// maintenance job starts in between.
    slot: Option<Slot>,
    /// The lock on the install folder, from the download on; see [`lock_install`].
    install_lock: Option<File>,
}

struct Job {
    version: String,
    step: Step,
    done_bytes: u64,
    total_bytes: Option<u64>,
    /// Set at `ready`, and taken by the install call.
    staged: Option<Staged>,
    /// Set at `ready`, and kept while the install call restarts.
    schema_changed: Option<bool>,
}

impl Updater {
    pub async fn new(config: &Path, postgres: bool) -> Self {
        let install = Install::detect().await;
        // A download lives in memory until it is installed, so what an earlier process
        // left in the staging folder is of no use anymore. Another infinidysk that runs
        // from the same folder may hold the lock: the download in it is that one's.
        if install.blocked(None).is_none()
            && let Some(dir) = install.exe.as_deref().and_then(Path::parent)
        {
            let held = lock_install(dir);
            if !matches!(held, Ok(None)) {
                let _ = tokio::fs::remove_dir_all(dir.join(stage::STAGING)).await;
            }
        }
        Self {
            install,
            source: Source::release(),
            config: config.to_owned(),
            postgres,
            state: Mutex::default(),
            installing: AtomicBool::new(false),
        }
    }

    /// Whether the install call planned an update for when this process stops serving.
    pub fn installing(&self) -> bool {
        self.installing.load(Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, Downloads> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a binary that says `about` changes the database in use or the metrics
    /// store, which is a SQLite file with either database. The old version cannot open
    /// them after that, so nothing goes back by itself.
    fn schema_changed(&self, about: &About) -> bool {
        schema_changes(&About::own().schema, &about.schema, self.postgres)
    }

    fn job(&self) -> Option<JobView> {
        self.lock().job.as_ref().map(|job| JobView {
            version: job.version.clone(),
            step: job.step,
            done_bytes: job.done_bytes,
            total_bytes: job.total_bytes,
            schema_changed: job.schema_changed,
        })
    }

    /// Downloads and checks release `tag` for the install folder `dir`, and keeps the
    /// outcome for the API.
    async fn download(&self, dir: &Path, tag: &str) {
        let progress = |progress| {
            if let Some(job) = &mut self.lock().job {
                match progress {
                    Progress::Downloading { done, total } => {
                        job.step = Step::Downloading;
                        (job.done_bytes, job.total_bytes) = (done, total);
                    }
                    Progress::Verifying => job.step = Step::Verifying,
                    Progress::Checking => job.step = Step::Checking,
                }
            }
        };
        let staged = stage::stage(&self.source, dir, tag, &progress).await;
        let mut state = self.lock();
        match staged {
            Ok(staged) => {
                tracing::info!(version = tag, "the update is downloaded and checked");
                if let Some(job) = &mut state.job {
                    job.step = Step::Ready;
                    job.schema_changed = Some(self.schema_changed(&staged.about));
                    job.staged = Some(staged);
                }
            }
            Err(error) => {
                let reason = error.failure();
                tracing::warn!(
                    reason = reason.as_str(),
                    detail = %error,
                    version = tag,
                    "could not get the update ready; nothing changed"
                );
                state.job = None;
                state.install_lock = None;
                state.failure = Some(FailureView {
                    version: tag.to_owned(),
                    reason,
                    detail: error.to_string(),
                    at_ms: now_ms(),
                });
            }
        }
    }
}

/// Locks the install folder `dir` for the update of this process, without waiting. Another
/// infinidysk that runs from the same folder, with another config folder, then neither
/// updates it at the same time nor removes the release this one staged. `None` when
/// another process holds the lock; the operating system releases it when this process
/// ends or starts another binary.
///
/// # Errors
///
/// The folder cannot be opened, or its filesystem has no file locks.
fn lock_install(dir: &Path) -> io::Result<Option<File>> {
    let folder = File::open(dir)?;
    match folder.try_lock() {
        Ok(()) => Ok(Some(folder)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Whether `new`, the schema numbers of another binary, changes the database in use or
/// the metrics store, which is a SQLite file with either database.
fn schema_changes(own: &Schema, new: &Schema, postgres: bool) -> bool {
    let database = if postgres {
        new.postgres != own.postgres
    } else {
        new.sqlite != own.sqlite
    };
    database || new.metrics != own.metrics
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = UpdateStep)]
pub enum Step {
    Downloading,
    Verifying,
    /// The new binary runs once, to see that it starts on this system.
    Checking,
    /// Downloaded and checked; the install call restarts into it.
    Ready,
    Restarting,
}

#[derive(Serialize, ToSchema)]
#[schema(as = UpdateJob)]
pub struct JobView {
    /// The release tag.
    version: String,
    step: Step,
    done_bytes: u64,
    /// Absent when the download host does not tell.
    total_bytes: Option<u64>,
    /// Whether the new version changes the database, so that infinidysk cannot go back
    /// by itself when it does not start. Known from `ready` on.
    schema_changed: Option<bool>,
}

#[derive(Clone, Serialize, ToSchema)]
#[schema(as = UpdateFailureView)]
pub struct FailureView {
    /// The release tag.
    version: String,
    reason: Failure,
    /// One line for the admin.
    detail: String,
    at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = UpdateOutcome)]
pub enum Outcome {
    Updated,
    /// The new version did not start; the old one came back.
    RolledBack,
    /// Nothing changed.
    Failed,
}

#[derive(Serialize, ToSchema)]
#[schema(as = UpdateLast)]
pub struct LastView {
    from: String,
    to: String,
    outcome: Outcome,
    /// The word for why; absent for `updated`.
    reason: Option<String>,
    detail: Option<String>,
    at_ms: i64,
}

impl LastView {
    /// An update that ended, for the two versions it was about.
    fn of(marker: Marker) -> Option<Self> {
        let me = super::running();
        let outcome = match marker.state {
            swap::State::Updated => Outcome::Updated,
            swap::State::RolledBack => Outcome::RolledBack,
            swap::State::Failed => Outcome::Failed,
            swap::State::Staged | swap::State::Pending | swap::State::RollingBack => return None,
        };
        (marker.from == me || marker.to == me).then_some(Self {
            from: marker.from,
            to: marker.to,
            outcome,
            reason: marker.reason,
            detail: marker.detail,
            at_ms: marker.at_ms,
        })
    }
}

#[derive(Serialize, ToSchema)]
pub struct UpdateView {
    /// How this install gets a newer version.
    method: Method,
    /// Why infinidysk does not update itself; absent when it can.
    reason: Option<Reason>,
    /// What to do instead, as one sentence; set with `reason`.
    advice: Option<String>,
    /// The newer release, when one is out.
    offered: Option<Update>,
    /// The download, while it runs and when it is ready to install.
    job: Option<JobView>,
    /// When the newest scheduled or manual backup was made. Absent on PostgreSQL and when there
    /// is none; uploaded and added backups do not count.
    newest_backup_ms: Option<i64>,
    /// Why the last download did not end as `ready`.
    failure: Option<FailureView>,
    /// How the last update ended.
    last: Option<LastView>,
}

async fn view(admin: &Admin) -> UpdateView {
    let updater = &admin.updater;
    let offered = admin.updates.get();
    let reason = updater
        .install
        .blocked(offered.as_ref().map(|update| update.version.as_str()));
    let config = updater.config.clone();
    // Quiet: the page asks often, and the next start warns about a file it ignores.
    let last = tokio::task::spawn_blocking(move || Marker::peek(&config))
        .await
        .ok()
        .flatten()
        .and_then(LastView::of);
    UpdateView {
        method: reason.map_or(Method::InApp, Reason::method),
        advice: reason.map(|reason| updater.install.advice(reason)),
        reason,
        offered,
        job: updater.job(),
        newest_backup_ms: admin.backups.newest_ms(),
        failure: updater.lock().failure.clone(),
        last,
    }
}

/// How this install is updated, the newer release when one is out, and the update in
/// progress.
#[utoipa::path(get, path = "/api/v1/update", tag = "status",
    responses((status = 200, body = UpdateView)))]
pub async fn get_update(State(admin): State<Arc<Admin>>) -> Json<UpdateView> {
    Json(view(&admin).await)
}

#[derive(Deserialize, ToSchema)]
pub struct UpdateRequest {
    /// The release tag, as `offered.version` gives it.
    version: String,
}

/// Downloads and checks the offered release. Nothing is interrupted; the install call
/// restarts into it.
#[utoipa::path(post, path = "/api/v1/update", tag = "status", request_body = UpdateRequest,
    responses((status = 202, body = UpdateView), (status = 400, body = ApiError),
        (status = 409, body = ApiError)))]
pub async fn post_update(
    State(admin): State<Arc<Admin>>,
    Json(request): Json<UpdateRequest>,
) -> Result<(StatusCode, Json<UpdateView>), Fail> {
    let updater = &admin.updater;
    let tag = request.version;
    if let Some(reason) = updater.install.blocked(Some(&tag)) {
        return Err(Fail::Bad(updater.install.advice(reason)));
    }
    // Updates come from the release assets of `latest`: stable releases only.
    let stable = tag
        .strip_prefix('v')
        .and_then(|version| Version::parse(version).ok())
        .is_some_and(|version| version.pre.is_empty());
    if !stable {
        return Err(Fail::Bad(
            "Only a stable release can be installed from here.".to_owned(),
        ));
    }
    if admin
        .updates
        .get()
        .is_none_or(|offered| offered.version != tag)
    {
        return Err(Fail::Conflict(
            "This is not the version on offer. Load the page again.".to_owned(),
        ));
    }
    let Some(dir) = updater.install.exe.as_deref().and_then(Path::parent) else {
        return Err(Fail::Bad(updater.install.advice(Reason::NotArchive)));
    };
    {
        let mut state = updater.lock();
        if state
            .job
            .as_ref()
            .is_some_and(|job| job.step != Step::Ready)
        {
            return Err(Fail::Conflict(
                "The update is already in progress.".to_owned(),
            ));
        }
        if state.install_lock.is_none() {
            match lock_install(dir) {
                Ok(Some(lock)) => state.install_lock = Some(lock),
                Ok(None) => {
                    return Err(Fail::Conflict(format!(
                        "Another infinidysk that runs from {} is updating it.",
                        dir.display()
                    )));
                }
                // A filesystem without file locks: nothing to agree with, as before locks.
                Err(error) => {
                    tracing::debug!(reason = %error, "cannot lock the install folder");
                }
            }
        }
        state.failure = None;
        state.job = Some(Job {
            version: tag.clone(),
            step: Step::Downloading,
            done_bytes: 0,
            total_bytes: None,
            staged: None,
            schema_changed: None,
        });
    }
    let (worker, dir) = (Arc::clone(&admin), dir.to_owned());
    tokio::spawn(async move { worker.updater.download(&dir, &tag).await });
    Ok((StatusCode::ACCEPTED, Json(view(&admin).await)))
}

/// Restarts into the downloaded release. Open files and running imports are interrupted,
/// as for a restart.
#[utoipa::path(post, path = "/api/v1/update/install", tag = "status",
    request_body = UpdateRequest,
    responses((status = 202, description = "Restarting into the new version"),
        (status = 400, body = ApiError), (status = 409, body = ApiError),
        (status = 500, body = ApiError)))]
pub async fn post_install(
    State(admin): State<Arc<Admin>>,
    Json(request): Json<UpdateRequest>,
) -> Result<StatusCode, Fail> {
    let updater = &admin.updater;
    let Some(exe) = updater.install.exe.as_deref() else {
        return Err(Fail::Bad(updater.install.advice(Reason::NotArchive)));
    };
    // Taken first: a restore or an undo holds it while it writes the plan for the next
    // start, so the checks below see that plan.
    let (slot, _) = admin.maintenance.claim("Installing the update")?;
    // A restore, an undo and a move to PostgreSQL also decide what the next start does.
    if admin.backups.restore_waiting() {
        return Err(Fail::Conflict(
            "A database restore waits for the next start. Restart infinidysk first.".to_owned(),
        ));
    }
    if admin.database.migrating() {
        return Err(Fail::Conflict(
            "The move to PostgreSQL is not finished. Finish or cancel it first.".to_owned(),
        ));
    }
    // The job leaves `ready` while the plan is written, so no other call takes it.
    let staged = updater
        .lock()
        .job
        .as_mut()
        .filter(|job| job.version == request.version && job.step == Step::Ready)
        .and_then(|job| {
            let staged = job.staged.take()?;
            job.step = Step::Restarting;
            Some(staged)
        });
    let Some(staged) = staged else {
        return Err(Fail::Conflict(
            "This version is not downloaded yet.".to_owned(),
        ));
    };
    let rollback = if updater.schema_changed(&staged.about) {
        Rollback::None
    } else {
        Rollback::Files
    };
    // Something else may have removed the files since the download. Serving stops only for
    // a release that is still there.
    if let Some(name) = FILES.iter().find(|name| !staged.dir.join(name).is_file()) {
        tracing::warn!(
            file = name,
            dir = %staged.dir.display(),
            "the downloaded update is gone; it is not installed"
        );
        let mut state = updater.lock();
        state.job = None;
        state.install_lock = None;
        drop(state);
        return Err(Fail::Conflict(
            "The downloaded files are gone. Download the update again.".to_owned(),
        ));
    }
    let from = super::running();
    // Without the lock: the plan is synced to disk, and the download progress and the
    // status page must not wait for that. Nothing awaits between taking the job and
    // putting it back, so a dropped request cannot leave it half done.
    let planned = swap::plan(&updater.config, exe, from, &staged, rollback);
    let mut state = updater.lock();
    if let Err(error) = planned {
        if let Some(job) = &mut state.job {
            job.step = Step::Ready;
            job.staged = Some(staged);
        }
        tracing::warn!(reason = %error, "cannot write update.json; the update is not installed");
        return Err(Fail::Failed(format!(
            "Cannot write update.json in the config folder: {error}"
        )));
    }
    state.slot = Some(slot);
    // The swap runs after the updater is gone, so the lock on the install folder must
    // outlive it. The operating system releases it when this process ends or starts the
    // new binary (the file closes on exec).
    if let Some(lock) = state.install_lock.take() {
        std::mem::forget(lock);
    }
    drop(state);
    tracing::info!(from, to = %staged.about.version, "installing the update; restarting");
    updater.installing.store(true, Ordering::Relaxed);
    admin.cancel.cancel();
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_process_at_a_time_locks_the_install_folder() {
        let dir = std::env::temp_dir().join(format!(
            "infinidysk-install-lock-{}",
            infinidysk_core::ItemId::new()
        ));
        std::fs::create_dir(&dir).unwrap();
        // Two opens hold two locks, as two processes would.
        let first = lock_install(&dir).unwrap();
        assert!(first.is_some());
        assert!(lock_install(&dir).unwrap().is_none());
        drop(first);
        assert!(lock_install(&dir).unwrap().is_some());
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_schema_change_counts_for_the_database_in_use_and_the_metrics_store() {
        let own = Schema {
            sqlite: 7,
            postgres: 5,
            metrics: 4,
        };
        let with = |change: fn(&mut Schema)| {
            let mut new = own;
            change(&mut new);
            new
        };
        for postgres in [false, true] {
            assert!(!schema_changes(&own, &with(|_| {}), postgres));
            // The metrics store is SQLite with either database.
            assert!(schema_changes(&own, &with(|s| s.metrics += 1), postgres));
        }
        // Only the database in use counts.
        assert!(schema_changes(&own, &with(|s| s.sqlite += 1), false));
        assert!(!schema_changes(&own, &with(|s| s.sqlite += 1), true));
        assert!(schema_changes(&own, &with(|s| s.postgres += 1), true));
        assert!(!schema_changes(&own, &with(|s| s.postgres += 1), false));
    }
}
