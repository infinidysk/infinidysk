//! Manual PAR2 actions stay distinct from the existing Arr replacement action.

mod coverage;

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use infinidysk_core::{BlobId, ItemId};
use infinidysk_db::{
    repair::Owner,
    repair_jobs::{DAMAGED, EXHAUSTED, Job},
};
use infinidysk_queue::repair::{Phase, PhaseProgress};
use infinidysk_vfs::Vfs;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::admin::{Admin, ApiError, Fail};
use coverage::{BucketStorage, RepairCoverage};

/// What a step of a running repair counts.
#[derive(Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Par2ProgressUnit {
    /// Files the NZB lists that were examined as candidates. Not verified sources: the
    /// list also holds parity and unprotected files.
    PostedFiles,
    /// Slices of the protected files checked, good or damaged.
    Slices,
    /// Independent recovery rows accepted, of those the damaged slices need.
    RecoveryRows,
    /// Intact slices fed to the solver.
    InputSlices,
    /// Protected files whose complete hash matched.
    VerifiedFiles,
}

/// How far the current step of a running repair got. It covers this step of the current
/// PAR2 set only, never the whole job.
#[derive(Serialize, ToSchema)]
pub struct Par2Progress {
    unit: Par2ProgressUnit,
    completed: usize,
    /// Always above zero.
    total: usize,
}

impl Par2Progress {
    /// `None` when the step has nothing to count.
    fn of(step: &PhaseProgress) -> Option<Self> {
        (step.total() > 0).then(|| Self {
            unit: match step.phase() {
                Phase::Sources => Par2ProgressUnit::PostedFiles,
                Phase::Slices => Par2ProgressUnit::Slices,
                Phase::Recovery => Par2ProgressUnit::RecoveryRows,
                Phase::Reconstruction => Par2ProgressUnit::InputSlices,
                Phase::Verification => Par2ProgressUnit::VerifiedFiles,
            },
            completed: step.completed(),
            total: step.total(),
        })
    }
}

/// What the current PAR2 set of a running repair still needs. It covers that set only;
/// other sets of the same job can follow.
#[derive(Serialize, ToSchema)]
pub struct Par2Assessment {
    /// Slices to rebuild, missing or corrupt. Zero when the set only needs its complete
    /// files verified. Not a count of damaged articles.
    affected_slices: usize,
    /// Independent recovery rows selected so far. Equals `affected_slices` once selection
    /// ends. It does not say how many more rows are available.
    selected_rows: usize,
    /// Estimated decoded bytes of source articles the solver and the final verification
    /// still process. It assumes the source data stays readable. An article counts in full,
    /// once per pass that uses it. It is not provider traffic: read-ahead, retries, recovery
    /// data and protocol overhead are left out. Null while unknown, such as before enough
    /// rows are selected; zero when no source data is left.
    estimated_remaining_source_bytes: Option<u64>,
}

impl Par2Assessment {
    /// `None` until every slice of the set was checked. `progress` is the sample of `step`
    /// already taken, so both show the same row count.
    fn of(step: &PhaseProgress, progress: Option<&Par2Progress>) -> Option<Self> {
        let affected_slices = step.affected_slices()?;
        Some(Self {
            affected_slices,
            selected_rows: match step.phase() {
                Phase::Recovery => progress?.completed,
                // The solver starts with one row for each affected slice.
                _ => affected_slices,
            },
            estimated_remaining_source_bytes: step.estimated_remaining_source_bytes(),
        })
    }
}

#[derive(Serialize, ToSchema)]
pub struct Par2Job {
    id: Uuid,
    state: &'static str,
    /// The current step of a running attempt, in English. Null when the job is not running
    /// or its step is unknown.
    phase: Option<&'static str>,
    /// Counts of the step in `phase`. Null when the step has no known count.
    progress: Option<Par2Progress>,
    /// What the current PAR2 set still needs. Null when the job is not a running repair or
    /// the set's slices are not all checked.
    assessment: Option<Par2Assessment>,
    /// The saved result or deferral, in English. While the job runs, it is from an earlier
    /// attempt, unless `refresh_pending` is set.
    reason: String,
    refresh_pending: bool,
    attempts: i32,
    verify_only: bool,
    transferred_bytes: i64,
    stored_bytes: i64,
    updated_at: i64,
    duration_ms: i64,
    verified_bytes: i64,
    item_id: Option<Uuid>,
    file_path: Option<String>,
    next_at: i64,
    checked_articles: i64,
    total_articles: i64,
    completed_requests: i64,
    missing_requests: i64,
}

