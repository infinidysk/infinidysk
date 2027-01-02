//! Admin API for the UI under `/api/v1`, behind [`auth::require`]. `/api/v1/openapi.json`
//! describes it.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use infinidysk_health::Health;
use infinidysk_nntp::Client;
use infinidysk_queue::{Queue, service};
use infinidysk_vfs::Vfs;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{RwLock, watch};
use tokio_util::sync::CancellationToken;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, SecurityScheme};
use utoipa::{IntoParams, Modify, OpenApi, ToSchema};

use crate::app::Live;
use crate::auth::{self, Auth};
use crate::backup;
use crate::config::{self, ConfigStore};
use crate::database;
use crate::files;
use crate::library;
use crate::maintenance;
use crate::metrics::{self, Metrics};
use crate::provider_status;
use crate::provider_test;
use crate::quota;
use crate::release_notes;
use crate::sab;
use crate::upgrade;

mod arr;
mod docs;
mod events;
mod health;
mod history;
mod holds;
mod inspect;
mod notifications;
mod queue;
mod settings;
mod status;
mod support;
mod torrents;
mod traces;

pub use health::{
    ActionNeededFile, ActionNeededPage, CheckRepair, CheckResult, HealthCheckView,
    HealthHistoryEntry, ItemHealth, ScheduledCheck, StateCount, UserRequestAction, UserRequestView,
};
pub(crate) use settings::SpacePreview;
pub use traces::TRACE_CAPACITY;

const DEFAULT_PAGE: usize = 500;
const MAX_PAGE: usize = 10_000;

