//! Admin file pin requests and status.
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use infinidysk_core::ItemId;
use infinidysk_db::{HealthState, now_ms};
use infinidysk_stream::{PinError, PinLease, PinMode};
use infinidysk_vfs::Node;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{Job, Sources};
use crate::admin::{Admin, ApiError, Fail};

pub(super) fn reason(error: &PinError) -> &'static str {
    match error {
        PinError::Disabled => "Enable the disk cache in Performance settings.",
        PinError::Indexing => "The disk cache is still starting. Try again shortly.",
        PinError::Conflict | PinError::Placement(_) => "An article conflicts with another pin.",
        PinError::Capacity { disk: false, .. } => {
            "Release other pins or increase the disk cache size."
        }
        PinError::Capacity { disk: true, .. } => "Free space on the disk cache volume.",
        PinError::Unresolved => "Could not verify article position.",
        PinError::Missing => {
            "Some articles are missing or damaged. Check the file before retrying."
        }
        PinError::Unavailable => "The disk cache or file metadata is unavailable.",
        PinError::Provider => "Could not fetch an article. Retrying in the background.",
    }
}

#[derive(Serialize, ToSchema)]
pub(crate) struct PinFailure {
    error: &'static str,
    code: &'static str,
    required_bytes: Option<u64>,
    available_bytes: Option<u64>,
}

