//! The download queue: adding a job with its NZB, the order jobs run in, retries and
//! pauses, and moving a finished job to history.

use std::sync::atomic::Ordering;

use infinidysk_core::{BlobId, ItemId, JobId, name::fold};
use uuid::Uuid;

use crate::{
    Change, DELETE_UNUSED_BLOB, Db, Error, FirstCheck, Handoff, HealthState, HistoryEntry, Item,
    ListingChange, Pool, RELEASE_NZB, Repair, handoffs::insert_handoff, history::insert_history,
    history::insert_history_row, insert_rows, now_ms, on, release_nzb,
};

/// A download waiting to be imported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueEntry {
    pub id: JobId,
    pub created_at: i64,
    /// The NZB's name as submitted.
    pub file_name: String,
    pub job_name: String,
    pub category: String,
    pub priority: i16,
    pub post_processing: i16,
    pub nzb_blob: BlobId,
    pub nzb_size: u64,
    pub total_bytes: u64,
    /// Held until resumed; separate from `retry_at`.
    pub paused: bool,
    /// Unix milliseconds before which the job is not retried.
    pub retry_at: Option<i64>,
    /// Attempts that ended in a transient error.
    pub attempts: u32,
    /// Attempts cancelled for making no progress.
    pub stuck_count: u32,
    /// Why the last attempt was retried.
    pub last_error: Option<String>,
    /// Hex SHA-256 of the NZB's message-ids; a submission matching it returns this job.
    pub content_hash: Option<String>,
}

#[derive(sqlx::FromRow)]
struct QueueRow {
    id: Uuid,
    created_at: i64,
    file_name: String,
    job_name: String,
    category: String,
    priority: i16,
    post_processing: i16,
    nzb_blob: Uuid,
    nzb_size: i64,
    total_bytes: i64,
    paused: bool,
    retry_at: Option<i64>,
    attempts: i32,
    stuck_count: i32,
    last_error: Option<String>,
    content_hash: Option<String>,
}

impl From<QueueRow> for QueueEntry {
    fn from(r: QueueRow) -> Self {
        Self {
            id: JobId(r.id),
            created_at: r.created_at,
            file_name: r.file_name,
            job_name: r.job_name,
            category: r.category,
            priority: r.priority,
            post_processing: r.post_processing,
            nzb_blob: BlobId(r.nzb_blob),
            nzb_size: r.nzb_size.cast_unsigned(),
            total_bytes: r.total_bytes.cast_unsigned(),
            paused: r.paused,
            retry_at: r.retry_at,
            attempts: r.attempts.try_into().unwrap_or(0),
            stuck_count: r.stuck_count.try_into().unwrap_or(0),
            last_error: r.last_error,
            content_hash: r.content_hash,
        }
    }
}

macro_rules! select_queue {
    ($filter:literal) => {
        concat!(
            "SELECT id, created_at, file_name, job_name, category, priority, post_processing, \
             nzb_blob, nzb_size, total_bytes, paused, retry_at, attempts, stuck_count, \
             last_error, content_hash FROM queue ",
            $filter
        )
    };
}

