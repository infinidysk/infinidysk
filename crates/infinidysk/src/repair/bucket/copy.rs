//! The background copy of committed repairs to the bound bucket
//! (`infinidysk-lab:plans/issue-2236.md` §4).
//!
//! [`run`] is one loop for one active binding revision. It pages through repairs without
//! a verified copy at the destination, one at a time:
//!
//! 1. Takes the shared background slot, then one reader permit, and reads the local file
//!    in a blocking task without changing the eviction order. The permit and the file are
//!    released before any SQL or network work.
//! 2. Encodes the article ([`Envelope::patch`]) and records the planned object. The key,
//!    digest and size never change at one destination.
//! 3. Stores the object ([`Bucket::store`] reads it back completely before it answers).
//! 4. Confirms the copy only while the binding, the source generation and an owner still
//!    hold. A cancelled loop confirms nothing.
//!
//! A failure records its category and a bounded retry time and leaves the local repair
//! and its publication as they are. A failure that is not about one object (the bucket,
//! the local store or the catalog is unavailable) pauses the whole pass with backoff:
//! one warning when the outage starts, one event when a copy succeeds again.

use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use infinidysk_db::now_ms;
use infinidysk_db::repair_bucket::{Binding, CopyWork, MAX_PAGE, Object};
use infinidysk_nntp::MAX_DECODED_LEN;
use infinidysk_nntp::patch::Error as StoreError;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use super::format::Envelope;
use super::{Bucket, Key, OBJECT_MAX, Problem, WriteMode};
use crate::repair::Repairs;

/// Copy work one catalog page holds.
const PAGE: usize = if cfg!(test) { 2 } else { MAX_PAGE };
/// With nothing due, look again this often for copies whose retry time passed.
const IDLE: Duration = Duration::from_mins(15);
/// First retry of one failed copy, doubled per recorded attempt up to [`RETRY_MAX`].
const RETRY_MIN: Duration = if cfg!(test) {
    Duration::from_millis(1)
} else {
    Duration::from_secs(60)
};
const RETRY_MAX: Duration = Duration::from_hours(1);
/// First pause of every copy after an outage, doubled per failed pass up to [`PAUSE_MAX`].
const PAUSE_MIN: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(30)
};
const PAUSE_MAX: Duration = Duration::from_mins(30);

/// A replaced session cancels its own pass. Read the newest revision before
/// restarting so a pause, reconnect or credential change never starts two writers.
pub(crate) async fn follow(
    repairs: Arc<Repairs>,
    mut changes: tokio::sync::watch::Receiver<Option<Arc<super::Session>>>,
    shutdown: CancellationToken,
) {
    loop {
        let current = changes.borrow_and_update().clone();
        if let Some(session) = current
            && let Some(mode) = session.write_mode
        {
            run(
                &repairs,
                &session.binding,
                &session.client,
                mode,
                &session.background,
                &repairs.copy_wake,
                &session.cancel,
            )
            .await;
        }
        tokio::select! {
            () = shutdown.cancelled() => return,
            changed = changes.changed() => if changed.is_err() { return; }
        }
    }
}

/// Copies committed repairs to `bucket` until `cancel`. Call it for an active `binding`
/// with the [`WriteMode`] its connection test chose, and cancel it when the binding's
/// revision ends or the server stops; a cancelled loop confirms nothing.
///
/// `slot` is the one background transfer slot shared with other bucket work; it is held
/// for one object at a time. Call `wake.notify_one()` after a local publication so new
/// repairs are copied promptly; otherwise the loop looks again after retry times and at
/// least every 15 minutes. It never holds the staging lock or a provider permit.
pub(crate) async fn run(
    repairs: &Arc<Repairs>,
    binding: &Binding,
    bucket: &Bucket,
    mode: WriteMode,
    slot: &Semaphore,
    wake: &Notify,
    cancel: &CancellationToken,
) {
    let mut copier = Copier {
        repairs,
        binding,
        bucket,
        mode,
        outage: None,
    };
    loop {
        let (wait, woken) = match copier.pass(slot, cancel).await {
            Ok(next) => (next, true),
            Err(Stop::Cancelled) => return,
            Err(Stop::Outage(reason)) => (copier.paused(reason), false),
        };
        // A publication during an outage pause keeps its wake for the pass after it.
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(wait) => {}
            () = wake.notified(), if woken => {}
        }
    }
}

/// Why a pass stopped early.
enum Stop {
    Cancelled,
    Outage(Reason),
}

