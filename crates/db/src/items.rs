//! The item tree: looking an item up, listing a folder, inserting and deleting, and
//! the blobs items link to.
//!
//! [`Item`] and the SQL that reads its columns stay in the crate root, because the
//! other domains decode items too.

use std::sync::atomic::Ordering;

use infinidysk_core::{BlobId, ItemId, ItemKind, JobId, name::fold};
use uuid::Uuid;

use crate::health::{HealthCheck, INSERT_HEALTH_CHECK, bind_health_check};
use crate::torrents::listed_torrents;
use crate::{
    Change, DELETE_UNUSED_BLOB, Db, EMPTY_DIR, Error, Guarded, HealthState, Item, ItemRow,
    JobStatus, KEPT_FROM_CLEANUP, KEPT_RETRY_MS, ListingChange, PUBLISHING, Pool, RELEASE_NZB,
    SUBTREE_BLOBS, delete_subtree, insert_rows, item_columns, lock_subtree, now_ms, on,
    refuse_publishing, release_nzb, select_items,
};

/// `1` when a file is anywhere below item `$1`.
const HOLDS_FILES: &str = "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE parent_id = $1 \
        UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
    SELECT 1 FROM items WHERE id IN (SELECT id FROM sub) AND kind <> 1 LIMIT 1";

/// `1` when [`Db::completed_dirs`] lists directory `$1`; `$2` is [`JobStatus::Completed`].
pub(crate) const COMPLETED_DIR: &str = concat!(
    "SELECT 1 FROM history WHERE download_dir = $1 AND status = $2 \
             UNION ALL SELECT 1 FROM torrent_jobs WHERE download_dir = $1 AND ",
    listed_torrents!(),
    " LIMIT 1"
);

impl Db {
    pub async fn item(&self, id: ItemId) -> Result<Option<Item>, Error> {
        let sql = select_items!("WHERE id = $1");
        let row: Option<ItemRow> =
            on!(self, pool => sqlx::query_as(sql).bind(id.0).fetch_optional(pool).await?);
        row.map(Item::try_from).transpose()
    }

    pub async fn item_by_path(&self, path: &str) -> Result<Option<Item>, Error> {
        let sql = select_items!("WHERE path = $1");
        let row: Option<ItemRow> =
            on!(self, pool => sqlx::query_as(sql).bind(path).fetch_optional(pool).await?);
        row.map(Item::try_from).transpose()
    }

    /// Children of `parent`, ordered by name.
    pub async fn children(&self, parent: ItemId) -> Result<Vec<Item>, Error> {
        let sql = select_items!("WHERE parent_id = $1 ORDER BY name");
        let rows: Vec<ItemRow> =
            on!(self, pool => sqlx::query_as(sql).bind(parent.0).fetch_all(pool).await?);
        rows.into_iter().map(Item::try_from).collect()
    }

    /// Whether `parent` has a child named `name`, compared case-insensitively with
    /// [`fold`] as Windows clients do.
    pub async fn has_child_named(&self, parent: ItemId, name: &str) -> Result<bool, Error> {
        let sql = "SELECT EXISTS (SELECT 1 FROM items WHERE parent_id = $1 AND name_folded = $2)";
        Ok(on!(self, pool => sqlx::query_scalar(sql)
            .bind(parent.0)
            .bind(fold(name))
            .fetch_one(pool)
            .await?))
    }

    /// Files (not directories) with ids in `start..end`, ordered by id.
    pub async fn files_in_id_range(
        &self,
        start: ItemId,
        end: Option<ItemId>,
    ) -> Result<Vec<Item>, Error> {
        let sql =
            select_items!("WHERE id >= $1 AND ($2 IS NULL OR id < $2) AND kind <> $3 ORDER BY id");
        let rows: Vec<ItemRow> = on!(self, pool => sqlx::query_as(sql)
            .bind(start.0)
            .bind(end.map(|e| e.0))
            .bind(ItemKind::Directory as i16)
            .fetch_all(pool)
            .await?);
        rows.into_iter().map(Item::try_from).collect()
    }

