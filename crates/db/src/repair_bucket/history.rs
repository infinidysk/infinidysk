//! Which bucket objects this install verified at some point. Deleting a repair or an NZB
//! cascades to its catalog references; these rows stay, so the keys are not forgotten.
//!
//! History only. A row does not say that the object still exists, who else uses it or
//! when its last reference went away.

use super::{BINDING, BindingRow, Stored, binding, unsigned};
use crate::{Db, Error, Pool, on};

/// Records one verified object (`$1` destination, `$2` key, `$3` encoded bytes). Run it
/// last in the transaction that commits the verified reference.
pub(super) const RECORD: &str = "INSERT INTO repair_bucket_history (destination, object_key, encoded_bytes) \
     VALUES ($1, $2, $3) ON CONFLICT (destination, object_key) DO NOTHING";

/// History keys at `$1` that no reference table names there. Planned and failed patch
/// copies count as references. Grouping reads each table once on both backends; the
/// reference tables have no index on the key for an anti-join to use.
const UNREFERENCED: &str = "SELECT COUNT(*), CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM (\
     SELECT MAX(encoded_bytes) AS size FROM (\
       SELECT object_key, encoded_bytes, 0 AS referenced FROM repair_bucket_history WHERE destination = $1 \
       UNION ALL SELECT object_key, encoded_bytes, 1 FROM repair_patch_copies WHERE destination = $1 \
       UNION ALL SELECT object_key, encoded_bytes, 1 FROM repair_bucket_sets WHERE destination = $1 \
       UNION ALL SELECT object_key, encoded_bytes, 1 FROM repair_bucket_recovery WHERE destination = $1) k \
     GROUP BY object_key HAVING MAX(referenced) = 0) u";

impl Db {
    /// Dry run: previously verified objects at the bound destination that this catalog no
    /// longer references, and their encoded size when verified. `None` without a binding.
    /// Reads the catalog in one snapshot and never the bucket.
    ///
    /// Never use this to decide that an object may be deleted. Backups, rollback copies
    /// and PostgreSQL dumps may still reference it, a restored catalog may need its
    /// remote parity, and an upload in progress may be about to reference it again.
    ///
    /// It scans the history and every reference, so call it on demand, not from a poll.
    pub async fn unreferenced_bucket_history(&self) -> Result<Option<Stored>, Error> {
        let (objects, bytes): (i64, i64) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_read()).await?;
            let row: Option<BindingRow> = sqlx::query_as(BINDING).fetch_optional(&mut *tx).await?;
            let Some(bound) = row.map(binding).transpose()?.flatten() else {
                tx.commit().await?;
                return Ok(None);
            };
            let row = sqlx::query_as(UNREFERENCED).bind(&bound.destination[..])
                .fetch_one(&mut *tx).await?;
            tx.commit().await?;
            row
        });
        Ok(Some(Stored {
            objects: unsigned(objects)?,
            encoded_bytes: unsigned(bytes)?,
        }))
    }
}
