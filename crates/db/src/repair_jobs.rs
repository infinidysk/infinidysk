//! Durable, NZB-scoped work. One application owns claims; startup resumes interrupted jobs.

use infinidysk_core::{BlobId, ItemId, JobId};
use uuid::Uuid;

use crate::{
    DELETE_UNUSED_BLOB, Db, Error, Ordering, Pool, RELEASE_NZB, now_ms, on, release_nzb,
    repair::{Owner, Source, capture},
};

/// Pending (queued, running and deferred) jobs, checks and repairs together. A check
/// that finds damage hands its slot to the repair it queues.
pub const QUEUE_CAPACITY: i64 = 50;

/// [`Job::outcome`] of an unavailable check that found missing or corrupt articles.
pub const DAMAGED: i16 = 1;
/// [`Job::outcome`] of an unavailable job that used every attempt.
pub const EXHAUSTED: i16 = 2;

/// 0 queued, 1 running, 2 verified, 3 repaired, 4 deferred, 5 unavailable, 6 cancelled.
#[derive(Debug, sqlx::FromRow)]
pub struct Job {
    pub id: Uuid,
    pub nzb_blob: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub meta_blob: Option<Uuid>,
    pub meta_generation: Option<i64>,
    pub generation: i64,
    pub claim_generation: i64,
    pub verify_only: bool,
    pub state: i16,
    pub attempts: i32,
    pub reason: String,
    pub transferred_bytes: i64,
    pub stored_bytes: i64,
    pub updated_at: i64,
    pub duration_ms: i64,
    pub verified_bytes: i64,
    pub started_at: Option<i64>,
    pub next_at: i64,
    pub scan_at: Option<i64>,
    pub repair_on_failure: bool,
    pub checked_articles: i64,
    pub total_articles: i64,
    pub completed_requests: i64,
    pub missing_requests: i64,
    /// 0, [`DAMAGED`] or [`EXHAUSTED`]; never derived from `reason`.
    pub outcome: i16,
    #[sqlx(default)]
    pub file_path: Option<String>,
}

/// Captured from a claimed job, never reconstructed from its current database row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claim {
    pub(crate) id: Uuid,
    pub(crate) generation: i64,
}

/// A repair's successful result, saved by the transaction that publishes its work. The
/// settled job then proves that publication, even when the COMMIT reply is lost.
#[derive(Clone, Copy, Debug)]
pub struct Settlement {
    pub claim: Claim,
    pub reason: &'static str,
    pub verified: i64,
    pub transferred: i64,
    /// Includes the articles in this publication.
    pub stored: i64,
    pub completed_requests: i64,
    pub missing_requests: i64,
}

impl Job {
    /// Queued, running or deferred: the job has not reached a result yet.
    pub const fn pending(&self) -> bool {
        matches!(self.state, 0 | 1 | 4)
    }

    pub const fn claim(&self) -> Claim {
        Claim {
            id: self.id,
            generation: self.claim_generation,
        }
    }
}

macro_rules! columns {
    () => { "id, nzb_blob, item_id, meta_blob, meta_generation, generation, claim_generation, verify_only, state, attempts, reason, transferred_bytes, stored_bytes, updated_at, duration_ms, verified_bytes, started_at, next_at, scan_at, repair_on_failure, checked_articles, total_articles, completed_requests, missing_requests, outcome" };
}

macro_rules! stale_coverage {
    () => { "verify_only = FALSE AND state IN (2, 3) AND (EXISTS (SELECT i.id, i.meta_blob, m.generation FROM items i JOIN blobs m ON m.id = i.meta_blob WHERE i.nzb_blob = repair_jobs.nzb_blob AND i.kind <> 1 EXCEPT SELECT c.item_id, c.meta_blob, c.generation FROM repair_coverage c WHERE c.job_id = repair_jobs.id) OR EXISTS (SELECT c.item_id, c.meta_blob, c.generation FROM repair_coverage c WHERE c.job_id = repair_jobs.id EXCEPT SELECT i.id, i.meta_blob, m.generation FROM items i JOIN blobs m ON m.id = i.meta_blob WHERE i.nzb_blob = repair_jobs.nzb_blob AND i.kind <> 1))" };
}

/// Ends the wait of every import parked on repair `$job` of NZB `$nzb` in `$tx`, which
/// just settled or cancelled the job. Imports wait only on repairs, so an availability
/// check wakes none. Evaluates to the number of imports woken.
/// PostgreSQL callers run READ COMMITTED and have already locked the repair row, which
/// waited for any park still holding its share lock, so the update reads what the park
/// wrote. With `$lock`, the queue rows are locked in ID order first, as bulk queue writes
/// lock them, so a wake that touches several imports cannot deadlock with them.
macro_rules! wake_imports {
    ($lock:expr, $tx:ident, $nzb:expr, $job:expr) => {{
        if $lock {
            sqlx::query("SELECT id FROM queue WHERE nzb_blob = $1 ORDER BY id FOR UPDATE")
                .bind($nzb)
                .execute(&mut *$tx)
                .await?;
        }
        sqlx::query(
            "UPDATE queue SET retry_at = NULL, waiting_par2_job = NULL \
             WHERE nzb_blob = $1 AND waiting_par2_job = $2",
        )
        .bind($nzb)
        .bind($job)
        .execute(&mut *$tx)
        .await?
        .rows_affected()
    }};
}

