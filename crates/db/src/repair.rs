//! Committed references to immutable repair files. File durability belongs to the caller.

use std::collections::HashMap;

use infinidysk_core::{
    BlobId, ByteRange, ItemId, JobId,
    repair::{self, Omitted, Patch},
};
use sqlx::Connection as _;
use uuid::Uuid;

use crate::{
    DELETE_UNUSED_BLOB, Db, Error, Ordering, Pool, RELEASE_NZB, now_ms, on,
    repair_bucket::MAX_FILE_REPAIRS,
    repair_jobs::{Claim, Settlement, WAKE_ITEMS, close_claim},
};

/// Bound the descriptors held for one atomic publication.
pub const MAX_PATCHES: usize = 1024;

/// Visit the patches in an offline SQLite rollback copy without migrating
/// it. The caller excludes writers and checks for journals before opening.
/// Discard the entire result if a read fails or the visitor stops early.
pub async fn rollback_patch_ids(
    path: &std::path::Path,
    mut visit: impl FnMut(infinidysk_core::PatchId) -> bool,
) -> Result<(), Error> {
    use futures_util::TryStreamExt as _;
    use sqlx::{ConnectOptions as _, sqlite::SqliteConnectOptions};

    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .immutable(true)
        .connect()
        .await?;
    let (version, dirty, patches): (i64, bool, bool) = sqlx::query_as(
        "SELECT MAX(version), EXISTS(SELECT 1 FROM _sqlx_migrations WHERE NOT success), \
         EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'repair_patches') \
         FROM _sqlx_migrations",
    )
    .fetch_one(&mut conn)
    .await?;
    // Migration 10 introduced repair_patches. A contradictory catalog
    // cannot prove which repairs the saved database needs.
    if dirty
        || !(1..=crate::latest_sqlite_schema()).contains(&version)
        || patches != (version >= 10)
    {
        return Err(Error::Corrupt("unrecognized rollback database version"));
    }
    if patches {
        // A damaged covering index can disagree with the row read by article ID.
        // A malformed ID fails decoding without buffering an oversized value.
        let mut rows = sqlx::query_scalar::<_, Uuid>(
            "SELECT CASE WHEN typeof(id) = 'blob' AND length(id) = 16 THEN id END FROM repair_patches NOT INDEXED",
        ).fetch(&mut conn);
        while let Some(id) = rows.try_next().await? {
            if !visit(infinidysk_core::PatchId(id)) {
                return Err(Error::Interrupted);
            }
        }
    }
    conn.close().await?;
    Ok(())
}

/// Changed repair bytes start structural evidence over; the hold stays until a walk clears it.
const FORGET_DEFECTS: &str = "UPDATE media_probes SET defect_offset = NULL, defect_size = NULL, \
     defect_seen_at = NULL, defect_source = NULL \
     WHERE item_id IN (SELECT id FROM items WHERE nzb_blob = $1)";

/// Replace repaired metadata only while the item still owns it at the captured generations.
const REPAIRED_METADATA: &str = "UPDATE blobs SET data = $2, generation = generation + 1 \
     WHERE id = $1 AND generation = $3 \
     AND EXISTS (SELECT 1 FROM items i JOIN blobs n ON n.id = i.nzb_blob \
     WHERE i.id = $4 AND i.meta_blob = $1 AND n.id = $5 AND n.generation = $6)";

/// The state of claim `$1`/`$2` while it still repairs NZB `$3` at generation `$4`.
const CLAIM_STATE: &str = "SELECT state FROM repair_jobs WHERE id = $1 AND claim_generation = $2 \
     AND nzb_blob = $3 AND generation = $4 AND verify_only = FALSE";

const SETTLE_CLAIM: &str = "UPDATE repair_jobs SET state = $3, reason = $4, outcome = 0, \
     verified_bytes = $5, transferred_bytes = $6, stored_bytes = $7, completed_requests = $8, \
     missing_requests = $9, updated_at = $10, next_at = $10, \
     duration_ms = duration_ms + CASE WHEN started_at IS NULL OR started_at > $10 THEN 0 \
     ELSE $10 - started_at END, started_at = NULL \
     WHERE id = $1 AND claim_generation = $2 AND state = 1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    Item(ItemId),
    Queue(JobId),
}

/// Captured before reading source bytes. Metadata changes invalidate publication;
/// already published bytes remain usable while their original NZB is unchanged and owned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub(crate) owner: Owner,
    pub(crate) nzb: BlobId,
    pub(crate) generation: i64,
    pub(crate) metadata: Option<(BlobId, i64)>,
}

impl Source {
    pub const fn nzb(&self) -> BlobId {
        self.nzb
    }

    pub const fn generation(&self) -> i64 {
        self.generation
    }
}

/// The repairs committed for one NZB generation.
#[derive(Clone, Debug, Default)]
pub struct Committed {
    /// Articles the NZB does not list, by their exact posted range.
    pub omitted: Vec<Omitted>,
    /// Articles the NZB lists, by message ID.
    pub listed: HashMap<String, repair::Source>,
}

pub(crate) const ITEM: &str = "SELECT b.id, b.generation, m.id, m.generation FROM items i \
    JOIN blobs b ON b.id = i.nzb_blob JOIN blobs m ON m.id = i.meta_blob \
    WHERE i.id = $1 AND i.kind <> 1";
pub(crate) const QUEUE: &str = "SELECT b.id, b.generation FROM queue q \
    JOIN blobs b ON b.id = q.nzb_blob WHERE q.id = $1";

