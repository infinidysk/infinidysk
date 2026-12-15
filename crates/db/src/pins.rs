//! Durable file pin requests. Coverage is checked against the disk at startup.

use crate::{Db, Error, HealthState, Pool, on};
use infinidysk_core::{BlobId, ItemId};
use uuid::Uuid;

#[derive(sqlx::FromRow)]
pub struct CachePin {
    pub item_id: Uuid,
    pub source: String,
    pub expires_at: Option<i64>,
    pub failed: bool,
    pub path: String,
    pub meta_blob: Option<Uuid>,
    pub generation: Option<i64>,
    pub hidden: bool,
}

impl Db {
    pub async fn cache_pins(&self, now: i64) -> Result<Vec<CachePin>, Error> {
        let sql = "SELECT p.item_id, p.source, p.expires_at, \
                   COALESCE(p.failed_blob = i.meta_blob AND p.failed_generation = b.generation, \
                   FALSE) AS failed, i.path, i.meta_blob, b.generation, (i.health_state = $1) AS hidden FROM cache_pins p \
                   JOIN items i ON p.item_id = i.id LEFT JOIN blobs b ON b.id = i.meta_blob \
                   WHERE p.expires_at IS NULL OR p.expires_at > $2 ORDER BY p.item_id, p.source";
        Ok(on!(self, pool => sqlx::query_as(sql)
            .bind(HealthState::Hidden as i16).bind(now).fetch_all(pool).await?))
    }

    /// The layout must still be the one for which we reserved space. A
    /// `ttl_ms` starts after write admission. Returns the saved deadline, or
    /// `None` when the file is no longer at `revision`.
    pub async fn save_cache_pin(
        &self,
        item: ItemId,
        source: &str,
        ttl_ms: Option<i64>,
        revision: (BlobId, i64),
    ) -> Result<Option<Option<i64>>, Error> {
        let _writing = self.write_permit().await;
        let sql = "INSERT INTO cache_pins (item_id, source, expires_at) \
                   SELECT i.id, $2, $3 FROM items i JOIN blobs b ON i.meta_blob = b.id \
                   WHERE i.id = $1 AND b.id = $4 AND b.generation = $5 AND i.health_state <> $6 \
                   ON CONFLICT(item_id,source) DO UPDATE SET expires_at = excluded.expires_at";
        Ok(on!(self, pool => {
            // Taking the write lock first starts the deadline after any wait for
            // another writer. The caller checked `ttl_ms` against an earlier
            // clock, so only a TTL within that wait of the timestamp limit
            // saturates.
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let expiry = ttl_ms.map(|ms| crate::now_ms().saturating_add(ms));
            let saved = sqlx::query(sql).bind(item.0).bind(source).bind(expiry)
                .bind(revision.0.0).bind(revision.1).bind(HealthState::Hidden as i16)
                .execute(&mut *tx).await?.rows_affected() != 0;
            if saved {
                sqlx::query("UPDATE cache_pins SET failed_blob = NULL, failed_generation = NULL \
                             WHERE item_id = $1 AND failed_blob IS NOT NULL")
                    .bind(item.0).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            saved.then_some(expiry)
        }))
    }

    /// The failure applies only while the file stays at `revision`.
    pub async fn fail_cache_pin(&self, item: ItemId, revision: (BlobId, i64)) -> Result<(), Error> {
        let _writing = self.write_permit().await;
        let sql =
            "UPDATE cache_pins SET failed_blob = $2, failed_generation = $3 WHERE item_id = $1";
        on!(self, pool => sqlx::query(sql).bind(item.0).bind(revision.0.0).bind(revision.1)
            .execute(pool).await?.rows_affected());
        Ok(())
    }

    /// A rebuilt request finished on `revision`.
    pub async fn clear_cache_pin_failure(
        &self,
        item: ItemId,
        revision: (BlobId, i64),
    ) -> Result<(), Error> {
        let _writing = self.write_permit().await;
        let sql = "UPDATE cache_pins SET failed_blob = NULL, failed_generation = NULL \
                   WHERE item_id = $1 AND failed_blob = $2 AND failed_generation = $3";
        on!(self, pool => sqlx::query(sql).bind(item.0).bind(revision.0.0).bind(revision.1)
            .execute(pool).await?.rows_affected());
        Ok(())
    }

    pub async fn remove_cache_pin(&self, item: ItemId, source: &str) -> Result<(), Error> {
        let _writing = self.write_permit().await;
        on!(self, pool => sqlx::query("DELETE FROM cache_pins WHERE item_id = $1 AND source = $2")
            .bind(item.0).bind(source).execute(pool).await?.rows_affected());
        Ok(())
    }

    pub async fn expire_cache_pins(&self, now: i64) -> Result<(), Error> {
        let _writing = self.write_permit().await;
        on!(self, pool => sqlx::query("DELETE FROM cache_pins WHERE expires_at <= $1")
            .bind(now).execute(pool).await?.rows_affected());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Item;
    use infinidysk_core::ItemKind;

    #[tokio::test]
    async fn cache_pin_sources_expire_retry_and_follow_item_deletion() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let root = db.item_by_path("/content").await.unwrap().unwrap();
        let mut file = Item::child(&root, "item", ItemKind::NzbFile).unwrap();
        let id = file.id;
        let blob = BlobId::new();
        file.meta_blob = Some(blob);
        db.insert(&[file], &[(blob, b"data")]).await.unwrap();
        let rev = db.item_meta_generation(id).await.unwrap().unwrap();
        assert_eq!(
            db.save_cache_pin(id, "old", None, (rev.0, rev.1 + 1))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            db.save_cache_pin(id, "manual", None, rev).await.unwrap(),
            Some(None)
        );
        let before = crate::now_ms();
        let app = db
            .save_cache_pin(id, "app", Some(5_000), rev)
            .await
            .unwrap();
        let deadline = app.flatten().unwrap();
        assert!((before + 5_000..=crate::now_ms() + 5_000).contains(&deadline));
        db.fail_cache_pin(id, rev).await.unwrap();
        assert!(db.cache_pins(0).await.unwrap().iter().all(|p| p.failed));
        db.clear_cache_pin_failure(id, (rev.0, rev.1 + 1))
            .await
            .unwrap();
        assert!(
            db.cache_pins(0).await.unwrap().iter().all(|p| p.failed),
            "another revision's recovery keeps the failure"
        );
        db.clear_cache_pin_failure(id, rev).await.unwrap();
        assert!(db.cache_pins(0).await.unwrap().iter().all(|p| !p.failed));
        db.fail_cache_pin(id, rev).await.unwrap();
        db.update_blob(blob, b"repaired").await.unwrap();
        assert!(
            db.cache_pins(0).await.unwrap().iter().all(|p| !p.failed),
            "a failure applies only to the revision that failed"
        );
        let rev = db.item_meta_generation(id).await.unwrap().unwrap();
        db.fail_cache_pin(id, rev).await.unwrap();
        let deadline = db
            .save_cache_pin(id, "app", Some(10), rev)
            .await
            .unwrap()
            .flatten()
            .unwrap();
        let live = db.cache_pins(deadline - 1).await.unwrap();
        assert_eq!(live.len(), 2);
        assert!(live.iter().all(|p| !p.failed));
        db.expire_cache_pins(deadline).await.unwrap();
        let left = db.cache_pins(0).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].source, "manual");
        db.delete_item(id).await.unwrap();
        assert!(db.cache_pins(0).await.unwrap().is_empty());
    }
}