pub(crate) use wake_imports;

/// Ends claim `$job` after `$tx` saved its result. A success whose files changed since the
/// claim is deferred with its attempt refunded, and imports keep waiting. Any other result
/// is final. Evaluates to the number of imports woken; `$lock` is for `wake_imports!`.
macro_rules! close_claim {
    ($db:expr, $lock:expr, $tx:ident, $nzb:expr, $job:expr, $success:expr, $now:expr) => {{
        let stale = $success
            && sqlx::query($crate::repair_jobs::DEFER_STALE)
                .bind($job)
                .bind($now)
                .execute(&mut *$tx)
                .await?
                .rows_affected()
                != 0;
        if stale {
            0
        } else {
            let woken = $crate::repair_jobs::wake_imports!($lock, $tx, $nzb, $job);
            $crate::release_nzb!($db, $tx, $nzb);
            woken
        }
    }};
}
pub(crate) use close_claim;

pub(crate) const DEFER_STALE: &str = concat!(
    "UPDATE repair_jobs SET state = 4, next_at = $2, \
     reason = 'File metadata changed during verification', attempts = attempts - 1 \
     WHERE id = $1 AND ",
    stale_coverage!()
);

/// Makes every file of NZB `$1` due for a check at `$2`.
pub(crate) const WAKE_ITEMS: &str = "UPDATE items SET next_health_check = $2, \
     repair_request = repair_request + CASE WHEN health_state IN (0, 1, 2, 3, 6) \
     THEN 1 ELSE 0 END WHERE nzb_blob = $1 AND kind <> 1";

/// Runs first in a PostgreSQL transaction that wakes imports; see `wake_imports!`.
const READ_COMMITTED: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";

/// The accepted check and the metadata generation it left on disk.
#[derive(Clone, Copy, Debug)]
pub struct DegradedCheck {
    pub started: i64,
    pub repair_request: i64,
    pub metadata: (BlobId, i64),
}

const RETRY: &str = "UPDATE repair_jobs SET state = 0, claim_generation = claim_generation + 1, attempts = 0, outcome = 0, reason = '', next_at = $2, updated_at = $2, verified_bytes = 0, duration_ms = 0, transferred_bytes = 0, stored_bytes = 0, started_at = NULL, scan_at = NULL, repair_on_failure = FALSE, checked_articles = 0, total_articles = 0, completed_requests = 0, missing_requests = 0 WHERE id = $1 AND claim_generation = $3 AND state IN (2, 3)";

impl Db {
    pub async fn update_par2_requests(
        &self,
        claim: Claim,
        completed: i64,
        missing: i64,
    ) -> Result<(), Error> {
        if missing < 0 || completed < missing {
            return Err(Error::RepairBounds("request progress"));
        }
        on!(self, pool => sqlx::query("UPDATE repair_jobs SET completed_requests = $2, missing_requests = $3 WHERE id = $1 AND claim_generation = $4 AND (state = 1 OR (state = 6 AND started_at IS NOT NULL))")
            .bind(claim.id).bind(completed).bind(missing).bind(claim.generation).execute(pool).await?.rows_affected());
        Ok(())
    }

    /// Defer the job and refund its claimed attempt in one statement.
    #[allow(clippy::too_many_arguments)] // Persist both byte counters and the actual stop and retry times.
    pub async fn yield_par2(
        &self,
        claim: Claim,
        claimed_attempt: i32,
        reason: &str,
        transferred: i64,
        stored: i64,
        now: i64,
        retry_at: i64,
    ) -> Result<(), Error> {
        self.settle_par2(
            claim,
            4,
            reason,
            transferred,
            stored,
            now,
            Some(retry_at),
            0,
            claimed_attempt,
        )
        .await
    }