fn refused(error: &PinError) -> Response {
    let (status, code) = match error {
        PinError::Disabled => (StatusCode::CONFLICT, "disabled"),
        PinError::Indexing => (StatusCode::SERVICE_UNAVAILABLE, "indexing"),
        PinError::Unresolved | PinError::Conflict | PinError::Placement(_) => {
            (StatusCode::CONFLICT, "placement")
        }
        PinError::Capacity { disk: false, .. } => (StatusCode::CONFLICT, "cache_limit"),
        PinError::Capacity { disk: true, .. } => (StatusCode::CONFLICT, "disk_space"),
        PinError::Missing => (StatusCode::CONFLICT, "needs_repair"),
        PinError::Unavailable | PinError::Provider => {
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
    };
    let (required_bytes, available_bytes) = match *error {
        PinError::Capacity {
            required,
            available,
            ..
        } => (Some(required), Some(available)),
        _ => (None, None),
    };
    let mut response = (
        status,
        Json(PinFailure {
            error: reason(error),
            code,
            required_bytes,
            available_bytes,
        }),
    )
        .into_response();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response
            .headers_mut()
            .insert("retry-after", axum::http::HeaderValue::from_static("5"));
    }
    response
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in=Query)]
pub(crate) struct Source {
    /// Stable name for this automation. The explorer uses manual.
    source: String,
}
impl Source {
    fn validated(self) -> Result<String, Fail> {
        if !(1..=64).contains(&self.source.len())
            || !self
                .source
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        {
            return Err(Fail::Bad(
                "Use 1 to 64 lowercase letters, digits, dots, underscores or hyphens for source."
                    .into(),
            ));
        }
        Ok(self.source)
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PinRequest {
    /// Positive duration from acceptance. Omit for an indefinite pin.
    ttl_seconds: Option<i64>,
}
impl PinRequest {
    fn expiry(&self, now: i64) -> Result<Option<i64>, Fail> {
        self.ttl_seconds
            .map(|ttl| {
                ttl.checked_mul(1000)
                    .filter(|v| *v > 0)
                    .and_then(|ms| now.checked_add(ms))
                    .ok_or_else(|| {
                        Fail::Bad(
                            "Use a positive duration in seconds within the timestamp range.".into(),
                        )
                    })
            })
            .transpose()
    }

    /// Call after [`Self::expiry`] has accepted the duration.
    fn ttl_ms(&self) -> Option<i64> {
        self.ttl_seconds.map(|ttl| ttl.saturating_mul(1000))
    }
}

#[derive(Serialize, ToSchema, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PinState {
    Unpinned,
    Queued,
    Pinning,
    Pinned,
    Failed,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct PinSource {
    name: String,
    expires_at: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct PinStatus {
    item_id: Uuid,
    path: String,
    state: PinState,
    segments_ready: usize,
    segments_total: usize,
    /// Latest expiry in Unix milliseconds. Null while held indefinitely.
    expires_at: Option<i64>,
    sources: Vec<PinSource>,
    reason: Option<&'static str>,
}

impl Job {
    /// Every article was filled and its local copy is still verified. A read
    /// error clears `verified` before the monitor resets the job.
    fn pinned(&self) -> bool {
        self.ready == self.articles.len() && self.lease.as_ref().is_some_and(PinLease::intact)
    }

    fn state(&self) -> PinState {
        if self.hidden || self.reason.is_some() {
            PinState::Failed
        } else if self.ready == 0 || !self.current() {
            PinState::Queued
        } else if self.pinned() {
            PinState::Pinned
        } else {
            PinState::Pinning
        }
    }

    fn status(&self, id: ItemId) -> PinStatus {
        let expires_at = if self.sources.values().any(Option::is_none) {
            None
        } else {
            self.sources.values().flatten().copied().max()
        };
        PinStatus {
            item_id: id.0,
            path: self.path.clone(),
            state: self.state(),
            segments_ready: self.ready,
            segments_total: self.articles.len(),
            expires_at,
            sources: self
                .sources
                .iter()
                .map(|(name, &expires_at)| PinSource {
                    name: name.clone(),
                    expires_at,
                })
                .collect(),
            reason: if self.hidden {
                Some("The file is hidden pending replacement.")
            } else {
                self.reason
            },
        }
    }
}

/// Pin a file on disk or renew one source. Wait for pinned before relying on local playback.
#[utoipa::path(put,path="/api/v1/files/{id}/pin",tag="files",params(("id"=Uuid,Path),Source),request_body=PinRequest,
 responses((status=200,body=PinStatus),(status=202,body=PinStatus),(status=400,body=ApiError),(status=404,body=ApiError),(status=409,body=PinFailure),(status=503,body=PinFailure)))]
pub(crate) async fn put_pin(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
    Query(source): Query<Source>,
    Json(req): Json<PinRequest>,
) -> Result<Response, Fail> {
    let source = source.validated()?;
    let id = ItemId(id);
    let _settings = admin.config.read().await;
    let db = admin.vfs.db();
    let item = db
        .item(id)
        .await?
        .filter(|item| item.health_state != HealthState::Hidden)
        .ok_or(Fail::NotFound)?;
    if item.meta_blob.is_none() {
        return Err(Fail::Bad("Only files can be pinned.".into()));
    }
    let mut jobs = Arc::clone(&admin.pins.jobs).lock_owned().await;
    // Once SQL starts, publish the result even if the client disconnects.
    // Only the holder of the admission lock can start a commit.
    let admin = Arc::clone(&admin);
    tokio::spawn(async move {
        let db = admin.vfs.db();
        let now = now_ms();
        req.expiry(now)?;
        jobs.retain(|_, job| job.expire(now));
        let revision = db.item_meta_generation(id).await?.ok_or(Fail::NotFound)?;
        let existing = jobs.get(&id);
        if existing.is_some_and(|j| j.sources.len() >= 64 && !j.sources.contains_key(&source)) {
            return Err(Fail::Bad("A file can have at most 64 pin sources.".into()));
        }
        let replace = existing.is_none_or(|job| {
            job.reason.is_some()
                || job.hidden
                || !job.current()
                || job.revision != Some(revision)
                || job.ready == job.articles.len() && !job.pinned()
        });
        let mut pending = None;
        if replace {
            let mut job = Job::new(
                item.path.clone(),
                existing.map_or_else(Sources::new, |j| j.sources.clone()),
                Some(revision),
                false,
            );
            if let Err(e) = job
                .reserve(&item, &admin.vfs, admin.live.cache(), PinMode::New)
                .await
            {
                return Ok(refused(&e));
            }
            pending = Some(job);
        }
        // The database starts the duration after the reservation and admission waits.
        let Some(expiry) = db
            .save_cache_pin(id, &source, req.ttl_ms(), revision)
            .await?
        else {
            return Err(Fail::NotFound);
        };
        if let Some(job) = pending {
            jobs.insert(id, job);
        }
        let job = jobs.get_mut(&id).ok_or(Fail::Internal)?;
        job.sources.insert(source, expiry);
        let status = job.status(id);
        drop(jobs);
        admin.pins.wake.notify_one();
        let code = if status.state == PinState::Pinned {
            StatusCode::OK
        } else {
            StatusCode::ACCEPTED
        };
        Ok((code, Json(status)).into_response())
    })
    .await
    .map_err(|_| Fail::Internal)?
}

/// Release only this source. The last removal returns entries to normal eviction.
#[utoipa::path(delete,path="/api/v1/files/{id}/pin",tag="files",params(("id"=Uuid,Path),Source),
 responses((status=204),(status=400,body=ApiError)))]
