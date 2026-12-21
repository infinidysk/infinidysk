//! Reading repaired articles back from the bucket (`infinidysk-lab:plans/issue-2236.md` §5).
//!
//! [`Reads`] serves readers for one binding revision: it fetches the exact object a
//! confirmed copy names, verifies it against the committed local descriptor and rebuilds
//! the body with local placement. Readers of one object share one transfer, and the last
//! reader to leave stops it. A pause after an outage keeps readers from waiting on a
//! bucket that is down; one read probes after each pause.
//!
//! A copy counts as lost only after a repeated `NoSuchKey` or integrity failure and a
//! good read of the destination marker. Every other failure is no verdict.
//!
//! [`fetch_patch`] is the same verified read for background work on a saved snapshot.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared, WeakShared};
use infinidysk_core::repair::Patch;
use infinidysk_db::repair_bucket::{Binding, Mode, Object, PatchCopy};
use infinidysk_db::{Db, now_ms};
use infinidysk_nntp::{Body, MAX_DECODED_LEN};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::format::{self, Header};
use super::{Bucket, Key, Lane, Marker, Problem};

/// Distinct objects fetched at once for readers. Readers of one object share a transfer.
const TRANSFERS: usize = 8;
/// The first pause after an outage; each further failure doubles it.
const MIN_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(60);
/// After a confirmed loss, reads treat the copy as lost for this long without asking.
const LOSS_RETRY_MS: i64 = 3_600_000;
/// Copy error categories for a confirmed loss.
const MISSING: &str = "missing";
const CORRUPT: &str = "corrupt";

/// Why a bucket read gave no bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The service answered `NoSuchKey`. From [`Reads::read`]: repeatedly, and the
    /// destination marker read fine.
    Missing,
    /// The object at the key is not the recorded one. From [`Reads::read`]: repeatedly,
    /// and the destination marker read fine.
    Corrupt,
    /// The local reference does not describe this repair's object.
    Reference,
    /// No verdict: the bucket could not answer, the read was cancelled or timed out,
    /// reads are paused, or this revision cannot read this copy.
    Unavailable(Option<Problem>),
}

impl Failure {
    const fn lost(self) -> Option<&'static str> {
        match self {
            Self::Missing => Some(MISSING),
            Self::Corrupt => Some(CORRUPT),
            Self::Reference | Self::Unavailable(_) => None,
        }
    }
}

/// Reads one patch object for background work, such as a backup copy, against a saved
/// snapshot: no owner lookup, no pause, one attempt. Verified like a reader's fetch.
pub(crate) async fn fetch_patch(
    bucket: &Bucket,
    lane: Lane,
    patch: &Patch,
    object: &Object,
    deadline: Option<Instant>,
) -> Result<Body, Failure> {
    let (key, header) = expected(patch, object)?;
    let payload = fetch(bucket, lane, &key, &header, patch, object, deadline).await?;
    Ok(body(patch, payload))
}

/// The key and header a committed descriptor expects of its recorded object, checked
/// before any request so the read never allocates more than one article.
fn expected(patch: &Patch, object: &Object) -> Result<(Key, Header), Failure> {
    if patch.source.range.len() > MAX_DECODED_LEN as u64 {
        return Err(Failure::Reference);
    }
    let header = Header::patch(patch).map_err(|_| Failure::Reference)?;
    if object.encoded_bytes > super::OBJECT_MAX
        || object.encoded_bytes != header.object_len()
        || header.key(&object.sha256) != object.key
    {
        return Err(Failure::Reference);
    }
    let key = Key::new(object.key.clone()).ok_or(Failure::Reference)?;
    Ok((key, header))
}

/// One exact GET of at most the object's length, then the envelope check.
async fn fetch(
    bucket: &Bucket,
    lane: Lane,
    key: &Key,
    header: &Header,
    patch: &Patch,
    object: &Object,
    deadline: Option<Instant>,
) -> Result<Bytes, Failure> {
    let length = header.object_len();
    let response = match (lane, deadline) {
        (Lane::Playback, Some(end)) => {
            bucket
                .get_before(lane, key, length, first_by(end), end)
                .await
        }
        _ => bucket.get(lane, key, length, deadline).await,
    };
    let found = match response {
        Ok(Some(found)) => found,
        Ok(None) => return Err(Failure::Missing),
        Err(Problem::TooLarge | Problem::Mismatch) => return Err(Failure::Corrupt),
        Err(problem) => return Err(Failure::Unavailable(Some(problem))),
    };
    if found.len() as u64 != length {
        return Err(Failure::Corrupt);
    }
    let payload =
        format::verify_patch(&found, patch, &object.sha256).map_err(|_| Failure::Corrupt)?;
    Ok(found.slice_ref(payload))
}