impl From<Job> for Par2Job {
    fn from(job: Job) -> Self {
        Self {
            id: job.id,
            state: match job.state {
                0 => "queued",
                1 => "running",
                2 if job.verify_only => "available",
                2 => "verified",
                3 => "repaired",
                4 => "deferred",
                5 if job.outcome == DAMAGED => "damaged",
                5 if job.outcome == EXHAUSTED => "failed",
                5 => "unavailable",
                6 => "cancelled",
                _ => "failed",
            },
            phase: None,
            progress: None,
            assessment: None,
            reason: job.reason,
            refresh_pending: false,
            attempts: job.attempts,
            verify_only: job.verify_only,
            transferred_bytes: job.transferred_bytes,
            stored_bytes: job.stored_bytes,
            updated_at: job.updated_at,
            duration_ms: job.duration_ms.saturating_add(
                job.started_at
                    .filter(|_| job.state == 1)
                    .map_or(0, |started| {
                        infinidysk_db::now_ms().saturating_sub(started).max(0)
                    }),
            ),
            verified_bytes: job.verified_bytes,
            item_id: job.item_id,
            file_path: job.file_path,
            next_at: job.next_at,
            checked_articles: job.checked_articles,
            total_articles: job.total_articles,
            completed_requests: job.completed_requests,
            missing_requests: job.missing_requests,
        }
    }
}

const WAITING: &str = "Waiting for the FUSE mount to refresh.";

// An uncertain commit also needs invalidation. Preserve its error and never
// describe a failed attempt as a saved repair.
pub(super) fn job_status(repairs: &super::Repairs, vfs: &Vfs, job: Job) -> Par2Job {
    let live = repairs.live_phase(&job);
    let nzb = job.nzb_blob;
    let mut view = Par2Job::from(job);
    if let Some(live) = live {
        view.phase = Some(live.label);
        if let Some(step) = live.step.as_deref() {
            view.progress = Par2Progress::of(step);
            view.assessment = Par2Assessment::of(step, view.progress.as_ref());
        }
    }
    if !view.verify_only && nzb.is_some_and(|id| vfs.repair_refresh_pending(BlobId(id))) {
        view.refresh_pending = true;
        if matches!(view.state, "verified" | "repaired") {
            // Keep the verified scope, such as missing slice checksums.
            view.reason = if view.reason.is_empty() {
                format!("Repair saved. {WAITING}")
            } else {
                format!("Repair saved. {WAITING} {}", view.reason)
            };
        } else if view.reason.is_empty() {
            view.reason.push_str(WAITING);
        } else if view.state == "running" {
            // The saved reason is from an earlier attempt; the refresh is current.
            view.reason = format!("{WAITING} Previous attempt · {}", view.reason);
        } else {
            view.reason = format!("{WAITING} {}", view.reason);
        }
    }
    view
}

#[derive(Serialize, ToSchema)]
pub struct Par2Status {
    enabled: bool,
    repair: Option<Par2Job>,
    verification: Option<Par2Job>,
    /// A saved repair still waits for the FUSE mount to refresh, even when
    /// `repair` is absent because its coverage is stale. Repairs wait for it.
    refresh_pending: bool,
    /// Where the saved repairs this file reads are kept, from the local catalog. Absent
    /// when no repair, saved PAR2 data or bucket could apply to the file. A past job is
    /// never coverage.
    coverage: Option<RepairCoverage>,
}

async fn file(db: &infinidysk_db::Db, id: Uuid) -> Result<infinidysk_db::Item, Fail> {
    let item = db.item(ItemId(id)).await?.ok_or(Fail::NotFound)?;
    if item.meta_blob.is_none() {
        return Err(Fail::Bad("Only files support PAR2 work.".into()));
    }
    Ok(item)
}

async fn owner(db: &infinidysk_db::Db, id: Uuid) -> Result<(Owner, Option<BlobId>), Fail> {
    let item = file(db, id).await?;
    Ok((Owner::Item(item.id), item.nzb_blob))
}

/// The PAR2 repair and verification jobs of one file.
#[utoipa::path(get, path = "/api/v1/files/{id}/par2", tag = "files",
    params(("id" = Uuid, Path)), responses((status = 200, body = Par2Status), (status = 404, body = ApiError)))]