    /// Children of `parent` that are the directory of a completed download or of a torrent
    /// its client is still offered, by name.
    pub async fn completed_dirs(&self, parent: ItemId) -> Result<Vec<Item>, Error> {
        const SQL: &str = concat!(
            select_items!(
                "WHERE parent_id = $1 AND id IN (SELECT download_dir FROM history WHERE status = $2 \
                 UNION ALL SELECT download_dir FROM torrent_jobs WHERE "
            ),
            listed_torrents!(),
            ") ORDER BY name"
        );
        let rows: Vec<ItemRow> = on!(self, pool => sqlx::query_as(SQL)
            .bind(parent.0)
            .bind(JobStatus::Completed as i16)
            .fetch_all(pool)
            .await?);
        rows.into_iter().map(Item::try_from).collect()
    }

    /// Whether [`Db::completed_dirs`] lists directory `id`.
    pub async fn is_completed_dir(&self, id: ItemId) -> Result<bool, Error> {
        let found: Option<i32> = on!(self, pool => sqlx::query_scalar(COMPLETED_DIR)
        .bind(id.0)
        .bind(JobStatus::Completed as i16)
        .fetch_optional(pool)
        .await?);
        Ok(found.is_some())
    }

    /// Inserts `blobs` then `items` (parents before children) in one transaction.
    pub async fn insert(&self, items: &[Item], blobs: &[(BlobId, &[u8])]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            insert_rows!(tx, items, blobs);
            tx.commit().await?;
        });
        self.items_changed(items);
        Ok(())
    }

    pub async fn item_ids(&self) -> Result<Vec<ItemId>, Error> {
        let ids: Vec<Uuid> =
            on!(self, pool => sqlx::query_scalar("SELECT id FROM items").fetch_all(pool).await?);
        Ok(ids.into_iter().map(ItemId).collect())
    }

    pub async fn blob_ids(&self) -> Result<Vec<BlobId>, Error> {
        let ids: Vec<Uuid> =
            on!(self, pool => sqlx::query_scalar("SELECT id FROM blobs").fetch_all(pool).await?);
        Ok(ids.into_iter().map(BlobId).collect())
    }

    /// Deletes `id`, its subtree, the job folders this leaves empty, and the blobs nothing
    /// references anymore. For a person's own delete: it takes hosted and held files too.
    ///
    /// # Errors
    ///
    /// [`Error::Publishing`] while a torrent job writes there or reads it back.
    pub async fn delete_item(&self, id: ItemId) -> Result<(), Error> {
        let (removed, took_hosted) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_subtree!(self, tx, id.0);
            refuse_publishing!(tx, id.0);
            let removed = delete_subtree!(self, tx, id.0);
            tx.commit().await?;
            removed
        });
        if removed > 0 {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
        }
        if took_hosted {
            self.notify(Change::Torrents);
        }
        // A job whose download directory is gone reports as failed.
        self.notify(Change::History);
        Ok(())
    }

    /// Deletes `id` like [`Db::delete_item`] for a caller that acts on its own, such as repair
    /// once an Arr replaced a broken file. A hosted file, one held for a replacement and a
    /// folder a torrent job publishes stay, checked in the same transaction. Returns whether
    /// it went.
    pub async fn delete_replaced(&self, id: ItemId) -> Result<bool, Error> {
        let removed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_subtree!(self, tx, id.0);
            let kept: bool =
                sqlx::query_scalar(KEPT_FROM_CLEANUP).bind(id.0).fetch_one(&mut *tx).await?;
            if kept {
                tx.rollback().await?;
                return Ok(false);
            }
            let (removed, _) = delete_subtree!(self, tx, id.0);
            tx.commit().await?;
            removed
        });
        if removed > 0 {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
        }
        self.notify(Change::History);
        Ok(true)
    }

    /// Deletes file `id` like [`Db::delete_item`] while it is in health state `state`,
    /// checked in the same transaction, so a file that left the state stays. A folder is
    /// never deleted here: it reads as [`Guarded::NotFound`].
    pub async fn delete_item_in_state(
        &self,
        id: ItemId,
        state: HealthState,
    ) -> Result<Guarded, Error> {
        self.delete_in_state(id, state, None, || None).await
    }

    /// Automatic deletion after an unowned verdict. A new repair request,
    /// patch reset or reader during the owner lookup keeps the file, and so does a hold for
    /// a replacement. So does a claim by one of the `enabled` Arrs: the lookup saw none, so
    /// it is newer than the verdict.
    pub async fn delete_after_check(
        &self,
        check: &HealthCheck,
        request: i64,
        enabled: &[Uuid],
        defer: impl Fn() -> Option<i64>,
    ) -> Result<bool, Error> {
        Ok(self
            .delete_in_state(
                check.item_id,
                HealthState::Repairing,
                Some((request, check, enabled)),
                defer,
            )
            .await?
            == Guarded::Applied)
    }

    async fn delete_in_state(
        &self,
        id: ItemId,
        state: HealthState,
        request: Option<(i64, &HealthCheck, &[Uuid])>,
        defer: impl Fn() -> Option<i64>,
    ) -> Result<Guarded, Error> {
        // The files `files_in_state!` lists; a folder has no metadata blob.
        const LOCK: &str = "SELECT health_state, repair_request FROM items \
                            WHERE id = $1 AND kind <> $2 AND meta_blob IS NOT NULL FOR UPDATE";
        const STATE: &str = "SELECT health_state, repair_request FROM items \
                             WHERE id = $1 AND kind <> $2 AND meta_blob IS NOT NULL";
        const CLAIMED: &str = "SELECT EXISTS (SELECT 1 FROM arr_owners \
                                 WHERE item_id = $1 AND instance_id = $2) \
                               OR EXISTS (SELECT 1 FROM arr_link_holds \
                                 WHERE item_id = $1 AND instance_id = $2)";
        // READ COMMITTED lets the claims below include one committed while the lock waited.
        const ISOLATION: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let read = if postgres { LOCK } else { STATE };
        let done = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(ISOLATION).execute(&mut *tx).await?;
            }
            let stored: Option<(i16, i64)> = sqlx::query_as(read)
                .bind(id.0)
                .bind(ItemKind::Directory as i16)
                .fetch_optional(&mut *tx)
                .await?;
            // `record_link_owner` takes the same lock, so it ran before this or waits.
            let mut claimed = false;
            for arr in request.map_or(&[][..], |(_, _, enabled)| enabled) {
                claimed |= sqlx::query_scalar::<_, bool>(CLAIMED)
                    .bind(id.0)
                    .bind(arr)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            match stored {
                None => {
                    tx.rollback().await?;
                    Guarded::NotFound
                }
                Some((stored, revision)) if stored != state as i16 || claimed || request.is_some_and(|(r, ..)| r != revision) => {
                    tx.rollback().await?;
                    Guarded::LeftState
                }
                Some((_, revision)) => {
                    let kept: bool = request.is_some()
                        && sqlx::query_scalar(KEPT_FROM_CLEANUP)
                            .bind(id.0)
                            .fetch_one(&mut *tx)
                            .await?;
                    let mut hold = if kept {
                        Some(now_ms().saturating_add(KEPT_RETRY_MS))
                    } else {
                        defer()
                    };
                    if hold.is_none() {
                        if let Some((_, check, _)) = request {
                            bind_health_check!(sqlx::query(INSERT_HEALTH_CHECK), check)
                                .execute(&mut *tx).await?;
                        }
                        delete_subtree!(self, tx, id.0);
                        hold = defer();
                    }
                    if let Some(until) = hold {
                        tx.rollback().await?;
                        self.postpone_health(id, until, revision).await?;
                        return Ok(Guarded::LeftState);
                    }
                    tx.commit().await?;
                    Guarded::Applied
                }
            }
        });
        if done == Guarded::Applied {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
            // A job whose download directory is gone reports as failed, and the file left
            // the list of its health state.
            self.notify(Change::History);
            self.notify(Change::Health);
        }
        Ok(done)
    }

    /// Deletes folder `id` like [`Db::delete_item`] if no file is below it, checked in the
    /// same transaction. Returns whether it went.
    ///
    /// # Errors
    ///
    /// [`Error::Publishing`] while a torrent job writes there.
    pub async fn delete_without_files(&self, id: ItemId) -> Result<bool, Error> {
        let deleted = on!(self, pool => {
            let holds: Option<i32> = sqlx::query_scalar(HOLDS_FILES)
                .bind(id.0)
                .fetch_optional(pool)
                .await?;
            if holds.is_some() {
                return Ok(false);
            }
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // As in `delete_item_holding`: a publication that commits meanwhile is seen by the
            // check below instead of going with the folder.
            lock_subtree!(self, tx, id.0);
            refuse_publishing!(tx, id.0);
            let holds: Option<i32> = sqlx::query_scalar(HOLDS_FILES)
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            let removed = if holds.is_none() {
                let (removed, _) = delete_subtree!(self, tx, id.0);
                tx.commit().await?;
                removed
            } else {
                tx.rollback().await?;
                0
            };
            if removed > 0 {
                self.legacy_paths_changed();
                self.listing_changed(|| ListingChange::Tree);
            }
            holds.is_none()
        });
        if deleted {
            self.notify(Change::History);
        }
        Ok(deleted)
    }

    /// Deletes `id` like [`Db::delete_item`] if its subtree still holds exactly `files`
    /// files, checked in the same transaction. Returns whether it went.
    ///
    /// # Errors
    ///
    /// [`Error::Publishing`] while a torrent job writes there or reads it back.
    pub async fn delete_item_holding(&self, id: ItemId, files: u64) -> Result<bool, Error> {
        // Locking every folder in the subtree holds new files out; SQLite has one writer.
        // READ COMMITTED lets the count below see files committed while the lock waited.
        const COUNT: &str = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
            SELECT CAST(COUNT(*) AS BIGINT) FROM items \
            WHERE id IN (SELECT id FROM sub) AND kind <> $2";
        let (deleted, took_hosted) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_subtree!(self, tx, id.0);
            refuse_publishing!(tx, id.0);
            let held: i64 = sqlx::query_scalar(COUNT)
                .bind(id.0)
                .bind(ItemKind::Directory as i16)
                .fetch_one(&mut *tx)
                .await?;
            let matches = held.cast_unsigned() == files;
            let mut took_hosted = false;
            if matches {
                (_, took_hosted) = delete_subtree!(self, tx, id.0);
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            (matches, took_hosted)
        });
        if deleted {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
        }
        if took_hosted {
            self.notify(Change::Torrents);
        }
        Ok(deleted)
    }

    pub async fn blob(&self, id: BlobId) -> Result<Option<Vec<u8>>, Error> {
        Ok(
            on!(self, pool => sqlx::query_scalar("SELECT data FROM blobs WHERE id = $1")
            .bind(id.0)
            .fetch_optional(pool)
            .await?),
        )
    }

    /// A blob's bytes with the generation every write of them advances.
    pub async fn blob_with_generation(&self, id: BlobId) -> Result<Option<(i64, Vec<u8>)>, Error> {
        Ok(
            on!(self, pool => sqlx::query_as("SELECT generation, data FROM blobs WHERE id = $1")
            .bind(id.0)
            .fetch_optional(pool)
            .await?),
        )
    }

    /// The metadata blob `item` links to now, with its generation.
    pub async fn item_meta_generation(&self, item: ItemId) -> Result<Option<(BlobId, i64)>, Error> {
        let row: Option<(Uuid, i64)> = on!(self, pool => sqlx::query_as(
            "SELECT b.id, b.generation FROM items i JOIN blobs b ON b.id = i.meta_blob WHERE i.id = $1")
            .bind(item.0)
            .fetch_optional(pool)
            .await?);
        Ok(row.map(|(id, generation)| (BlobId(id), generation)))
    }

    /// Replaces a blob's bytes, e.g. after health checks record missing segments.
    pub async fn update_blob(&self, id: BlobId, data: &[u8]) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("UPDATE blobs SET data = $2, generation = generation + 1 WHERE id = $1")
                .bind(id.0)
                .bind(data)
                .execute(pool)
                .await?;
        });
        self.blob_epoch.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Replaces a blob's bytes only while it is still at `generation`, so a write
    /// computed from older bytes never replaces a newer one. `false` when it changed.
    pub async fn update_blob_if(
        &self,
        id: BlobId,
        generation: i64,
        data: &[u8],
    ) -> Result<bool, Error> {
        let updated = on!(self, pool => sqlx::query(
            "UPDATE blobs SET data = $2, generation = generation + 1 WHERE id = $1 AND generation = $3")
            .bind(id.0)
            .bind(data)
            .bind(generation)
            .execute(pool)
            .await?
            .rows_affected());
        if updated == 0 {
            return Ok(false);
        }
        self.blob_epoch.fetch_add(1, Ordering::Release);
        Ok(true)
    }

    /// The job, as `(id, name)`, that created the download directory at `dir_path`; it
    /// outlives the job's history row.
    pub async fn job_at(&self, dir_path: &str) -> Result<Option<(JobId, String)>, Error> {
        let sql = "SELECT job_id, job_name FROM items \
                   WHERE path = $1 AND job_id IS NOT NULL AND job_name IS NOT NULL";
        let row: Option<(Uuid, String)> =
            on!(self, pool => sqlx::query_as(sql).bind(dir_path).fetch_optional(pool).await?);
        Ok(row.map(|(id, name)| (JobId(id), name)))
    }

    /// The path of the download directory job `job` created, while it exists.
    pub async fn job_dir(&self, job: JobId) -> Result<Option<String>, Error> {
        let sql = "SELECT path FROM items WHERE job_id = $1";
        Ok(on!(self, pool => sqlx::query_scalar(sql).bind(job.0).fetch_optional(pool).await?))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::str::FromStr as _;
    use std::sync::Arc;
    use std::time::Duration;

    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{ConnectOptions as _, Connection as _};
    use tokio::sync::Barrier;

    use super::*;
    use crate::AFTER_SUBTREE_READ;

    struct TempSqlite(PathBuf);

    impl Drop for TempSqlite {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    #[tokio::test]
    async fn delete_item_holds_sqlite_write_lock_before_reading_subtree() {
        const WAIT: Duration = Duration::from_secs(5);

        let temp = TempSqlite(
            std::env::temp_dir().join(format!("infinidysk-db-delete-{}.sqlite", ItemId::new())),
        );
        let url = format!("sqlite:{}", temp.0.display());
        let db = Db::connect(&url).await.expect("connect");

        let content = db
            .item(ItemId::CONTENT)
            .await
            .expect("root")
            .expect("seeded");
        let file = Item::child(&content, "a.mkv", ItemKind::NzbFile).expect("file");
        db.insert(std::slice::from_ref(&file), &[])
            .await
            .expect("insert");

        let mut other = SqliteConnectOptions::from_str(&url)
            .expect("sqlite url")
            .busy_timeout(Duration::ZERO)
            .connect()
            .await
            .expect("other connection");

        let barrier = Arc::new(Barrier::new(2));
        let delete = AFTER_SUBTREE_READ.scope(Arc::clone(&barrier), db.delete_item(file.id));
        let writer = async {
            barrier.wait().await;
            let result = sqlx::query("INSERT INTO blobs (id, data) VALUES ($1, $2)")
                .bind(Uuid::now_v7())
                .bind(b"concurrent".as_slice())
                .execute(&mut other)
                .await;
            barrier.wait().await;
            result
        };
        let (deleted, competing) =
            tokio::time::timeout(WAIT, async { tokio::join!(delete, writer) })
                .await
                .expect("timed out coordinating delete_item and the competing writer");

        other.close().await.expect("close other");

        deleted.expect("delete_item survives a concurrent writer");
        let err = competing.expect_err(
            "delete_item must already hold the SQLite write lock before reading the subtree",
        );
        let code = err
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code);
        assert_eq!(code.as_deref(), Some("5"), "{err}");

        assert!(db.item(file.id).await.expect("query file").is_none());

        db.close().await;
    }
}