// Leaving Repairing (4) makes the file checkable. Give those checks a new
// revision, but remember the Arr step's revision across further resets and
// wake-ups. Hidden (5) files stay hidden and keep their reconciliation step.
macro_rules! reset_patch_items {
    ($filter:literal) => {
        concat!(
            "UPDATE items SET reset_repair_request = CASE WHEN health_state = 4 THEN repair_request \
             ELSE reset_repair_request END, \
             repair_request = repair_request + CASE WHEN health_state = 5 THEN 0 ELSE 1 END, \
             health_state = CASE WHEN health_state = 5 THEN 5 ELSE 0 END, \
             next_health_check = 0, recheck_requested = CASE WHEN recheck_requested = 2 THEN 2 ELSE 1 END, \
             blocklist_arr = NULL, blocklist_since = NULL, \
             user_action = CASE WHEN health_state = 6 THEN NULL ELSE user_action END, \
             user_action_at = CASE WHEN health_state = 6 THEN NULL ELSE user_action_at END \
             WHERE health_state <> 7 AND ", $filter
        )
    };
}
pub(super) use reset_patch_items;

macro_rules! capture {
    ($executor:expr, $owner:expr) => {
        match $owner {
            $crate::repair::Owner::Item(id) => {
                let row: Option<(uuid::Uuid, i64, uuid::Uuid, i64)> =
                    sqlx::query_as($crate::repair::ITEM)
                        .bind(id.0)
                        .fetch_optional($executor)
                        .await?;
                row.map(|(nzb, generation, meta, version)| $crate::repair::Source {
                    owner: $owner,
                    nzb: infinidysk_core::BlobId(nzb),
                    generation,
                    metadata: Some((infinidysk_core::BlobId(meta), version)),
                })
            }
            $crate::repair::Owner::Queue(id) => {
                let row: Option<(uuid::Uuid, i64)> = sqlx::query_as($crate::repair::QUEUE)
                    .bind(id.0)
                    .fetch_optional($executor)
                    .await?;
                row.map(|(nzb, generation)| $crate::repair::Source {
                    owner: $owner,
                    nzb: infinidysk_core::BlobId(nzb),
                    generation,
                    metadata: None,
                })
            }
        }
    };
}
pub(crate) use capture;

// Every lookup checks current NZB bytes and a live source owner in the same statement.
macro_rules! active {
    () => {
        " FROM repair_patches p JOIN blobs b ON b.id = p.nzb_blob \
         WHERE p.nzb_blob = $1 AND p.generation = $2 AND b.generation = p.generation \
         AND (EXISTS (SELECT 1 FROM items WHERE nzb_blob = b.id) \
           OR EXISTS (SELECT 1 FROM queue WHERE nzb_blob = b.id)) "
    };
}

macro_rules! columns {
    () => {
        "SELECT p.id, p.set_id, p.file_id, p.start_byte, p.end_byte, p.message_id, p.descriptor"
    };
}

#[derive(sqlx::FromRow)]
pub(super) struct Row {
    pub(super) id: Uuid,
    set_id: Vec<u8>,
    file_id: Vec<u8>,
    start_byte: i64,
    end_byte: i64,
    message_id: Option<String>,
    descriptor: Vec<u8>,
}

/// Startup checks each descriptor independently. Read payloads only for the rows
/// that actually have them, one at a time, even after a large offline restore.
pub struct StartupRepair {
    pub id: infinidysk_core::PatchId,
    pub patch: Result<Patch, Error>,
    pub embedded: bool,
    /// Local presence, only for a verified copy at the bound destination.
    pub on_disk: Option<bool>,
}

/// A dropped caller must not cancel a COMMIT that may land without its cache invalidation.
async fn owned<T>(task: tokio::task::JoinHandle<Result<T, Error>>) -> Result<T, Error> {
    match task.await {
        Ok(result) => result,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => Err(Error::Interrupted),
        },
    }
}

pub(super) fn decode(row: &Row) -> Result<Patch, Error> {
    let patch = Patch::decode(&row.descriptor)?;
    if patch.id.0 != row.id
        || patch.source.set.as_slice() != row.set_id
        || patch.source.file.as_slice() != row.file_id
        || i64::try_from(patch.source.range.start) != Ok(row.start_byte)
        || i64::try_from(patch.source.range.end) != Ok(row.end_byte)
        || patch.source.message_id != row.message_id
    {
        return Err(Error::Corrupt("repair descriptor differs from its index"));
    }
    Ok(patch)
}