pub struct Admin {
    pub config: Arc<RwLock<ConfigStore>>,
    pub queue: Arc<Queue>,
    pub client: Arc<Client>,
    pub debrid: Arc<crate::debrid::Debrid>,
    pub qbit: Arc<crate::qbit::Qbit>,
    pub(crate) checks: Arc<crate::debrid::checks::Checks>,
    pub torrents: Arc<infinidysk_queue::torrents::Torrents>,
    pub vfs: Arc<Vfs>,
    pub(crate) pins: crate::pins::Pins,
    pub health: Arc<Health>,
    pub repairs: Arc<crate::repair::Repairs>,
    pub live: Live,
    pub(crate) space_preview: SpacePreview,
    pub metrics: Arc<Metrics>,
    pub arr: Arc<crate::arr::Discovery>,
    pub tests: provider_test::Tests,
    /// `Ok` while FUSE is mounted, otherwise why not.
    pub mount: watch::Receiver<Result<infinidysk_vfs::Kernel, String>>,
    pub library: Arc<crate::library::Library>,
    pub maintenance: Arc<crate::maintenance::Maintenance>,
    pub backups: Arc<crate::backup::Backups>,
    pub updates: Arc<crate::update::Updates>,
    pub updater: Arc<crate::update::api::Updater>,
    pub database: Arc<crate::database::Migrator>,
    pub leftovers: Arc<upgrade::leftovers::Leftovers>,
    /// Ends event streams at shutdown.
    pub cancel: CancellationToken,
    /// Set before `cancel` when the process should start again.
    pub restart: Arc<AtomicBool>,
    /// `INFINIDYSK_API_DOCS`: serve the API browser at `/api/v1/docs`.
    pub api_docs: bool,
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "infinidysk admin API",
        description = "The API the web UI uses. Scripts send the admin API key from Settings / Access \
            in the `X-Api-Key` header; a browser signed in to the web UI sends its session cookie. \
            Sizes are decimal bytes and times are Unix milliseconds unless a field says otherwise."
    ),
    tags(
        (name = "arr", description = "Arr instances: discovery, connection tests and the daily reconciliation"),
        (name = "auth", description = "Signing in and out, first-time setup and the admin password"),
        (name = "backups", description = "Database backups: list, download, upload, verify and restore"),
        (name = "debrid", description = "Debrid accounts: status, signing in, token tests and reconnecting"),
        (name = "database", description = "Which database runs, and the move from SQLite to PostgreSQL"),
        (name = "events", description = "Server-sent events that say which list changed"),
        (name = "files", description = "Files under `/content`: details, health checks, repair, analysis and removal"),
        (name = "health", description = "Files that need action, health check results, the check schedule and rejected releases"),
        (name = "history", description = "Finished import jobs"),
        (name = "library", description = "Converting library folders between symlinks and STRM files"),
        (name = "maintenance", description = "Maintenance jobs, their window and their reports"),
        (name = "metrics", description = "Throughput, provider scores, reads and Prometheus metrics"),
        (name = "notifications", description = "Outbound notification tests and delivery status"),
        (name = "queue", description = "Adding, inspecting, pausing and removing NZB import jobs"),
        (name = "settings", description = "Settings, providers, provider tests and quotas"),
        (name = "torrents", description = "Torrent jobs: adding, inspecting, pausing, retrying and removing them, and the apps that add some"),
        (name = "status", description = "Version, mount and cache state, logs, restart and support packs"),
        (name = "tracing", description = "Open reads and read traces for bug reports"),
        (name = "upgrade", description = "The one-time import from 1.x and the 1.x data it left behind"),
    ),
    paths(
        notifications::get_notifications,
        notifications::test_notification,
        settings::get_settings,
        settings::put_settings,
        settings::patch_settings,
        settings::get_key,
        settings::get_catalog,
        provider_status::post_provider_check,
        provider_status::post_proxy_check,
        provider_status::get_provider_status,
        provider_status::post_provider_retry,
        provider_test::post_speed_test,
        provider_test::get_provider_tests,
        provider_test::delete_provider_test,
        quota::get_provider_usage,
        quota::post_reset_usage,
        queue::get_queue,
        queue::post_queue,
        queue::get_queue_paused,
        queue::put_queue_paused,
        queue::put_queue_job_paused,
        queue::delete_queue_job,
        queue::get_queue_nzb,
        inspect::post_nzb_inspect,
        history::get_history,
        history::delete_history_job,
        history::get_history_nzb,
        history::post_retry,
        health::get_health,
        health::get_health_summary,
        health::get_health_schedule,
        health::get_rejected_releases,
        health::get_action_needed,
        health::get_action_needed_ids,
        health::post_action_needed,
        crate::pins::api::put_pin,
        crate::pins::api::delete_pin,
        crate::pins::api::get_pin,
        crate::pins::api::get_pins,
        crate::pins::api::resolve_file,
        files::get_files,
        files::get_file,
        files::post_check,
        files::post_repair,
        crate::repair::api::get_par2_status,
        crate::repair::api::post_par2_repair,
        crate::repair::api::post_par2_verify,
        crate::repair::api::delete_par2_repair,
        crate::repair::api::delete_par2_verify,
        crate::repair::api::get_par2_jobs,
        crate::repair::bucket::api::get_bucket,
        crate::repair::bucket::api::put_bucket_uploads,
        crate::repair::bucket::api::post_bucket_check,
        crate::repair::bucket::detach::post_bucket_detach,
        crate::repair::bucket::estimate::get_bucket_estimate,
        crate::repair::api::delete_par2_job,
        files::post_analyze,
        files::get_nzb,
        files::get_removal,
        files::delete_file,
        files::post_link,
        events::get_events,
        status::get_status,
        release_notes::get_release_notes,
        release_notes::get_whats_new,
        release_notes::post_whats_new_seen,
        crate::update::api::get_update,
        crate::update::api::post_update,
        crate::update::api::post_install,
        status::post_restart,
        arr::get_arr_status,
        arr::post_arr_discover,
        arr::post_arr_test,
        arr::get_reconcile,
        arr::post_reconcile_confirm,
        arr::delete_reconcile,
        settings::get_performance,
        crate::debrid::api::get_debrid_accounts,
        crate::debrid::api::post_debrid_test,
        crate::debrid::api::post_debrid_reconnect,
        crate::debrid::sign_in::post_debrid_sign_in,
        crate::debrid::sign_in::post_debrid_signed_in,
        crate::qbit::api::get_torrent_clients,
        torrents::get_torrents,
        torrents::post_torrents,
        torrents::get_torrent,
        torrents::post_pause,
        torrents::post_resume,
        torrents::post_torrent_retry,
        torrents::post_delete,
        torrents::get_torrents_paused,
        torrents::put_torrents_paused,
        crate::debrid::health_api::get_hosted_health,
        crate::debrid::health_api::get_hosted_files,
        crate::debrid::health_api::get_hosted_file,
        crate::debrid::health_api::post_check_access,
        holds::get_kept,
        holds::delete_kept,
        status::get_logs,
        support::post_support_pack,
        traces::get_reads,
        traces::get_tracing,
        traces::put_tracing,
        traces::get_traces,
        traces::get_trace,
        traces::export_trace,
        metrics::get_overview,
        metrics::get_file_reads,
        metrics::get_live,
        metrics::get_prometheus,
        auth::status,
        auth::setup,
        auth::login,
        auth::logout,
        auth::change_password,
        upgrade::get_upgrade_status,
        upgrade::get_upgrade_report,
        upgrade::post_upgrade_report_seen,
        upgrade::post_upgrade_retry,
        upgrade::leftovers::get_leftovers,
        upgrade::leftovers::post_leftovers_scan,
        upgrade::leftovers::post_leftovers_dismiss,
        library::get_library,
        library::post_library_preview,
        library::delete_library_preview,
        library::post_library_confirm,
        library::post_library_cancel,
        library::post_library_check,
        library::post_library_revoke_keys,
        library::post_library_legacy_stop,
        library::post_library_altmount_paths_stop,
        library::post_library_decypharr_paths_stop,
        library::post_library_altmount_strm_stop,
        library::post_library_decypharr_strm_stop,
        maintenance::get_maintenance,
        maintenance::post_run,
        maintenance::post_cancel,
        maintenance::get_report,
        maintenance::post_confirm,
        maintenance::delete_report,
        database::get_database,
        database::delete_rollback,
        database::post_database_check,
        database::post_migration,
        database::delete_migration,
        database::post_cutover,
        database::get_cutover_none,
        backup::api::get_backups,
        backup::api::get_file,
        backup::api::patch_backup,
        backup::api::delete_backup,
        backup::api::post_verify,
        backup::api::delete_legacy,
        backup::api::post_restore,
        backup::api::post_undo,
        backup::api::delete_undo,
        backup::api::delete_last_restore,
        backup::api::put_upload,
    ),
    modifiers(&Security, &Version),
    security(("session" = []), ("api_key" = []))
)]
struct ApiDoc;

