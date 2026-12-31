//! The import queue.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Multipart, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use infinidysk_core::JobId;
use infinidysk_queue::{Submission, service};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Admin, ApiError, Fail};
use crate::files;
use crate::sab;

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum QueueStatus {
    Importing,
    Queued,
    /// Held until resumed.
    Paused,
    /// Waiting to retry until `retry_at`, for `last_error`.
    Waiting,
}

#[derive(Serialize, ToSchema)]
pub(super) struct QueueJob {
    id: Uuid,
    name: String,
    file_name: String,
    category: String,
    priority: i16,
    status: QueueStatus,
    total_bytes: u64,
    /// Unix milliseconds.
    created_at: i64,
    /// Unix milliseconds.
    retry_at: Option<i64>,
    /// Failed attempts so far.
    attempts: u32,
    /// Times the import stopped making progress and was put back.
    stuck_count: u32,
    last_error: Option<String>,
}

/// Jobs in import order; importing ones first.
#[utoipa::path(get, path = "/api/v1/queue", tag = "queue",
    responses((status = 200, body = [QueueJob], description = "Every queued job")))]
pub(super) async fn get_queue(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<Vec<QueueJob>>, Fail> {
    let active = admin.queue.active();
    let now = infinidysk_db::now_ms();
    let mut jobs: Vec<QueueJob> = admin
        .queue
        .db()
        .queue()
        .await?
        .into_iter()
        .map(|j| QueueJob {
            status: if active.contains(&j.id) {
                QueueStatus::Importing
            } else if j.paused {
                QueueStatus::Paused
            } else if j.retry_at.is_some_and(|t| t > now) {
                QueueStatus::Waiting
            } else {
                QueueStatus::Queued
            },
            id: j.id.0,
            name: j.job_name,
            file_name: j.file_name,
            category: j.category,
            priority: j.priority,
            total_bytes: j.total_bytes,
            created_at: j.created_at,
            retry_at: j.retry_at,
            attempts: j.attempts,
            stuck_count: j.stuck_count,
            last_error: j.last_error,
        })
        .collect();
    jobs.sort_by_key(|j| !matches!(j.status, QueueStatus::Importing));
    Ok(Json(jobs))
}

/// One NZB to queue.
#[derive(ToSchema)]
#[allow(dead_code)] // OpenAPI shape only; `post_queue` reads the form fields itself.
pub(super) struct Upload {
    /// The NZB file: plain, gzip or bzip2, at most 256 MB. Its file name names the job;
    /// `name{{password}}.nzb` also gives the archive password.
    #[schema(value_type = String, format = Binary)]
    nzb: Vec<u8>,
    /// One of the configured categories; the manual category when absent.
    category: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct Queued {
    /// The new job, or the queued job with the same NZB.
    pub(super) id: Uuid,
}

/// Queues an uploaded NZB, like a download client's `addfile`.
///
/// The same NZB already queued returns that job. A finished job moves to
/// `GET /api/v1/history`.
#[utoipa::path(post, path = "/api/v1/queue", tag = "queue",
    request_body(content = Upload, content_type = "multipart/form-data"),
    responses(
        (status = 201, body = Queued, description = "Queued"),
        (status = 400, body = ApiError,
            description = "No NZB, a bad file name, an NZB over 256 MB, one that does not parse, or an unknown category"),
    ))]
