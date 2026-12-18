//! Finished jobs.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use infinidysk_core::JobId;
use infinidysk_db::{HistoryQuery, JobStatus};
use infinidysk_queue::service;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::queue::Queued;
use super::{Admin, ApiError, DEFAULT_PAGE, Fail, MAX_PAGE, Page};
use crate::files;

#[derive(Serialize, Deserialize, ToSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub(super) enum HistoryStatus {
    Completed,
    Failed,
}

#[derive(Deserialize, IntoParams, Default)]
#[into_params(parameter_in = Query)]
pub(super) struct HistoryFilter {
    /// Case-insensitive part of the job or file name.
    search: Option<String>,
    status: Option<HistoryStatus>,
    /// Hides old stored failures without deleting them; missing-folder completed jobs still match `status=failed` at any age but return `completed`.
    failed_max_age_ms: Option<u64>,
    /// Hide finished jobs at or before this finish time (Unix milliseconds).
    finished_after_ms: Option<i64>,
    /// Hide completed jobs that finished at or before this time (Unix milliseconds). Failed jobs stay; `failed_max_age_ms` hides old ones.
    completed_after_ms: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct HistoryJob {
    id: Uuid,
    name: String,
    file_name: String,
    category: String,
    status: HistoryStatus,
    fail_message: Option<String>,
    total_bytes: u64,
    download_seconds: i32,
    /// Unix milliseconds.
    created_at: i64,
    /// The job's directory under `/content`, while it exists.
    path: Option<String>,
}

/// Finished jobs, newest first.
#[utoipa::path(get, path = "/api/v1/history", tag = "history", params(Page, HistoryFilter),
    responses((status = 200, body = [HistoryJob], description = "One page of finished jobs")))]
pub(super) async fn get_history(
    State(admin): State<Arc<Admin>>,
    Query(page): Query<Page>,
    Query(filter): Query<HistoryFilter>,
) -> Result<Json<Vec<HistoryJob>>, Fail> {
    let query = HistoryQuery {
        search: filter.search.as_deref().filter(|s| !s.is_empty()),
        status: filter.status.map(|s| match s {
            HistoryStatus::Completed => JobStatus::Completed,
            HistoryStatus::Failed => JobStatus::Failed,
        }),
        failed_since: filter.failed_max_age_ms.map(|age| {
            infinidysk_db::now_ms().saturating_sub(i64::try_from(age).unwrap_or(i64::MAX))
        }),
        finished_after: filter.finished_after_ms,
        completed_after: filter.completed_after_ms,
        offset: page.offset.unwrap_or(0),
        limit: Some(page.limit.unwrap_or(DEFAULT_PAGE).min(MAX_PAGE)),
        ..HistoryQuery::default()
    };
    let (rows, _) = admin.queue.db().history_page(&query).await?;
    Ok(Json(
        rows.into_iter()
            .map(|(h, path)| HistoryJob {
                id: h.id.0,
                name: h.job_name,
                file_name: h.file_name,
                category: h.category,
                status: match h.status {
                    JobStatus::Completed => HistoryStatus::Completed,
                    JobStatus::Failed => HistoryStatus::Failed,
                },
                fail_message: h.fail_message,
                total_bytes: h.total_bytes,
                download_seconds: h.download_seconds,
                created_at: h.created_at,
                path,
            })
            .collect(),
    ))
}

/// Forgets a finished job; its files stay.
#[utoipa::path(delete, path = "/api/v1/history/{id}", tag = "history",
    params(("id" = Uuid, Path, description = "`id` from `GET /api/v1/history`")),
    responses((status = 204, description = "Forgotten"),
        (status = 404, body = ApiError, description = "No finished job has this id")))]
pub(super) async fn delete_history_job(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    if admin.queue.db().delete_history(&[JobId(id)]).await? == 1 {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Fail::NotFound)
    }
}

/// The NZB a finished job was submitted with.
#[utoipa::path(get, path = "/api/v1/history/{id}/nzb", tag = "history",
    params(("id" = Uuid, Path)),
    responses((status = 200, content_type = "application/x-nzb", body = String),
        (status = 404, body = ApiError)))]
pub(super) async fn get_history_nzb(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Response, Fail> {
    let db = admin.queue.db();
    let job = db.history_entry(JobId(id)).await?.ok_or(Fail::NotFound)?;
    let blob = job.nzb_blob.ok_or(Fail::NotFound)?;
    files::nzb_download(db, blob, &job.file_name).await
}

/// Queues a failed job again from its stored NZB, as a new job.
#[utoipa::path(post, path = "/api/v1/history/{id}/retry", tag = "history",
    params(("id" = Uuid, Path)),
    responses((status = 201, body = Queued), (status = 400, body = ApiError),
        (status = 404, body = ApiError)))]
pub(super) async fn post_retry(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<Queued>), Fail> {
    match admin.queue.retry(JobId(id)).await {
        Ok(id) => Ok((StatusCode::CREATED, Json(Queued { id: id.0 }))),
        Err(service::Error::NotInHistory) => Err(Fail::NotFound),
        Err(
            error @ (service::Error::Nzb(_) | service::Error::NotFailed | service::Error::NoNzb),
        ) => Err(Fail::Bad(error.to_string())),
        Err(error) => {
            tracing::warn!(
                target: "infinidysk::admin",
                reason = %error,
                "could not retry a failed job",
            );
            Err(Fail::Internal)
        }
    }
}