struct Security;

impl Modify for Security {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "session",
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new(auth::COOKIE))),
        );
        components.add_security_scheme(
            "api_key",
            SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::new("X-Api-Key"))),
        );
    }
}

/// The product version; the macro would take the crate's `0.0.0`.
struct Version;

impl Modify for Version {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        crate::update::VERSION.clone_into(&mut openapi.info.version);
    }
}

pub fn router(admin: Arc<Admin>, auth: Arc<Auth>) -> Router {
    let docs = docs::router(&auth, admin.api_docs);
    Router::new()
        .route(
            "/api/v1/settings",
            get(settings::get_settings)
                .put(settings::put_settings)
                .patch(settings::patch_settings),
        )
        .route("/api/v1/settings/keys/{name}", get(settings::get_key))
        .route(
            "/api/v1/notifications",
            get(notifications::get_notifications),
        )
        .route(
            "/api/v1/notifications/test",
            post(notifications::test_notification),
        )
        .route("/api/v1/catalog", get(settings::get_catalog))
        .route(
            "/api/v1/providers/check",
            post(provider_status::post_provider_check),
        )
        .route(
            "/api/v1/providers/proxy-check",
            post(provider_status::post_proxy_check),
        )
        .route(
            "/api/v1/providers/status",
            get(provider_status::get_provider_status),
        )
        .route(
            "/api/v1/providers/{id}/retry",
            post(provider_status::post_provider_retry),
        )
        .route(
            "/api/v1/providers/{id}/speed-test",
            post(provider_test::post_speed_test),
        )
        .route(
            "/api/v1/provider-tests",
            get(provider_test::get_provider_tests),
        )
        .route(
            "/api/v1/provider-tests/{id}",
            delete(provider_test::delete_provider_test),
        )
        .route("/api/v1/provider-usage", get(quota::get_provider_usage))
        .route(
            "/api/v1/providers/{id}/usage/reset",
            post(quota::post_reset_usage),
        )
        .route(
            "/api/v1/queue",
            get(queue::get_queue)
                .post(queue::post_queue)
                .layer(DefaultBodyLimit::max(sab::MAX_NZB)),
        )
        .route(
            "/api/v1/queue/paused",
            get(queue::get_queue_paused).put(queue::put_queue_paused),
        )
        .route("/api/v1/queue/{id}", delete(queue::delete_queue_job))
        .route(
            "/api/v1/queue/{id}/paused",
            put(queue::put_queue_job_paused),
        )
        .route("/api/v1/queue/{id}/nzb", get(queue::get_queue_nzb))
        .route(
            "/api/v1/nzb/inspect",
            post(inspect::post_nzb_inspect).layer(DefaultBodyLimit::max(sab::MAX_NZB)),
        )
        .route(
            "/api/v1/torrents",
            get(torrents::get_torrents)
                .post(torrents::post_torrents)
                .layer(DefaultBodyLimit::max(torrents::MAX_UPLOAD)),
        )
        .route(
            "/api/v1/torrents/paused",
            get(torrents::get_torrents_paused).put(torrents::put_torrents_paused),
        )
        .route("/api/v1/torrents/delete", post(torrents::post_delete))
        .route("/api/v1/torrents/{id}", get(torrents::get_torrent))
        .route("/api/v1/torrents/{id}/pause", post(torrents::post_pause))
        .route("/api/v1/torrents/{id}/resume", post(torrents::post_resume))
        .route(
            "/api/v1/torrents/{id}/retry",
            post(torrents::post_torrent_retry),
        )
        .route("/api/v1/history", get(history::get_history))
        .route("/api/v1/history/{id}", delete(history::delete_history_job))
        .route("/api/v1/history/{id}/nzb", get(history::get_history_nzb))
        .route("/api/v1/history/{id}/retry", post(history::post_retry))
        .route("/api/v1/health", get(health::get_health))
        .route("/api/v1/health/summary", get(health::get_health_summary))
        .route(
            "/api/v1/health/par2",
            get(crate::repair::api::get_par2_jobs),
        )
        .route(
            "/api/v1/health/par2/bucket",
            get(crate::repair::bucket::api::get_bucket),
        )
        .route(
            "/api/v1/health/par2/bucket/uploads",
            put(crate::repair::bucket::api::put_bucket_uploads),
        )
        .route(
            "/api/v1/health/par2/bucket/check",
            post(crate::repair::bucket::api::post_bucket_check),
        )
        .route(
            "/api/v1/health/par2/bucket/detach",
            post(crate::repair::bucket::detach::post_bucket_detach),
        )
        .route(
            "/api/v1/health/par2/bucket/estimate",
            get(crate::repair::bucket::estimate::get_bucket_estimate),
        )
        .route(
            "/api/v1/files/{id}/par2",
            get(crate::repair::api::get_par2_status)
                .post(crate::repair::api::post_par2_repair)
                .delete(crate::repair::api::delete_par2_repair),
        )
        .route(
            "/api/v1/files/{id}/verify",
            post(crate::repair::api::post_par2_verify)
                .delete(crate::repair::api::delete_par2_verify),
        )
        .route("/api/v1/health/schedule", get(health::get_health_schedule))
        .route(
            "/api/v1/health/rejected",
            get(health::get_rejected_releases),
        )
        .route(
            "/api/v1/health/action-needed",
            get(health::get_action_needed).post(health::post_action_needed),
        )
        .route(
            "/api/v1/health/action-needed/ids",
            get(health::get_action_needed_ids),
        )
        .route("/api/v1/files", get(files::get_files))
        .route("/api/v1/files/resolve", get(crate::pins::api::resolve_file))
        .route(
            "/api/v1/files/{id}/pin",
            get(crate::pins::api::get_pin)
                .put(crate::pins::api::put_pin)
                .delete(crate::pins::api::delete_pin),
        )
        .route("/api/v1/pins", get(crate::pins::api::get_pins))
        .route(
            "/api/v1/files/{id}",
            get(files::get_file).delete(files::delete_file),
        )
        .route("/api/v1/files/{id}/check", post(files::post_check))
        .route("/api/v1/files/{id}/repair", post(files::post_repair))
        .route(
            "/api/v1/health/par2-jobs/{id}",
            delete(crate::repair::api::delete_par2_job),
        )
        .route("/api/v1/files/{id}/analyze", post(files::post_analyze))
        .route("/api/v1/files/{id}/nzb", get(files::get_nzb))
        .route("/api/v1/files/{id}/removal", get(files::get_removal))
        .route("/api/v1/files/{id}/reads", get(metrics::get_file_reads))
        .route("/api/v1/links", post(files::post_link))
        .route("/api/v1/events", get(events::get_events))
        .route("/api/v1/status", get(status::get_status))
        .route(
            "/api/v1/release-notes",
            get(release_notes::get_release_notes),
        )
        .route("/api/v1/whats-new", get(release_notes::get_whats_new))
        .route(
            "/api/v1/whats-new/seen",
            post(release_notes::post_whats_new_seen),
        )
        .route(
            "/api/v1/update",
            get(crate::update::api::get_update).post(crate::update::api::post_update),
        )
        .route(
            "/api/v1/update/install",
            post(crate::update::api::post_install),
        )
        .route("/api/v1/restart", post(status::post_restart))
        .route("/api/v1/arr/status", get(arr::get_arr_status))
        .route("/api/v1/arr/discover", post(arr::post_arr_discover))
        .route("/api/v1/arr/test", post(arr::post_arr_test))
        .route("/api/v1/arr/reconcile", get(arr::get_reconcile))
        .route(
            "/api/v1/arr/reconcile/{instance}/{at}",
            delete(arr::delete_reconcile),
        )
        .route(
            "/api/v1/arr/reconcile/{instance}/{at}/confirm",
            post(arr::post_reconcile_confirm),
        )
        .route("/api/v1/performance", get(settings::get_performance))
        .route(
            "/api/v1/debrid/accounts",
            get(crate::debrid::api::get_debrid_accounts),
        )
        .route(
            "/api/v1/debrid/accounts/{id}/reconnect",
            post(crate::debrid::api::post_debrid_reconnect),
        )
        .route(
            "/api/v1/debrid/sign-ins",
            post(crate::debrid::sign_in::post_debrid_sign_in),
        )
        .route(
            "/api/v1/debrid/sign-ins/{id}",
            post(crate::debrid::sign_in::post_debrid_signed_in),
        )
        .route(
            "/api/v1/debrid/test",
            post(crate::debrid::api::post_debrid_test),
        )
        .route(
            "/api/v1/torrents/clients",
            get(crate::qbit::api::get_torrent_clients),
        )
        .route(
            "/api/v1/health/hosted",
            get(crate::debrid::health_api::get_hosted_health),
        )
        .route(
            "/api/v1/health/hosted/files",
            get(crate::debrid::health_api::get_hosted_files),
        )
        .route(
            "/api/v1/files/{id}/hosted",
            get(crate::debrid::health_api::get_hosted_file),
        )
        .route(
            "/api/v1/files/{id}/check-access",
            post(crate::debrid::health_api::post_check_access),
        )
        .route("/api/v1/health/kept", get(holds::get_kept))
        .route("/api/v1/health/kept/{id}", delete(holds::delete_kept))
        .route("/api/v1/logs", get(status::get_logs))
        .route("/api/v1/support-pack", post(support::post_support_pack))
        .route("/api/v1/reads", get(traces::get_reads))
        .route(
            "/api/v1/tracing",
            get(traces::get_tracing).put(traces::put_tracing),
        )
        .route("/api/v1/traces", get(traces::get_traces))
        .route("/api/v1/traces/{id}", get(traces::get_trace))
        .route("/api/v1/traces/{id}/export", get(traces::export_trace))
        .route("/api/v1/overview", get(metrics::get_overview))
        .route("/api/v1/live", get(metrics::get_live))
        .route("/metrics", get(metrics::get_prometheus))
        .route("/api/v1/upgrade/report", get(upgrade::get_upgrade_report))
        .route(
            "/api/v1/upgrade/report/seen",
            post(upgrade::post_upgrade_report_seen),
        )
        .route(
            "/api/v1/upgrade/leftovers",
            get(upgrade::leftovers::get_leftovers),
        )
        .route(
            "/api/v1/upgrade/leftovers/scan",
            post(upgrade::leftovers::post_leftovers_scan),
        )
        .route(
            "/api/v1/upgrade/leftovers/dismiss",
            post(upgrade::leftovers::post_leftovers_dismiss),
        )
        .route("/api/v1/library", get(library::get_library))
        .route(
            "/api/v1/library/preview",
            post(library::post_library_preview).delete(library::delete_library_preview),
        )
        .route(
            "/api/v1/library/confirm",
            post(library::post_library_confirm),
        )
        .route("/api/v1/library/cancel", post(library::post_library_cancel))
        .route("/api/v1/library/check", post(library::post_library_check))
        .route(
            "/api/v1/library/keys/revoke",
            post(library::post_library_revoke_keys),
        )
        .route(
            "/api/v1/library/legacy/stop",
            post(library::post_library_legacy_stop),
        )
        .route(
            "/api/v1/library/decypharr/paths/stop",
            post(library::post_library_decypharr_paths_stop),
        )
        .route(
            "/api/v1/library/altmount/paths/stop",
            post(library::post_library_altmount_paths_stop),
        )
        .route(
            "/api/v1/library/altmount/strm/stop",
            post(library::post_library_altmount_strm_stop),
        )
        .route(
            "/api/v1/library/decypharr/strm/stop",
            post(library::post_library_decypharr_strm_stop),
        )
        .route("/api/v1/maintenance", get(maintenance::get_maintenance))
        .route("/api/v1/maintenance/cancel", post(maintenance::post_cancel))
        .route("/api/v1/maintenance/{job}/run", post(maintenance::post_run))
        .route(
            "/api/v1/maintenance/{job}/report",
            get(maintenance::get_report).delete(maintenance::delete_report),
        )
        .route(
            "/api/v1/maintenance/{job}/report/confirm",
            post(maintenance::post_confirm),
        )
        .route("/api/v1/database", get(database::get_database))
        .route(
            "/api/v1/database/rollback/{revision}",
            delete(database::delete_rollback),
        )
        .route(
            "/api/v1/database/check",
            post(database::post_database_check),
        )
        .route(
            "/api/v1/database/migration",
            post(database::post_migration).delete(database::delete_migration),
        )
        .route("/api/v1/database/cutover", post(database::post_cutover))
        .route("/api/v1/backups", get(backup::api::get_backups))
        .route("/api/v1/backups/legacy", delete(backup::api::delete_legacy))
        .route(
            "/api/v1/backups/undo",
            post(backup::api::post_undo).delete(backup::api::delete_undo),
        )
        .route(
            "/api/v1/backups/last-restore",
            delete(backup::api::delete_last_restore),
        )
        .route(
            "/api/v1/backups/upload",
            put(backup::api::put_upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/backups/{name}",
            axum::routing::patch(backup::api::patch_backup).delete(backup::api::delete_backup),
        )
        .route("/api/v1/backups/{name}/file", get(backup::api::get_file))
        .route(
            "/api/v1/backups/{name}/verify",
            post(backup::api::post_verify),
        )
        .route(
            "/api/v1/backups/{name}/restore",
            post(backup::api::post_restore),
        )
        // Keep unmatched `/api/v1` paths off the WebDAV fallback and its Basic challenge.
        // `{*path}` requires a non-empty tail, so `/api/v1` and `/api/v1/` need their own routes.
        .route("/api/v1", any(not_found))
        .route("/api/v1/", any(not_found))
        .route("/api/v1/{*path}", any(not_found))
        .route_layer(axum::middleware::from_fn_with_state(auth, auth::require))
        .route("/api/v1/upgrade/status", get(upgrade::get_upgrade_status))
        .route("/api/v1/database/cutover", get(database::get_cutover_none))
        .route("/api/v1/openapi.json", get(openapi))
        .merge(docs)
        .with_state(admin)
}

async fn not_found() -> Fail {
    Fail::NotFound
}

async fn openapi() -> Json<utoipa::openapi::OpenApi> {
    Json(ApiDoc::openapi())
}

/// The admin API spec as pretty JSON, for generating the UI client.
///
/// # Errors
///
/// Fails only if the spec does not serialize.
pub fn openapi_json() -> Result<String, serde_json::Error> {
    ApiDoc::openapi().to_pretty_json()
}

pub enum Fail {
    Bad(String),
    /// A bad request about the setting at a dotted path.
    Setting(String, String),
    NotFound,
    Conflict(String),
    Unavailable(String),
    /// The body is larger than the route takes.
    TooLarge(String),
    /// A server-side failure the caller should read.
    Failed(String),
    Internal,
}

impl From<config::Error> for Fail {
    fn from(error: config::Error) -> Self {
        if let Some(path) = error.path() {
            Self::Setting(path.to_owned(), error.to_string())
        } else {
            tracing::warn!(reason = %error, "could not save settings");
            Self::Internal
        }
    }
}

impl From<infinidysk_db::Error> for Fail {
    fn from(error: infinidysk_db::Error) -> Self {
        if matches!(
            error,
            infinidysk_db::Error::Publishing | infinidysk_db::Error::TorrentListed
        ) {
            return Self::Conflict(error.to_string());
        }
        tracing::warn!(reason = %error, "admin API request failed");
        Self::Internal
    }
}

impl From<service::Error> for Fail {
    fn from(error: service::Error) -> Self {
        tracing::warn!(reason = %error, "admin API queue request failed");
        Self::Internal
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        let (code, error) = match self {
            Self::Bad(msg) => (StatusCode::BAD_REQUEST, msg),
            Self::Setting(path, error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": error, "path": path })),
                )
                    .into_response();
            }
            Self::NotFound => (StatusCode::NOT_FOUND, "not found".to_owned()),
            Self::Conflict(msg) => (StatusCode::CONFLICT, msg),
            Self::Unavailable(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg),
            Self::TooLarge(msg) => (StatusCode::PAYLOAD_TOO_LARGE, msg),
            Self::Failed(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error".to_owned(),
            ),
        };
        (code, Json(json!({ "error": error }))).into_response()
    }
}

