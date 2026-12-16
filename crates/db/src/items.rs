//! The item tree: looking an item up, listing a folder, inserting and deleting, and
//! the blobs items link to.
//!
//! [`Item`] and the SQL that reads its columns stay in the crate root, because the
//! other domains decode items too.

use std::sync::atomic::Ordering;

use infinidysk_core::{BlobId, ItemId, ItemKind, JobId, name::fold};
use uuid::Uuid;

use crate::{
    Change, DELETE_UNUSED_BLOB, Db, EMPTY_DIR, Error, Guarded, HealthState, Item, ItemRow,
    JobStatus, LOCK_SUBTREE, ListingChange, Pool, RELEASE_NZB, SUBTREE_BLOBS, delete_subtree,
    insert_rows, item_columns, now_ms, on, release_nzb, select_items,
};

/// `1` when a file is anywhere below item `$1`.
const HOLDS_FILES: &str = "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE parent_id = $1 \
        UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
    SELECT 1 FROM items WHERE id IN (SELECT id FROM sub) AND kind <> 1 LIMIT 1";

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

    /// Children of `parent` that are the directory of a completed download, by name.
    pub async fn completed_dirs(&self, parent: ItemId) -> Result<Vec<Item>, Error> {
        let sql = select_items!(
            "WHERE parent_id = $1 AND id IN (SELECT download_dir FROM history WHERE status = $2) ORDER BY name"
        );
        let rows: Vec<ItemRow> = on!(self, pool => sqlx::query_as(sql)
            .bind(parent.0)
            .bind(JobStatus::Completed as i16)
            .fetch_all(pool)
            .await?);
        rows.into_iter().map(Item::try_from).collect()
    }

    /// Whether `id` is the directory of a completed download.
    pub async fn is_completed_dir(&self, id: ItemId) -> Result<bool, Error> {
        let found: Option<i32> = on!(self, pool => sqlx::query_scalar(
            "SELECT 1 FROM history WHERE download_dir = $1 AND status = $2 LIMIT 1",
        )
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
    /// references anymore.
    pub async fn delete_item(&self, id: ItemId) -> Result<(), Error> {
        let removed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let removed = delete_subtree!(self, tx, id.0);
            tx.commit().await?;
            removed
        });
        if removed > 0 {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
        }
        // A job whose download directory is gone reports as failed.
        self.notify(Change::History);
        Ok(())
    }

    /// Deletes file `id` like [`Db::delete_item`] while it is in health state `state`,
    /// checked in the same transaction, so a file that left the state stays. A folder is
    /// never deleted here: it reads as [`Guarded::NotFound`].
    pub async fn delete_item_in_state(
        &self,
        id: ItemId,
        state: HealthState,
    ) -> Result<Guarded, Error> {
        // The files `files_in_state!` lists; a folder has no metadata blob.
        const LOCK: &str = "SELECT health_state FROM items \
                            WHERE id = $1 AND kind <> $2 AND meta_blob IS NOT NULL FOR UPDATE";
        const STATE: &str = "SELECT health_state FROM items \
                             WHERE id = $1 AND kind <> $2 AND meta_blob IS NOT NULL";
        let read = if matches!(self.pool, Pool::Postgres(_)) {
            LOCK
        } else {
            STATE
        };
        let done = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let stored: Option<i16> = sqlx::query_scalar(read)
                .bind(id.0)
                .bind(ItemKind::Directory as i16)
                .fetch_optional(&mut *tx)
                .await?;
            match stored {
                None => {
                    tx.rollback().await?;
                    Guarded::NotFound
                }
                Some(stored) if stored != state as i16 => {
                    tx.rollback().await?;
                    Guarded::LeftState
                }
                Some(_) => {
                    delete_subtree!(self, tx, id.0);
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
            let holds: Option<i32> = sqlx::query_scalar(HOLDS_FILES)
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            let removed = if holds.is_none() {
                let removed = delete_subtree!(self, tx, id.0);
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
    pub async fn delete_item_holding(&self, id: ItemId, files: u64) -> Result<bool, Error> {
        // Locking every folder in the subtree holds new files out; SQLite has one writer.
        // READ COMMITTED lets the count below see files committed while the lock waited.
        const ISOLATION: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
        const COUNT: &str = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
            SELECT CAST(COUNT(*) AS BIGINT) FROM items \
            WHERE id IN (SELECT id FROM sub) AND kind <> $2";
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let deleted = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(ISOLATION).execute(&mut *tx).await?;
                sqlx::query(LOCK_SUBTREE).bind(id.0).execute(&mut *tx).await?;
            }
            let held: i64 = sqlx::query_scalar(COUNT)
                .bind(id.0)
                .bind(ItemKind::Directory as i16)
                .fetch_one(&mut *tx)
                .await?;
            let matches = held.cast_unsigned() == files;
            if matches {
                delete_subtree!(self, tx, id.0);
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            matches
        });
        if deleted {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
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
    use tokio::sync::oneshot;

    use super::*;
    use crate::{AFTER_SUBTREE_READ, SubtreeReadPause};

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
        let mut dir = Item::child(&content, "job", ItemKind::Directory).expect("dir");
        let nzb = BlobId::new();
        dir.nzb_blob = Some(nzb);
        let mut file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).expect("file");
        let meta = BlobId::new();
        file.meta_blob = Some(meta);
        file.nzb_blob = Some(nzb);
        db.insert(
            &[dir.clone(), file.clone()],
            &[(nzb, b"nzb"), (meta, b"meta")],
        )
        .await
        .expect("insert");

        let mut other = SqliteConnectOptions::from_str(&url)
            .expect("sqlite url")
            .busy_timeout(Duration::ZERO)
            .connect()
            .await
            .expect("other connection");

        let (entered_tx, entered_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let pause = Arc::new(SubtreeReadPause::new(entered_tx, resume_rx));
        let delete_db = db.clone();
        let file_id = file.id;
        let delete = tokio::spawn(
            AFTER_SUBTREE_READ.scope(pause, async move { delete_db.delete_item(file_id).await }),
        );

        tokio::time::timeout(WAIT, entered_rx)
            .await
            .expect("timed out waiting for subtree read")
            .expect("subtree read did not signal");

        let competing = sqlx::query("INSERT INTO blobs (id, data) VALUES ($1, $2)")
            .bind(Uuid::now_v7())
            .bind(b"concurrent".as_slice())
            .execute(&mut other)
            .await;

        resume_tx.send(()).expect("resume delete_item");

        let deleted = tokio::time::timeout(WAIT, delete)
            .await
            .expect("timed out waiting for delete_item")
            .expect("delete_item task");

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
        assert!(db.item(dir.id).await.expect("query dir").is_none());
        assert!(db.blob(meta).await.expect("query meta").is_none());

        db.close().await;
    }
}