pub async fn get_par2_status(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Par2Status>, Fail> {
    let mut status = par2_status(&admin.repairs, &admin.vfs, id).await?;
    if let Some(coverage) = &mut status.coverage
        && coverage.bucket_only > 0
        && !coverage
            .issues
            .contains(&coverage::CoverageIssue::BucketOff)
        && admin
            .repairs
            .bucket_session()
            .is_none_or(|session| session.reads.problem().is_some())
    {
        coverage
            .issues
            .push(coverage::CoverageIssue::BucketUnavailable);
    }
    Ok(Json(status))
}

pub(super) async fn par2_status(
    repairs: &super::Repairs,
    vfs: &Vfs,
    id: Uuid,
) -> Result<Par2Status, Fail> {
    let db = &repairs.db;
    let item = file(db, id).await?;
    let (owner, nzb) = (Owner::Item(item.id), item.nzb_blob);
    Ok(Par2Status {
        enabled: infinidysk_core::experiment("par2-repair"),
        repair: db
            .par2_result(owner, false)
            .await?
            .map(|job| job_status(repairs, vfs, job)),
        verification: db
            .par2_result(owner, true)
            .await?
            .map(|job| job_status(repairs, vfs, job)),
        refresh_pending: nzb.is_some_and(|nzb| vfs.repair_refresh_pending(nzb)),
        coverage: coverage::file_coverage(db, &item).await,
    })
}

async fn request(admin: &Admin, id: Uuid, verify: bool) -> Result<StatusCode, Fail> {
    if !infinidysk_core::experiment("par2-repair") {
        // Missing files and directories keep their usual errors when disabled.
        owner(admin.queue.db(), id).await?;
        return Err(Fail::Conflict(
            "Turn on PAR2 repair in Settings → Health monitoring → Advanced settings and restart first.".into(),
        ));
    }
    enqueue(&admin.repairs, &admin.vfs, id, verify).await
}

pub(super) async fn enqueue(
    repairs: &super::Repairs,
    vfs: &Vfs,
    id: Uuid,
    verify: bool,
) -> Result<StatusCode, Fail> {
    // Keep the refresh check and both database writes on the same side
    // of publication. Verification uses a separate job.
    let _guard = if verify {
        None
    } else {
        Some(repairs.lifecycle.lock().await)
    };
    let db = &repairs.db;
    let (owner, nzb) = owner(db, id).await?;
    if !verify && nzb.is_some_and(|nzb| vfs.repair_refresh_pending(nzb)) {
        return Err(Fail::Conflict(WAITING.to_owned()));
    }
    let full = |error: infinidysk_db::Error| -> Fail {
        match error {
            infinidysk_db::Error::RepairQueueFull => Fail::Conflict(
                "The repair queue is full. Wait for a job to finish or cancel a pending one."
                    .into(),
            ),
            error => error.into(),
        }
    };
    let now = infinidysk_db::now_ms();
    let Some(job) = db.request_par2(owner, verify, now).await.map_err(full)? else {
        return Err(Fail::Conflict(
            "The file has no original NZB needed for reconstruction.".into(),
        ));
    };
    db.restart_par2(job, now).await.map_err(full)?;
    Ok(StatusCode::ACCEPTED)
}

/// Queues a PAR2 repair of one file; needs `health.par2_repair`.
#[utoipa::path(post, path = "/api/v1/files/{id}/par2", tag = "files",
    params(("id" = Uuid, Path)), responses((status = 202), (status = 404, body = ApiError), (status = 409, body = ApiError)))]
pub async fn post_par2_repair(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    request(&admin, id, false).await
}

#[utoipa::path(post, path = "/api/v1/files/{id}/verify", tag = "files",
    params(("id" = Uuid, Path)), responses((status = 202), (status = 404, body = ApiError), (status = 409, body = ApiError)))]
/// Check every article's availability with bounded body spot checks. Never downloads a full file for hashing.
pub async fn post_par2_verify(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    request(&admin, id, true).await
}

async fn cancel_job(repairs: &super::Repairs, id: Uuid, verify: bool) -> Result<(), Fail> {
    if verify {
        return Ok(repairs.db.cancel_par2(id, infinidysk_db::now_ms()).await?);
    }
    let published = repairs.lifecycle.lock().await;
    repairs
        .db
        .cancel_unpublished_par2(id, infinidysk_db::now_ms(), *published)
        .await?;
    drop(published);
    Ok(())
}

async fn cancel(admin: &Admin, id: Uuid, verify: bool) -> Result<StatusCode, Fail> {
    let (owner, _) = owner(admin.queue.db(), id).await?;
    if let Some(job) = admin.queue.db().par2_result(owner, verify).await? {
        cancel_job(&admin.repairs, job.id, job.verify_only).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Cancels the PAR2 repair of one file; with none queued or running, nothing changes.
#[utoipa::path(delete, path = "/api/v1/files/{id}/par2", tag = "files",
    params(("id" = Uuid, Path)), responses((status = 204), (status = 404, body = ApiError)))]