    /// Release the availability slot and queue its repair in the same commit, even at capacity.
    pub async fn escalate_par2(&self, claim: Claim, now: i64) -> Result<bool, Error> {
        let _serial = self.searches.lock().await;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if matches!(self.pool, Pool::Postgres(_)) {
                sqlx::query("SELECT id FROM items WHERE id = (SELECT item_id FROM repair_jobs WHERE id = $1) FOR UPDATE")
                    .bind(claim.id).execute(&mut *tx).await?;
                sqlx::query("SELECT id FROM blobs WHERE id = (SELECT nzb_blob FROM repair_jobs WHERE id = $1) FOR UPDATE")
                    .bind(claim.id).execute(&mut *tx).await?;
            }
            let source: Option<(Uuid, i64, Option<i64>)> = sqlx::query_as(
                "UPDATE repair_jobs SET state = 5, outcome = 1, reason = 'Missing or corrupt articles found; PAR2 repair queued separately.', updated_at = $2, duration_ms = duration_ms + CASE WHEN started_at IS NULL OR started_at > $2 THEN 0 ELSE $2 - started_at END, started_at = NULL WHERE id = $1 AND claim_generation = $3 AND state = 1 AND verify_only = TRUE AND EXISTS (SELECT 1 FROM blobs b WHERE b.id = repair_jobs.nzb_blob AND b.generation = repair_jobs.generation) AND EXISTS (SELECT 1 FROM items i JOIN blobs m ON m.id = i.meta_blob WHERE i.id = repair_jobs.item_id AND i.nzb_blob = repair_jobs.nzb_blob AND m.id = repair_jobs.meta_blob AND m.generation = repair_jobs.meta_generation) RETURNING nzb_blob, generation, scan_at")
                .bind(claim.id).bind(now).bind(claim.generation).fetch_optional(&mut *tx).await?;
            let Some((nzb, generation, scan_at)) = source else {
                // Release the write lock before another claim can use a pooled connection.
                tx.rollback().await?;
                return Ok(false);
            };
            let existing: Option<Uuid> = sqlx::query_scalar("SELECT id FROM repair_jobs WHERE nzb_blob = $1 AND generation = $2 AND verify_only = FALSE")
                .bind(nzb).bind(generation).fetch_optional(&mut *tx).await?;
            if let Some(existing) = existing {
                sqlx::query("UPDATE repair_jobs SET state = 0, claim_generation = claim_generation + 1, attempts = 0, outcome = 0, reason = '', next_at = $2, updated_at = $2, started_at = NULL, duration_ms = 0, transferred_bytes = 0, stored_bytes = 0, verified_bytes = 0, completed_requests = 0, missing_requests = 0, scan_at = $3 WHERE id = $1 AND state IN (2, 3, 5, 6)")
                    .bind(existing).bind(now).bind(scan_at).execute(&mut *tx).await?;
            } else {
                sqlx::query("INSERT INTO repair_jobs (id, nzb_blob, generation, verify_only, next_at, updated_at, scan_at) VALUES ($1, $2, $3, FALSE, $4, $4, $5)")
                    .bind(Uuid::new_v4()).bind(nzb).bind(generation).bind(now).bind(scan_at).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    pub async fn update_availability_progress(
        &self,
        claim: Claim,
        checked: i64,
        total: i64,
    ) -> Result<(), Error> {
        if checked < 0 || total < checked {
            return Err(Error::RepairBounds("article progress"));
        }
        on!(self, pool => sqlx::query("UPDATE repair_jobs SET checked_articles = $2, total_articles = $3 WHERE id = $1 AND claim_generation = $4 AND (state = 1 OR (state = 6 AND started_at IS NOT NULL))")
            .bind(claim.id).bind(checked).bind(total).bind(claim.generation).execute(pool).await?.rows_affected());
        Ok(())
    }

    /// Independent availability/repair lanes; every fourth claim can prefer scan work.
    pub async fn claim_par2_lane(
        &self,
        now: i64,
        verify: bool,
        prefer_scan: bool,
    ) -> Result<Option<Job>, Error> {
        self.claim_lane(now, Some(verify), prefer_scan).await
    }

    async fn claim_lane(
        &self,
        now: i64,
        lane: Option<bool>,
        prefer_scan: bool,
    ) -> Result<Option<Job>, Error> {
        Ok(on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let job: Option<Job> = sqlx::query_as(concat!(
            "UPDATE repair_jobs SET state = 1, claim_generation = claim_generation + 1, attempts = attempts + 1, updated_at = $1, started_at = $1 WHERE id = ",
            "(SELECT id FROM repair_jobs WHERE state IN (0, 4) AND next_at <= $1 AND (verify_only = $2 OR $4) ",
            "ORDER BY CASE WHEN $4 OR (scan_at IS NOT NULL) = $3 THEN 0 ELSE 1 END, next_at, id LIMIT 1) ",
            "AND state IN (0, 4) AND next_at <= $1 RETURNING ", columns!()))
            .bind(now).bind(lane.unwrap_or(false)).bind(prefer_scan).bind(lane.is_none()).fetch_optional(&mut *tx).await?;
            if let Some(job) = &job && !job.verify_only {
                sqlx::query("DELETE FROM repair_coverage WHERE job_id = $1").bind(job.id).execute(&mut *tx).await?;
                sqlx::query("INSERT INTO repair_coverage(job_id, item_id, meta_blob, generation) SELECT $1, i.id, i.meta_blob, m.generation FROM items i JOIN blobs m ON m.id = i.meta_blob WHERE i.nzb_blob = $2 AND i.kind <> 1")
                    .bind(job.id).bind(job.nzb_blob).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            job
        }))
    }

    pub async fn advance_par2_coverage(
        &self,
        claim: Claim,
        source: &crate::repair::Source,
    ) -> Result<(), Error> {
        let (Owner::Item(item), Some((meta, generation))) = (source.owner, source.metadata) else {
            return Ok(());
        };
        on!(self, pool => sqlx::query("UPDATE repair_coverage SET generation = generation + 1 WHERE job_id = $1 AND item_id = $2 AND meta_blob = $3 AND generation = $4 AND EXISTS (SELECT 1 FROM repair_jobs WHERE id = $1 AND claim_generation = $5 AND state = 1)")
            .bind(claim.id).bind(item.0).bind(meta.0).bind(generation).bind(claim.generation).execute(pool).await?.rows_affected());
        Ok(())
    }

    /// Tag only a new request or an explicit scan retry; pending manual work keeps its priority.
    pub async fn request_par2_scan(
        &self,
        item: ItemId,
        now: i64,
        scan_at: i64,
        repair: bool,
    ) -> Result<Option<Uuid>, Error> {
        self.request_verification(item, now, Some(scan_at), repair)
            .await
    }

    /// All pending work, followed by the twenty most recent results.
    pub async fn par2_jobs(&self) -> Result<Vec<Job>, Error> {
        self.par2_jobs_with_refresh(&[]).await
    }

    pub async fn par2_jobs_with_refresh(&self, refreshing: &[BlobId]) -> Result<Vec<Job>, Error> {
        Ok(on!(self, pool => {
            let mut sql = sqlx::QueryBuilder::new(
                "WITH pending AS (SELECT id FROM repair_jobs WHERE state IN (0, 1, 4)"
            );
            if !refreshing.is_empty() {
                sql.push(" OR (verify_only = FALSE AND nzb_blob IN (");
                let mut ids = sql.separated(", ");
                for id in refreshing {
                    ids.push_bind(id.0);
                }
                sql.push("))");
            }
            sql.push(concat!(") SELECT ", columns!(),
                ", (SELECT path FROM items WHERE id = repair_jobs.item_id OR (repair_jobs.item_id IS NULL AND nzb_blob = repair_jobs.nzb_blob AND kind <> 1) ORDER BY id LIMIT 1) AS file_path FROM repair_jobs ",
                "WHERE id IN (SELECT id FROM pending) OR id IN (SELECT id FROM repair_jobs WHERE id NOT IN (SELECT id FROM pending) ORDER BY updated_at DESC, id LIMIT 20) ",
                "ORDER BY CASE WHEN state = 1 THEN 0 WHEN id IN (SELECT id FROM pending) THEN 1 ELSE 2 END, updated_at DESC, id"));
            sql.build_query_as().fetch_all(pool).await?
        }))
    }

    pub async fn par2_counts(&self) -> Result<Vec<(i16, i64, i64, i64)>, Error> {
        Ok(
            on!(self, pool => sqlx::query_as("SELECT state, COUNT(*), SUM(CASE WHEN verify_only = TRUE THEN 1 ELSE 0 END), SUM(CASE WHEN state = 5 AND outcome = 1 THEN 1 ELSE 0 END) FROM repair_jobs GROUP BY state ORDER BY state")
            .fetch_all(pool).await?),
        )
    }

    /// Latest terminal repair results updated within the inclusive window; excludes checks.
    /// Retrying a job replaces its previous result rather than adding an event.
    pub async fn par2_history(
        &self,
        since: i64,
        until: i64,
    ) -> Result<(i64, i64, i64, i64), Error> {
        Ok(
            on!(self, pool => sqlx::query_as("SELECT COALESCE(SUM(CASE WHEN state = 2 THEN 1 ELSE 0 END), 0), COALESCE(SUM(CASE WHEN state = 3 THEN 1 ELSE 0 END), 0), COALESCE(SUM(CASE WHEN state = 5 THEN 1 ELSE 0 END), 0), COALESCE(SUM(CASE WHEN state = 6 THEN 1 ELSE 0 END), 0) FROM repair_jobs WHERE verify_only = FALSE AND state IN (2, 3, 5, 6) AND updated_at >= $1 AND updated_at <= $2")
            .bind(since).bind(until).fetch_one(pool).await?),
        )
    }

    /// Persist live byte counters without overwriting a cancellation or completed result.
    /// `reason` stays: it explains the last deferral until the attempt settles.
    pub async fn update_par2_progress(
        &self,
        claim: Claim,
        transferred: i64,
        stored: i64,
        now: i64,
    ) -> Result<(), Error> {
        if transferred < 0 || stored < 0 {
            return Err(Error::RepairBounds("job progress"));
        }
        on!(self, pool => sqlx::query("UPDATE repair_jobs SET transferred_bytes = $2, stored_bytes = $3, updated_at = $4 WHERE id = $1 AND claim_generation = $5 AND state = 1")
            .bind(claim.id).bind(transferred).bind(stored).bind(now).bind(claim.generation).execute(pool).await?.rows_affected());
        Ok(())
    }

    pub async fn par2_scan_total(&self, boundary: ItemId, before: i64) -> Result<i64, Error> {
        Ok(
            on!(self, pool => sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE kind <> 1 AND meta_blob IS NOT NULL AND id <= $1 AND created_at <= $2")
            .bind(boundary.0).bind(before).fetch_one(pool).await?),
        )
    }

    pub async fn set_par2_verified(&self, claim: Claim, bytes: i64) -> Result<(), Error> {
        if bytes < 0 {
            return Err(Error::RepairBounds("verified byte count"));
        }
        on!(self, pool => sqlx::query("UPDATE repair_jobs SET verified_bytes = $2 WHERE id = $1 AND claim_generation = $3 AND (state = 1 OR (state = 6 AND started_at IS NOT NULL))")
            .bind(claim.id).bind(bytes).bind(claim.generation).execute(pool).await?.rows_affected());
        Ok(())
    }
    pub async fn advance_par2_scan(&self, old: &str, new: &str) -> Result<bool, Error> {
        Ok(
            on!(self, pool => sqlx::query("UPDATE config SET value = $2 WHERE key = 'par2.scan' AND value = $1")
            .bind(old).bind(new).execute(pool).await?.rows_affected())
                > 0,
        )
    }

    pub async fn par2_is_verification(&self, id: Uuid) -> Result<bool, Error> {
        Ok(
            on!(self, pool => sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM repair_jobs WHERE id = $1 AND verify_only = TRUE)")
            .bind(id).fetch_one(pool).await?),
        )
    }