/// The article's bytes at their committed place, as a local read returns them.
fn body(patch: &Patch, data: Bytes) -> Body {
    Body {
        data,
        offset: patch.source.range.start,
        file_size: patch.source.file_length,
        part: patch.source.part,
        total: patch.source.total,
        provider: None,
        inferred: None,
        announced: patch.source.range.len(),
    }
}

/// The payload of one verified object, with the header it matched.
type Transfer = BoxFuture<'static, Result<(Header, Bytes), Failure>>;

#[derive(Default)]
struct Outage {
    failures: u32,
    /// No new transfer starts before this time, except one probe.
    until: Option<Instant>,
    probing: bool,
    problem: Option<Problem>,
}

/// Bucket reads for one binding revision. Holds no lock or permit across a request.
pub(crate) struct Reads {
    binding: Binding,
    bucket: Bucket,
    cancel: CancellationToken,
    admission: Arc<Semaphore>,
    /// Running transfers by object key. Weak, so the last reader to leave stops one.
    flights: Mutex<HashMap<String, WeakShared<Transfer>>>,
    outage: Mutex<Outage>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn first_by(end: Instant) -> Instant {
    end - Lane::Playback
        .total()
        .saturating_sub(Lane::Playback.first_byte())
}

pub(crate) fn retry_later(copy: &PatchCopy) -> bool {
    matches!(copy.error.as_deref(), Some(MISSING | CORRUPT))
        && copy.retry_at.is_some_and(|at| at > now_ms())
}

impl Reads {
    /// Reads for `binding`, through a client of the same destination and keys.
    /// Cancelling `cancel` stops every transfer and fails later reads as unavailable.
    pub(crate) fn new(binding: Binding, bucket: Bucket, cancel: CancellationToken) -> Self {
        Self {
            binding,
            bucket,
            cancel,
            admission: Arc::new(Semaphore::new(TRANSFERS)),
            flights: Mutex::new(HashMap::new()),
            outage: Mutex::new(Outage::default()),
        }
    }

