//! The known PAR2 set inventory of an NZB generation: every set one full discovery pass
//! found, recorded before any of that generation's indexes upload.
//!
//! A saved index proves one set; it cannot say which sets exist. Repair seeds read the
//! inventory to know a multi-set source is complete, and the indexes to skip discovery
//! of the sets they cover. An empty inventory is unknown and keeps provider discovery on.

use infinidysk_core::BlobId;
use uuid::Uuid;

use super::{Binding, MAX_SETS, id16, owned_source, owner_id};
use crate::{Db, Error, Pool, on, repair::Source};

impl Db {
    /// Adds the sets of one full discovery pass of `source` to its inventory. Known
    /// membership only grows: a pass that misses a set keeps it. Drops the inventory of
    /// the blob's other generations. False when the binding is stale or not active, or
    /// the owner no longer uses this generation. An inventory past `MAX_SETS` distinct
    /// sets changes nothing.
    pub async fn record_set_inventory(
        &self,
        binding: &Binding,
        source: &Source,
        sets: &[[u8; 16]],
    ) -> Result<bool, Error> {
        if sets.is_empty() {
            return Err(Error::BucketReference("set inventory"));
        }
        if sets.len() > MAX_SETS {
            return Err(Error::RepairBounds("set inventory"));
        }
        let max = i64::try_from(MAX_SETS).expect("1024 fits i64");
        let postgres = matches!(self.pool, Pool::Postgres(_));
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // Serialize the bound check across writers, as for recovery packets.
            let lock = if postgres { concat!(hold!(), " FOR UPDATE") } else { hold!() };
            let held: Option<i16> = sqlx::query_scalar(lock)
                .bind(&binding.destination[..]).bind(binding.revision).fetch_optional(&mut *tx).await?;
            let owned: Option<i64> = sqlx::query_scalar(owned_source(source.owner))
                .bind(source.nzb.0).bind(source.generation).bind(owner_id(source.owner))
                .fetch_optional(&mut *tx).await?;
            if held.is_none() || owned.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            sqlx::query("DELETE FROM repair_bucket_inventory WHERE nzb_blob = $1 AND generation <> $2")
                .bind(source.nzb.0).bind(source.generation).execute(&mut *tx).await?;
            for set in sets {
                sqlx::query("INSERT INTO repair_bucket_inventory (id, nzb_blob, generation, set_id) \
                     VALUES ($1, $2, $3, $4) ON CONFLICT (nzb_blob, generation, set_id) DO NOTHING")
                    .bind(Uuid::now_v7()).bind(source.nzb.0).bind(source.generation).bind(&set[..])
                    .execute(&mut *tx).await?;
            }
            let known: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM repair_bucket_inventory WHERE nzb_blob = $1 AND generation = $2")
                .bind(source.nzb.0).bind(source.generation).fetch_one(&mut *tx).await?;
            if known > max {
                tx.rollback().await?;
                return Err(Error::RepairBounds("set inventory"));
            }
            tx.commit().await?;
        });
        Ok(true)
    }

    /// The recorded inventory of an unchanged NZB generation, by set ID. Empty means
    /// unknown. Independent of [`Db::bucket_sets`]: a missing index never shrinks it.
    pub async fn set_inventory(
        &self,
        nzb: BlobId,
        generation: i64,
    ) -> Result<Vec<[u8; 16]>, Error> {
        let limit = i64::try_from(MAX_SETS + 1).expect("1025 fits i64");
        let rows: Vec<Vec<u8>> = on!(self, pool => sqlx::query_scalar(
            "SELECT i.set_id FROM repair_bucket_inventory i JOIN blobs b ON b.id = i.nzb_blob \
             AND b.generation = i.generation WHERE i.nzb_blob = $1 AND i.generation = $2 \
             ORDER BY i.set_id LIMIT $3")
            .bind(nzb.0).bind(generation).bind(limit).fetch_all(pool).await?);
        if rows.len() > MAX_SETS {
            return Err(Error::RepairBounds("set inventory"));
        }
        rows.into_iter().map(id16).collect()
    }
}