impl Db {
    /// Stored NZBs with this content hash, to reuse for an identical submission.
    pub async fn nzbs_with_content(&self, hash: &str) -> Result<Vec<BlobId>, Error> {
        let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT id FROM blobs WHERE content_hash = $1",
        )
        .bind(hash)
        .fetch_all(pool)
        .await?);
        Ok(ids.into_iter().map(BlobId).collect())
    }

    /// Queues the job with its NZB blob. A stored blob with the job's `nzb_blob` id is
    /// reused (and kept from expiring), so pass an existing id only for identical content.
    pub async fn enqueue(&self, job: &QueueEntry, nzb: &[u8]) -> Result<(), Error> {
        self.enqueue_with_unread_consent(job, nzb, false).await
    }

    /// Stores the submitter's cleanup consent in the queue transaction.
    pub async fn enqueue_with_unread_consent(
        &self,
        job: &QueueEntry,
        nzb: &[u8],
        consent: bool,
    ) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            let reused = sqlx::query("UPDATE blobs SET unreferenced_at = NULL WHERE id = $1")
                .bind(job.nzb_blob.0)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if reused == 0 {
                sqlx::query("INSERT INTO blobs (id, data, content_hash) VALUES ($1, $2, $3)")
                    .bind(job.nzb_blob.0)
                    .bind(nzb)
                    .bind(&job.content_hash)
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query(
                "INSERT INTO queue (id, created_at, sort_order, file_name, job_name, category, \
                 priority, post_processing, nzb_blob, nzb_size, total_bytes, paused, retry_at, \
                 attempts, stuck_count, last_error, content_hash, unread_consent) \
                 VALUES ($1, $2, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
            )
            .bind(job.id.0)
            .bind(job.created_at)
            .bind(&job.file_name)
            .bind(&job.job_name)
            .bind(&job.category)
            .bind(job.priority)
            .bind(job.post_processing)
            .bind(job.nzb_blob.0)
            .bind(job.nzb_size.cast_signed())
            .bind(job.total_bytes.cast_signed())
            .bind(job.paused)
            .bind(job.retry_at)
            .bind(i32::try_from(job.attempts).unwrap_or(i32::MAX))
            .bind(i32::try_from(job.stuck_count).unwrap_or(i32::MAX))
            .bind(&job.last_error)
            .bind(&job.content_hash)
            .bind(consent)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        self.listing_changed(|| ListingChange::Nzbs);
        self.notify(Change::Queue);
        Ok(())
    }

    /// Reuses a queued job only with the consent common to both submitters.
    pub async fn duplicate_submission(
        &self,
        hash: &str,
        consent: bool,
    ) -> Result<Option<JobId>, Error> {
        if consent {
            return self.job_with_content(hash).await;
        }
        let id: Option<Uuid> = on!(self, pool => sqlx::query_scalar(
            "UPDATE queue SET unread_consent = FALSE WHERE id = (SELECT id FROM queue WHERE content_hash = $1 ORDER BY sort_order, id LIMIT 1) RETURNING id",
        ).bind(hash).fetch_optional(pool).await?);
        Ok(id.map(JobId))
    }

    /// The oldest queued job with this content hash.
    pub async fn job_with_content(&self, hash: &str) -> Result<Option<JobId>, Error> {
        let id: Option<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT id FROM queue WHERE content_hash = $1 ORDER BY sort_order, id LIMIT 1",
        )
        .bind(hash)
        .fetch_optional(pool)
        .await?);
        Ok(id.map(JobId))
    }

    /// Queued jobs without a content hash, with their NZB blob.
    pub async fn unhashed_jobs(&self) -> Result<Vec<(JobId, BlobId)>, Error> {
        let rows: Vec<(Uuid, Uuid)> = on!(self, pool => sqlx::query_as(
            "SELECT id, nzb_blob FROM queue WHERE content_hash IS NULL",
        )
        .fetch_all(pool)
        .await?);
        Ok(rows
            .into_iter()
            .map(|(id, blob)| (JobId(id), BlobId(blob)))
            .collect())
    }

    pub async fn set_content_hash(&self, id: JobId, hash: &str) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("UPDATE queue SET content_hash = $2 WHERE id = $1")
                .bind(id.0)
                .bind(hash)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Up to `limit` jobs neither paused nor waiting to retry at `now` (Unix milliseconds),
    /// in processing order.
    pub async fn next_jobs(&self, now: i64, limit: usize) -> Result<Vec<QueueEntry>, Error> {
        let sql = select_queue!(
            "WHERE NOT paused AND (retry_at IS NULL OR retry_at <= $1) \
             ORDER BY priority DESC, sort_order, id LIMIT $2"
        );
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows: Vec<QueueRow> = on!(self, pool => sqlx::query_as(sql)
            .bind(now)
            .bind(limit)
            .fetch_all(pool)
            .await?);
        Ok(rows.into_iter().map(QueueEntry::from).collect())
    }

    /// Queued jobs in processing order.
    pub async fn queue(&self) -> Result<Vec<QueueEntry>, Error> {
        let sql = select_queue!("ORDER BY priority DESC, sort_order");
        let rows: Vec<QueueRow> = on!(self, pool => sqlx::query_as(sql).fetch_all(pool).await?);
        Ok(rows.into_iter().map(QueueEntry::from).collect())
    }

    /// Drops a queued job and its NZB; `false` when it was not queued.
    pub async fn remove_job(&self, id: JobId) -> Result<bool, Error> {
        let removed = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let blob: Option<Uuid> = sqlx::query_scalar("DELETE FROM queue WHERE id = $1 RETURNING nzb_blob")
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(blob) = blob {
                release_nzb!(self, tx, blob);
            }
            tx.commit().await?;
            blob.is_some()
        });
        if removed {
            self.listing_changed(|| ListingChange::Nzbs);
            self.notify(Change::Queue);
        }
        Ok(removed)
    }

    /// Counts a failed attempt and holds the job until `at` (Unix milliseconds).
    pub async fn retry_job(&self, id: JobId, at: i64, error: &str) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query(
                "UPDATE queue SET retry_at = $2, last_error = $3, waiting_par2_job = NULL, \
                 attempts = CASE WHEN attempts < 2147483647 THEN attempts + 1 ELSE attempts END \
                 WHERE id = $1",
            )
            .bind(id.0)
            .bind(at)
            .bind(error)
            .execute(pool)
            .await?;
        });
        self.notify(Change::Queue);
        Ok(())
    }

    /// Counts a failed attempt that waits for PAR2 repair `repair`. While the repair is
    /// pending, holds the job until `at` (Unix milliseconds) and records the wait, so
    /// settling or cancelling the repair ends it at once. A repair that already ended,
    /// or no longer belongs to the job's NZB, makes the job due now.
    pub async fn retry_job_after_par2(
        &self,
        id: JobId,
        repair: Uuid,
        at: i64,
        error: &str,
    ) -> Result<(), Error> {
        let postgres = matches!(self.pool, Pool::Postgres(_));
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                // Each statement reads what committed before it. Lock as a settlement does:
                // the repair, then the queue row. A settlement in progress commits before the
                // check below, even when it never saw this queue row; a later one waits for
                // this park. Only a pending repair is locked, so a finished one never waits.
                sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                    .execute(&mut *tx).await?;
                sqlx::query("SELECT id FROM repair_jobs WHERE id = $1 AND state IN (0, 1, 4) FOR SHARE")
                    .bind(repair).execute(&mut *tx).await?;
                sqlx::query("SELECT id FROM queue WHERE id = $1 FOR UPDATE")
                    .bind(id.0).execute(&mut *tx).await?;
            }
            let pending: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM queue q JOIN repair_jobs j ON j.nzb_blob = q.nzb_blob \
                 JOIN blobs b ON b.id = j.nzb_blob WHERE q.id = $1 AND j.id = $2 \
                 AND j.generation = b.generation AND j.state IN (0, 1, 4))",
            )
            .bind(id.0)
            .bind(repair)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE queue SET retry_at = $2, waiting_par2_job = $3, last_error = $4, \
                 attempts = CASE WHEN attempts < 2147483647 THEN attempts + 1 ELSE attempts END \
                 WHERE id = $1",
            )
            .bind(id.0)
            .bind(pending.then_some(at))
            .bind(pending.then_some(repair))
            .bind(error)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        self.notify(Change::Queue);
        Ok(())
    }

    /// Counts a stalled attempt and moves the job behind every other job of its priority.
    pub async fn requeue_stuck(&self, id: JobId, error: &str) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query(
                "UPDATE queue SET last_error = $2, retry_at = NULL, waiting_par2_job = NULL, \
                 stuck_count = CASE WHEN stuck_count < 2147483647 THEN stuck_count + 1 ELSE stuck_count END, \
                 sort_order = (SELECT MAX(q.sort_order) + 1 FROM queue q) \
                 WHERE id = $1",
            )
            .bind(id.0)
            .bind(error)
            .execute(pool)
            .await?;
        });
        self.notify(Change::Queue);
        Ok(())
    }

    /// Holds or releases queued jobs; returns how many exist.
    pub async fn pause_jobs(&self, ids: &[JobId], paused: bool) -> Result<u64, Error> {
        // Lock rows in ID order, as a PAR2 settlement does, so the two cannot deadlock.
        let mut sorted = ids.to_vec();
        sorted.sort_unstable_by_key(|id| id.0);
        let changed = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let mut changed = 0;
            for id in &sorted {
                changed += sqlx::query("UPDATE queue SET paused = $2 WHERE id = $1")
                    .bind(id.0)
                    .bind(paused)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            }
            tx.commit().await?;
            changed
        });
        self.notify(Change::Queue);
        Ok(changed)
    }

    /// Moves a queued job to history, inserting its output, the first health `checks` of
    /// its files and the files it was handed off with in the same transaction. `false`,
    /// writing nothing, when the job is no longer queued (it was removed meanwhile).
    ///
    /// # Errors
    ///
    /// [`Error::CommitUnconfirmed`] when the COMMIT failed and `handoffs` may be saved.
    pub async fn finish_job(
        &self,
        history: &HistoryEntry,
        items: &[Item],
        blobs: &[(BlobId, &[u8])],
        checks: &[(ItemId, FirstCheck)],
        handoffs: &[Handoff],
    ) -> Result<bool, Error> {
        let announcing = self.announcing.read().await;
        let finished = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let queued: Option<(Uuid, bool)> = sqlx::query_as("DELETE FROM queue WHERE id = $1 RETURNING nzb_blob, unread_consent")
                .bind(history.id.0)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some((blob, consent)) = queued {
                insert_history!(tx, history, items, blobs);
                if consent && let Some(dir) = history.download_dir && items.iter().any(|item| item.id == dir) {
                    sqlx::query("UPDATE items SET unread_consent = TRUE WHERE id = $1").bind(dir.0).execute(&mut *tx).await?;
                }
                for (id, check) in checks {
                    let at = check.status.last_check.unwrap_or(history.created_at);
                    sqlx::query(
                        "UPDATE items SET health_state = $2, last_health_check = $3, \
                         next_health_check = $4 WHERE id = $1",
                    )
                    .bind(id.0)
                    .bind(check.status.state as i16)
                    .bind(at)
                    .bind(check.status.next_check)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "INSERT INTO health_checks (id, created_at, item_id, path, path_folded, \
                         result, repair, message) SELECT $1, $2, id, path, path_folded, $3, $4, \
                         $5 FROM items WHERE id = $6",
                    )
                    .bind(Uuid::now_v7())
                    .bind(at)
                    .bind(check.result as i16)
                    .bind(Repair::None as i16)
                    .bind(check.message.as_deref())
                    .bind(id.0)
                    .execute(&mut *tx)
                    .await?;
                    // A passing import check is conclusive: kept for the Arr's import
                    // webhook, which links this file to the one it replaced later.
                    if matches!(check.status.state, HealthState::Healthy | HealthState::Degraded) {
                        sqlx::query(
                            "INSERT INTO replacement_results (item_id, result, checked_at) \
                             VALUES ($1, $2, $3) ON CONFLICT (item_id) DO NOTHING",
                        )
                        .bind(id.0)
                        .bind(check.result as i16)
                        .bind(at)
                        .execute(&mut *tx)
                        .await?;
                    }
                    if check.defect.is_some() || check.analyze {
                        let defect = check.defect.as_ref();
                        sqlx::query(
                            "INSERT INTO media_probes (item_id, requested_at, defect_offset, \
                             defect_size, defect_seen_at, defect_source, structural_hold) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7)",
                        )
                        .bind(id.0)
                        .bind(check.analyze.then_some(at))
                        .bind(defect.map(|d| d.offset.cast_signed()))
                        .bind(defect.map(|d| d.size.cast_signed()))
                        .bind(defect.map(|d| d.seen_at))
                        .bind(defect.map(|d| d.source))
                        .bind(i16::from(defect.is_some()))
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                // A path left by an earlier job holds this job's file now.
                for f in handoffs {
                    insert_handoff!(tx, f, "DO UPDATE SET item_id = excluded.item_id, \
                        job_id = excluded.job_id, size = excluded.size");
                }
                // Usually history keeps it; a no-op then.
                release_nzb!(self, tx, blob);
                if let Err(error) = tx.commit().await {
                    // Nothing is announced after an error, and the write below can wait long.
                    drop(announcing);
                    let error = Error::from(error);
                    // PostgreSQL can still be committing when its reply is lost. This write
                    // waits for that transaction, where a plain read would not, and finds
                    // the job only if it rolled back.
                    let rolled_back = handoffs.is_empty()
                        || sqlx::query("UPDATE queue SET attempts = attempts WHERE id = $1")
                            .bind(history.id.0)
                            .execute(pool)
                            .await
                            .is_ok_and(|done| done.rows_affected() == 1);
                    return Err(if rolled_back {
                        error
                    } else {
                        Error::CommitUnconfirmed(Box::new(error))
                    });
                }
            } else {
                tx.rollback().await?;
            }
            queued.is_some()
        });
        if finished {
            self.listing_changed(|| ListingChange::Nzbs);
            self.history_listed(history, items);
            self.notify(Change::Queue);
            self.notify(Change::History);
            if !checks.is_empty() {
                self.notify(Change::Health);
            }
        }
        Ok(finished)
    }
}
