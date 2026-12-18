//! History: finished jobs. Recording one, reading and filtering the list, and
//! forgetting old ones. Their downloads stay in the tree.

use std::sync::atomic::Ordering;

use infinidysk_core::{BlobId, ItemId, JobId, name::fold};
use uuid::Uuid;

use crate::{
    Change, DELETE_UNUSED_BLOB, Db, Error, Item, ListingChange, Pool, RELEASE_NZB, insert_rows,
    like_escape, now_ms, on, release_nzb,
};

/// Stored as `SMALLINT`; values must never change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum JobStatus {
    Completed = 1,
    Failed = 2,
}

/// A finished download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: JobId,
    pub created_at: i64,
    pub file_name: String,
    pub job_name: String,
    pub category: String,
    pub status: JobStatus,
    pub total_bytes: u64,
    pub download_seconds: i32,
    pub fail_message: Option<String>,
    /// The job's directory under `/content`, while it exists.
    pub download_dir: Option<ItemId>,
    pub nzb_blob: Option<BlobId>,
    /// The SAB `storage` path fixed when the job was handed off; `None` derives it from
    /// the mount.
    pub storage: Option<String>,
}

#[derive(sqlx::FromRow)]
struct HistoryRow {
    id: Uuid,
    created_at: i64,
    file_name: String,
    job_name: String,
    category: String,
    status: i16,
    total_bytes: i64,
    download_seconds: i32,
    fail_message: Option<String>,
    download_dir: Option<Uuid>,
    nzb_blob: Option<Uuid>,
    storage: Option<String>,
}

impl TryFrom<HistoryRow> for HistoryEntry {
    type Error = Error;

    fn try_from(r: HistoryRow) -> Result<Self, Error> {
        Ok(Self {
            id: JobId(r.id),
            created_at: r.created_at,
            file_name: r.file_name,
            job_name: r.job_name,
            category: r.category,
            status: match r.status {
                1 => JobStatus::Completed,
                2 => JobStatus::Failed,
                _ => return Err(Error::Corrupt("unknown job status")),
            },
            total_bytes: r.total_bytes.cast_unsigned(),
            download_seconds: r.download_seconds,
            fail_message: r.fail_message,
            download_dir: r.download_dir.map(ItemId),
            nzb_blob: r.nzb_blob.map(BlobId),
            storage: r.storage,
        })
    }
}

#[derive(sqlx::FromRow)]
struct HistoryListRow {
    #[sqlx(flatten)]
    entry: HistoryRow,
    dir_path: Option<String>,
}

/// Filters and page for [`Db::history_page`]; `None` matches anything.
#[derive(Clone, Copy, Debug, Default)]
pub struct HistoryQuery<'a> {
    /// Only these jobs.
    pub ids: Option<&'a [JobId]>,
    pub category: Option<&'a str>,
    /// Case-insensitive substring of the job or file name.
    pub search: Option<&'a str>,
    /// As reported: a completed job whose folder is gone counts as failed.
    pub status: Option<JobStatus>,
    /// Leaves out jobs stored as failed that were created before this (Unix ms).
    pub failed_since: Option<i64>,
    /// Only show finished jobs newer than this finish time (Unix ms).
    pub finished_after: Option<i64>,
    /// Leaves out jobs stored as completed that finished at or before this (Unix ms).
    /// Failed jobs stay; `failed_since` ages them out.
    pub completed_after: Option<i64>,
    pub offset: usize,
    /// `None` means all.
    pub limit: Option<usize>,
}

/// `FROM … WHERE …` of [`Db::history_page`], then `$extra`; binds `$1`-`$6`.
macro_rules! history_filter {
    ($extra:literal) => {
        concat!(
            "FROM history h LEFT JOIN items i ON i.id = h.download_dir \
             WHERE ($1 IS NULL OR h.category = $1) \
             AND ($2 IS NULL OR h.job_name_folded LIKE $2 ESCAPE '\\' \
                  OR h.file_name_folded LIKE $2 ESCAPE '\\') \
             AND ($3 IS NULL \
                  OR (CASE WHEN h.status = 1 AND i.id IS NOT NULL THEN 1 ELSE 2 END) = $3) \
             AND ($4 IS NULL OR h.created_at >= $4 OR h.status <> 2) \
             AND ($5 IS NULL OR h.created_at > $5) \
             AND ($6 IS NULL OR h.status <> 1 OR h.created_at > $6)",
            $extra
        )
    };
}