    /// Reads `patch` from its confirmed `copy` for a waiting reader, by `deadline`.
    /// Reuse a previous candidate's failure only after checking this reference too.
    pub(crate) async fn read(
        self: &Arc<Self>,
        patch: &Patch,
        copy: &PatchCopy,
        deadline: Instant,
        tried: &mut HashMap<String, Failure>,
    ) -> Result<Body, Failure> {
        if self.cancel.is_cancelled()
            || self.binding.mode == Mode::Off
            || copy.destination != self.binding.destination
        {
            return Err(Failure::Unavailable(None));
        }
        let (key, header) = expected(patch, &copy.object)?;
        if retry_later(copy) {
            return Err(if copy.error.as_deref() == Some(MISSING) {
                Failure::Missing
            } else {
                Failure::Corrupt
            });
        }
        if let Some(failure) = tried.get(key.as_str()) {
            return Err(*failure);
        }
        let transfer = self.join(&key, patch, &copy.object, deadline)?;
        let result = tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Failure::Unavailable(None)),
            result = timeout_at(deadline, transfer) => {
                result.unwrap_or(Err(Failure::Unavailable(Some(Problem::Timeout))))
            }
        };
        match result {
            // A shared transfer verified another descriptor with the same object key.
            Ok((found, _)) if found != header => Err(Failure::Reference),
            Ok((_, payload)) => Ok(body(patch, payload)),
            Err(failure) => {
                tried.insert(copy.object.key.clone(), failure);
                Err(failure)
            }
        }
    }

    /// Keep the reference. Only the first report requests a new Health check.
    pub(crate) async fn record_loss(
        &self,
        db: &Db,
        id: infinidysk_core::PatchId,
        copy: &PatchCopy,
        failure: Failure,
    ) -> bool {
        let Some(category) = failure.lost() else {
            return false;
        };
        if self.cancel.is_cancelled() {
            return false;
        }
        match db
            .record_patch_loss(
                &self.binding,
                id,
                copy,
                category,
                now_ms().saturating_add(LOSS_RETRY_MS),
            )
            .await
        {
            Ok(true) => {
                tracing::warn!(
                    reason = category,
                    "a repaired article is missing locally and in the bucket"
                );
                true
            }
            Ok(false) => {
                self.current(db).await
                    && matches!(db.patch_copy(id).await, Ok(Some(current))
                if current.destination == copy.destination && current.object == copy.object && retry_later(&current))
            }
            Err(error) => {
                tracing::warn!(reason = %error, "a lost bucket copy could not be recorded");
                false
            }
        }
    }

    /// Whether delivery may still use bytes this revision read: same destination and
    /// revision, not off, not cancelled.
    pub(crate) async fn current(&self, db: &Db) -> bool {
        !self.cancel.is_cancelled()
            && matches!(db.repair_bucket().await, Ok(Some(binding))
                if binding.destination == self.binding.destination
                    && binding.revision == self.binding.revision
                    && binding.mode != Mode::Off)
    }

    /// Last failed transfer causing a pause. No probe is needed for a status query.
    pub(crate) fn problem(&self) -> Option<Problem> {
        lock(&self.outage).problem
    }

    /// At most one refill. Never wait for publication or keep a queue of article bytes.
    /// The lifecycle guard and the receipt both survive until catalog reconciliation.
    pub(crate) fn refill(
        self: &Arc<Self>,
        repairs: &Arc<crate::repair::Repairs>,
        patch: Patch,
        data: Bytes,
    ) {
        let Ok(guard) = Arc::clone(&repairs.lifecycle).try_lock_owned() else {
            return;
        };
        let reads = Arc::clone(self);
        let repairs = Arc::clone(repairs);
        let verified_at = now_ms();
        tokio::spawn(async move {
            let id = patch.id;
            let cancel = reads.cancel.clone();
            let db = repairs.db.clone();
            let stored = tokio::task::spawn_blocking(move || {
                let capacity = crate::repair::worker::STORE_BYTES - super::trim::RESERVE_BYTES;
                let store = repairs.store(capacity).ok()?;
                if store
                    .used_bytes()
                    .ok()?
                    .checked_add(infinidysk_nntp::patch::Store::charge(&patch).ok()?)?
                    > capacity
                {
                    return None;
                }
                let receipt = store
                    .restore(&patch, &data, || cancel.is_cancelled())
                    .ok()?;
                Some((guard, receipt))
            })
            .await;
            if let Ok(Some(_held)) = stored
                && !reads.cancel.is_cancelled()
                && let Err(error) = db
                    .record_patch_refill(&reads.binding, id, verified_at)
                    .await
            {
                tracing::debug!(reason = %error, "the local repair refill could not be recorded");
            }
        });
    }

    /// No transfer runs and no admission is held.
    #[cfg(test)]
    pub(super) fn idle(&self) -> bool {
        self.admission.available_permits() == TRANSFERS
            && lock(&self.flights)
                .values()
                .all(|weak| weak.upgrade().is_none_or(|s| s.peek().is_some()))
    }

    /// The running transfer of `key`, or a new one if reads are not paused.
    fn join(
        self: &Arc<Self>,
        key: &Key,
        patch: &Patch,
        object: &Object,
        deadline: Instant,
    ) -> Result<Shared<Transfer>, Failure> {
        let mut flights = lock(&self.flights);
        if let Some(running) = flights
            .get(key.as_str())
            .and_then(WeakShared::upgrade)
            .filter(|shared| shared.peek().is_none())
        {
            return Ok(running);
        }
        // Finished and abandoned transfers leave dead entries; drop them here.
        flights.retain(|_, weak| weak.upgrade().is_some_and(|s| s.peek().is_none()));
        let gate = self.admit()?;
        let transfer: Transfer = Box::pin(Arc::clone(self).transfer(
            gate,
            key.clone(),
            patch.clone(),
            object.clone(),
            deadline,
        ));
        let shared = transfer.shared();
        // A transfer nobody has polled yet can always be downgraded.
        if let Some(weak) = shared.downgrade() {
            flights.insert(key.as_str().to_owned(), weak);
        }
        drop(flights);
        Ok(shared)
    }

    /// Lets a new transfer start, unless reads pause after an outage. After the pause,
    /// one transfer probes while the others still fail fast.
    fn admit(self: &Arc<Self>) -> Result<Gate, Failure> {
        let mut outage = lock(&self.outage);
        let probe = match outage.until {
            None => false,
            Some(until) if Instant::now() >= until && !outage.probing => {
                outage.probing = true;
                true
            }
            Some(_) => return Err(Failure::Unavailable(None)),
        };
        drop(outage);
        Ok(Gate {
            reads: Arc::clone(self),
            probe,
        })
    }

    async fn transfer(
        self: Arc<Self>,
        gate: Gate,
        key: Key,
        patch: Patch,
        object: Object,
        deadline: Instant,
    ) -> Result<(Header, Bytes), Failure> {
        let header = Header::patch(&patch).map_err(|_| Failure::Reference)?;
        let result = tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Failure::Unavailable(None)),
            result = self.attempt(&key, &header, &patch, &object, deadline) => result,
        };
        gate.settle(&result);
        result.map(|payload| (header, payload))
    }

    /// GET, and on a miss or bad bytes GET again, then read the marker before
    /// believing the copy is lost.
    async fn attempt(
        &self,
        key: &Key,
        header: &Header,
        patch: &Patch,
        object: &Object,
        deadline: Instant,
    ) -> Result<Bytes, Failure> {
        let admit_by = first_by(deadline);
        let _permit = timeout_at(admit_by, Arc::clone(&self.admission).acquire_owned())
            .await
            .map_err(|_| Failure::Unavailable(None))?
            .map_err(|_| Failure::Unavailable(None))?;
        let fetch = || {
            fetch(
                &self.bucket,
                Lane::Playback,
                key,
                header,
                patch,
                object,
                Some(deadline),
            )
        };
        let first = match fetch().await {
            Err(failure @ (Failure::Missing | Failure::Corrupt)) => failure,
            other => return other,
        };
        let second = match fetch().await {
            Err(failure @ (Failure::Missing | Failure::Corrupt)) => failure,
            Err(Failure::Unavailable(problem)) => {
                tracing::debug!(first = ?first, "a bucket copy looked lost, then could not be read");
                return Err(Failure::Unavailable(problem));
            }
            other => return other,
        };
        if first != second {
            // Two different failures are not a repeatable loss.
            return Err(Failure::Unavailable(None));
        }
        let marker = Key::new(self.binding.marker_key.clone()).map(|key| Marker {
            key,
            sha256: self.binding.marker_sha256,
        });
        let checked = match marker {
            Some(marker) => {
                self.bucket
                    .check_marker_before(Lane::Playback, &marker, admit_by, deadline)
                    .await
            }
            None => Err(Problem::Settings),
        };
        match checked {
            Ok(()) => Err(second),
            Err(problem) => Err(Failure::Unavailable(Some(problem))),
        }
    }
}