pub(crate) async fn delete_pin(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
    Query(source): Query<Source>,
) -> Result<StatusCode, Fail> {
    let source = source.validated()?;
    let mut jobs = Arc::clone(&admin.pins.jobs).lock_owned().await;
    let id = ItemId(id);
    tokio::spawn(async move {
        admin.vfs.db().remove_cache_pin(id, &source).await?;
        if let Some(job) = jobs.get_mut(&id) {
            job.sources.remove(&source);
            if !job.expire(now_ms()) {
                jobs.remove(&id);
            }
        }
        drop(jobs);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(|_| Fail::Internal)?
}

/// Show local coverage, progress and the sources keeping this file.
#[utoipa::path(get,path="/api/v1/files/{id}/pin",tag="files",params(("id"=Uuid,Path)),responses((status=200,body=PinStatus),(status=404,body=ApiError)))]
pub(crate) async fn get_pin(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Json<PinStatus>, Fail> {
    let id = ItemId(id);
    let item = admin.vfs.db().item(id).await?.ok_or(Fail::NotFound)?;
    let mut jobs = admin.pins.jobs.lock().await;
    if let Some(j) = jobs.get_mut(&id)
        && j.expire(now_ms())
    {
        return Ok(Json(j.status(id)));
    }
    jobs.remove(&id);
    drop(jobs);
    Ok(Json(PinStatus {
        item_id: id.0,
        path: item.path,
        state: PinState::Unpinned,
        segments_ready: 0,
        segments_total: 0,
        expires_at: None,
        sources: Vec::new(),
        reason: None,
    }))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in=Query)]
pub(crate) struct PinsQuery {
    source: Option<String>,
    state: Option<PinState>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct PinPage {
    entries: Vec<PinStatus>,
    total: usize,
}

/// List files with active requests, including pending and failed pins.
#[utoipa::path(get,path="/api/v1/pins",tag="files",params(PinsQuery),responses((status=200,body=PinPage)))]
pub(crate) async fn get_pins(
    State(admin): State<Arc<Admin>>,
    Query(q): Query<PinsQuery>,
) -> Json<PinPage> {
    let mut jobs = admin.pins.jobs.lock().await;
    let now = now_ms();
    jobs.retain(|_, j| j.expire(now));
    let filtered = jobs.iter().filter(|(_, j)| {
        q.source.as_ref().is_none_or(|s| j.sources.contains_key(s))
            && q.state.is_none_or(|s| s == j.state())
    });
    let total = filtered.clone().count();
    let entries = filtered
        .skip(q.offset.unwrap_or_default())
        .take(q.limit.unwrap_or(100).min(1000))
        .map(|(&id, j)| j.status(id))
        .collect();
    drop(jobs);
    Json(PinPage { entries, total })
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in=Query)]
pub(crate) struct Resolve {
    /// Absolute virtual file path, optionally prefixed by the configured mount directory.
    path: String,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct ResolvedFile {
    item_id: Uuid,
}

/// Resolve an exact virtual path to the underlying file, without opening it.
#[utoipa::path(get,path="/api/v1/files/resolve",tag="files",params(Resolve),responses((status=200,body=ResolvedFile),(status=404,body=ApiError)))]
pub(crate) async fn resolve_file(
    State(admin): State<Arc<Admin>>,
    Query(q): Query<Resolve>,
) -> Result<Json<ResolvedFile>, Fail> {
    let path = virtual_path(admin.live.mount_dir(), &q.path).ok_or(Fail::NotFound)?;
    let node = admin.vfs.lookup(path).await.map_err(|_| Fail::Internal)?;
    let Some(Node::Item(item) | Node::IdFile(item) | Node::Link { item, .. }) = node else {
        return Err(Fail::NotFound);
    };
    if item.meta_blob.is_none() {
        return Err(Fail::NotFound);
    }
    Ok(Json(ResolvedFile { item_id: item.id.0 }))
}

/// Strip the mount directory only when the rest is a virtual root. A mount
/// at `/content` must not turn `/content/a.bin` into `/a.bin`.
fn virtual_path<'a>(mount_dir: &str, path: &'a str) -> Option<&'a str> {
    let rooted = |p: &str| {
        ["/content/", "/.ids/", "/completed-symlinks/"]
            .iter()
            .any(|root| p.starts_with(root))
    };
    path.strip_prefix(mount_dir.trim_end_matches('/'))
        .filter(|p| rooted(p))
        .or_else(|| rooted(path).then_some(path))
}

impl super::Pins {
    pub(crate) async fn annotate(&self, entries: &mut [crate::files::FileEntry]) {
        let jobs = self.jobs.lock().await;
        if jobs.is_empty() {
            return;
        }
        let now = now_ms();
        for entry in entries {
            if let Some(id) = entry.item_id
                && let Some(job) = jobs.get(&ItemId(id))
                && job
                    .sources
                    .values()
                    .any(|deadline| deadline.is_none_or(|d| d > now))
            {
                entry.pin_state = Some(job.state());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::virtual_path;

    #[test]
    fn mount_prefix_is_stripped_only_before_a_virtual_root() {
        assert_eq!(
            virtual_path("/mnt/dysk/", "/mnt/dysk/content/a.bin"),
            Some("/content/a.bin")
        );
        assert_eq!(
            virtual_path("/mnt/dysk", "/content/a.bin"),
            Some("/content/a.bin")
        );
        assert_eq!(
            virtual_path("/content", "/content/a.bin"),
            Some("/content/a.bin")
        );
        assert_eq!(virtual_path("/content", "/content/.ids/a"), Some("/.ids/a"));
        assert_eq!(virtual_path("/mnt/dysk", "/mnt/dysk/etc/passwd"), None);
        assert_eq!(virtual_path("/mnt/dysk", "/nzbs/a.nzb"), None);
    }
}
