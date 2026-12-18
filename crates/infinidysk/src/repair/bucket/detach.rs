//! `POST /api/v1/health/par2/bucket/detach`: bring every repair kept only in the bucket
//! back to disk, then clear the binding (`infinidysk-lab:plans/issue-2236.md` §8).
//!
//! 1. Under the settings-transition and lifecycle locks: read the catalog. With nothing
//!    kept only in the bucket, clear the binding at once, without any bucket I/O.
//!    Otherwise check the space as a backup restore does (past the normal repair storage
//!    only with `expand_repairs`, and the repair folder needs the files plus a reserve),
//!    then pause uploads, eviction and collection. The pause is saved with the binding,
//!    so a restart stays paused.
//! 2. In the background, one repair at a time: a local file that already verifies (left
//!    by an interrupted detach) needs no download. Otherwise read the object on the
//!    background lane in the shared background slot, verified against the committed
//!    descriptor. No lock, permit or SQL transaction is held across the read.
//! 3. Under the lifecycle lock: recheck the binding revision and the copy row, write the
//!    file durably under the same repair ID, and mark it local. Nothing is evicted.
//! 4. When every repair is local, clear the binding under both locks again. The database
//!    rechecks the binding revision and that no repair is kept only in the bucket in the
//!    same transaction, so a repair published meanwhile stays local and never blocks it.
//!
//! An outage stops the run. A missing or mismatched object is counted and the rest go on.
//! Either way the bucket stays bound and paused, and a new request resumes. Bucket
//! objects are never deleted; saved PAR2 indexes and recovery packets stay at the old
//! destination.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use bytes::Bytes;
use infinidysk_db::repair_bucket::{CopyWork, Detach, MAX_PAGE};
use infinidysk_nntp::patch;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::api::{BucketStatus, status};
use super::read::{Failure, fetch_patch};
use super::{EXPERIMENT, Lane, Problem, Session};
use crate::admin::{Admin, ApiError, Fail};
use crate::backup::{BLOCK_BYTES, REPAIR_ADVICE, Volume, gb, room};
use crate::repair::Repairs;

#[cfg(test)]
mod tests;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DetachQuery {
    /// Let local repair storage grow past its normal size (`repair_quota_bytes` of
    /// `GET /api/v1/backups`). Without it such a detach fails with 409.
    #[serde(default)]
    expand_repairs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = RepairBucketDetachState)]
pub enum DetachState {
    /// Bringing repairs back to disk; uploads stay paused.
    Restoring,
    /// The binding is cleared. The bucket settings are still saved as they were.
    Detached,
    /// Stopped with `reason`. The bucket stays bound, with uploads paused unless it was
    /// turned off meanwhile; detach again to resume.
    Failed,
}

/// A detach in this server run. Decimal bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = RepairBucketDetach)]
pub struct Progress {
    pub state: DetachState,
    /// Repairs kept only in the bucket when the detach started.
    pub articles: u64,
    /// Back on disk and verified.
    pub restored: u64,
    /// Bytes the object reads downloaded (GET).
    pub get_bytes: u64,
    /// Repairs whose object was missing or did not match. They keep their bucket
    /// reference; with any, the bucket stays bound.
    pub unreadable: u64,
    /// Why the detach stopped; set when `state` is `failed`.
    pub reason: Option<String>,
    /// Saved PAR2 set indexes and recovery packets at the bucket. They stay there and
    /// repairs cannot use them once detached.
    pub left_indexes: u64,
    pub left_recovery_packets: u64,
}

impl Progress {
    pub(super) fn running(&self) -> bool {
        self.state == DetachState::Restoring
    }
}

/// How a detach request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Started {
    /// Nothing was kept only in the bucket: the binding is cleared.
    Detached,
    /// Repairs are coming back in the background.
    Restoring,
}

/// Brings every repair kept only in the bucket back to disk, then clears the binding.
/// Never deletes bucket objects. Saved PAR2 indexes and recovery packets stay at the
/// bucket. Uploads, eviction and collection pause first and stay paused if the detach
/// fails; a new request resumes it. After a detach the bucket settings stay saved: turn
/// the bucket off in settings to stop using them, or test and save to bind again. Needs
/// the `par2-bucket` experiment.
#[utoipa::path(post, path = "/api/v1/health/par2/bucket/detach", tag = "health",
    params(DetachQuery),
    responses(
        (status = 200, body = BucketStatus,
            description = "detached at once: no repair was kept only in the bucket"),
        (status = 202, body = BucketStatus,
            description = "bringing repairs back in the background; `detach` reports progress"),
        (status = 409, body = ApiError,
            description = "no bucket bound, a detach running, the bucket not connected, not enough space, or more repairs than the normal storage without `expand_repairs`"),
        (status = 500, body = ApiError)))]
