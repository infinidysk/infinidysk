//! Catalog totals for estimating bucket transfers and backup size, with no network or
//! disk I/O: a few aggregate queries in one read transaction.

use super::{BINDING, Binding, BindingRow, binding, unsigned};
use crate::{Db, Error, Pool, on};

/// A number of repaired articles and their posted bytes, without any header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Articles {
    pub count: u64,
    pub payload_bytes: u64,
}

/// What [`Db::bucket_estimate`] read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Estimate {
    pub binding: Option<Binding>,
    /// Repairs in use that still need an upload: without a verified copy at the bound
    /// destination, or, with none bound, every one still on disk.
    pub pending: Articles,
    /// Every repair in the catalog, in use or not, bucket-only ones included: what a
    /// SQLite backup embeds.
    pub all: Articles,
    /// Repairs whose only copy is in a bucket, bound or not.
    pub bucket_only: Articles,
    /// Encoded object bytes of the bucket-only copies, as recorded when verified.
    pub bucket_only_encoded_bytes: u64,
    /// Local descriptor headers of the bucket-only repairs, as the local store writes them.
    pub bucket_only_header_bytes: u64,
}

/// Count and posted bytes of the `repair_patches p` rows the query selects.
macro_rules! articles {
    () => {
        "SELECT COUNT(*), CAST(COALESCE(SUM(p.end_byte - p.start_byte), 0) AS BIGINT) "
    };
}

/// Repairs `p` with copy `c`, if any, that a bucket upload would still send.
macro_rules! pending {
    ($copy:literal) => {
        concat!(
            articles!(),
            "FROM repair_patches p JOIN blobs b ON b.id = p.nzb_blob \
             LEFT JOIN repair_patch_copies c ON c.patch_id = p.id WHERE ",
            live!(),
            " AND (c.patch_id IS NULL OR ",
            $copy,
            ")"
        )
    };
}

fn articles((count, bytes): (i64, i64)) -> Result<Articles, Error> {
    Ok(Articles {
        count: unsigned(count)?,
        payload_bytes: unsigned(bytes)?,
    })
}

impl Db {
    /// Totals for what enabling, switching off or backing up bucket storage would move.
    /// Reads only the catalog. Pending uploads match [`Db::pending_patch_copies`] in any
    /// mode and without its backoff: failed copies count too.
    pub async fn bucket_estimate(&self) -> Result<Estimate, Error> {
        let mut estimate = Estimate::default();
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_read()).await?;
            let row: Option<BindingRow> = sqlx::query_as(BINDING).fetch_optional(&mut *tx).await?;
            estimate.binding = row.map(binding).transpose()?.flatten();
            let pending: (i64, i64) = match &estimate.binding {
                Some(bound) => sqlx::query_as(pending!(
                    "(c.on_disk AND (c.destination <> $1 OR c.verified_at IS NULL))"))
                    .bind(&bound.destination[..]).fetch_one(&mut *tx).await?,
                None => sqlx::query_as(pending!("c.on_disk")).fetch_one(&mut *tx).await?,
            };
            estimate.pending = articles(pending)?;
            let all: (i64, i64) = sqlx::query_as(concat!(articles!(), "FROM repair_patches p"))
                .fetch_one(&mut *tx).await?;
            estimate.all = articles(all)?;
            let (count, bytes, encoded, headers): (i64, i64, i64, i64) = sqlx::query_as(
                "SELECT COUNT(*), CAST(COALESCE(SUM(p.end_byte - p.start_byte), 0) AS BIGINT), \
                 CAST(COALESCE(SUM(c.encoded_bytes), 0) AS BIGINT), \
                 CAST(COALESCE(SUM(length(p.descriptor)), 0) AS BIGINT) \
                 FROM repair_patch_copies c JOIN repair_patches p ON p.id = c.patch_id WHERE NOT c.on_disk")
                .fetch_one(&mut *tx).await?;
            tx.commit().await?;
            estimate.bucket_only = articles((count, bytes))?;
            estimate.bucket_only_encoded_bytes = unsigned(encoded)?;
            estimate.bucket_only_header_bytes = unsigned(headers)?;
        });
        Ok(estimate)
    }
}