pub async fn delete_par2_repair(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    cancel(&admin, id, false).await
}

/// Cancels the PAR2 verification of one file; with none queued or running, nothing changes.
#[utoipa::path(delete, path = "/api/v1/files/{id}/verify", tag = "files",
    params(("id" = Uuid, Path)), responses((status = 204), (status = 404, body = ApiError)))]
pub async fn delete_par2_verify(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    cancel(&admin, id, true).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CleanupResolution {
    /// Inspect the file or delete the saved cutover copy in Settings → Database.
    DatabaseSettings,
    /// Inspect the file or delete the restore undo copy in Settings → Backups.
    BackupSettings,
    /// Inspect the file, any journal sidecars, and folder permissions on disk.
    Manual,
    /// Check the volume and folder permissions so the directory sync succeeds.
    DirectorySync,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct RepairCleanupPause {
    /// Which saved database prevented repair cleanup from running.
    pub database: super::storage::RollbackDatabase,
    /// Path to the affected saved database on disk.
    pub path: String,
    /// Why the saved database could not be read reliably.
    pub reason: String,
    /// Where the operator can resolve the saved copy without automatic deletion.
    pub resolution: CleanupResolution,
}

pub(super) fn cleanup_pause_view(
    pause: super::storage::CleanupPause,
    is_postgres: bool,
    env_managed: bool,
    undo_listed: bool,
) -> RepairCleanupPause {
    use super::storage::RollbackDatabase;

    let resolution = if pause.directory_sync {
        CleanupResolution::DirectorySync
    } else {
        match pause.database {
            RollbackDatabase::Cutover if is_postgres && !env_managed => {
                CleanupResolution::DatabaseSettings
            }
            // Backups hides the undo copy when only its sidecars remain or a restore waits.
            RollbackDatabase::Undo if undo_listed => CleanupResolution::BackupSettings,
            RollbackDatabase::PreviousSqlite
            | RollbackDatabase::Cutover
            | RollbackDatabase::Undo => CleanupResolution::Manual,
        }
    };
    RepairCleanupPause {
        database: pause.database,
        path: pause.path.display().to_string(),
        reason: pause.reason,
        resolution,
    }
}

#[derive(Serialize, ToSchema)]
pub struct Par2Jobs {
    enabled: bool,
    pending_jobs: i64,
    /// Pending jobs, then the latest finished ones.
    jobs: Vec<Par2Job>,
    /// `None` when the repair store cannot be read; the jobs stay usable.
    storage_used_bytes: Option<u64>,
    /// Set when repair cleanup paused to protect an unreadable rollback database.
    cleanup_pause: Option<RepairCleanupPause>,
    /// Referenced bucket storage from the local catalog. Absent while no bucket is bound
    /// and no repair or saved PAR2 data depends on an earlier one, or when the catalog
    /// cannot be read; the jobs stay usable.
    bucket: Option<BucketStorage>,
}

/// PAR2 jobs of every file, pending ones first, and the space the repair store uses.
#[utoipa::path(get, path = "/api/v1/health/par2", tag = "health",
    responses((status = 200, body = Par2Jobs), (status = 500, body = ApiError)))]
pub async fn get_par2_jobs(State(admin): State<Arc<Admin>>) -> Result<Json<Par2Jobs>, Fail> {
    let cleanup_pause = admin.repairs.cleanup_pause().map(|pause| {
        let undo_listed =
            pause.database == super::storage::RollbackDatabase::Undo && admin.backups.undo_listed();
        cleanup_pause_view(
            pause,
            admin.database.is_postgres(),
            admin.database.is_env_managed(),
            undo_listed,
        )
    });
    Ok(Json(Par2Jobs {
        enabled: infinidysk_core::experiment("par2-repair"),
        pending_jobs: admin.queue.db().par2_pending().await?,
        jobs: admin
            .queue
            .db()
            .par2_jobs_with_refresh(&admin.vfs.repair_refreshes())
            .await?
            .into_iter()
            .map(|job| job_status(&admin.repairs, &admin.vfs, job))
            .collect(),
        storage_used_bytes: admin
            .repairs
            .used_bytes()
            .await
            .inspect_err(|error| {
                tracing::warn!(reason = %error, "repair storage use could not be read");
            })
            .ok(),
        cleanup_pause,
        bucket: admin
            .queue
            .db()
            .bucket_summary()
            .await
            .inspect_err(|error| {
                tracing::warn!(reason = %error, "repair bucket storage could not be read");
            })
            .ok()
            .and_then(|summary| coverage::storage(&summary)),
    }))
}