impl Db {
    /// Keep a damaged inner NZB as the queued repair source before parking its import.
    /// Returns the new NZB blob, or `None` when the source changed. The job keeps the
    /// submitted NZB's content hash, so resubmitting that NZB still finds this job.
    pub async fn replace_queued_repair_nzb(
        &self,
        source: &Source,
        encoded: &[u8],
        nzb_size: u64,
        total_bytes: u64,
        file_name: &str,
    ) -> Result<Option<BlobId>, Error> {
        let Owner::Queue(job) = source.owner else {
            return Err(Error::RepairBounds("queued repair owner"));
        };
        let total = i64::try_from(total_bytes).map_err(|_| Error::RepairBounds("NZB size"))?;
        let size = i64::try_from(nzb_size).map_err(|_| Error::RepairBounds("NZB size"))?;
        let replacement = BlobId::new();
        let changed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if matches!(self.pool, Pool::Postgres(_)) {
                sqlx::query("SELECT id FROM queue WHERE id = $1 FOR UPDATE").bind(job.0).execute(&mut *tx).await?;
                sqlx::query("SELECT id FROM blobs WHERE id = $1 FOR UPDATE").bind(source.nzb.0).execute(&mut *tx).await?;
            }
            if capture!(&mut *tx, source.owner) != Some(source.clone()) {
                tx.rollback().await?;
                return Ok(None);
            }
            sqlx::query("INSERT INTO blobs (id, data) VALUES ($1, $2)")
                .bind(replacement.0).bind(encoded).execute(&mut *tx).await?;
            sqlx::query("UPDATE queue SET nzb_blob = $2, total_bytes = $3, file_name = $4, nzb_size = $5, waiting_par2_job = NULL WHERE id = $1")
                .bind(job.0).bind(replacement.0).bind(total).bind(file_name).bind(size).execute(&mut *tx).await?;
            crate::release_nzb!(self, tx, source.nzb.0);
            tx.commit().await?;
            true
        });
        if changed {
            self.listing_changed(|| crate::ListingChange::Nzbs);
            self.notify(crate::Change::Queue);
        }
        Ok(changed.then_some(replacement))
    }

    /// Bound compressed source allocation before loading it from either database.
    pub async fn repair_blob(&self, id: BlobId, limit: i64) -> Result<Option<Vec<u8>>, Error> {
        Ok(
            on!(self, pool => sqlx::query_scalar("SELECT data FROM blobs WHERE id = $1 AND length(data) <= $2")
            .bind(id.0).bind(limit).fetch_optional(pool).await?),
        )
    }
    pub async fn patch_nzb(&self, id: infinidysk_core::PatchId) -> Result<Option<BlobId>, Error> {
        let id: Option<Uuid> = on!(self, pool => sqlx::query_scalar("SELECT nzb_blob FROM repair_patches WHERE id = $1")
            .bind(id.0).fetch_optional(pool).await?);
        Ok(id.map(BlobId))
    }

    pub async fn drain_repair_writes(&self) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if matches!(self.pool, Pool::Postgres(_)) {
                sqlx::query("LOCK TABLE repair_patches IN SHARE MODE").execute(&mut *tx).await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    /// Makes every file of the NZB that owns repair `id` due for a check, forgetting any
    /// blocklisted release: the repaired metadata starts a new repair.
    pub async fn recheck_missing_repair(&self, id: infinidysk_core::PatchId) -> Result<(), Error> {
        let sql =
            reset_patch_items!("nzb_blob = (SELECT nzb_blob FROM repair_patches WHERE id = $1)");
        on!(self, pool => sqlx::query(sql)
            .bind(id.0).execute(pool).await?.rows_affected());
        Ok(())
    }
    /// Catalog order is stable across deletion; at most 64 descriptors per page.
    pub async fn repair_files(
        &self,
        after: Option<infinidysk_core::PatchId>,
    ) -> Result<Vec<Patch>, Error> {
        let rows: Vec<Row> = on!(self, pool => match after {
            Some(id) => sqlx::query_as(concat!(columns!(), " FROM repair_patches p WHERE p.id > $1 ORDER BY p.id LIMIT 64")).bind(id.0).fetch_all(pool).await?,
            None => sqlx::query_as(concat!(columns!(), " FROM repair_patches p ORDER BY p.id LIMIT 64")).fetch_all(pool).await?,
        });
        rows.iter().map(decode).collect()
    }

    pub async fn startup_repairs(
        &self,
        after: Option<infinidysk_core::PatchId>,
    ) -> Result<Vec<StartupRepair>, Error> {
        #[derive(sqlx::FromRow)]
        struct Entry {
            #[sqlx(flatten)]
            row: Row,
            embedded: bool,
            on_disk: Option<bool>,
        }
        const PAGE: &str = concat!(
            columns!(),
            ", p.backup_payload IS NOT NULL AS embedded, c.on_disk FROM repair_patches p \
             LEFT JOIN repair_patch_copies c ON c.patch_id = p.id AND c.verified_at IS NOT NULL \
             AND c.destination = (SELECT destination FROM repair_bucket WHERE id = 1) \
             WHERE p.id >= $1 AND (p.id > $1 OR $2) ORDER BY p.id LIMIT 64"
        );
        let rows: Vec<Entry> = on!(self, pool => sqlx::query_as(PAGE)
            .bind(after.map_or(Uuid::nil(), |id| id.0)).bind(after.is_none()).fetch_all(pool).await?);
        Ok(rows
            .iter()
            .map(|entry| StartupRepair {
                id: infinidysk_core::PatchId(entry.row.id),
                patch: decode(&entry.row),
                embedded: entry.embedded,
                on_disk: entry.on_disk,
            })
            .collect())
    }

    pub async fn repair_payload(
        &self,
        id: infinidysk_core::PatchId,
    ) -> Result<Option<Vec<u8>>, Error> {
        Ok(on!(self, pool => sqlx::query_scalar::<_, Option<Vec<u8>>>("SELECT backup_payload FROM repair_patches WHERE id = $1")
            .bind(id.0).fetch_optional(pool).await?).flatten())
    }

    /// Backup copies embed payloads. Live catalogs clear them only after durable restore.
    pub async fn set_repair_payload(
        &self,
        patch: &Patch,
        data: Option<&[u8]>,
    ) -> Result<(), Error> {
        if let Some(data) = data {
            use sha2::{Digest as _, Sha256};
            if data.len() as u64 != patch.source.range.len()
                || <[u8; 32]>::from(Sha256::digest(data)) != patch.sha256
            {
                return Err(Error::Corrupt(
                    "backup repair payload differs from its descriptor",
                ));
            }
        }
        // Backups embed payloads into a SQLite copy; a full disk there must read as one.
        let sqlite = matches!(self.pool, Pool::Sqlite(_));
        on!(self, pool => sqlx::query("UPDATE repair_patches SET backup_payload = $2 WHERE id = $1 AND descriptor = $3")
            .bind(patch.id.0).bind(data).bind(patch.encode()?).execute(pool).await
            .map_err(|error| if sqlite { crate::backup::sqlite_error(error) } else { error.into() })?
            .rows_affected());
        Ok(())
    }

    pub async fn remove_unused_patch(&self, id: infinidysk_core::PatchId) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query(
            "DELETE FROM repair_patches WHERE id = $1 AND NOT EXISTS (SELECT 1 FROM blobs b WHERE b.id = repair_patches.nzb_blob \
             AND b.generation = repair_patches.generation AND (EXISTS (SELECT 1 FROM items WHERE nzb_blob = b.id) \
             OR EXISTS (SELECT 1 FROM queue WHERE nzb_blob = b.id)))",
        ).bind(id.0).execute(pool).await?.rows_affected())
            > 0)
    }
    /// Drop one reference, live or not, so the store can evict its file. Items reading
    /// its source are checked again; they are returned for the caller's eviction log.
    pub async fn evict_patch(
        &self,
        id: infinidysk_core::PatchId,
    ) -> Result<Vec<(ItemId, String)>, Error> {
        let db = self.clone();
        owned(tokio::spawn(async move { db.drop_patch(id).await })).await
    }

    async fn drop_patch(
        &self,
        id: infinidysk_core::PatchId,
    ) -> Result<Vec<(ItemId, String)>, Error> {
        let _commit = self.repair_commits.write().await;
        let items: Vec<(Uuid, String)> = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let nzb: Option<Uuid> = sqlx::query_scalar("DELETE FROM repair_patches WHERE id = $1 RETURNING nzb_blob")
                .bind(id.0).fetch_optional(&mut *tx).await?;
            let Some(nzb) = nzb else {
                tx.rollback().await?;
                return Ok(Vec::new());
            };
            let items = sqlx::query_as(reset_patch_items!("nzb_blob = $1 AND kind <> 1 RETURNING id, path"))
                .bind(nzb).fetch_all(&mut *tx).await?;
            sqlx::query(FORGET_DEFECTS).bind(nzb).execute(&mut *tx).await?;
            let committed = tx.commit().await;
            self.blob_epoch.fetch_add(1, Ordering::Release);
            self.repair_epoch.fetch_add(1, Ordering::Release);
            committed?;
            items
        });
        Ok(items
            .into_iter()
            .map(|(id, path)| (ItemId(id), path))
            .collect())
    }

    /// Publish recovered proof/layout metadata under the same owner/blob source check.
    /// Only the running `check` that produced it moves to the new metadata generation;
    /// other checks keep the generation they read, so their results never cover it.
    pub async fn publish_repair_metadata(
        &self,
        source: &Source,
        data: &[u8],
        check: Option<Claim>,
    ) -> Result<bool, Error> {
        let (db, source, data) = (self.clone(), source.clone(), data.to_vec());
        owned(tokio::spawn(async move {
            db.write_repair_metadata(&source, &data, check).await
        }))
        .await
    }

    async fn write_repair_metadata(
        &self,
        source: &Source,
        data: &[u8],
        check: Option<Claim>,
    ) -> Result<bool, Error> {
        let Some((meta, generation)) = source.metadata else {
            return Ok(false);
        };
        let Owner::Item(item) = source.owner else {
            return Ok(false);
        };
        let changed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if matches!(self.pool, Pool::Postgres(_)) {
                sqlx::query("SELECT id FROM items WHERE id = $1 FOR UPDATE").bind(item.0).execute(&mut *tx).await?;
                sqlx::query("SELECT id FROM blobs WHERE id = $1 OR id = $2 ORDER BY id FOR UPDATE")
                    .bind(source.nzb.0).bind(meta.0).execute(&mut *tx).await?;
            }
            let changed = sqlx::query(REPAIRED_METADATA)
            .bind(meta.0).bind(data).bind(generation).bind(item.0).bind(source.nzb.0).bind(source.generation)
            .execute(&mut *tx).await?.rows_affected();
            if changed > 0 && let Some(check) = check {
                let matched = sqlx::query("UPDATE repair_jobs SET meta_generation = meta_generation + 1 WHERE id = $6 AND claim_generation = $7 AND item_id = $1 AND meta_blob = $2 AND meta_generation = $3 AND generation = $4 AND nzb_blob = $5 AND state = 1 AND verify_only = TRUE")
                    .bind(item.0).bind(meta.0).bind(generation).bind(source.generation).bind(source.nzb.0)
                    .bind(check.id).bind(check.generation).execute(&mut *tx).await?.rows_affected();
                if matched == 0 {
                    tx.rollback().await?;
                    return Ok(false);
                }
            }
            let committed = tx.commit().await;
            if changed > 0 {
                self.blob_epoch.fetch_add(1, Ordering::Release);
            }
            committed?;
            changed
        });
        Ok(changed > 0)
    }
    /// Capture a queued original and its generation in one SQL snapshot.
    pub async fn queued_repair_nzb(
        &self,
        job: JobId,
        nzb: BlobId,
    ) -> Result<Option<(Source, Vec<u8>)>, Error> {
        let row: Option<(i64, Vec<u8>)> = on!(self, pool => sqlx::query_as(
            "SELECT b.generation, b.data FROM queue q JOIN blobs b ON b.id = q.nzb_blob \
             WHERE q.id = $1 AND q.nzb_blob = $2")
            .bind(job.0).bind(nzb.0).fetch_optional(pool).await?);
        Ok(row.map(|(generation, bytes)| {
            (
                Source {
                    owner: Owner::Queue(job),
                    nzb,
                    generation,
                    metadata: None,
                },
                bytes,
            )
        }))
    }

    /// Bind an omitted-article layout to the NZB generation from the same SQL snapshot.
    /// Expected links prevent an old VFS node from using a replacement item's source.
    pub async fn repair_metadata(
        &self,
        item: ItemId,
        meta: BlobId,
        nzb: BlobId,
    ) -> Result<Option<(i64, Vec<u8>)>, Error> {
        self.repair_metadata_limited(item, meta, nzb, i64::MAX)
            .await
    }

    pub async fn repair_metadata_limited(
        &self,
        item: ItemId,
        meta: BlobId,
        nzb: BlobId,
        limit: i64,
    ) -> Result<Option<(i64, Vec<u8>)>, Error> {
        Ok(on!(self, pool => sqlx::query_as(
            "SELECT b.generation, m.data FROM items i \
             JOIN blobs b ON b.id = i.nzb_blob JOIN blobs m ON m.id = i.meta_blob \
             WHERE i.id = $1 AND i.meta_blob = $2 AND i.nzb_blob = $3 AND i.kind <> 1 AND length(m.data) <= $4")
            .bind(item.0).bind(meta.0).bind(nzb.0).bind(limit).fetch_optional(pool).await?))
    }

    /// Like [`Db::repair_metadata`], with the metadata blob's generation instead of its bytes.
    pub async fn repair_generations(
        &self,
        item: ItemId,
        meta: BlobId,
        nzb: BlobId,
    ) -> Result<Option<(i64, i64)>, Error> {
        Ok(on!(self, pool => sqlx::query_as(
            "SELECT b.generation, m.generation FROM items i \
             JOIN blobs b ON b.id = i.nzb_blob JOIN blobs m ON m.id = i.meta_blob \
             WHERE i.id = $1 AND i.meta_blob = $2 AND i.nzb_blob = $3 AND i.kind <> 1")
            .bind(item.0).bind(meta.0).bind(nzb.0).fetch_optional(pool).await?))
    }

    /// What a queue retry must place, or check in full, before it trusts the original
    /// listing. The reader still verifies the exact key and payload on use.
    pub async fn committed_repairs(&self, source: &Source) -> Result<Committed, Error> {
        let rows: Vec<Row> = on!(self, pool => sqlx::query_as(concat!(columns!(), active!(),
            "ORDER BY p.start_byte LIMIT $3"))
            .bind(source.nzb.0).bind(source.generation)
            .bind(i64::try_from(MAX_FILE_REPAIRS + 1).expect("65537 fits i64"))
            .fetch_all(pool).await?);
        if rows.len() > MAX_FILE_REPAIRS {
            return Err(Error::RepairBounds("repaired article count"));
        }
        let mut committed = Committed::default();
        for row in &rows {
            let patch = decode(row)?.source;
            if let Some(id) = patch.message_id.clone() {
                committed.listed.insert(id, patch);
            } else {
                committed.omitted.push(Omitted {
                    nzb: source.nzb,
                    generation: source.generation,
                    set: patch.set,
                    file: patch.file,
                    range: patch.range,
                    file_length: patch.file_length,
                });
            }
        }
        Ok(committed)
    }

    /// Exact omitted article only, never a global empty-message-ID lookup or an overlap.
    pub async fn omitted_patch(&self, key: &Omitted) -> Result<Option<Patch>, Error> {
        if key.generation < 0
            || key.range.is_empty()
            || key.range.end > key.file_length
            || key.range.end > i64::MAX as u64
        {
            return Err(Error::RepairBounds("omitted article identity"));
        }
        let row: Option<Row> = on!(self, pool => sqlx::query_as(concat!(columns!(), active!(),
            "AND p.set_id = $3 AND p.file_id = $4 AND p.start_byte = $5 AND p.end_byte = $6 \
             AND p.message_id IS NULL"))
            .bind(key.nzb.0).bind(key.generation).bind(key.set.as_slice()).bind(key.file.as_slice())
            .bind(i64::try_from(key.range.start).expect("validated SQL offset"))
            .bind(i64::try_from(key.range.end).expect("validated SQL offset"))
            .fetch_optional(pool).await?);
        let patch = row.as_ref().map(decode).transpose()?;
        if patch
            .as_ref()
            .is_some_and(|p| p.source.file_length != key.file_length)
        {
            return Err(Error::Corrupt(
                "omitted article length differs from its proof",
            ));
        }
        Ok(patch)
    }

    /// Conservative fast path for this database owner and its clones. False is known
    /// empty; true may include failed publications or references no longer eligible.
    pub fn may_have_repairs(&self) -> bool {
        self.repair_present.load(Ordering::Acquire)
    }

    /// Every stored article repair, eligible or not: a superset for cheap read misses.
    pub async fn repair_message_ids(&self) -> Result<Vec<String>, Error> {
        Ok(on!(self, pool => sqlx::query_scalar(
            "SELECT DISTINCT message_id FROM repair_patches WHERE message_id IS NOT NULL")
            .fetch_all(pool).await?))
    }

    /// Named-article candidates across current owners. Callers must reject different
    /// payload/range identities before selecting a local file; message IDs alone do not
    /// justify choosing between conflicting repairs.
    pub async fn article_repairs(&self, message_id: &str) -> Result<Vec<Patch>, Error> {
        let rows: Vec<Row> = on!(self, pool => sqlx::query_as(
            concat!(columns!(),
                " FROM repair_patches p JOIN blobs b ON b.id = p.nzb_blob \
                 WHERE p.message_id = $1 AND b.generation = p.generation \
                 AND (EXISTS (SELECT 1 FROM items WHERE nzb_blob = b.id) \
                   OR EXISTS (SELECT 1 FROM queue WHERE nzb_blob = b.id)) \
                 ORDER BY p.id LIMIT $2"))
            .bind(message_id).bind(i64::try_from(MAX_PATCHES + 1).expect("1025 fits i64"))
            .fetch_all(pool).await?);
        if rows.len() > MAX_PATCHES {
            return Err(Error::RepairBounds("article candidates"));
        }
        rows.iter().map(decode).collect()
    }

    pub async fn repair_source(&self, owner: Owner) -> Result<Option<Source>, Error> {
        Ok(on!(self, pool => capture!(pool, owner)))
    }

    /// Publish one bounded batch atomically. Transfer write admission and all durability
    /// receipts in `guard` after verifying the reconstructed source bytes.
    /// False means the source changed or disappeared. Errors never publish a partial batch.
    /// An uncertain commit may have succeeded. Retry the same IDs; retain files until
    /// reference reconciliation proves they can be removed.
    pub async fn publish_patches(
        &self,
        guard: impl Send + 'static,
        source: &Source,
        patches: &[Patch],
    ) -> Result<bool, Error> {
        self.publish_repair(guard, source, patches, None).await
    }

    /// [`publish_patches`](Self::publish_patches) plus the repaired file metadata in the
    /// same transaction, so neither becomes visible without the other. A retry after an
    /// uncertain COMMIT returns true when it finds exactly this publication committed.
    pub async fn publish_repair(
        &self,
        guard: impl Send + 'static,
        source: &Source,
        patches: &[Patch],
        metadata: Option<&[u8]>,
    ) -> Result<bool, Error> {
        let updates = metadata
            .map(|data| (source.clone(), data.to_vec()))
            .into_iter()
            .collect();
        self.publish_replacements(guard, source, patches, updates, Vec::new(), None)
            .await
    }

    /// [`publish_repair`](Self::publish_repair) for many files. With `settlement`, only its
    /// running claim may publish, and the same transaction saves the job's result: repaired
    /// with patches, verified without. False leaves the claim running or already ended. Only
    /// a claim that ended in that state may replay its batch; a deferred one needs a new pass.
    pub async fn publish_replacements(
        &self,
        guard: impl Send + 'static,
        source: &Source,
        patches: &[Patch],
        metadata: Vec<(Source, Vec<u8>)>,
        replacements: Vec<(infinidysk_core::PatchId, infinidysk_core::PatchId)>,
        settlement: Option<Settlement>,
    ) -> Result<bool, Error> {
        if (patches.is_empty() && (metadata.is_empty() || settlement.is_none()))
            || patches.len() > MAX_PATCHES
        {
            return Err(Error::RepairBounds("batch size"));
        }
        if settlement.is_some_and(|s| {
            s.verified < 0
                || s.transferred < 0
                || s.stored < 0
                || s.missing_requests < 0
                || s.completed_requests < s.missing_requests
        }) {
            return Err(Error::RepairBounds("job result"));
        }
        let (db, source, patches) = (self.clone(), source.clone(), patches.to_vec());
        owned(tokio::spawn(async move {
            let result = db
                .write_patches(&source, &patches, &metadata, &replacements, settlement)
                .await;
            drop(guard);
            result
        }))
        .await
    }

    async fn write_patches(
        &self,
        source: &Source,
        patches: &[Patch],
        metadata: &[(Source, Vec<u8>)],
        replacements: &[(infinidysk_core::PatchId, infinidysk_core::PatchId)],
        settlement: Option<Settlement>,
    ) -> Result<bool, Error> {
        let encoded: Vec<_> = patches
            .iter()
            .map(|patch| {
                if patch.source.range.end > i64::MAX as u64 {
                    return Err(Error::RepairBounds("source offset"));
                }
                Ok(patch.encode()?)
            })
            .collect::<Result<_, Error>>()?;
        let _commit = self.repair_commits.write().await;
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let claim = settlement.map(|settlement| settlement.claim);
        let settled = if patches.is_empty() { 2_i16 } else { 3 };
        on!(self, pool => {
            // Never return a connection with a changed durability setting to the pool,
            // including when this future is cancelled before COMMIT.
            let mut conn = pool.acquire().await?;
            if !postgres {
                conn.close_on_drop();
                sqlx::query("PRAGMA synchronous = FULL").execute(&mut *conn).await?;
            }
            let mut tx = conn.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                    .execute(&mut *tx).await?;
                sqlx::query("SET LOCAL synchronous_commit = on").execute(&mut *tx).await?;
            }
            let mut running = false;
            if let Some(claim) = claim {
                if postgres {
                    // The repair before its queue rows, as a park and a settlement lock them.
                    // An ended claim is only read, so a replay never waits for this row.
                    sqlx::query("SELECT id FROM repair_jobs WHERE id = $1 AND claim_generation = $2 AND state = 1 FOR UPDATE")
                        .bind(claim.id).bind(claim.generation).execute(&mut *tx).await?;
                }
                let state: Option<i16> = sqlx::query_scalar(CLAIM_STATE)
                    .bind(claim.id).bind(claim.generation).bind(source.nzb.0).bind(source.generation)
                    .fetch_optional(&mut *tx).await?;
                match state {
                    Some(1) => running = true,
                    // Maybe settled by this very batch.
                    Some(state) if state == settled => {}
                    _ => {
                        tx.rollback().await?;
                        return Ok(false);
                    }
                }
            }
            if postgres {
                // Lock the owners before their blobs, each in stable order.
                if claim.is_some() {
                    sqlx::query("SELECT id FROM queue WHERE nzb_blob = $1 ORDER BY id FOR UPDATE")
                        .bind(source.nzb.0).execute(&mut *tx).await?;
                } else if let Owner::Queue(id) = source.owner {
                    sqlx::query("SELECT id FROM queue WHERE id = $1 FOR UPDATE")
                        .bind(id.0).execute(&mut *tx).await?;
                }
                sqlx::query("SELECT id FROM items WHERE nzb_blob = $1 ORDER BY id FOR UPDATE")
                    .bind(source.nzb.0).execute(&mut *tx).await?;
            }
            if running {
                // Before the blob locks, so no file is locked after them.
                sqlx::query(WAKE_ITEMS).bind(source.nzb.0).bind(now_ms()).execute(&mut *tx).await?;
            }
            if postgres {
                sqlx::query("SELECT id FROM blobs WHERE id = $1 OR id IN (SELECT meta_blob FROM items WHERE nzb_blob = $1) ORDER BY id FOR UPDATE")
                    .bind(source.nzb.0).execute(&mut *tx).await?;
            }
            // An uncertain COMMIT is a success only if every updated file and
            // every patch already match. Never complete a mixed batch by replay.
            if !metadata.iter().any(|(file, _)| file == source)
                && capture!(&mut *tx, source.owner).as_ref() != Some(source)
            {
                tx.rollback().await?;
                return Ok(false);
            }
            let mut advanced = 0;
            for (file, data) in metadata {
                let Some((meta, generation)) = file.metadata else {
                    return Err(Error::RepairBounds("metadata owner"));
                };
                if file.nzb != source.nzb || file.generation != source.generation {
                    return Err(Error::RepairBounds("metadata source"));
                }
                let current = capture!(&mut *tx, file.owner);
                if current.as_ref() == Some(file) {
                    continue;
                }
                let next = generation.checked_add(1).map(|version| (meta, version));
                if current != Some(Source { metadata: next, ..file.clone() }) {
                    tx.rollback().await?;
                    return Ok(false);
                }
                let same: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM blobs WHERE id = $1 AND data = $2)")
                    .bind(meta.0).bind(data).fetch_one(&mut *tx).await?;
                if !same {
                    tx.rollback().await?;
                    return Ok(false);
                }
                advanced += 1;
            }
            // A running claim published nothing yet, so matching metadata came from elsewhere.
            if advanced != 0 || (claim.is_some() && !running) {
                let mut replayed = !running && advanced == metadata.len();
                for (patch, descriptor) in patches.iter().zip(&encoded) {
                    if !replayed { break; }
                    replayed = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM repair_patches WHERE id = $1 AND nzb_blob = $2 AND generation = $3 AND descriptor = $4)")
                        .bind(patch.id.0).bind(source.nzb.0).bind(source.generation).bind(descriptor)
                        .fetch_one(&mut *tx).await?;
                }
                tx.rollback().await?;
                return Ok(replayed);
            }
            let mut inserted = false;
            for (patch, descriptor) in patches.iter().zip(&encoded) {
                let s = &patch.source;
                if let Some((_, old)) = replacements.iter().find(|(new, _)| *new == patch.id) {
                    let previous = Patch { id: *old, ..patch.clone() }.encode()?;
                    sqlx::query("DELETE FROM repair_patches WHERE id = $1 AND descriptor = $2 AND nzb_blob = $3 AND generation = $4")
                        .bind(old.0).bind(previous).bind(source.nzb.0).bind(source.generation).execute(&mut *tx).await?;
                }
                let start = i64::try_from(s.range.start).expect("validated SQL offset");
                let end = i64::try_from(s.range.end).expect("validated SQL offset");
                let existing: Vec<(Uuid, i64, Vec<u8>)> = sqlx::query_as(
                    "SELECT nzb_blob, generation, descriptor FROM repair_patches WHERE id = $1 \
                     OR (nzb_blob = $2 AND generation = $3 AND \
                       ((set_id = $4 AND file_id = $5 AND start_byte < $7 AND end_byte > $6) \
                         OR message_id = $8)) LIMIT 2",
                ).bind(patch.id.0).bind(source.nzb.0).bind(source.generation)
                    .bind(s.set.as_slice()).bind(s.file.as_slice()).bind(start).bind(end)
                    .bind(&s.message_id).fetch_all(&mut *tx).await?;
                if !existing.is_empty() {
                    if existing.len() != 1
                        || existing[0].0 != source.nzb.0
                        || existing[0].1 != source.generation
                        || &existing[0].2 != descriptor
                    {
                        let _ = tx.rollback().await;
                        return Err(Error::RepairConflict);
                    }
                    continue;
                }
                sqlx::query(
                    "INSERT INTO repair_patches (id, nzb_blob, generation, set_id, file_id, \
                     start_byte, end_byte, message_id, descriptor) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
                ).bind(patch.id.0).bind(source.nzb.0).bind(source.generation)
                    .bind(s.set.as_slice()).bind(s.file.as_slice()).bind(start).bind(end)
                    .bind(&s.message_id).bind(descriptor).execute(&mut *tx).await?;
                inserted = true;
            }
            for (file, data) in metadata {
                let changed = match (file.metadata, file.owner) {
                    (Some((meta, generation)), Owner::Item(item)) => sqlx::query(REPAIRED_METADATA)
                        .bind(meta.0).bind(data).bind(generation).bind(item.0)
                        .bind(source.nzb.0).bind(source.generation)
                        .execute(&mut *tx).await?.rows_affected(),
                    _ => 0,
                };
                if changed == 0 {
                    tx.rollback().await?;
                    return Ok(false);
                }
                if let (Some(claim), Some((meta, generation)), Owner::Item(item)) = (claim, file.metadata, file.owner) {
                    let matched = sqlx::query("UPDATE repair_coverage SET generation = generation + 1 WHERE job_id = $1 AND item_id = $2 AND meta_blob = $3 AND generation = $4 AND EXISTS (SELECT 1 FROM repair_jobs WHERE id = $1 AND claim_generation = $5 AND state = 1)")
                        .bind(claim.id).bind(item.0).bind(meta.0).bind(generation).bind(claim.generation).execute(&mut *tx).await?.rows_affected();
                    if matched == 0 {
                        tx.rollback().await?;
                        return Ok(false);
                    }
                }
            }
            // An idempotent retry adds no bytes, so later defect evidence still stands.
            if inserted {
                sqlx::query(FORGET_DEFECTS).bind(source.nzb.0).execute(&mut *tx).await?;
            }
            let mut woken = 0;
            if let Some(result) = settlement {
                let now = now_ms();
                let ended = sqlx::query(SETTLE_CLAIM)
                    .bind(result.claim.id).bind(result.claim.generation).bind(settled).bind(result.reason)
                    .bind(result.verified).bind(result.transferred).bind(result.stored)
                    .bind(result.completed_requests).bind(result.missing_requests).bind(now)
                    .execute(&mut *tx).await?.rows_affected();
                if ended != 1 {
                    tx.rollback().await?;
                    return Ok(false);
                }
                // The queue rows are already locked.
                woken = close_claim!(self, false, tx, source.nzb.0, result.claim.id, true, now);
            }
            // Enabled before visibility so a concurrent read cannot skip a committed row.
            self.repair_present.store(true, Ordering::Release);
            // Released health observations must retry even after an uncertain COMMIT.
            let committed = tx.commit().await;
            self.blob_epoch.fetch_add(1, Ordering::Release);
            self.repair_epoch.fetch_add(1, Ordering::Release);
            // Also after an uncertain COMMIT: no later save announces this result.
            if settlement.is_some() {
                self.notify(crate::Change::Health);
            }
            if woken > 0 {
                self.notify(crate::Change::Queue);
            }
            committed?;
        });
        Ok(true)
    }

    /// Only committed patches for this unchanged original NZB, shared by its live owners.
    pub async fn article_patch(
        &self,
        source: &Source,
        message_id: &str,
    ) -> Result<Option<Patch>, Error> {
        let row: Option<Row> = on!(self, pool => sqlx::query_as(concat!(columns!(), active!(),
            "AND p.message_id = $3"))
            .bind(source.nzb.0).bind(source.generation).bind(message_id)
            .fetch_optional(pool).await?);
        row.as_ref().map(decode).transpose()
    }

    /// Intersections include omitted articles whose message ID is absent.
    pub async fn range_patches(
        &self,
        source: &Source,
        set: [u8; 16],
        file: [u8; 16],
        range: ByteRange,
    ) -> Result<Vec<Patch>, Error> {
        if range.is_empty() || range.end > i64::MAX as u64 {
            return Err(Error::RepairBounds("source range"));
        }
        let rows: Vec<Row> = on!(self, pool => sqlx::query_as(concat!(columns!(), active!(),
            "AND p.set_id = $3 AND p.file_id = $4 AND p.start_byte < $6 AND p.end_byte > $5 \
             ORDER BY p.start_byte LIMIT $7"))
            .bind(source.nzb.0).bind(source.generation).bind(set.as_slice()).bind(file.as_slice())
            .bind(i64::try_from(range.start).expect("validated SQL offset"))
            .bind(i64::try_from(range.end).expect("validated SQL offset"))
            .bind(i64::try_from(MAX_PATCHES + 1).expect("1025 fits i64"))
            .fetch_all(pool).await?);
        if rows.len() > MAX_PATCHES {
            return Err(Error::RepairBounds("lookup size"));
        }
        rows.iter().map(decode).collect()
    }
}
