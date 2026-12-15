//! Server status, restart and logs.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::Admin;
use crate::config;
use crate::logs::{self, Entry, Level};

#[derive(Serialize, ToSchema)]
pub(super) struct Status {
    version: &'static str,
    /// The full commit this build came from, when known.
    commit: Option<&'static str>,
    /// The name of an unreleased build (`edge-<YYYYMMDD>.<HHMM>`, `nightly-<YYYYMMDD>.<HHMM>`);
    /// absent for a release. Such a build has `main` changes past `version`.
    build: Option<&'static str>,
    /// The entry script of the UI this server serves; tabs running another one are stale.
    ui_entry: Option<&'static str>,
    /// Set when a newer release is out.
    update: Option<crate::update::Update>,
    mount: MountStatus,
    /// The segment cache's disk tier; none while it is off.
    disk_cache: Option<DiskCacheStatus>,
    /// Unix milliseconds this process started; changes after a restart.
    started_ms: i64,
    /// Why scheduled backups need a look; absent when they are fine or off.
    backup_warning: Option<String>,
    /// The API browser is served at `/api/v1/docs` (`INFINIDYSK_API_DOCS=true`).
    api_docs: bool,
}

#[derive(Serialize, ToSchema)]
pub(super) struct MountStatus {
    dir: String,
    /// This process serves the built-in FUSE mount (on in the settings it started with,
    /// and Linux). Off means nothing to warn about.
    enabled: bool,
    mounted: bool,
    /// Why it is not mounted.
    reason: Option<String>,
}

/// Sizes are bytes; counters are since the disk cache started.
#[derive(Default, Serialize, ToSchema)]
pub(super) struct DiskCacheStatus {
    dir: String,
    /// Why it is enabled but not running; the rest is 0 then.
    reason: Option<String>,
    /// Still indexing files an earlier run left; the sizes grow meanwhile.
    indexing: bool,
    used_bytes: u64,
    protected_bytes: u64,
    committed_bytes: u64,
    available_bytes: u64,
    segments: u64,
    /// The size limit, lowered so the volume keeps 1 GB free.
    capacity_bytes: u64,
    /// The configured size limit.
    limit_bytes: u64,
    /// Free space on the cache's volume.
    free_bytes: Option<u64>,
    /// Segments not read for this long are deleted.
    max_age_hours: u64,
    hits: u64,
    written_bytes: u64,
    /// Deleted to stay under the size limit or because they were not read in time.
    evicted_bytes: u64,
    /// Segments not cached because the disk fell behind.
    skipped_writes: u64,
    failed_writes: u64,
}

/// Server version, whether a newer build exists, FUSE mount and disk cache state.
#[utoipa::path(get, path = "/api/v1/status", tag = "status",
    responses((status = 200, body = Status)))]
pub(super) async fn get_status(State(admin): State<Arc<Admin>>) -> Json<Status> {
    let mount = admin.mount.borrow().clone();
    let cache = admin.live.cache().stats();
    let disk_cache = match (cache.disk, cache.disk_failure) {
        (Some(d), _) => Some(DiskCacheStatus {
            dir: d.dir.display().to_string(),
            reason: None,
            indexing: d.indexing,
            used_bytes: d.bytes,
            protected_bytes: d.protected_bytes,
            committed_bytes: d.committed_bytes,
            available_bytes: d.capacity.saturating_sub(d.committed_bytes),
            segments: d.items,
            capacity_bytes: d.capacity,
            limit_bytes: d.limit,
            free_bytes: d.free,
            max_age_hours: d.max_age.as_secs() / 3600,
            hits: cache.disk_hits,
            written_bytes: d.written,
            evicted_bytes: d.evicted,
            skipped_writes: d.skipped,
            failed_writes: d.failed,
        }),
        (None, Some((dir, reason))) => Some(DiskCacheStatus {
            dir: dir.display().to_string(),
            reason: Some(reason),
            ..DiskCacheStatus::default()
        }),
        (None, None) => None,
    };
    let backup_warning = admin.backups.warning(
        admin.config.read().await.settings(),
        admin
            .maintenance
            .last_run(config::MaintenanceJob::BackupDatabase)
            .as_ref(),
    );
    Json(Status {
        version: crate::update::running(),
        commit: crate::update::COMMIT,
        build: crate::update::BUILD,
        ui_entry: crate::ui::entry(),
        update: admin.updates.get(),
        mount: MountStatus {
            dir: admin.live.mount_dir().to_owned(),
            enabled: admin.live.fuse_enabled(),
            mounted: mount.is_ok(),
            reason: mount.err(),
        },
        disk_cache,
        started_ms: logs::started_ms(),
        backup_warning,
        api_docs: admin.api_docs,
    })
}

/// Stops gracefully and starts again in the same process, to apply settings read only at
/// startup. Open files and running imports are interrupted.
#[utoipa::path(post, path = "/api/v1/restart", tag = "status",
    responses((status = 202, description = "Restarting")))]
pub(super) async fn post_restart(State(admin): State<Arc<Admin>>) -> StatusCode {
    tracing::info!(target: "infinidysk::admin", "restarting to apply settings");
    admin.restart.store(true, Ordering::Relaxed);
    admin.cancel.cancel();
    StatusCode::ACCEPTED
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct LogQuery {
    /// Least severe level to include; default `info`.
    level: Option<Level>,
    /// Only events logged for this task (a maintenance job id); the server keeps the
    /// last 1000 per task.
    task: Option<String>,
}

/// Recent log events, oldest first; the server keeps the last 2000.
#[utoipa::path(get, path = "/api/v1/logs", tag = "status", params(LogQuery),
    responses((status = 200, body = [Entry])))]
pub(super) async fn get_logs(Query(query): Query<LogQuery>) -> Json<Vec<Entry>> {
    Json(logs::LOGS.snapshot(query.level.unwrap_or(Level::Info), query.task.as_deref()))
}