/// Cancels one PAR2 job.
#[utoipa::path(delete, path = "/api/v1/health/par2-jobs/{id}", tag = "health",
    params(("id" = Uuid, Path)), responses((status = 204), (status = 500, body = ApiError)))]
pub async fn delete_par2_job(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    let verify = admin.repairs.db.par2_is_verification(id).await?;
    cancel_job(&admin.repairs, id, verify).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    #[test]
    fn stored_outcome_names_terminal_states_and_duration_stops_growing() {
        use infinidysk_db::repair_jobs::{DAMAGED, EXHAUSTED};
        for (outcome, verify_only, expected) in [
            (EXHAUSTED, false, "failed"),
            (0, false, "unavailable"),
            (DAMAGED, true, "damaged"),
            // Reason text no longer decides the state.
            (0, true, "unavailable"),
        ] {
            let reason = "Retry limit reached: Missing or corrupt articles found.";
            let view = super::Par2Job::from(infinidysk_db::repair_jobs::Job {
                id: uuid::Uuid::nil(),
                nzb_blob: None,
                item_id: None,
                meta_blob: None,
                meta_generation: None,
                generation: 0,
                claim_generation: 0,
                verify_only,
                state: 5,
                attempts: 3,
                reason: reason.into(),
                transferred_bytes: 0,
                stored_bytes: 0,
                updated_at: 1,
                duration_ms: 100,
                verified_bytes: 0,
                started_at: Some(0),
                next_at: 1,
                scan_at: None,
                repair_on_failure: false,
                checked_articles: 0,
                total_articles: 0,
                completed_requests: 0,
                missing_requests: 0,
                file_path: None,
                outcome,
            });

            assert_eq!(view.state, expected);
            assert_eq!(view.duration_ms, 100);
        }
    }

    #[test]
    fn repair_api_keeps_operation_names_unique_and_preserves_server_status() {
        let spec: serde_json::Value =
            serde_json::from_str(&crate::admin::openapi_json().unwrap()).unwrap();
        let mut names = std::collections::HashSet::new();
        for path in spec["paths"].as_object().unwrap().values() {
            for operation in path.as_object().unwrap().values() {
                if let Some(name) = operation["operationId"].as_str() {
                    assert!(names.insert(name), "duplicate operation: {name}");
                }
            }
        }
        let status = &spec["paths"]["/api/v1/status"]["get"]["parameters"];
        assert!(status.as_array().is_none_or(Vec::is_empty));
    }

    #[test]
    fn cleanup_pause_view_picks_valid_resolution_for_each_database() {
        use std::path::PathBuf;

        use super::super::storage::{CleanupPause, RollbackDatabase};
        use super::{CleanupResolution, cleanup_pause_view};

        let make = |database, directory_sync| CleanupPause {
            database,
            path: PathBuf::from("/config/saved.sqlite"),
            reason: "rollback database has a journal (-wal)".into(),
            directory_sync,
        };

        assert_eq!(
            cleanup_pause_view(make(RollbackDatabase::Cutover, false), true, false, false)
                .resolution,
            CleanupResolution::DatabaseSettings
        );
        assert_eq!(
            cleanup_pause_view(make(RollbackDatabase::Cutover, false), true, true, false)
                .resolution,
            CleanupResolution::Manual
        );
        assert_eq!(
            cleanup_pause_view(make(RollbackDatabase::Cutover, false), false, false, false)
                .resolution,
            CleanupResolution::Manual
        );
        assert_eq!(
            cleanup_pause_view(make(RollbackDatabase::Undo, false), false, false, true).resolution,
            CleanupResolution::BackupSettings
        );
        // Only sidecars remain, or a restore waits: Backups shows no delete control.
        assert_eq!(
            cleanup_pause_view(make(RollbackDatabase::Undo, false), false, false, false).resolution,
            CleanupResolution::Manual
        );
        assert_eq!(
            cleanup_pause_view(make(RollbackDatabase::Undo, false), true, false, false).resolution,
            CleanupResolution::Manual
        );
        assert_eq!(
            cleanup_pause_view(
                make(RollbackDatabase::PreviousSqlite, false),
                true,
                false,
                false
            )
            .resolution,
            CleanupResolution::Manual
        );
        assert_eq!(
            cleanup_pause_view(make(RollbackDatabase::Cutover, true), true, false, false)
                .resolution,
            CleanupResolution::DirectorySync
        );
        assert_eq!(
            cleanup_pause_view(make(RollbackDatabase::Undo, true), false, false, false).resolution,
            CleanupResolution::DirectorySync
        );
    }
}
