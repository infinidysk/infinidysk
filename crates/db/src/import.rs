//! Writes of the one-time importer: items, finished jobs and download directories
//! carried over from another install.

use infinidysk_core::{BlobId, ItemId, JobId, name::fold};
use uuid::Uuid;

use crate::{
    Change, Db, Error, HealthStatus, HistoryEntry, Item, ListingChange, Pool,
    history::insert_history_row, insert_rows, on,
};

impl Db {
    /// Writes `blobs`, then items carried over from another install with their health
    /// bookkeeping (parents before children), in one transaction.
    pub async fn import_items(
        &self,
        items: &[(Item, HealthStatus)],
        blobs: &[(BlobId, &[u8])],
    ) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            insert_rows!(tx, &[] as &[Item], blobs);
            for (item, h) in items {
                sqlx::query(
                    "INSERT INTO items (id, parent_id, name, path, kind, size, meta_blob, \
                     nzb_blob, created_at, release_date, health_state, last_health_check, \
                     next_health_check, encrypted, name_folded, path_folded) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                     $16)",
                )
                .bind(item.id.0)
                .bind(item.parent.map(|p| p.0))
                .bind(&item.name)
                .bind(&item.path)
                .bind(item.kind as i16)
                .bind(item.size.map(u64::cast_signed))
                .bind(item.meta_blob.map(|b| b.0))
                .bind(item.nzb_blob.map(|b| b.0))
                .bind(item.created_at)
                .bind(item.release_date)
                .bind(h.state as i16)
                .bind(h.last_check)
                .bind(h.next_check)
                .bind(i16::from(item.encrypted))
                .bind(fold(&item.name))
                .bind(fold(&item.path))
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        });
        self.items_changed(items.iter().map(|(item, _)| item));
        Ok(())
    }

    /// Records finished jobs carried over from another install, in one transaction.
    /// Unlike [`Db::add_history`], no Arr hears about them: they finished long ago.
    pub async fn import_history(&self, entries: &[HistoryEntry]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for h in entries {
                insert_history_row!(tx, h);
            }
            tx.commit().await?;
        });
        if !entries.is_empty() {
            self.listing_changed(|| ListingChange::Completed);
        }
        self.notify(Change::History);
        Ok(())
    }

    /// Stamps download directories carried over without a job, as `(path, job)`, with
    /// that job and their own name, in one transaction. Directories that already have a
    /// job, and jobs another directory has, are left alone. Returns how many changed.
    pub async fn stamp_jobs(&self, dirs: &[(String, JobId)]) -> Result<u64, Error> {
        let sql = "UPDATE items SET job_id = $2, job_name = name WHERE path = $1 \
                   AND job_id IS NULL AND NOT EXISTS (SELECT 1 FROM items WHERE job_id = $2)";
        let mut stamped = 0;
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for (path, job) in dirs {
                let done = sqlx::query(sql).bind(path).bind(job.0).execute(&mut *tx).await?;
                stamped += done.rows_affected();
            }
            tx.commit().await?;
        });
        Ok(stamped)
    }

    /// Records `(virtual_path, item_id)` rows carried over from an imported app, in one
    /// transaction. Existing paths are kept so a resumed import is idempotent.
    pub async fn import_legacy_paths(&self, paths: &[(String, ItemId)]) -> Result<(), Error> {
        if paths.is_empty() {
            return Ok(());
        }
        let sql = "INSERT INTO legacy_paths (virtual_path, item_id) VALUES ($1, $2) \
                   ON CONFLICT (virtual_path) DO NOTHING";
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for (path, item) in paths {
                sqlx::query(sql).bind(path).bind(item.0).execute(&mut *tx).await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    /// The item mapped to an imported app's `virtual_path` (no leading slash), if any.
    pub async fn legacy_path(&self, virtual_path: &str) -> Result<Option<ItemId>, Error> {
        let sql = "SELECT item_id FROM legacy_paths WHERE virtual_path = $1";
        let id: Option<Uuid> = on!(self, pool => {
            sqlx::query_scalar(sql).bind(virtual_path).fetch_optional(pool).await?
        });
        Ok(id.map(ItemId))
    }

    /// All recorded `virtual_path` values, for resuming an interrupted import.
    pub async fn legacy_paths(&self) -> Result<Vec<String>, Error> {
        let sql = "SELECT virtual_path FROM legacy_paths";
        on!(self, pool => {
            Ok(sqlx::query_scalar(sql).fetch_all(pool).await?)
        })
    }
}

#[cfg(test)]
mod tests {
    use infinidysk_core::{ItemId, ItemKind};

    use crate::{Db, Item};

    #[tokio::test]
    async fn legacy_paths_record_resume_and_cascade_on_item_delete() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let file = Item::child(&content, "1.mkv", ItemKind::NzbFile).unwrap();
        db.insert(std::slice::from_ref(&file), &[]).await.unwrap();

        db.import_legacy_paths(&[("tv/1/1.mkv".to_owned(), file.id)])
            .await
            .unwrap();
        // Resuming with the same path keeps the original row.
        db.import_legacy_paths(&[("tv/1/1.mkv".to_owned(), ItemId::new())])
            .await
            .unwrap();
        assert_eq!(db.legacy_path("tv/1/1.mkv").await.unwrap(), Some(file.id));
        assert_eq!(db.legacy_paths().await.unwrap(), ["tv/1/1.mkv"]);

        db.delete_item(file.id).await.unwrap();
        assert_eq!(db.legacy_path("tv/1/1.mkv").await.unwrap(), None);
    }
}