/// What stopped every copy for now. Shown as it is: no service text or identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
enum Reason {
    #[error(transparent)]
    Bucket(#[from] Problem),
    #[error("the local repair store cannot be read")]
    Store,
    #[error("the repair catalog cannot be read or updated")]
    Catalog,
}

/// What became of one repair.
enum Step {
    Copied,
    /// Stale work, or a local copy that cannot serve as a source; nothing recorded.
    Skipped,
    /// Another object holds the key; recorded with a retry after this long.
    Mismatch(Duration),
}

/// An encoded object ready to upload.
struct Encoded {
    object: Object,
    key: Key,
    body: Bytes,
}

struct Copier<'a> {
    repairs: &'a Arc<Repairs>,
    binding: &'a Binding,
    bucket: &'a Bucket,
    mode: WriteMode,
    /// Consecutive failed passes since the outage started.
    outage: Option<u32>,
}

impl Copier<'_> {
    /// Copies every repair that is due, one page at a time. Returns how long to wait
    /// for the earliest retry this pass recorded, at most [`IDLE`].
    async fn pass(
        &mut self,
        slot: &Semaphore,
        cancel: &CancellationToken,
    ) -> Result<Duration, Stop> {
        let mut after = None;
        let mut next = IDLE;
        let mut mismatched = 0_u64;
        loop {
            let page = self
                .repairs
                .db
                .pending_patch_copies(self.binding, after, now_ms(), PAGE)
                .await
                .map_err(|_| Stop::Outage(Reason::Catalog))?;
            let Some(last) = page.last() else {
                break;
            };
            after = Some(last.patch.id);
            for work in &page {
                let _slot = tokio::select! {
                    slot = slot.acquire() => slot.map_err(|_| Stop::Cancelled)?,
                    () = cancel.cancelled() => return Err(Stop::Cancelled),
                };
                match self.copy(work, cancel).await? {
                    Step::Copied => {
                        // Idle trim checks whether the store needs room; it never runs
                        // a cleanup per copy.
                        self.repairs.trim_wake.notify_one();
                        if self.outage.take().is_some() {
                            tracing::info!("repair bucket copies resumed");
                        }
                    }
                    Step::Skipped => {}
                    Step::Mismatch(retry) => {
                        mismatched += 1;
                        next = next.min(retry);
                    }
                }
            }
        }
        if mismatched > 0 {
            tracing::warn!(
                count = mismatched,
                reason = %Problem::Mismatch,
                "repairs were not copied to the bucket; the objects at their keys need attention"
            );
        }
        Ok(next)
    }

    /// Records a failed pass. Warns once per outage; returns the pause before the next pass.
    fn paused(&mut self, reason: Reason) -> Duration {
        if self.outage.is_none() {
            tracing::warn!(reason = %reason, "repair bucket copies paused; retrying with backoff");
        }
        let failures = *self
            .outage
            .insert(self.outage.map_or(0, |n| n.saturating_add(1)));
        backoff(PAUSE_MIN, failures, PAUSE_MAX)
    }

    async fn copy(&self, work: &CopyWork, cancel: &CancellationToken) -> Result<Step, Stop> {
        let Some(encoded) = self.encode(work, cancel).await? else {
            return Ok(Step::Skipped);
        };
        let db = &self.repairs.db;
        match db
            .plan_patch_copy(self.binding, work, &encoded.object)
            .await
        {
            Ok(true) => {}
            Ok(false) => return Ok(Step::Skipped),
            Err(error) => return skip_or_stop(&error),
        }
        // Only the object leaves for the network: no permit, file, lock or transaction.
        let stored = tokio::select! {
            stored = self.bucket.store(self.mode, &encoded.key, encoded.body) => stored,
            () = cancel.cancelled() => return Err(Stop::Cancelled),
        };
        // The binding or the server ended while the reply was on its way.
        if cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        let Err(problem) = stored else {
            return match db
                .confirm_patch_copy(self.binding, work, &encoded.object, now_ms())
                .await
            {
                Ok(true) => Ok(Step::Copied),
                // The source, owner or binding changed: the object stays unused.
                Ok(false) => Ok(Step::Skipped),
                Err(error) => skip_or_stop(&error),
            };
        };
        let attempts = work
            .copy
            .as_ref()
            .filter(|copy| copy.destination == self.binding.destination)
            .map_or(0, |copy| copy.attempts);
        let retry = backoff(RETRY_MIN, u32::try_from(attempts).unwrap_or(0), RETRY_MAX);
        let retry_at =
            now_ms().saturating_add(i64::try_from(retry.as_millis()).unwrap_or(i64::MAX));
        db.fail_patch_copy(
            self.binding,
            work.patch.id,
            &category(problem),
            retry_at,
            false,
        )
        .await
        .map_err(|_| Stop::Outage(Reason::Catalog))?;
        if matches!(problem, Problem::Mismatch | Problem::TooLarge) {
            Ok(Step::Mismatch(retry))
        } else {
            Err(Stop::Outage(problem.into()))
        }
    }

    /// Reads the committed article under normal reader admission, without changing the
    /// eviction order, and encodes it. `None` when this repair cannot be a source now.
    async fn encode(
        &self,
        work: &CopyWork,
        cancel: &CancellationToken,
    ) -> Result<Option<Encoded>, Stop> {
        if work.patch.source.range.len() > MAX_DECODED_LEN as u64 {
            tracing::debug!("a repair larger than an article is not copied to the bucket");
            return Ok(None);
        }
        let permit = tokio::select! {
            permit = Arc::clone(&self.repairs.readers).acquire_owned() => {
                permit.map_err(|_| Stop::Outage(Reason::Store))?
            }
            () = cancel.cancelled() => return Err(Stop::Cancelled),
        };
        let repairs = Arc::clone(self.repairs);
        let patch = work.patch.clone();
        // The permit stays in the blocking task until its read ends, even if this
        // future is dropped.
        let task = tokio::task::spawn_blocking(move || {
            let body = repairs.store(u64::MAX)?.read_untouched(&patch);
            drop(permit);
            let body = body?;
            let Ok(envelope) = Envelope::patch(&patch, &body.data) else {
                return Ok(None);
            };
            let key = envelope.key();
            let Some(bucket_key) = Key::new(key.clone()) else {
                return Ok(None);
            };
            let size = envelope.object_len();
            let Ok(capacity) = usize::try_from(size) else {
                return Ok(None);
            };
            if size > OBJECT_MAX {
                return Ok(None);
            }
            let mut object = BytesMut::with_capacity(capacity);
            object.extend_from_slice(envelope.header_bytes());
            object.extend_from_slice(&body.data);
            drop(body);
            Ok::<_, StoreError>(Some(Encoded {
                object: Object {
                    key,
                    sha256: *envelope.digest(),
                    encoded_bytes: size,
                },
                key: bucket_key,
                body: object.freeze(),
            }))
        });
        let read = tokio::select! {
            read = task => read,
            () = cancel.cancelled() => return Err(Stop::Cancelled),
        };
        match read {
            Ok(Ok(Some(encoded))) => Ok(Some(encoded)),
            Ok(Ok(None)) => {
                tracing::debug!("a stored repair cannot be encoded for the bucket");
                Ok(None)
            }
            // This file is missing or damaged; reads report it and Health rechecks it.
            Ok(Err(StoreError::Integrity(_) | StoreError::Descriptor(_))) => {
                tracing::debug!("a stored repair failed its check and is not copied to the bucket");
                Ok(None)
            }
            Ok(Err(StoreError::Io(error))) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!("a stored repair is missing and is not copied to the bucket");
                Ok(None)
            }
            Ok(Err(_)) | Err(_) => Err(Stop::Outage(Reason::Store)),
        }
    }
}

/// A catalog refusal about this one repair skips it; any other catalog error pauses.
fn skip_or_stop(error: &infinidysk_db::Error) -> Result<Step, Stop> {
    match error {
        infinidysk_db::Error::RepairConflict
        | infinidysk_db::Error::Corrupt(_)
        | infinidysk_db::Error::BucketReference(_) => {
            tracing::warn!(
                reason = %error,
                "a repair's recorded bucket copy does not match it; it is not copied"
            );
            Ok(Step::Skipped)
        }
        _ => Err(Stop::Outage(Reason::Catalog)),
    }
}

/// The stored failure category: the API name of the problem, such as `timeout`.
pub(super) fn category(problem: Problem) -> String {
    match serde_json::to_value(problem) {
        Ok(serde_json::Value::String(name)) => name,
        _ => "ambiguous".to_owned(),
    }
}

/// `min × 2^attempts`, at most `max`.
fn backoff(min: Duration, attempts: u32, max: Duration) -> Duration {
    min.saturating_mul(1_u32 << attempts.min(16)).min(max)
}