/// Every API error body.
#[derive(Serialize, ToSchema)]
pub struct ApiError {
    pub error: String,
    /// The dotted setting path the error is about, like `mount.dir`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct Page {
    /// Default 500, at most 10000.
    limit: Option<usize>,
    offset: Option<usize>,
}

impl Page {
    fn apply<T>(&self, items: Vec<T>) -> Vec<T> {
        items
            .into_iter()
            .skip(self.offset.unwrap_or(0))
            .take(self.limit.unwrap_or(DEFAULT_PAGE).min(MAX_PAGE))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    /// A new endpoint or tag must arrive documented: the API browser lists operations by
    /// summary and groups them under described tags.
    #[test]
    fn spec_has_a_version_summaries_and_described_tags() {
        let spec: Value = serde_json::from_str(&super::openapi_json().unwrap()).unwrap();
        assert_eq!(spec["info"]["version"], crate::update::VERSION);
        assert!(
            spec["info"]["description"]
                .as_str()
                .is_some_and(|d| !d.trim().is_empty())
        );

        let mut used = BTreeSet::new();
        for (path, operations) in spec["paths"].as_object().unwrap() {
            for (method, operation) in operations.as_object().unwrap() {
                let summary = operation["summary"].as_str().unwrap_or_default();
                assert!(!summary.trim().is_empty(), "{method} {path} has no summary");
                let tags = operation["tags"].as_array().map_or_default(Vec::as_slice);
                assert!(!tags.is_empty(), "{method} {path} has no tag");
                for tag in tags {
                    used.insert(tag.as_str().unwrap().to_owned());
                }
            }
        }
        let mut described = BTreeSet::new();
        for tag in spec["tags"].as_array().unwrap() {
            let name = tag["name"].as_str().unwrap();
            let description = tag["description"].as_str().unwrap_or_default();
            assert!(
                !description.trim().is_empty(),
                "tag {name} has no description"
            );
            assert!(
                described.insert(name.to_owned()),
                "tag {name} is listed twice"
            );
        }
        assert_eq!(used, described, "operation tags and described tags differ");
    }
}