pub async fn post_bucket_detach(
    State(admin): State<Arc<Admin>>,
    Query(query): Query<DetachQuery>,
) -> Result<(StatusCode, Json<BucketStatus>), Fail> {
    if !infinidysk_core::experiment(EXPERIMENT) {
        return Err(Fail::Conflict(
            "Enable S3-compatible storage for PAR2 repairs in Settings → Experiments and restart first."
                .into(),
        ));
    }
    // Complete the pause and the start even if the caller disconnects.
    let repairs = Arc::clone(&admin.repairs);
    let started =
        tokio::spawn(
            async move { start(&repairs, query.expand_repairs, patch::CAPACITY_BYTES).await },
        )
        .await
        .map_err(|_| Fail::Internal)??;
    let code = match started {
        Started::Detached => StatusCode::OK,
        Started::Restoring => StatusCode::ACCEPTED,
    };
    Ok((code, Json(status(&admin.repairs))))
}

/// Space for `need` more bytes in `files` repair files beside `used`: past `quota` only
/// with `expand`, and the repair folder needs them in whole blocks plus the restore
/// reserve. `Err` is for people.
fn preflight(
    used: u64,
    need: u64,
    files: u64,
    quota: u64,
    expand: bool,
    free: Option<u64>,
) -> Result<(), String> {
    let total = used.saturating_add(need);
    if total > quota && !expand {
        return Err(format!(
            "Detaching brings {} of repairs back from the bucket, so local repair storage \
             grows to {}, more than its normal {}. Confirm the expansion to restore all of them.",
            gb(need),
            gb(total),
            gb(quota)
        ));
    }
    let expansion = need.saturating_add(files.saturating_mul(BLOCK_BYTES));
    room(free, expansion, "The repair folder", REPAIR_ADVICE)
}

/// Step 1 of the module docs; spawns the rest. `quota` is the normal repair storage.
pub(super) async fn start(
    repairs: &Arc<Repairs>,
    expand: bool,
    quota: u64,
) -> Result<Started, Fail> {
    let runtime = repairs.bucket();
    let hold = runtime.hold().await;
    if runtime.detaching() {
        return Err(Fail::Conflict("A detach is already running.".into()));
    }
    let summary = repairs.db.bucket_summary().await?;
    let Some(binding) = summary.binding else {
        return Err(Fail::Conflict("No bucket is bound.".into()));
    };
    let progress = |state, articles| Progress {
        state,
        articles,
        restored: 0,
        get_bytes: 0,
        unreadable: 0,
        reason: None,
        left_indexes: summary.indexes.objects,
        left_recovery_packets: summary.recovery.objects,
    };
    let changed = || Fail::Conflict("The bucket changed; try again.".into());
    if summary.bucket_only == 0 {
        // Nothing to download: no bucket I/O, connected or not.
        return match runtime.detach(&hold, &binding).await? {
            Detach::Detached => {
                runtime.set_detach(progress(DetachState::Detached, 0));
                Ok(Started::Detached)
            }
            Detach::Stale | Detach::BucketOnly(_) => Err(changed()),
        };
    }
    if runtime
        .session()
        .is_none_or(|session| session.binding != binding)
    {
        return Err(Fail::Conflict(format!(
            "{} repairs are kept only in the bucket, and it is not connected. Reconnect it, \
             then detach again.",
            summary.bucket_only
        )));
    }
    let estimate = repairs.db.bucket_estimate().await?;
    let only = estimate.bucket_only;
    let need = only
        .payload_bytes
        .checked_add(estimate.bucket_only_header_bytes)
        .ok_or(Fail::Internal)?;
    let used = repairs.used_bytes().await.map_err(|error| {
        tracing::warn!(reason = %format!("{error:#}"), "repair storage size cannot be read");
        Fail::Failed("The size of local repair storage cannot be read.".into())
    })?;
    let path = repairs.path.clone();
    let free = tokio::task::spawn_blocking(move || Volume::of(&path).free)
        .await
        .map_err(|_| Fail::Internal)?;
    preflight(used, need, only.count, quota, expand, free).map_err(Fail::Conflict)?;
    let session = runtime.pause_for_detach(&hold).await?;
    runtime.set_detach(progress(DetachState::Restoring, only.count));
    drop(hold);
    tracing::info!(
        articles = only.count,
        local_bytes = need,
        "detaching the repair bucket: bringing its repairs back to disk"
    );
    let run = Run {
        repairs: Arc::clone(repairs),
        session,
    };
    tokio::spawn(async move {
        let mut ended = Ended(Some(Arc::clone(&run.repairs)));
        let reason = run.finish().await;
        ended.settle(reason);
    });
    Ok(Started::Restoring)
}