pub(super) async fn post_queue(
    State(admin): State<Arc<Admin>>,
    mut form: Multipart,
) -> Result<(StatusCode, Json<Queued>), Fail> {
    let mut nzb = None;
    let mut category = None;
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|e| Fail::Bad(e.body_text()))?
    {
        match field.name() {
            Some("nzb") => {
                let name = field.file_name().unwrap_or_default().to_owned();
                let data = field.bytes().await.map_err(|e| Fail::Bad(e.body_text()))?;
                nzb = Some((name, data));
            }
            Some("category") => {
                category = Some(field.text().await.map_err(|e| Fail::Bad(e.body_text()))?);
            }
            _ => {}
        }
    }
    let Some((name, data)) = nzb else {
        return Err(Fail::Bad("no NZB file was sent".to_owned()));
    };
    let file_name = sab::nzb_file_name(&name).map_err(|e| Fail::Bad(e.to_owned()))?;
    let sab = admin.config.read().await.settings().sab.clone();
    let category = match category.filter(|c| !c.is_empty()) {
        None => sab.manual_category,
        Some(c) if sab.categories().any(|known| known == c) => c,
        Some(c) => return Err(Fail::Bad(format!("unknown category {c:?}"))),
    };
    let job = Submission {
        file_name: &file_name,
        category: &category,
        priority: 0,
        post_processing: 0,
    };
    match admin.queue.enqueue_owned(&job, Vec::from(data)).await {
        Ok(id) => Ok((StatusCode::CREATED, Json(Queued { id: id.0 }))),
        Err(error @ (service::Error::Nzb(_) | service::Error::Invalid { .. })) => {
            Err(Fail::Bad(error.to_string()))
        }
        Err(error) => {
            tracing::warn!(
                target: "infinidysk::admin",
                reason = %error,
                "could not queue an uploaded NZB",
            );
            Err(Fail::Internal)
        }
    }
}

#[derive(Serialize, Deserialize, ToSchema)]
pub(super) struct Paused {
    pub(super) paused: bool,
}

/// Whether new imports are held.
#[utoipa::path(get, path = "/api/v1/queue/paused", tag = "queue",
    responses((status = 200, body = Paused)))]
pub(super) async fn get_queue_paused(State(admin): State<Arc<Admin>>) -> Json<Paused> {
    Json(Paused {
        paused: admin.queue.is_paused(),
    })
}

/// Holds or releases the whole queue; imports already running finish.
#[utoipa::path(put, path = "/api/v1/queue/paused", tag = "queue",
    request_body = Paused, responses((status = 200, body = Paused)))]
pub(super) async fn put_queue_paused(
    State(admin): State<Arc<Admin>>,
    Json(body): Json<Paused>,
) -> Result<Json<Paused>, Fail> {
    admin.queue.set_paused(body.paused).await?;
    Ok(Json(body))
}

/// Holds or releases one queued job; a job already importing finishes.
#[utoipa::path(put, path = "/api/v1/queue/{id}/paused", tag = "queue",
    params(("id" = Uuid, Path)), request_body = Paused,
    responses((status = 204), (status = 404, body = ApiError)))]
pub(super) async fn put_queue_job_paused(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
    Json(body): Json<Paused>,
) -> Result<StatusCode, Fail> {
    if admin.queue.pause_jobs(&[JobId(id)], body.paused).await? == 0 {
        return Err(Fail::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Removes a queued job; one importing is cancelled at once.
///
/// Files of finished jobs stay; `DELETE /api/v1/files/{id}` removes those.
#[utoipa::path(delete, path = "/api/v1/queue/{id}", tag = "queue",
    params(("id" = Uuid, Path, description = "The job id that `POST /api/v1/queue` returned, or `id` from `GET /api/v1/queue`")),
    responses((status = 204, description = "Removed"),
        (status = 404, body = ApiError, description = "No queued job has this id")))]
pub(super) async fn delete_queue_job(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Fail> {
    if admin.queue.remove_job(JobId(id)).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Fail::NotFound)
    }
}

/// The NZB a queued job was submitted with.
#[utoipa::path(get, path = "/api/v1/queue/{id}/nzb", tag = "queue",
    params(("id" = Uuid, Path)),
    responses((status = 200, content_type = "application/x-nzb", body = String),
        (status = 404, body = ApiError)))]
pub(super) async fn get_queue_nzb(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Response, Fail> {
    let db = admin.queue.db();
    let job = db.queue().await?.into_iter().find(|j| j.id.0 == id);
    let job = job.ok_or(Fail::NotFound)?;
    files::nzb_download(db, job.nzb_blob, &job.file_name).await
}