/// Admission of one transfer through the outage pause. A probe that ends without a
/// result, such as an abandoned transfer, lets the next read probe.
struct Gate {
    reads: Arc<Reads>,
    probe: bool,
}

impl Gate {
    fn settle(mut self, result: &Result<Bytes, Failure>) {
        // Settled: Drop must not touch the probe flag again.
        let probe = std::mem::take(&mut self.probe);
        let mut outage = lock(&self.reads.outage);
        if probe {
            outage.probing = false;
        }
        let (paused, resumed) = match result {
            Err(Failure::Unavailable(Some(problem))) => {
                outage.problem = Some(*problem);
                outage.failures = outage.failures.saturating_add(1);
                let pause = MIN_PAUSE
                    .saturating_mul(1 << outage.failures.saturating_sub(1).min(6))
                    .min(MAX_PAUSE);
                outage.until = Some(Instant::now() + pause);
                ((outage.failures == 1).then_some(*problem), false)
            }
            // Admission, cancellation and timeouts of the reader say nothing of the bucket.
            Err(Failure::Unavailable(None) | Failure::Reference) => (None, false),
            Ok(_) | Err(Failure::Missing | Failure::Corrupt) => {
                let resumed = outage.until.is_some();
                *outage = Outage::default();
                (None, resumed)
            }
        };
        drop(outage);
        if let Some(problem) = paused {
            tracing::warn!(
                reason = %problem,
                "the repair bucket cannot be read; bucket reads pause and providers are tried"
            );
        }
        if resumed {
            tracing::info!("repair bucket reads resumed");
        }
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        if self.probe {
            lock(&self.reads.outage).probing = false;
        }
    }
}