/// Ends the progress exactly once: with the run's result, or as failed if the task
/// panicked, so a stuck "restoring" can never keep uploads blocked.
struct Ended(Option<Arc<Repairs>>);

impl Ended {
    fn settle(&mut self, reason: Option<String>) {
        let Some(repairs) = self.0.take() else {
            return;
        };
        if let Some(reason) = &reason {
            tracing::warn!(%reason, "repair bucket detach stopped; the bucket stays bound");
        }
        repairs.bucket().update_detach(|progress| {
            progress.state = if reason.is_some() {
                DetachState::Failed
            } else {
                DetachState::Detached
            };
            progress.reason = reason;
        });
    }
}

impl Drop for Ended {
    fn drop(&mut self) {
        self.settle(Some(
            "The detach stopped unexpectedly. Detach again to resume.".into(),
        ));
    }
}

/// Why the background part stopped before clearing the binding.
#[derive(Debug)]
enum Stop {
    Cancelled,
    /// The binding or its revision changed.
    Changed,
    Outage(Option<Problem>),
    Local(patch::Error),
    Catalog(infinidysk_db::Error),
}

impl From<infinidysk_db::Error> for Stop {
    fn from(error: infinidysk_db::Error) -> Self {
        Self::Catalog(error)
    }
}

const RESUME: &str = "The bucket stays bound. Detach again to resume.";

impl Stop {
    fn reason(&self) -> String {
        match self {
            Self::Cancelled => format!(
                "The bucket connection changed, or infinidysk is stopping. Repairs already back \
                 on disk stay there. {RESUME}"
            ),
            Self::Changed => format!("The bucket binding changed during the detach. {RESUME}"),
            Self::Outage(Some(problem)) => {
                format!("The bucket could not be read: {problem} {RESUME}")
            }
            Self::Outage(None) => format!("The bucket could not be read. {RESUME}"),
            Self::Local(error) => {
                format!("A repair could not be written to local storage ({error}). {RESUME}")
            }
            Self::Catalog(error) => {
                tracing::debug!(reason = %error, "repair bucket detach catalog error");
                format!("The repair catalog could not be read or updated. {RESUME}")
            }
        }
    }
}

/// What one repair needed.
enum Outcome {
    Restored {
        get_bytes: u64,
    },
    /// The object was missing or did not match: the copy stays bucket-only.
    Unreadable,
    /// Already local, or no longer in the catalog.
    Gone,
}

struct Run {
    repairs: Arc<Repairs>,
    /// Paused, for the binding the detach started with.
    session: Arc<Session>,
}

impl Run {
    /// Steps 2 to 4 of the module docs. `None` once detached.
    async fn finish(&self) -> Option<String> {
        let runtime = self.repairs.bucket();
        let unreadable = match self.restore_all().await {
            Ok(unreadable) => unreadable,
            Err(stop) => return Some(stop.reason()),
        };
        if unreadable > 0 {
            return Some(format!(
                "{unreadable} repairs could not be read back: their bucket objects are missing \
                 or do not match. {RESUME}"
            ));
        }
        let hold = runtime.hold().await;
        match runtime.detach(&hold, &self.session.binding).await {
            Ok(Detach::Detached) => None,
            Ok(Detach::Stale) => Some(Stop::Changed.reason()),
            Ok(Detach::BucketOnly(count)) => Some(format!(
                "{count} repairs are still kept only in the bucket. {RESUME}"
            )),
            Err(error) => Some(Stop::Catalog(error).reason()),
        }
    }

    /// Restores every repair kept only in the bucket; returns how many were unreadable.
    async fn restore_all(&self) -> Result<u64, Stop> {
        let runtime = self.repairs.bucket();
        let (mut after, mut unreadable) = (None, 0u64);
        loop {
            if self.session.cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            let page = self.repairs.db.bucket_only_patches(after, MAX_PAGE).await?;
            let Some(last) = page.last() else {
                return Ok(unreadable);
            };
            after = Some(last.patch.id);
            for work in page {
                match self.restore(&work).await? {
                    Outcome::Restored { get_bytes } => runtime.update_detach(|progress| {
                        progress.restored += 1;
                        progress.get_bytes = progress.get_bytes.saturating_add(get_bytes);
                    }),
                    Outcome::Unreadable => {
                        unreadable += 1;
                        runtime.update_detach(|progress| progress.unreadable += 1);
                    }
                    Outcome::Gone => {}
                }
            }
        }
    }