/// Inserts the history row `$h` with its output `$items` and `$blobs` on executor `$tx`,
/// stamping the job onto its download directory, and marks its Arrs for a refresh.
macro_rules! insert_history {
    ($tx:expr, $h:expr, $items:expr, $blobs:expr) => {
        insert_rows!($tx, $items, $blobs);
        insert_history_row!($tx, $h);
        sqlx::query(
            "INSERT INTO arr_refresh (category, generation) VALUES ($1, 1) \
             ON CONFLICT (category) DO UPDATE SET generation = arr_refresh.generation + 1",
        )
        .bind($h.category.to_lowercase())
        .execute(&mut *$tx)
        .await?;
    };
}

pub(crate) use insert_history;

/// Inserts the history row `$h` on executor `$tx`, stamping the job onto its download
/// directory.
macro_rules! insert_history_row {
    ($tx:expr, $h:expr) => {
        sqlx::query(
            "INSERT INTO history (id, created_at, file_name, job_name, category, status, \
             total_bytes, download_seconds, fail_message, download_dir, nzb_blob, storage, \
             job_name_folded, file_name_folded) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind($h.id.0)
        .bind($h.created_at)
        .bind(&$h.file_name)
        .bind(&$h.job_name)
        .bind(&$h.category)
        .bind($h.status as i16)
        .bind($h.total_bytes.cast_signed())
        .bind($h.download_seconds)
        .bind(&$h.fail_message)
        .bind($h.download_dir.map(|d| d.0))
        .bind($h.nzb_blob.map(|b| b.0))
        .bind(&$h.storage)
        .bind(fold(&$h.job_name))
        .bind(fold(&$h.file_name))
        .execute(&mut *$tx)
        .await?;
        if let Some(dir) = $h.download_dir {
            sqlx::query(
                "UPDATE items SET job_id = $2, job_name = $3, unread_consent = FALSE WHERE id = $1",
            )
            .bind(dir.0)
            .bind($h.id.0)
            .bind(&$h.job_name)
            .execute(&mut *$tx)
            .await?;
        }
    };
}

pub(crate) use insert_history_row;

impl Db {
    /// Forgets finished jobs older than `before` (Unix milliseconds) like
    /// [`Db::delete_history`], in bounded batches; their downloads stay. Returns how many.
    pub async fn prune_history(&self, before: i64) -> Result<u64, Error> {
        const BATCH: u16 = 500;
        let mut pruned = 0;
        loop {
            let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(
                "SELECT id FROM history WHERE created_at < $1 ORDER BY created_at LIMIT $2",
            )
            .bind(before)
            .bind(i64::from(BATCH))
            .fetch_all(pool)
            .await?);
            let ids: Vec<JobId> = ids.into_iter().map(JobId).collect();
            pruned += self.delete_history(&ids).await?;
            if ids.len() < usize::from(BATCH) {
                return Ok(pruned);
            }
        }
    }

    /// Records a finished job that was never queued here (imported or seeded), with its
    /// output.
    pub async fn add_history(
        &self,
        history: &HistoryEntry,
        items: &[Item],
        blobs: &[(BlobId, &[u8])],
    ) -> Result<(), Error> {
        let _announcing = self.announcing.read().await;
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            insert_history!(tx, history, items, blobs);
            tx.commit().await?;
        });
        self.history_listed(history, items);
        self.notify(Change::History);
        Ok(())
    }

    pub async fn history_entry(&self, id: JobId) -> Result<Option<HistoryEntry>, Error> {
        let row: Option<HistoryRow> = on!(self, pool => sqlx::query_as(
            "SELECT id, created_at, file_name, job_name, category, status, total_bytes, \
             download_seconds, fail_message, download_dir, nzb_blob, storage FROM history \
             WHERE id = $1",
        )
        .bind(id.0)
        .fetch_optional(pool)
        .await?);
        row.map(HistoryEntry::try_from).transpose()
    }

    /// Every finished job, newest first, with the path of its download directory while it
    /// exists.
    pub async fn history(&self) -> Result<Vec<(HistoryEntry, Option<String>)>, Error> {
        Ok(self.history_page(&HistoryQuery::default()).await?.0)
    }

    /// One page of finished jobs matching `q`, newest first, with the path of each
    /// download directory while it exists, and how many match in total.
    pub async fn history_page(
        &self,
        q: &HistoryQuery<'_>,
    ) -> Result<(Vec<(HistoryEntry, Option<String>)>, u64), Error> {
        macro_rules! select {
            ($extra:literal) => {
                concat!(
                    "SELECT h.id, h.created_at, h.file_name, h.job_name, h.category, h.status, \
                     h.total_bytes, h.download_seconds, h.fail_message, h.download_dir, \
                     h.nzb_blob, h.storage, i.path AS dir_path ",
                    history_filter!($extra)
                )
            };
        }
        let search = q.search.map(|s| format!("%{}%", like_escape(&fold(s))));
        let status = q.status.map(|s| s as i16);
        let limit = q.limit.unwrap_or(usize::MAX);
        let (rows, total) = if let Some(ids) = q.ids {
            // ponytail: one lookup per id; clients ask for the few jobs they track.
            let mut rows: Vec<HistoryListRow> = Vec::with_capacity(ids.len());
            on!(self, pool => for id in ids {
                rows.extend(
                    sqlx::query_as(select!(" AND h.id = $7"))
                        .bind(q.category)
                        .bind(search.as_deref())
                        .bind(status)
                        .bind(q.failed_since)
                        .bind(q.finished_after)
                        .bind(q.completed_after)
                        .bind(id.0)
                        .fetch_optional(pool)
                        .await?,
                );
            });
            rows.sort_by(|a, b| {
                (b.entry.created_at, a.entry.id).cmp(&(a.entry.created_at, b.entry.id))
            });
            let total = rows.len() as u64;
            let rows = rows.into_iter().skip(q.offset).take(limit).collect();
            (rows, total)
        } else {
            let page = select!(" ORDER BY h.created_at DESC, h.id LIMIT $7 OFFSET $8");
            let count = concat!("SELECT COUNT(*) ", history_filter!(""));
            let (rows, total): (Vec<HistoryListRow>, i64) = on!(self, pool => {
                let rows = sqlx::query_as(page)
                    .bind(q.category)
                    .bind(search.as_deref())
                    .bind(status)
                    .bind(q.failed_since)
                    .bind(q.finished_after)
                    .bind(q.completed_after)
                    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
                    .bind(i64::try_from(q.offset).unwrap_or(i64::MAX))
                    .fetch_all(pool)
                    .await?;
                let total = sqlx::query_scalar(count)
                    .bind(q.category)
                    .bind(search.as_deref())
                    .bind(status)
                    .bind(q.failed_since)
                    .bind(q.finished_after)
                    .bind(q.completed_after)
                    .fetch_one(pool)
                    .await?;
                (rows, total)
            });
            (rows, total.cast_unsigned())
        };
        let rows = rows
            .into_iter()
            .map(|r| Ok((HistoryEntry::try_from(r.entry)?, r.dir_path)))
            .collect::<Result<_, Error>>()?;
        Ok((rows, total))
    }

    /// Ids of every finished job, or only of those that failed.
    pub async fn history_ids(&self, failed_only: bool) -> Result<Vec<JobId>, Error> {
        let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT id FROM history WHERE status = 2 OR NOT $1",
        )
        .bind(failed_only)
        .fetch_all(pool)
        .await?);
        Ok(ids.into_iter().map(JobId).collect())
    }

    /// Forgets finished jobs; their downloads stay. Returns how many were removed.
    pub async fn delete_history(&self, ids: &[JobId]) -> Result<u64, Error> {
        let removed = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let mut removed = 0;
            for id in ids {
                let blob: Option<Option<Uuid>> =
                    sqlx::query_scalar("DELETE FROM history WHERE id = $1 RETURNING nzb_blob")
                        .bind(id.0)
                        .fetch_optional(&mut *tx)
                        .await?;
                if let Some(blob) = blob {
                    removed += 1;
                    if let Some(blob) = blob {
                        release_nzb!(self, tx, blob);
                    }
                }
            }
            tx.commit().await?;
            removed
        });
        if removed > 0 {
            self.listing_changed(|| ListingChange::Completed);
            self.notify(Change::History);
        }
        Ok(removed)
    }
}