    pub async fn cancel_par2(&self, id: Uuid, now: i64) -> Result<(), Error> {
        self.cancel_unpublished_par2(id, now, None).await
    }

    pub async fn cancel_unpublished_par2(
        &self,
        id: Uuid,
        now: i64,
        published: Option<Claim>,
    ) -> Result<(), Error> {
        let protected = published
            .filter(|claim| claim.id == id)
            .map_or(-1, |claim| claim.generation);
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let woken = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(READ_COMMITTED).execute(&mut *tx).await?;
            }
            let source: Option<Option<Uuid>> = sqlx::query_scalar("UPDATE repair_jobs SET state = 6, reason = 'cancelled', updated_at = $2 WHERE id = $1 AND state IN (0, 1, 4) AND (state <> 1 OR claim_generation <> $3) RETURNING nzb_blob")
                .bind(id).bind(now).bind(protected).fetch_optional(&mut *tx).await?;
            let mut woken = 0;
            if let Some(Some(source)) = source {
                // A cancelled repair ends the wait now, even before its worker stops.
                woken = wake_imports!(postgres, tx, source, id);
                release_nzb!(self, tx, source);
            }
            tx.commit().await?;
            woken
        });
        if woken > 0 {
            self.notify(crate::Change::Queue);
        }
        Ok(())
    }

    /// A restart after a cancel requeues the job under a new claim, so this claim stays stopped.
    pub async fn par2_cancelled(&self, claim: Claim) -> Result<bool, Error> {
        let row: Option<(i16, i64)> = on!(self, pool => sqlx::query_as("SELECT state, claim_generation FROM repair_jobs WHERE id = $1")
            .bind(claim.id).fetch_optional(pool).await?);
        Ok(row.is_none_or(|(state, generation)| state == 6 || generation != claim.generation))
    }
    pub async fn par2_scan_boundary(&self) -> Result<Option<ItemId>, Error> {
        let id: Option<Uuid> = on!(self, pool => sqlx::query_scalar("SELECT id FROM items WHERE kind <> 1 AND meta_blob IS NOT NULL ORDER BY id DESC LIMIT 1")
            .fetch_optional(pool).await?);
        Ok(id.map(ItemId))
    }

    pub async fn par2_scan_page(
        &self,
        after: Option<ItemId>,
        boundary: ItemId,
        before: i64,
    ) -> Result<Vec<ItemId>, Error> {
        let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar("SELECT id FROM items WHERE kind <> 1 AND meta_blob IS NOT NULL AND (id > $1 OR $1 IS NULL) AND id <= $2 AND created_at <= $3 ORDER BY id LIMIT 16")
            .bind(after.map(|id| id.0)).bind(boundary.0).bind(before).fetch_all(pool).await?);
        Ok(ids.into_iter().map(ItemId).collect())
    }

    /// Optional collection yields to running work and work ready for admission.
    /// A deferred job waiting for the next retry does not block the whole window.
    pub async fn par2_due(&self, now: i64) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM repair_jobs WHERE state = 1 OR (state IN (0, 4) AND next_at <= $1))"
        ).bind(now).fetch_one(pool).await?))
    }

    pub async fn par2_pending(&self) -> Result<i64, Error> {
        Ok(
            on!(self, pool => sqlx::query_scalar("SELECT COUNT(*) FROM repair_jobs WHERE state IN (0, 1, 4)").fetch_one(pool).await?),
        )
    }
    /// Explicit retries may rerun a completed request; automatic requests stay idempotent.
    pub async fn restart_par2(&self, id: Uuid, now: i64) -> Result<(), Error> {
        self.restart_par2_scan(id, now, None, false).await
    }

    pub async fn restart_par2_scan(
        &self,
        id: Uuid,
        now: i64,
        scan_at: Option<i64>,
        repair: bool,
    ) -> Result<(), Error> {
        let _serial = self.searches.lock().await;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let state: Option<i16> = sqlx::query_scalar("SELECT state FROM repair_jobs WHERE id = $1")
                .bind(id).fetch_optional(&mut *tx).await?;
            if scan_at.is_none() && state.is_some_and(|state| matches!(state, 0 | 4)) {
                sqlx::query("UPDATE repair_jobs SET scan_at = NULL, next_at = $2, claim_generation = claim_generation + 1 WHERE id = $1 AND state IN (0, 4)")
                    .bind(id).bind(now).execute(&mut *tx).await?;
                tx.commit().await?;
                return Ok(());
            }
            if !state.is_some_and(|s| matches!(s, 2 | 3 | 5 | 6)) { tx.rollback().await?; return Ok(()) }
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repair_jobs WHERE state IN (0, 1, 4)")
                .fetch_one(&mut *tx).await?;
            if count >= QUEUE_CAPACITY { let _ = tx.rollback().await; return Err(Error::RepairQueueFull); }
            sqlx::query("UPDATE repair_jobs SET state = 0, claim_generation = claim_generation + 1, attempts = 0, outcome = 0, reason = '', next_at = $2, updated_at = $2, verified_bytes = 0, duration_ms = 0, transferred_bytes = 0, stored_bytes = 0, started_at = NULL, scan_at = $3, repair_on_failure = $4, checked_articles = 0, total_articles = 0, completed_requests = 0, missing_requests = 0 WHERE id = $1 AND state IN (2, 3, 5, 6)")
                .bind(id).bind(now).bind(scan_at).bind(repair).execute(&mut *tx).await?;
            tx.commit().await?;
            Ok(())
        })
    }
    /// Queues a verified or repaired job again only while it still holds the result
    /// `claim` observed; `false` when the job moved on since.
    pub async fn retry_par2(&self, claim: Claim, now: i64) -> Result<bool, Error> {
        let _serial = self.searches.lock().await;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repair_jobs WHERE state IN (0, 1, 4)")
                .fetch_one(&mut *tx).await?;
            if count >= QUEUE_CAPACITY { let _ = tx.rollback().await; return Err(Error::RepairQueueFull); }
            let retried = sqlx::query(RETRY)
                .bind(claim.id).bind(now).bind(claim.generation).execute(&mut *tx).await?.rows_affected() == 1;
            tx.commit().await?;
            if retried {
                self.notify(crate::Change::Health);
            }
            Ok(retried)
        })
    }

    /// Recheck availability after a repair that had nothing to publish; a claimed
    /// publication does this itself. Imports waiting for the repair wake when its result
    /// is saved, not here.
    pub async fn wake_par2(&self, nzb: BlobId, now: i64) -> Result<(), Error> {
        on!(self, pool => sqlx::query(WAKE_ITEMS)
            .bind(nzb.0).bind(now).execute(pool).await?.rows_affected());
        Ok(())
    }
    /// Acknowledgement follows COMMIT. Repeated requests share completed results too.
    pub async fn request_par2(
        &self,
        owner: Owner,
        verify: bool,
        now: i64,
    ) -> Result<Option<Uuid>, Error> {
        if verify {
            let Owner::Item(item) = owner else {
                return Ok(None);
            };
            return self.request_verification(item, now, None, false).await;
        }
        self.queue_repair(owner, now, None).await
    }

    /// A degraded check can queue or retry a repair only while its verdict is current.
    pub async fn queue_repair(
        &self,
        owner: Owner,
        now: i64,
        check: Option<DegradedCheck>,
    ) -> Result<Option<Uuid>, Error> {
        let verify = false;
        let _serial = self.searches.lock().await;
        let postgres = matches!(self.pool, Pool::Postgres(_));
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                // Owner first, then blobs in ID order, as publication and deletion lock them.
                let (lock, id) = match owner {
                    Owner::Item(id) => ("SELECT 1 FROM items WHERE id = $1 FOR UPDATE", id.0),
                    Owner::Queue(id) => ("SELECT 1 FROM queue WHERE id = $1 FOR UPDATE", id.0),
                };
                sqlx::query(lock).bind(id).execute(&mut *tx).await?;
                if let Some(source) = capture!(&mut *tx, owner) {
                    sqlx::query("SELECT id FROM blobs WHERE id = $1 OR id = $2 ORDER BY id FOR UPDATE")
                        .bind(source.nzb.0).bind(source.metadata.map(|(id, _)| id.0))
                        .execute(&mut *tx).await?;
                }
            }
            let Some(source) = capture!(&mut *tx, owner) else {
                tx.rollback().await?;
                return Ok(None);
            };
            // The owner and both blobs are locked through the enqueue.
            if let Some(check) = check {
                let Owner::Item(item) = owner else {
                    tx.rollback().await?;
                    return Ok(None);
                };
                let revision: i64 = sqlx::query_scalar("SELECT repair_request FROM items WHERE id = $1")
                    .bind(item.0).fetch_one(&mut *tx).await?;
                if revision != check.repair_request || source.metadata != Some(check.metadata) {
                    tx.rollback().await?;
                    return Ok(None);
                }
            }
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repair_jobs WHERE state IN (0, 1, 4)")
                .fetch_one(&mut *tx).await?;
            let existing: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM repair_jobs WHERE nzb_blob = $1 AND generation = $2 AND verify_only = $3")
                .bind(source.nzb().0).bind(source.generation()).bind(verify).fetch_optional(&mut *tx).await?;
            if let Some(id) = existing {
                let retry: Option<i64> = sqlx::query_scalar(concat!(
                    "SELECT claim_generation FROM repair_jobs WHERE id = $1 AND (",
                    stale_coverage!(), " OR (state IN (2, 3) AND updated_at < $2))"))
                    .bind(id).bind(check.map(|c| c.started)).fetch_optional(&mut *tx).await?;
                let Some(generation) = retry else { tx.rollback().await?; return Ok(Some(id)); };
                if count >= QUEUE_CAPACITY { let _ = tx.rollback().await; return Err(Error::RepairQueueFull); }
                sqlx::query(RETRY).bind(id).bind(now).bind(generation).execute(&mut *tx).await?;
                tx.commit().await?;
                self.notify(crate::Change::Health);
                return Ok(Some(id));
            }
            if count >= QUEUE_CAPACITY { let _ = tx.rollback().await; return Err(Error::RepairQueueFull); }
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO repair_jobs (id, nzb_blob, generation, verify_only, next_at, updated_at) VALUES ($1, $2, $3, $4, $5, $5)")
                .bind(id).bind(source.nzb().0).bind(source.generation()).bind(verify).bind(now)
                .execute(&mut *tx).await?;
            tx.commit().await?;
            self.notify(crate::Change::Health);
            Ok(Some(id))
        })
    }

    pub async fn claim_par2(&self, now: i64) -> Result<Option<Job>, Error> {
        self.claim_lane(now, None, false).await
    }

    /// Settles claims the last process left open. Call only at application startup, before
    /// anything can claim or read jobs. Only an open claim has `started_at`, so running it
    /// again changes nothing.
    ///
    /// An interrupted job is due now, without the attempt it spent. A cancelled one stays
    /// cancelled. Both keep their counters. Earlier versions deferred interrupted jobs (4)
    /// with the claim still open. Work counts up to the last saved update, except that a
    /// cancel may have set that time long after the work stopped, so it adds none.
    pub async fn resume_par2(&self, now: i64) -> Result<(), Error> {
        on!(self, pool => sqlx::query(
            "UPDATE repair_jobs SET state = CASE WHEN state = 6 THEN 6 ELSE 4 END, \
             claim_generation = claim_generation + 1, \
             attempts = CASE WHEN state <> 6 AND attempts > 0 THEN attempts - 1 ELSE attempts END, \
             next_at = CASE WHEN state = 6 THEN next_at ELSE $1 END, \
             reason = CASE WHEN state = 6 THEN reason ELSE 'Interrupted when infinidysk stopped.' END, \
             duration_ms = duration_ms + CASE WHEN state = 6 OR started_at IS NULL OR started_at > updated_at THEN 0 ELSE updated_at - started_at END, \
             started_at = NULL \
             WHERE state = 1 OR (state IN (4, 6) AND started_at IS NOT NULL)")
            .bind(now).execute(pool).await?.rows_affected());
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // One persisted result, including its measured byte counters.
    pub async fn finish_par2(
        &self,
        claim: Claim,
        state: i16,
        reason: &str,
        transferred: i64,
        stored: i64,
        now: i64,
        retry: Option<i64>,
        outcome: i16,
    ) -> Result<(), Error> {
        self.settle_par2(
            claim,
            state,
            reason,
            transferred,
            stored,
            now,
            retry,
            outcome,
            -1,
        )
        .await
    }

    /// `refund` is the claimed attempt to return; -1, which no job has, returns none.
    #[allow(clippy::too_many_arguments)] // One persisted result, including its measured byte counters.
    async fn settle_par2(
        &self,
        claim: Claim,
        state: i16,
        reason: &str,
        transferred: i64,
        stored: i64,
        now: i64,
        retry: Option<i64>,
        outcome: i16,
        refund: i32,
    ) -> Result<(), Error> {
        if !(2..=6).contains(&state)
            || (state == 4) != retry.is_some()
            || !(0..=EXHAUSTED).contains(&outcome)
            || (outcome != 0 && state != 5)
            || transferred < 0
            || stored < 0
        {
            return Err(Error::RepairBounds("job result"));
        }
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let woken = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(READ_COMMITTED).execute(&mut *tx).await?;
            }
            let result: Option<(i16, Option<Uuid>)> = sqlx::query_as("UPDATE repair_jobs SET attempts = CASE WHEN state = 1 AND attempts = $10 AND attempts > 0 THEN attempts - 1 ELSE attempts END, state = CASE WHEN state = 6 THEN 6 ELSE $2 END, reason = CASE WHEN state = 6 THEN reason ELSE $3 END, outcome = CASE WHEN state = 6 THEN outcome ELSE $9 END, transferred_bytes = $4, stored_bytes = $5, updated_at = $6, next_at = $7, duration_ms = duration_ms + CASE WHEN started_at IS NULL OR started_at > $6 THEN 0 ELSE $6 - started_at END, started_at = NULL WHERE id = $1 AND claim_generation = $8 AND (state = 1 OR (state = 6 AND started_at IS NOT NULL)) RETURNING state, nzb_blob")
                .bind(claim.id).bind(state).bind(reason).bind(transferred).bind(stored).bind(now).bind(retry.unwrap_or(now))
                .bind(claim.generation).bind(outcome).bind(refund).fetch_optional(&mut *tx).await?;
            let mut woken = 0;
            if let Some((state, Some(source))) = result && state != 4 {
                woken = close_claim!(self, postgres, tx, source, claim.id, matches!(state, 2 | 3), now);
            }
            tx.commit().await?;
            woken
        });
        self.notify(crate::Change::Health);
        if woken > 0 {
            self.notify(crate::Change::Queue);
        }
        Ok(())
    }

    pub async fn par2_result(&self, owner: Owner, verify: bool) -> Result<Option<Job>, Error> {
        if verify {
            let Owner::Item(item) = owner else {
                return Ok(None);
            };
            return Ok(
                on!(self, pool => sqlx::query_as(concat!("SELECT ", columns!(),
                " FROM repair_jobs WHERE id IN (SELECT j.id FROM repair_jobs j JOIN items i ON i.id = j.item_id ",
                "JOIN blobs m ON m.id = i.meta_blob LEFT JOIN blobs b ON b.id = i.nzb_blob ",
                "WHERE i.id = $1 AND j.verify_only = TRUE AND j.meta_blob = m.id AND j.meta_generation = m.generation ",
                "AND j.generation = COALESCE(b.generation, 0) AND (j.nzb_blob = i.nzb_blob OR (j.nzb_blob IS NULL AND i.nzb_blob IS NULL)))"))
                .bind(item.0).fetch_optional(pool).await?),
            );
        }
        let Some(source) = self.repair_source(owner).await? else {
            return Ok(None);
        };
        Ok(
            on!(self, pool => sqlx::query_as(concat!("SELECT ", columns!(),
            " FROM repair_jobs WHERE nzb_blob = $1 AND generation = $2 AND verify_only = $3 AND NOT (", stale_coverage!(), ")"))
            .bind(source.nzb().0).bind(source.generation()).bind(verify).fetch_optional(pool).await?),
        )
    }

    pub async fn par2_owner(&self, nzb: BlobId) -> Result<Option<Owner>, Error> {
        let item: Option<Uuid> = on!(self, pool => sqlx::query_scalar("SELECT id FROM items WHERE nzb_blob = $1 AND kind <> 1 AND meta_blob IS NOT NULL ORDER BY id LIMIT 1")
            .bind(nzb.0).fetch_optional(pool).await?);
        if let Some(id) = item {
            return Ok(Some(Owner::Item(ItemId(id))));
        }
        let job: Option<Uuid> = on!(self, pool => sqlx::query_scalar("SELECT id FROM queue WHERE nzb_blob = $1 ORDER BY id LIMIT 1")
            .bind(nzb.0).fetch_optional(pool).await?);
        Ok(job.map(|id| Owner::Queue(JobId(id))))
    }

    /// Every file of `nzb` with stored metadata: one NZB-wide repair must cover them all.
    pub async fn par2_files(
        &self,
        source: &Source,
        claim: Claim,
    ) -> Result<Vec<(ItemId, BlobId, Option<Source>)>, Error> {
        // Verify late arrivals too, but never write a layout outside the claim.
        // Settlement will retry when the set of files has changed.
        let rows: Vec<(Uuid, Uuid, Option<i64>)> = on!(self, pool => sqlx::query_as(
            "SELECT i.id, i.meta_blob, c.generation FROM items i LEFT JOIN repair_coverage c \
             ON c.job_id = $2 AND c.item_id = i.id AND c.meta_blob = i.meta_blob \
             WHERE i.nzb_blob = $1 AND i.kind <> 1 AND i.meta_blob IS NOT NULL ORDER BY i.id")
            .bind(source.nzb.0).bind(claim.id).fetch_all(pool).await?);
        Ok(rows
            .into_iter()
            .map(|(id, meta, generation)| {
                let item = ItemId(id);
                let meta = BlobId(meta);
                let captured = generation.map(|version| Source {
                    owner: Owner::Item(item),
                    metadata: Some((meta, version)),
                    ..source.clone()
                });
                (item, meta, captured)
            })
            .collect())
    }

    async fn request_verification(
        &self,
        item: ItemId,
        now: i64,
        scan_at: Option<i64>,
        repair: bool,
    ) -> Result<Option<Uuid>, Error> {
        let _serial = self.searches.lock().await;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if matches!(self.pool, Pool::Postgres(_)) {
                sqlx::query("SELECT id FROM items WHERE id = $1 FOR UPDATE").bind(item.0).execute(&mut *tx).await?;
                sqlx::query("SELECT id FROM blobs WHERE id IN (SELECT meta_blob FROM items WHERE id = $1 UNION ALL SELECT nzb_blob FROM items WHERE id = $1) ORDER BY id FOR UPDATE")
                    .bind(item.0).execute(&mut *tx).await?;
            }
            let source: Option<(Uuid, i64, Option<Uuid>, Option<i64>)> = sqlx::query_as(
                "SELECT m.id, m.generation, b.id, b.generation FROM items i JOIN blobs m ON m.id = i.meta_blob LEFT JOIN blobs b ON b.id = i.nzb_blob WHERE i.id = $1 AND i.kind <> 1")
                .bind(item.0).fetch_optional(&mut *tx).await?;
            let Some((meta, meta_generation, nzb, generation)) = source else { tx.rollback().await?; return Ok(None) };
            let generation = generation.unwrap_or(0);
            let query = sqlx::query_scalar::<_, Uuid>(if nzb.is_some() {
                "SELECT id FROM repair_jobs WHERE item_id = $1 AND meta_blob = $2 AND meta_generation = $3 AND generation = $4 AND nzb_blob = $5 AND verify_only = TRUE"
            } else {
                "SELECT id FROM repair_jobs WHERE item_id = $1 AND meta_blob = $2 AND meta_generation = $3 AND generation = $4 AND nzb_blob IS NULL AND verify_only = TRUE"
            }).bind(item.0).bind(meta).bind(meta_generation).bind(generation);
            let query = if let Some(nzb) = nzb { query.bind(nzb) } else { query };
            let existing: Option<Uuid> = query.fetch_optional(&mut *tx).await?;
            if let Some(id) = existing {
                tx.rollback().await?;
                return Ok(Some(id));
            }
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repair_jobs WHERE state IN (0, 1, 4)").fetch_one(&mut *tx).await?;
            if count >= QUEUE_CAPACITY { let _ = tx.rollback().await; return Err(Error::RepairQueueFull); }
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO repair_jobs (id, nzb_blob, item_id, meta_blob, meta_generation, generation, verify_only, next_at, updated_at, scan_at, repair_on_failure) VALUES ($1, $2, $3, $4, $5, $6, TRUE, $7, $7, $8, $9)")
                .bind(id).bind(nzb).bind(item.0).bind(meta).bind(meta_generation).bind(generation).bind(now).bind(scan_at).bind(repair).execute(&mut *tx).await?;
            tx.commit().await?;
            Ok(Some(id))
        })
    }
}