    async fn restore(&self, work: &CopyWork) -> Result<Outcome, Stop> {
        let session = &self.session;
        let Some(copy) = work.copy.as_ref().filter(|copy| !copy.on_disk) else {
            return Ok(Outcome::Gone);
        };
        // This session reads only its own destination.
        if copy.destination != session.binding.destination {
            tracing::warn!(patch = %work.patch.id, reason = "kept at another destination", "a repair cannot be brought back from the bucket");
            return Ok(Outcome::Unreadable);
        }
        // An interrupted detach can leave a verified file: no download.
        match self.settle(work, None).await? {
            Settled::Local => return Ok(Outcome::Restored { get_bytes: 0 }),
            Settled::Gone => return Ok(Outcome::Gone),
            Settled::Absent => {}
        }
        let read = async {
            let _slot = Arc::clone(&session.background)
                .acquire_owned()
                .await
                .map_err(|_| Failure::Unavailable(None))?;
            fetch_patch(
                &session.client,
                Lane::Background,
                &work.patch,
                &copy.object,
                None,
            )
            .await
        };
        let body = tokio::select! {
            biased;
            () = session.cancel.cancelled() => return Err(Stop::Cancelled),
            body = read => body,
        };
        match body {
            Ok(body) => match self.settle(work, Some(body.data)).await? {
                Settled::Local => Ok(Outcome::Restored {
                    get_bytes: copy.object.encoded_bytes,
                }),
                Settled::Gone | Settled::Absent => Ok(Outcome::Gone),
            },
            Err(Failure::Unavailable(problem)) => Err(Stop::Outage(problem)),
            Err(failure @ (Failure::Missing | Failure::Corrupt | Failure::Reference)) => {
                tracing::warn!(patch = %work.patch.id, reason = ?failure, "a repair cannot be brought back from the bucket");
                Ok(Outcome::Unreadable)
            }
        }
    }

    /// Step 3 of the module docs: writes `data`, or with `None` keeps a local file that
    /// already verifies, then marks the repair local. Local I/O only.
    async fn settle(&self, work: &CopyWork, data: Option<Bytes>) -> Result<Settled, Stop> {
        let session = &self.session;
        let repairs = &self.repairs;
        let _lifecycle = tokio::select! {
            biased;
            () = session.cancel.cancelled() => return Err(Stop::Cancelled),
            lifecycle = repairs.lifecycle.lock() => lifecycle,
        };
        if repairs.db.repair_bucket().await?.as_ref() != Some(&session.binding) {
            return Err(Stop::Changed);
        }
        let planned = work
            .copy
            .as_ref()
            .map(|copy| (copy.destination, &copy.object));
        let current = repairs.db.patch_copy(work.patch.id).await?;
        if !current.as_ref().is_some_and(|current| {
            !current.on_disk && Some((current.destination, &current.object)) == planned
        }) {
            return Ok(Settled::Gone);
        }
        let (owner, patch, cancel) = (
            Arc::clone(repairs),
            work.patch.clone(),
            session.cancel.clone(),
        );
        let written = tokio::task::spawn_blocking(move || {
            let store = owner.store(u64::MAX)?;
            let data = match data {
                Some(data) => data,
                // Missing or damaged: download it.
                None => match store.read_untouched(&patch) {
                    Ok(body) => body.data,
                    Err(_) => return Ok(None),
                },
            };
            // Same ID, verified against the descriptor, synced with its directory.
            store
                .restore(&patch, &data, || cancel.is_cancelled())
                .map(Some)
        })
        .await
        .map_err(|_| Stop::Local(patch::Error::Recovery))?;
        let receipt = match written {
            Ok(Some(receipt)) => receipt,
            Ok(None) => return Ok(Settled::Absent),
            Err(patch::Error::Cancelled) => return Err(Stop::Cancelled),
            Err(error) => return Err(Stop::Local(error)),
        };
        // The file is durable; a lost commit is settled at the next start.
        repairs.db.mark_patch_local(work.patch.id).await?;
        drop(receipt);
        Ok(Settled::Local)
    }
}

enum Settled {
    /// On disk, verified and marked local.
    Local,
    /// No verified local file, and no bytes given.
    Absent,
    /// The copy row changed: already local, or removed.
    Gone,
}
