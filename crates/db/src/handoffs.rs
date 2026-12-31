//! Handoffs: files written outside the tree for an Arr to import, and the item and
//! job each one belongs to.

use infinidysk_core::{ItemId, JobId};
use uuid::Uuid;

use crate::{Db, Error, Pool, on};

/// A file written outside the tree for an Arr to import (a STRM or a copied subtitle).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handoff {
    pub path: String,
    /// The item it points at or copies.
    pub item: ItemId,
    /// The job it was handed off with; absent when C# recorded none or its history row
    /// was not imported.
    pub job: Option<JobId>,
    /// Set for copies, which hold the item's bytes.
    pub size: Option<u64>,
}

#[derive(sqlx::FromRow)]
struct HandoffRow {
    path: String,
    item_id: Uuid,
    job_id: Option<Uuid>,
    size: Option<i64>,
}

impl From<HandoffRow> for Handoff {
    fn from(r: HandoffRow) -> Self {
        Self {
            path: r.path,
            item: ItemId(r.item_id),
            job: r.job_id.map(JobId),
            size: r.size.map(i64::cast_unsigned),
        }
    }
}

/// Records handoff row `$f` on executor `$tx`; `$conflict` follows `ON CONFLICT (path)`.
macro_rules! insert_handoff {
    ($tx:expr, $f:expr, $conflict:literal) => {
        sqlx::query(concat!(
            "INSERT INTO handoff_files (path, item_id, job_id, size) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (path) ",
            $conflict
        ))
        .bind(&$f.path)
        .bind($f.item.0)
        .bind($f.job.map(|j| j.0))
        .bind($f.size.map(u64::cast_signed))
        .execute(&mut *$tx)
        .await?;
    };
}

pub(crate) use insert_handoff;

impl Db {
    /// Records files written outside the tree for an Arr to import; an existing path is
    /// left alone.
    pub async fn record_handoffs(&self, files: &[Handoff]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for f in files {
                insert_handoff!(tx, f, "DO NOTHING");
            }
            tx.commit().await?;
        });
        Ok(())
    }

    /// Sets the job of recorded handoffs that have none, where the recorded path and item
    /// both match and the job's history row exists. A handoff without a job is skipped.
    /// Returns how many rows changed.
    pub async fn fill_handoff_jobs(&self, files: &[Handoff]) -> Result<u64, Error> {
        let sql = "UPDATE handoff_files SET job_id = $3 \
                   WHERE path = $1 AND item_id = $2 AND job_id IS NULL \
                   AND EXISTS (SELECT 1 FROM history WHERE id = $3)";
        let mut filled = 0;
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for f in files {
                let Some(job) = f.job else { continue };
                let done = sqlx::query(sql)
                    .bind(&f.path)
                    .bind(f.item.0)
                    .bind(job.0)
                    .execute(&mut *tx)
                    .await?;
                filled += done.rows_affected();
            }
            tx.commit().await?;
        });
        Ok(filled)
    }

    /// The item a handoff file at `path` points at.
    pub async fn handoff_item(&self, path: &str) -> Result<Option<ItemId>, Error> {
        let id: Option<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT item_id FROM handoff_files WHERE path = $1",
        )
        .bind(path)
        .fetch_optional(pool)
        .await?);
        Ok(id.map(ItemId))
    }

    /// Handoff files of NZB jobs whose item, or whose job's history row, is gone. A hosted
    /// file, or one a torrent job handed off, is never among them, see
    /// [`Db::stale_torrent_handoffs`].
    pub async fn stale_handoffs(&self) -> Result<Vec<Handoff>, Error> {
        let rows: Vec<HandoffRow> = on!(self, pool => sqlx::query_as(
            "SELECT path, item_id, job_id, size FROM handoff_files f \
             WHERE (NOT EXISTS (SELECT 1 FROM items WHERE id = f.item_id) \
                 OR (job_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM history WHERE id = f.job_id))) \
             AND NOT EXISTS (SELECT 1 FROM torrent_jobs t WHERE t.id = f.job_id) \
             AND NOT EXISTS (SELECT 1 FROM items i WHERE i.id = f.item_id AND i.kind = 4) \
             AND NOT EXISTS (SELECT 1 FROM retired_hosted_items r WHERE r.item_id = f.item_id)",
        )
        .fetch_all(pool)
        .await?);
        Ok(rows.into_iter().map(Handoff::from).collect())
    }

    /// Handoff files of torrent jobs that ended, are no longer offered to their client and
    /// have no member an Arr may still import. An import event can arrive after the client
    /// removed the job, and is matched by path, so a removal alone frees none. Only remove
    /// what still matches the job's reservation.
    pub async fn stale_torrent_handoffs(&self) -> Result<Vec<Handoff>, Error> {
        let rows: Vec<HandoffRow> = on!(self, pool => sqlx::query_as(
            "SELECT f.path, f.item_id, f.job_id, f.size FROM handoff_files f \
             JOIN torrent_jobs t ON t.id = f.job_id \
             WHERE t.state >= 6 AND NOT t.client_visible \
             AND NOT EXISTS (SELECT 1 FROM torrent_files m \
                 WHERE m.job_id = t.id AND m.handoff_state = 0) \
             ORDER BY f.job_id, f.path",
        )
        .fetch_all(pool)
        .await?);
        Ok(rows.into_iter().map(Handoff::from).collect())
    }

    /// Forgets exactly these handoffs: one whose path another item or job took over since
    /// they were read stays. Returns how many went.
    pub async fn forget_exact_handoffs(&self, files: &[Handoff]) -> Result<u64, Error> {
        let mut forgotten = 0;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            for f in files {
                forgotten += sqlx::query(
                    "DELETE FROM handoff_files WHERE path = $1 AND item_id = $2 \
                     AND job_id IS NOT DISTINCT FROM $3",
                )
                .bind(&f.path)
                .bind(f.item.0)
                .bind(f.job.map(|j| j.0))
                .execute(&mut *tx)
                .await?
                .rows_affected();
            }
            tx.commit().await?;
        });
        Ok(forgotten)
    }

    pub async fn forget_handoffs(&self, paths: &[String]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for path in paths {
                sqlx::query("DELETE FROM handoff_files WHERE path = $1")
                    .bind(path)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }
}
