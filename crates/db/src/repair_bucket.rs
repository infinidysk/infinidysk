//! What this install has verified in its one private repair bucket: copies of immutable
//! repairs, private PAR2 set indexes and recovery packets. No network I/O happens here.
//!
//! `repair_patches` stays the authority for an article. Every write that follows remote
//! I/O carries the [`Binding`] it started under and commits only while that destination,
//! revision and mode still hold, so a reply from an older configuration changes nothing.

use std::fmt::Write as _;

use infinidysk_core::{BlobId, PatchId, repair::Patch};
use sqlx::Connection as _;
use uuid::Uuid;

use crate::{
    Db, Error, Pool, on,
    repair::{Owner, Row, Source, decode},
};

/// Rows one page of copy work returns at most.
pub const MAX_PAGE: usize = 256;
/// Distinct recovery packets kept per set at one destination.
pub const MAX_RECOVERY_PACKETS: usize = 16;
/// Message IDs one negative-cache page returns at most.
pub const MAX_MESSAGE_ID_PAGE: usize = 4096;
/// Indexed sets one NZB generation may list.
const MAX_SETS: usize = 1024;
/// Repair candidates one delivered file's coverage may read.
pub const MAX_FILE_REPAIRS: usize = 65_536;
/// Message IDs per `IN` list, well under SQLite's 32,766 bound parameters.
// ponytail: one indexed query per 4,000 of a file's articles on every status read.
// Upgrade: skip IDs the repair reader's message-ID set already rules out.
const ID_BATCH: usize = 4000;

/// What the bucket may be used for. Every change bumps the binding's revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// No bucket I/O. References stay for reconnection.
    Off,
    /// Reads only: no uploads, no eviction, no collection.
    Paused,
    /// Uploads, eviction and collection.
    Active,
}

impl Mode {
    const fn code(self) -> i16 {
        match self {
            Self::Off => 0,
            Self::Paused => 1,
            Self::Active => 2,
        }
    }

    fn decode(code: i16) -> Result<Self, Error> {
        match code {
            0 => Ok(Self::Off),
            1 => Ok(Self::Paused),
            2 => Ok(Self::Active),
            _ => Err(Error::Corrupt("unknown repair bucket mode")),
        }
    }
}

/// The install's one bucket destination. Holds no secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    /// SHA-256 of the normalized endpoint, bucket and prefix.
    pub destination: [u8; 32],
    pub marker_key: String,
    pub marker_sha256: [u8; 32],
    pub mode: Mode,
    pub revision: i64,
    pub bound_at: i64,
}

/// An object below the configured prefix, as this install encoded and verified it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    /// Relative to the prefix, such as `v1/patch/<S>/<F>/<start>-<end>.<C>`.
    pub key: String,
    /// SHA-256 of the complete encoded object (`C` in the key).
    pub sha256: [u8; 32],
    pub encoded_bytes: u64,
}

impl Object {
    /// Checks the key's kind prefix, its digest suffix and its path components.
    fn check(&self, kind: &str) -> Result<i64, Error> {
        let mut suffix = String::with_capacity(65);
        suffix.push(if kind == INDEX { '/' } else { '.' });
        for byte in self.sha256 {
            let _ = write!(suffix, "{byte:02x}");
        }
        let key = &self.key;
        if key.len() > 1024
            || !key.starts_with(kind)
            || !key.ends_with(&suffix)
            || !key.bytes().all(|b| {
                b.is_ascii_digit() || b.is_ascii_lowercase() || matches!(b, b'/' | b'.' | b'-')
            })
            || key.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(Error::BucketReference("object key"));
        }
        i64::try_from(self.encoded_bytes)
            .ok()
            .filter(|size| *size > 0)
            .ok_or(Error::BucketReference("object size"))
    }
}

const PATCH: &str = "v1/patch/";
const INDEX: &str = "v1/index/";
const RECOVERY: &str = "v1/recovery/";

/// A repair's bucket copy. Key, digest and size never change at one destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchCopy {
    pub destination: [u8; 32],
    pub object: Object,
    /// Last complete GET that matched the local descriptor.
    pub verified_at: Option<i64>,
    /// False once the local file was released: the bucket holds the only copy.
    pub on_disk: bool,
    pub attempts: i32,
    pub retry_at: Option<i64>,
    /// Category of the last failure, cleared by a verification.
    pub error: Option<String>,
}

/// A committed repair with the source it was published for and its copy, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyWork {
    pub patch: Patch,
    pub nzb: BlobId,
    pub generation: i64,
    pub copy: Option<PatchCopy>,
}

/// Result of [`Db::detach_repair_bucket`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detach {
    Detached,
    /// The binding changed since the caller read it.
    Stale,
    /// These repairs exist only in the bucket. Restore them locally first.
    BucketOnly(u64),
}

/// Result of [`Db::save_bucket_recovery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverySaved {
    Saved,
    /// The binding or source changed.
    Stale,
    /// The set has no verified index for this source yet.
    NoIndex,
    /// The set already holds [`MAX_RECOVERY_PACKETS`] at this destination.
    Full,
}

/// A verified private index of one PAR2 set and its saved recovery packets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedSet {
    pub set: [u8; 16],
    pub slice_size: u64,
    pub destination: [u8; 32],
    pub index: Object,
    pub verified_at: i64,
    /// Packets at the index's destination, ordered by exponent.
    pub recovery: Vec<SavedRecovery>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedRecovery {
    pub exponent: u32,
    pub destination: [u8; 32],
    pub object: Object,
    pub verified_at: i64,
}

/// Repaired articles of one posted file of a source, by where their bytes are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileCoverage {
    pub set: [u8; 16],
    pub file: [u8; 16],
    pub local_only: u64,
    /// On disk and verified at the current destination.
    pub both: u64,
    pub bucket_only: u64,
    /// Copies at the current destination whose last attempt failed.
    pub failed: u64,
    pub last_verified_at: Option<i64>,
}

/// Distinct objects and their encoded size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stored {
    pub objects: u64,
    pub encoded_bytes: u64,
}

/// Referenced storage at the current destination. The provider may bill more.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub binding: Option<Binding>,
    pub patches: Stored,
    pub indexes: Stored,
    pub recovery: Stored,
    /// Eligible repairs without a verified copy at the current destination.
    pub pending: u64,
    pub failed: u64,
    pub bucket_only: u64,
    /// NZB sources with at least one bucket-only repair.
    pub bucket_only_sources: u64,
    /// Index and recovery references left at an earlier destination.
    pub elsewhere: u64,
    pub last_verified_at: Option<i64>,
}

/// The binding row, read in the same statement as the guarded write.
macro_rules! hold {
    () => {
        "SELECT id FROM repair_bucket WHERE id = 1 AND destination = $1 AND revision = $2 AND mode = 2"
    };
}

/// A patch `p` joined to its NZB blob `b` is eligible: unchanged source with a live owner.
macro_rules! live {
    () => {
        "b.generation = p.generation AND (EXISTS (SELECT 1 FROM items WHERE nzb_blob = b.id) \
         OR EXISTS (SELECT 1 FROM queue WHERE nzb_blob = b.id))"
    };
}

/// A patch `p` with its NZB blob `b` and its copy `c`, if any, as a [`CopyRow`].
macro_rules! copy_rows {
    () => {
        "SELECT p.id, p.set_id, p.file_id, p.start_byte, p.end_byte, p.message_id, p.descriptor, \
         p.nzb_blob, p.generation, c.destination AS c_destination, c.object_key AS c_object_key, \
         c.sha256 AS c_sha256, c.encoded_bytes AS c_encoded_bytes, c.verified_at AS c_verified_at, \
         c.on_disk AS c_on_disk, c.attempts AS c_attempts, c.retry_at AS c_retry_at, c.error AS c_error \
         FROM repair_patches p JOIN blobs b ON b.id = p.nzb_blob \
         LEFT JOIN repair_patch_copies c ON c.patch_id = p.id WHERE "
    };
}

macro_rules! copy_page {
    ($($filter:tt)+) => {
        concat!(copy_rows!(), "p.id > $1 AND ", $($filter)+, " ORDER BY p.id LIMIT $2")
    };
}

/// The patch is still published for this source and eligible (`$1` id, `$2` NZB, `$3` generation).
macro_rules! live_patch {
    () => {
        concat!(
            "SELECT p.id FROM repair_patches p JOIN blobs b ON b.id = p.nzb_blob \
             WHERE p.id = $1 AND p.nzb_blob = $2 AND p.generation = $3 AND ",
            live!()
        )
    };
}

// After the macros they use.
mod collection;
mod estimate;
mod history;
mod inventory;

pub use collection::{Candidate, CollectionEstimate, CollectionPage, Cursor, Phase};
pub use estimate::{Articles, Estimate};

#[derive(sqlx::FromRow)]
struct CopyRow {
    #[sqlx(flatten)]
    patch: Row,
    nzb_blob: Uuid,
    generation: i64,
    c_destination: Option<Vec<u8>>,
    c_object_key: Option<String>,
    c_sha256: Option<Vec<u8>>,
    c_encoded_bytes: Option<i64>,
    c_verified_at: Option<i64>,
    c_on_disk: Option<bool>,
    c_attempts: Option<i32>,
    c_retry_at: Option<i64>,
    c_error: Option<String>,
}

fn digest(value: Vec<u8>) -> Result<[u8; 32], Error> {
    value
        .try_into()
        .map_err(|_| Error::Corrupt("repair bucket digest length"))
}

fn id16(value: Vec<u8>) -> Result<[u8; 16], Error> {
    value
        .try_into()
        .map_err(|_| Error::Corrupt("repair bucket set ID length"))
}

fn unsigned(value: i64) -> Result<u64, Error> {
    u64::try_from(value).map_err(|_| Error::Corrupt("negative repair bucket size"))
}

fn object(key: String, sha256: Vec<u8>, size: i64) -> Result<Object, Error> {
    Ok(Object {
        key,
        sha256: digest(sha256)?,
        encoded_bytes: unsigned(size)?,
    })
}

impl CopyRow {
    fn work(self) -> Result<CopyWork, Error> {
        let patch = decode(&self.patch)?;
        let copy = match (
            self.c_destination,
            self.c_object_key,
            self.c_sha256,
            self.c_encoded_bytes,
            self.c_on_disk,
            self.c_attempts,
        ) {
            (None, ..) => None,
            (
                Some(destination),
                Some(key),
                Some(sha256),
                Some(size),
                Some(on_disk),
                Some(attempts),
            ) => Some(PatchCopy {
                destination: digest(destination)?,
                object: object(key, sha256, size)?,
                verified_at: self.c_verified_at,
                on_disk,
                attempts,
                retry_at: self.c_retry_at,
                error: self.c_error,
            }),
            _ => return Err(Error::Corrupt("incomplete repair copy row")),
        };
        Ok(CopyWork {
            patch,
            nzb: BlobId(self.nzb_blob),
            generation: self.generation,
            copy,
        })
    }
}

type BindingRow = (
    Option<Vec<u8>>,
    Option<String>,
    Option<Vec<u8>>,
    i16,
    i64,
    Option<i64>,
);

fn binding(row: BindingRow) -> Result<Option<Binding>, Error> {
    let (destination, marker_key, marker_sha256, mode, revision, bound_at) = row;
    let mode = Mode::decode(mode)?;
    Ok(match (destination, marker_key, marker_sha256, bound_at) {
        (None, None, None, None) => None,
        (Some(destination), Some(marker_key), Some(marker_sha256), Some(bound_at)) => {
            Some(Binding {
                destination: digest(destination)?,
                marker_key,
                marker_sha256: digest(marker_sha256)?,
                mode,
                revision,
                bound_at,
            })
        }
        _ => return Err(Error::Corrupt("incomplete repair bucket binding")),
    })
}

/// A copy row: destination, key, digest, size, verification, disk, attempts, retry, error.
type CopyColumns = (
    Vec<u8>,
    String,
    Vec<u8>,
    i64,
    Option<i64>,
    bool,
    i32,
    Option<i64>,
    Option<String>,
);
/// A planned copy: destination, key, digest, size, disk.
type Planned = (Vec<u8>, String, Vec<u8>, i64, bool);
/// A saved index: row ID, slice size, destination, key, digest, size.
type IndexColumns = (Uuid, i64, Vec<u8>, String, Vec<u8>, i64);

const BINDING: &str = "SELECT destination, marker_key, marker_sha256, mode, revision, bound_at \
     FROM repair_bucket WHERE id = 1";

fn page_limit(limit: usize) -> i64 {
    i64::try_from(limit.clamp(1, MAX_PAGE)).expect("MAX_PAGE fits i64")
}

fn after_id(after: Option<PatchId>) -> Uuid {
    // Patch IDs are random or time-ordered; none is nil, so nil starts the catalog.
    after.map_or(Uuid::nil(), |id| id.0)
}

impl Db {
    pub async fn repair_bucket(&self) -> Result<Option<Binding>, Error> {
        let row: Option<BindingRow> =
            on!(self, pool => sqlx::query_as(BINDING).fetch_optional(pool).await?);
        Ok(row.map(binding).transpose()?.flatten())
    }

    /// Binds the install to a destination whose marker the caller wrote and verified.
    /// `None` while another destination is bound: detach it first.
    pub async fn bind_repair_bucket(
        &self,
        destination: [u8; 32],
        marker_key: &str,
        marker_sha256: [u8; 32],
        mode: Mode,
        now: i64,
    ) -> Result<Option<Binding>, Error> {
        if marker_key.is_empty() || marker_key.len() > 1024 {
            return Err(Error::BucketReference("marker key"));
        }
        let revision: Option<i64> = on!(self, pool => sqlx::query_scalar(
            "INSERT INTO repair_bucket (id, destination, marker_key, marker_sha256, mode, revision, bound_at) \
             VALUES (1, $1, $2, $3, $4, 0, $5) ON CONFLICT (id) DO UPDATE SET \
             destination = excluded.destination, marker_key = excluded.marker_key, \
             marker_sha256 = excluded.marker_sha256, mode = excluded.mode, \
             revision = repair_bucket.revision + 1, bound_at = excluded.bound_at \
             WHERE repair_bucket.destination IS NULL RETURNING revision")
            .bind(&destination[..]).bind(marker_key).bind(&marker_sha256[..]).bind(mode.code()).bind(now)
            .fetch_optional(pool).await?);
        Ok(revision.map(|revision| Binding {
            destination,
            marker_key: marker_key.to_owned(),
            marker_sha256,
            mode,
            revision,
            bound_at: now,
        }))
    }

    /// Sets the mode and starts a new revision; also after a credential or addressing
    /// change, which keeps the destination. `None` when `expected` is stale.
    pub async fn revise_repair_bucket(
        &self,
        expected: &Binding,
        mode: Mode,
    ) -> Result<Option<Binding>, Error> {
        let revision: Option<i64> = on!(self, pool => sqlx::query_scalar(
            "UPDATE repair_bucket SET mode = $3, revision = revision + 1 \
             WHERE id = 1 AND destination = $1 AND revision = $2 RETURNING revision")
            .bind(&expected.destination[..]).bind(expected.revision).bind(mode.code())
            .fetch_optional(pool).await?);
        Ok(revision.map(|revision| Binding {
            mode,
            revision,
            ..expected.clone()
        }))
    }

    /// Clears the binding while no repair exists only in the bucket. Saved references
    /// stay with their destination; nothing is retargeted or deleted remotely.
    pub async fn detach_repair_bucket(&self, expected: &Binding) -> Result<Detach, Error> {
        let postgres = matches!(self.pool, Pool::Postgres(_));
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let lock = if postgres {
                "SELECT id FROM repair_bucket WHERE id = 1 AND destination = $1 AND revision = $2 FOR UPDATE"
            } else {
                "SELECT id FROM repair_bucket WHERE id = 1 AND destination = $1 AND revision = $2"
            };
            let held: Option<i16> = sqlx::query_scalar(lock)
                .bind(&expected.destination[..]).bind(expected.revision).fetch_optional(&mut *tx).await?;
            if held.is_none() {
                tx.rollback().await?;
                return Ok(Detach::Stale);
            }
            let remote: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repair_patch_copies WHERE NOT on_disk")
                .fetch_one(&mut *tx).await?;
            if remote > 0 {
                tx.rollback().await?;
                return Ok(Detach::BucketOnly(unsigned(remote)?));
            }
            sqlx::query("UPDATE repair_bucket SET destination = NULL, marker_key = NULL, \
                 marker_sha256 = NULL, bound_at = NULL, mode = 0, revision = revision + 1 WHERE id = 1")
                .execute(&mut *tx).await?;
            tx.commit().await?;
        });
        Ok(Detach::Detached)
    }

    /// Eligible repairs without a verified copy at the bound destination, in ID order,
    /// including failed copies due by `now`. Empty unless the binding is current and active.
    pub async fn pending_patch_copies(
        &self,
        binding: &Binding,
        after: Option<PatchId>,
        now: i64,
        limit: usize,
    ) -> Result<Vec<CopyWork>, Error> {
        let rows: Vec<CopyRow> = on!(self, pool => sqlx::query_as(copy_page!(concat!(live!(),
            " AND EXISTS (SELECT 1 FROM repair_bucket WHERE id = 1 AND destination = $3 \
             AND revision = $4 AND mode = 2) AND (c.patch_id IS NULL OR (c.on_disk AND \
             (c.destination <> $3 OR (c.verified_at IS NULL AND (c.retry_at IS NULL OR c.retry_at <= $5)))))")))
            .bind(after_id(after)).bind(page_limit(limit))
            .bind(&binding.destination[..]).bind(binding.revision).bind(now)
            .fetch_all(pool).await?);
        rows.into_iter().map(CopyRow::work).collect()
    }

    /// Eligible repairs on disk and verified at the bound destination: eviction candidates.
    /// The caller revalidates the remote bytes before [`Db::release_patch_copy`].
    pub async fn verified_patch_copies(
        &self,
        binding: &Binding,
        after: Option<PatchId>,
        limit: usize,
    ) -> Result<Vec<CopyWork>, Error> {
        let rows: Vec<CopyRow> = on!(self, pool => sqlx::query_as(copy_page!(concat!(live!(),
            " AND c.on_disk AND c.verified_at IS NOT NULL AND c.destination = $3")))
            .bind(after_id(after)).bind(page_limit(limit)).bind(&binding.destination[..])
            .fetch_all(pool).await?);
        rows.into_iter().map(CopyRow::work).collect()
    }

    /// One repair as [`Db::verified_patch_copies`] lists it, for a candidate the local
    /// store picked by age. `None` when it is not such a candidate now.
    pub async fn verified_patch_copy(
        &self,
        binding: &Binding,
        id: PatchId,
    ) -> Result<Option<CopyWork>, Error> {
        let row: Option<CopyRow> = on!(self, pool => sqlx::query_as(concat!(copy_rows!(),
            "p.id = $1 AND ", live!(), " AND c.on_disk AND c.verified_at IS NOT NULL AND c.destination = $2"))
            .bind(id.0).bind(&binding.destination[..]).fetch_optional(pool).await?);
        row.map(CopyRow::work).transpose()
    }

    /// Every repair whose only copy is in the bucket, eligible or not: for restart
    /// reconciliation, backups and restoring before a detach.
    pub async fn bucket_only_patches(
        &self,
        after: Option<PatchId>,
        limit: usize,
    ) -> Result<Vec<CopyWork>, Error> {
        let rows: Vec<CopyRow> = on!(self, pool => sqlx::query_as(copy_page!("c.on_disk = FALSE"))
            .bind(after_id(after)).bind(page_limit(limit)).fetch_all(pool).await?);
        rows.into_iter().map(CopyRow::work).collect()
    }

    /// Repairs without embedded bytes, with their bucket copy if any, in ID order. For a
    /// private backup copy that is filling in what it could not read locally.
    pub async fn unembedded_patches(
        &self,
        after: Option<PatchId>,
        limit: usize,
    ) -> Result<Vec<CopyWork>, Error> {
        let rows: Vec<CopyRow> = on!(self, pool => sqlx::query_as(copy_page!("p.backup_payload IS NULL"))
            .bind(after_id(after)).bind(page_limit(limit)).fetch_all(pool).await?);
        rows.into_iter().map(CopyRow::work).collect()
    }

    pub async fn patch_copy(&self, id: PatchId) -> Result<Option<PatchCopy>, Error> {
        let row: Option<CopyColumns> = on!(self, pool => sqlx::query_as(
                "SELECT destination, object_key, sha256, encoded_bytes, verified_at, on_disk, attempts, \
                 retry_at, error FROM repair_patch_copies WHERE patch_id = $1")
                .bind(id.0).fetch_optional(pool).await?);
        row.map(
            |(destination, key, sha256, size, verified_at, on_disk, attempts, retry_at, error)| {
                Ok(PatchCopy {
                    destination: digest(destination)?,
                    object: object(key, sha256, size)?,
                    verified_at,
                    on_disk,
                    attempts,
                    retry_at,
                    error,
                })
            },
        )
        .transpose()
    }

    /// Records the object the caller encoded from verified local bytes before uploading
    /// it. Idempotent for the same object. A local copy recorded for an earlier
    /// destination starts over. False when the binding or source changed.
    pub async fn plan_patch_copy(
        &self,
        binding: &Binding,
        work: &CopyWork,
        object: &Object,
    ) -> Result<bool, Error> {
        let size = object.check(PATCH)?;
        let postgres = matches!(self.pool, Pool::Postgres(_));
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let lock = if postgres { concat!(hold!(), " FOR SHARE") } else { hold!() };
            let held: Option<i16> = sqlx::query_scalar(lock)
                .bind(&binding.destination[..]).bind(binding.revision).fetch_optional(&mut *tx).await?;
            let live: Option<Uuid> = sqlx::query_scalar(live_patch!())
                .bind(work.patch.id.0).bind(work.nzb.0).bind(work.generation).fetch_optional(&mut *tx).await?;
            if held.is_none() || live.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            let existing: Option<Planned> = sqlx::query_as(
                "SELECT destination, object_key, sha256, encoded_bytes, on_disk FROM repair_patch_copies WHERE patch_id = $1")
                .bind(work.patch.id.0).fetch_optional(&mut *tx).await?;
            match existing {
                None => {
                    sqlx::query("INSERT INTO repair_patch_copies (patch_id, destination, object_key, sha256, encoded_bytes) \
                         VALUES ($1, $2, $3, $4, $5)")
                        .bind(work.patch.id.0).bind(&binding.destination[..]).bind(&object.key)
                        .bind(&object.sha256[..]).bind(size).execute(&mut *tx).await?;
                }
                Some((destination, key, sha256, stored, _)) if destination == binding.destination => {
                    if key != object.key || sha256 != object.sha256 || stored != size {
                        let _ = tx.rollback().await;
                        return Err(Error::RepairConflict);
                    }
                }
                // Only a verified copy at this destination may leave the disk.
                Some((.., false)) => {
                    let _ = tx.rollback().await;
                    return Err(Error::Corrupt("bucket-only repair at another destination"));
                }
                Some(_) => {
                    sqlx::query("UPDATE repair_patch_copies SET destination = $2, object_key = $3, sha256 = $4, \
                         encoded_bytes = $5, verified_at = NULL, attempts = 0, retry_at = NULL, error = NULL \
                         WHERE patch_id = $1 AND on_disk")
                        .bind(work.patch.id.0).bind(&binding.destination[..]).bind(&object.key)
                        .bind(&object.sha256[..]).bind(size).execute(&mut *tx).await?;
                }
            }
            tx.commit().await?;
        });
        Ok(true)
    }

    /// Records a failed upload or verification with its retry time. `lost` means the
    /// object at the key is missing or wrong: a copy still on disk becomes pending
    /// again; a bucket-only copy keeps its reference for the caller's loss handling.
    pub async fn fail_patch_copy(
        &self,
        binding: &Binding,
        id: PatchId,
        error: &str,
        retry_at: i64,
        lost: bool,
    ) -> Result<bool, Error> {
        if error.is_empty()
            || error.len() > 32
            || !error.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        {
            return Err(Error::BucketReference("error category"));
        }
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let changed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let lock = if postgres { concat!(hold!(), " FOR SHARE") } else { hold!() };
            let held: Option<i16> = sqlx::query_scalar(lock)
                .bind(&binding.destination[..]).bind(binding.revision).fetch_optional(&mut *tx).await?;
            if held.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            let changed = sqlx::query(
                "UPDATE repair_patch_copies SET attempts = attempts + 1, retry_at = $3, error = $4, \
                 verified_at = CASE WHEN $5 AND on_disk THEN NULL ELSE verified_at END \
                 WHERE patch_id = $1 AND destination = $2 AND (verified_at IS NULL OR $5)")
                .bind(id.0).bind(&binding.destination[..]).bind(retry_at).bind(error).bind(lost)
                .execute(&mut *tx).await?.rows_affected();
            tx.commit().await?;
            changed
        });
        Ok(changed > 0)
    }

    /// A verified playback GET was stored durably with the original patch ID.
    /// Keep the article local only while the same binding and live owner remain.
    pub async fn record_patch_refill(
        &self,
        binding: &Binding,
        id: PatchId,
        verified_at: i64,
    ) -> Result<bool, Error> {
        let changed = on!(self, pool => sqlx::query(concat!(
            "UPDATE repair_patch_copies SET on_disk = TRUE, verified_at = $4, attempts = 0, \
             retry_at = NULL, error = NULL WHERE patch_id = $1 AND destination = $2 \
             AND verified_at IS NOT NULL AND EXISTS (SELECT id FROM repair_bucket \
             WHERE id = 1 AND destination = $2 AND revision = $3 AND mode <> 0) \
             AND EXISTS (SELECT p.id FROM repair_patches p JOIN blobs b ON b.id = p.nzb_blob \
             WHERE p.id = $1 AND ", live!(), ")"))
            .bind(id.0).bind(&binding.destination[..]).bind(binding.revision).bind(verified_at)
            .execute(pool).await?.rows_affected());
        Ok(changed > 0)
    }

    /// The reader has ruled out all local and remote candidates. Keep the verified
    /// reference for recovery, but request a Health recheck only on the first loss.
    /// The binding may be paused. A changed owner, verification or refill invalidates
    /// the observation, as does another reader recording the same loss first.
    pub async fn record_patch_loss(
        &self,
        binding: &Binding,
        id: PatchId,
        copy: &PatchCopy,
        error: &str,
        retry_at: i64,
    ) -> Result<bool, Error> {
        if !matches!(error, "missing" | "corrupt") {
            return Err(Error::BucketReference("loss category"));
        }
        if copy.destination != binding.destination || binding.mode == Mode::Off {
            return Ok(false);
        }
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let changed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let held: Option<i16> = sqlx::query_scalar(if postgres {
                "SELECT id FROM repair_bucket WHERE id = 1 AND destination = $1 AND revision = $2 AND mode <> 0 FOR SHARE"
            } else {
                "SELECT id FROM repair_bucket WHERE id = 1 AND destination = $1 AND revision = $2 AND mode <> 0"
            })
                .bind(&binding.destination[..]).bind(binding.revision).fetch_optional(&mut *tx).await?;
            if held.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            let updated = sqlx::query(concat!(
                "UPDATE repair_patch_copies SET attempts = attempts + 1, retry_at = $3, error = $4, on_disk = FALSE \
                 WHERE patch_id = $1 AND destination = $2 AND object_key = $5 AND sha256 = $6 \
                 AND on_disk = $7 AND verified_at = $8 AND attempts = $9 \
                 AND EXISTS (SELECT p.id FROM repair_patches p JOIN blobs b ON b.id = p.nzb_blob \
                 WHERE p.id = $1 AND ", live!(), ")"))
                .bind(id.0).bind(&binding.destination[..]).bind(retry_at).bind(error)
                .bind(&copy.object.key).bind(&copy.object.sha256[..]).bind(copy.on_disk)
                .bind(copy.verified_at).bind(copy.attempts)
                .execute(&mut *tx).await?.rows_affected();
            if updated > 0 && !matches!(copy.error.as_deref(), Some("missing" | "corrupt")) {
                sqlx::query(crate::repair::reset_patch_items!(
                    "nzb_blob = (SELECT nzb_blob FROM repair_patches WHERE id = $1)"
                )).bind(id.0).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            updated
        });
        Ok(changed > 0)
    }

    /// Confirms a complete GET of the planned object that matched the local descriptor.
    /// False when the binding, source or planned object changed.
    pub async fn confirm_patch_copy(
        &self,
        binding: &Binding,
        work: &CopyWork,
        object: &Object,
        verified_at: i64,
    ) -> Result<bool, Error> {
        let size = object.check(PATCH)?;
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let changed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let lock = if postgres { concat!(hold!(), " FOR SHARE") } else { hold!() };
            let held: Option<i16> = sqlx::query_scalar(lock)
                .bind(&binding.destination[..]).bind(binding.revision).fetch_optional(&mut *tx).await?;
            if held.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            let changed = sqlx::query(concat!(
                "UPDATE repair_patch_copies SET verified_at = $8, retry_at = NULL, error = NULL \
                 WHERE patch_id = $1 AND destination = $4 AND object_key = $5 AND sha256 = $6 \
                 AND encoded_bytes = $7 AND EXISTS (", live_patch!(), ")"))
                .bind(work.patch.id.0).bind(work.nzb.0).bind(work.generation)
                .bind(&binding.destination[..]).bind(&object.key).bind(&object.sha256[..]).bind(size)
                .bind(verified_at).execute(&mut *tx).await?.rows_affected();
            if changed > 0 {
                sqlx::query(history::RECORD).bind(&binding.destination[..]).bind(&object.key).bind(size)
                    .execute(&mut *tx).await?;
            }
            tx.commit().await?;
            changed
        });
        Ok(changed > 0)
    }

    /// Commits that the bucket holds the only copy, after the caller revalidated the
    /// remote bytes and drained local readers; it unlinks the file afterwards. Keeps the
    /// repair, its health revision and defect history. The caller has already excluded
    /// every repair a rollback database, pin or publication receipt still claims.
    /// Durable when it returns true. On an uncertain error, keep the file.
    pub async fn release_patch_copy(
        &self,
        binding: &Binding,
        work: &CopyWork,
        object: &Object,
        verified_at: i64,
    ) -> Result<bool, Error> {
        let size = object.check(PATCH)?;
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let changed = on!(self, pool => {
            // As in publication: never return a connection with a changed durability setting.
            let mut conn = pool.acquire().await?;
            if !postgres {
                conn.close_on_drop();
                sqlx::query("PRAGMA synchronous = FULL").execute(&mut *conn).await?;
            }
            let mut tx = conn.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query("SET LOCAL synchronous_commit = on").execute(&mut *tx).await?;
            }
            let lock = if postgres { concat!(hold!(), " FOR SHARE") } else { hold!() };
            let held: Option<i16> = sqlx::query_scalar(lock)
                .bind(&binding.destination[..]).bind(binding.revision).fetch_optional(&mut *tx).await?;
            if held.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            let changed = sqlx::query(concat!(
                "UPDATE repair_patch_copies SET on_disk = FALSE, verified_at = $8, retry_at = NULL, \
                 error = NULL WHERE patch_id = $1 AND destination = $4 AND object_key = $5 \
                 AND sha256 = $6 AND encoded_bytes = $7 AND on_disk AND verified_at IS NOT NULL \
                 AND EXISTS (", live_patch!(), ")"))
                .bind(work.patch.id.0).bind(work.nzb.0).bind(work.generation)
                .bind(&binding.destination[..]).bind(&object.key).bind(&object.sha256[..]).bind(size)
                .bind(verified_at).execute(&mut *tx).await?.rows_affected();
            tx.commit().await?;
            changed
        });
        Ok(changed > 0)
    }

    /// Startup found no usable file for a verified copy at the bound bucket. This
    /// only corrects the catalog. Never use it to authorize removing a live file.
    pub async fn record_missing_local_patch(&self, id: PatchId) -> Result<(), Error> {
        on!(self, pool => sqlx::query(
            "UPDATE repair_patch_copies SET on_disk = FALSE WHERE patch_id = $1 AND on_disk \
             AND verified_at IS NOT NULL AND destination = (SELECT destination FROM repair_bucket WHERE id = 1)")
            .bind(id.0).execute(pool).await?.rows_affected());
        Ok(())
    }

    /// The repair's verified bytes are durable on disk again: after a refill, a restore
    /// or a restart that found an interrupted unlink. Needs no binding.
    pub async fn mark_patch_local(&self, id: PatchId) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query(
            "UPDATE repair_patch_copies SET on_disk = TRUE WHERE patch_id = $1 AND NOT on_disk")
            .bind(id.0).execute(pool).await?.rows_affected())
            > 0)
    }

    /// Records a set index verified against `source`'s own parsed packets. Idempotent
    /// for the same object; an index saved at an earlier destination is replaced, its
    /// recovery rows stay where they are. False when the binding or source changed.
    pub async fn save_bucket_index(
        &self,
        binding: &Binding,
        source: &Source,
        set: [u8; 16],
        slice_size: u64,
        object: &Object,
        verified_at: i64,
    ) -> Result<bool, Error> {
        let size = object.check(INDEX)?;
        let slice = i64::try_from(slice_size)
            .ok()
            .filter(|s| *s > 0 && s % 4 == 0)
            .ok_or(Error::BucketReference("slice size"))?;
        let postgres = matches!(self.pool, Pool::Postgres(_));
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // Capture and maintenance can finish the same index at once.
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
            let existing: Option<IndexColumns> = sqlx::query_as(
                "SELECT id, slice_size, destination, object_key, sha256, encoded_bytes FROM repair_bucket_sets \
                 WHERE nzb_blob = $1 AND generation = $2 AND set_id = $3")
                .bind(source.nzb.0).bind(source.generation).bind(&set[..]).fetch_optional(&mut *tx).await?;
            match existing {
                None => {
                    sqlx::query("INSERT INTO repair_bucket_sets (id, nzb_blob, generation, set_id, slice_size, \
                         destination, object_key, sha256, encoded_bytes, verified_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)")
                        .bind(Uuid::now_v7()).bind(source.nzb.0).bind(source.generation).bind(&set[..])
                        .bind(slice).bind(&binding.destination[..]).bind(&object.key).bind(&object.sha256[..])
                        .bind(size).bind(verified_at).execute(&mut *tx).await?;
                }
                Some((id, stored_slice, destination, key, sha256, stored)) => {
                    let same = key == object.key && sha256 == object.sha256 && stored == size;
                    if stored_slice != slice || (destination == binding.destination && !same) {
                        let _ = tx.rollback().await;
                        return Err(Error::RepairConflict);
                    }
                    sqlx::query("UPDATE repair_bucket_sets SET destination = $2, object_key = $3, sha256 = $4, \
                         encoded_bytes = $5, verified_at = $6 WHERE id = $1")
                        .bind(id).bind(&binding.destination[..]).bind(&object.key).bind(&object.sha256[..])
                        .bind(size).bind(verified_at).execute(&mut *tx).await?;
                }
            }
            sqlx::query(history::RECORD).bind(&binding.destination[..]).bind(&object.key).bind(size)
                .execute(&mut *tx).await?;
            tx.commit().await?;
        });
        Ok(true)
    }

    /// Records a recovery packet verified against the set's saved index. Idempotent for
    /// the same object. Packets at an earlier destination are replaced per exponent.
    #[expect(
        clippy::too_many_arguments,
        reason = "one guarded write of one reference"
    )]
    pub async fn save_bucket_recovery(
        &self,
        binding: &Binding,
        source: &Source,
        set: [u8; 16],
        slice_size: u64,
        exponent: u32,
        object: &Object,
        verified_at: i64,
    ) -> Result<RecoverySaved, Error> {
        let size = object.check(RECOVERY)?;
        let postgres = matches!(self.pool, Pool::Postgres(_));
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // Serialize the count and insert across capture and maintenance.
            let lock = if postgres { concat!(hold!(), " FOR UPDATE") } else { hold!() };
            let held: Option<i16> = sqlx::query_scalar(lock)
                .bind(&binding.destination[..]).bind(binding.revision).fetch_optional(&mut *tx).await?;
            let owned: Option<i64> = sqlx::query_scalar(owned_source(source.owner))
                .bind(source.nzb.0).bind(source.generation).bind(owner_id(source.owner))
                .fetch_optional(&mut *tx).await?;
            if held.is_none() || owned.is_none() {
                tx.rollback().await?;
                return Ok(RecoverySaved::Stale);
            }
            let indexed: Option<(Uuid, i64)> = sqlx::query_as(
                "SELECT id, slice_size FROM repair_bucket_sets WHERE nzb_blob = $1 \
                 AND generation = $2 AND set_id = $3 AND destination = $4")
                .bind(source.nzb.0).bind(source.generation).bind(&set[..])
                .bind(&binding.destination[..]).fetch_optional(&mut *tx).await?;
            let Some((set_ref, stored_slice)) = indexed else {
                tx.rollback().await?;
                return Ok(RecoverySaved::NoIndex);
            };
            if u64::try_from(stored_slice).ok() != Some(slice_size) {
                let _ = tx.rollback().await;
                return Err(Error::RepairConflict);
            }
            let existing: Option<(Vec<u8>, String, Vec<u8>, i64)> = sqlx::query_as(
                "SELECT destination, object_key, sha256, encoded_bytes FROM repair_bucket_recovery \
                 WHERE set_ref = $1 AND exponent = $2")
                .bind(set_ref).bind(i64::from(exponent)).fetch_optional(&mut *tx).await?;
            match existing {
                Some((destination, key, sha256, stored)) if destination == binding.destination => {
                    if key != object.key || sha256 != object.sha256 || stored != size {
                        let _ = tx.rollback().await;
                        return Err(Error::RepairConflict);
                    }
                    sqlx::query("UPDATE repair_bucket_recovery SET verified_at = $3 WHERE set_ref = $1 AND exponent = $2")
                        .bind(set_ref).bind(i64::from(exponent)).bind(verified_at).execute(&mut *tx).await?;
                }
                existing => {
                    let kept: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM repair_bucket_recovery WHERE set_ref = $1 AND destination = $2")
                        .bind(set_ref).bind(&binding.destination[..]).fetch_one(&mut *tx).await?;
                    if usize::try_from(kept).unwrap_or(usize::MAX) >= MAX_RECOVERY_PACKETS {
                        tx.rollback().await?;
                        return Ok(RecoverySaved::Full);
                    }
                    let sql = if existing.is_some() {
                        "UPDATE repair_bucket_recovery SET destination = $3, object_key = $4, sha256 = $5, \
                         encoded_bytes = $6, verified_at = $7 WHERE set_ref = $1 AND exponent = $2"
                    } else {
                        "INSERT INTO repair_bucket_recovery (set_ref, exponent, destination, object_key, sha256, \
                         encoded_bytes, verified_at) VALUES ($1, $2, $3, $4, $5, $6, $7)"
                    };
                    sqlx::query(sql).bind(set_ref).bind(i64::from(exponent)).bind(&binding.destination[..])
                        .bind(&object.key).bind(&object.sha256[..]).bind(size).bind(verified_at)
                        .execute(&mut *tx).await?;
                }
            }
            sqlx::query(history::RECORD).bind(&binding.destination[..]).bind(&object.key).bind(size)
                .execute(&mut *tx).await?;
            tx.commit().await?;
        });
        Ok(RecoverySaved::Saved)
    }

    /// Drops one recovery packet reference the caller confirmed unusable: repeated
    /// missing or corrupt reads with a verified destination marker. The object stays in
    /// the bucket. The binding may be paused. False unless the binding, owner, `saved`'s
    /// index and the packet as `saved` lists it are all still current, so a stale result
    /// or a packet `saved` never listed changes nothing. Leaves every other row alone.
    pub async fn quarantine_recovery(
        &self,
        binding: &Binding,
        source: &Source,
        saved: &SavedSet,
        exponent: u32,
    ) -> Result<bool, Error> {
        let Some(packet) = saved.recovery.iter().find(|r| r.exponent == exponent) else {
            return Ok(false);
        };
        if binding.mode == Mode::Off
            || saved.destination != binding.destination
            || packet.destination != saved.destination
        {
            return Ok(false);
        }
        let Ok(slice) = i64::try_from(saved.slice_size) else {
            return Ok(false);
        };
        let index_size = saved.index.check(INDEX)?;
        let size = packet.object.check(RECOVERY)?;
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let changed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let held: Option<i16> = sqlx::query_scalar(if postgres {
                "SELECT id FROM repair_bucket WHERE id = 1 AND destination = $1 AND revision = $2 AND mode <> 0 FOR SHARE"
            } else {
                "SELECT id FROM repair_bucket WHERE id = 1 AND destination = $1 AND revision = $2 AND mode <> 0"
            })
                .bind(&binding.destination[..]).bind(binding.revision).fetch_optional(&mut *tx).await?;
            let owned: Option<i64> = sqlx::query_scalar(owned_source(source.owner))
                .bind(source.nzb.0).bind(source.generation).bind(owner_id(source.owner))
                .fetch_optional(&mut *tx).await?;
            if held.is_none() || owned.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            let changed = sqlx::query(
                "DELETE FROM repair_bucket_recovery WHERE exponent = $1 AND destination = $2 \
                 AND object_key = $3 AND sha256 = $4 AND encoded_bytes = $5 AND verified_at = $6 \
                 AND set_ref = (SELECT id FROM repair_bucket_sets WHERE nzb_blob = $7 \
                 AND generation = $8 AND set_id = $9 AND slice_size = $10 AND destination = $2 \
                 AND object_key = $11 AND sha256 = $12 AND encoded_bytes = $13)")
                .bind(i64::from(exponent)).bind(&binding.destination[..]).bind(&packet.object.key)
                .bind(&packet.object.sha256[..]).bind(size).bind(packet.verified_at)
                .bind(source.nzb.0).bind(source.generation).bind(&saved.set[..]).bind(slice)
                .bind(&saved.index.key).bind(&saved.index.sha256[..]).bind(index_size)
                .execute(&mut *tx).await?.rows_affected();
            tx.commit().await?;
            changed
        });
        Ok(changed > 0)
    }

    /// Saved indexes and recovery packets of an unchanged NZB generation, by set ID.
    pub async fn bucket_sets(&self, nzb: BlobId, generation: i64) -> Result<Vec<SavedSet>, Error> {
        type SetRow = (Uuid, Vec<u8>, i64, Vec<u8>, String, Vec<u8>, i64, i64);
        type RecoveryRow = (Uuid, i64, Vec<u8>, String, Vec<u8>, i64, i64);
        let limit = i64::try_from(MAX_SETS + 1).expect("1025 fits i64");
        let (sets, packets): (Vec<SetRow>, Vec<RecoveryRow>) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_read()).await?;
            let sets = sqlx::query_as(
                "SELECT s.id, s.set_id, s.slice_size, s.destination, s.object_key, s.sha256, s.encoded_bytes, \
                 s.verified_at FROM repair_bucket_sets s JOIN blobs b ON b.id = s.nzb_blob \
                 AND b.generation = s.generation WHERE s.nzb_blob = $1 AND s.generation = $2 \
                 ORDER BY s.set_id LIMIT $3")
                .bind(nzb.0).bind(generation).bind(limit).fetch_all(&mut *tx).await?;
            let packets = sqlx::query_as(
                "SELECT r.set_ref, r.exponent, r.destination, r.object_key, r.sha256, r.encoded_bytes, \
                 r.verified_at FROM repair_bucket_recovery r JOIN repair_bucket_sets s ON s.id = r.set_ref \
                 AND s.destination = r.destination \
                 JOIN blobs b ON b.id = s.nzb_blob AND b.generation = s.generation \
                 WHERE s.nzb_blob = $1 AND s.generation = $2 ORDER BY r.set_ref, r.exponent LIMIT $3")
                .bind(nzb.0).bind(generation)
                .bind(limit.saturating_mul(i64::try_from(MAX_RECOVERY_PACKETS).expect("16 fits i64")))
                .fetch_all(&mut *tx).await?;
            tx.commit().await?;
            (sets, packets)
        });
        if sets.len() > MAX_SETS || packets.len() > MAX_SETS * MAX_RECOVERY_PACKETS {
            return Err(Error::RepairBounds("bucket sets"));
        }
        let mut saved = Vec::with_capacity(sets.len());
        let mut ids = Vec::with_capacity(sets.len());
        for (id, set, slice, destination, key, sha256, size, verified_at) in sets {
            ids.push(id);
            saved.push(SavedSet {
                set: id16(set)?,
                slice_size: unsigned(slice)?,
                destination: digest(destination)?,
                index: object(key, sha256, size)?,
                verified_at,
                recovery: Vec::new(),
            });
        }
        for (set_ref, exponent, destination, key, sha256, size, verified_at) in packets {
            let at = ids
                .iter()
                .position(|id| *id == set_ref)
                .ok_or(Error::Corrupt("recovery packet without its set"))?;
            saved[at].recovery.push(SavedRecovery {
                exponent: u32::try_from(exponent)
                    .map_err(|_| Error::Corrupt("recovery exponent out of range"))?,
                destination: digest(destination)?,
                object: object(key, sha256, size)?,
                verified_at,
            });
        }
        Ok(saved)
    }

    /// Where the repaired articles of an unchanged NZB generation are, per posted file.
    pub async fn bucket_patch_coverage(
        &self,
        nzb: BlobId,
        generation: i64,
    ) -> Result<Vec<FileCoverage>, Error> {
        type CoverageRow = (Vec<u8>, Vec<u8>, i64, i64, i64, i64, Option<i64>);
        let rows: Vec<CoverageRow> = on!(self, pool => sqlx::query_as(
            "SELECT p.set_id, p.file_id, COUNT(*), \
             SUM(CASE WHEN c.on_disk = FALSE THEN 1 ELSE 0 END), \
             SUM(CASE WHEN c.on_disk AND c.verified_at IS NOT NULL AND c.destination = d.destination THEN 1 ELSE 0 END), \
             SUM(CASE WHEN c.error IS NOT NULL AND c.destination = d.destination THEN 1 ELSE 0 END), \
             MAX(CASE WHEN c.destination = d.destination THEN c.verified_at END) \
             FROM repair_patches p JOIN blobs b ON b.id = p.nzb_blob AND b.generation = p.generation \
             LEFT JOIN repair_patch_copies c ON c.patch_id = p.id LEFT JOIN repair_bucket d ON d.id = 1 \
             WHERE p.nzb_blob = $1 AND p.generation = $2 \
             GROUP BY p.set_id, p.file_id ORDER BY p.set_id, p.file_id")
            .bind(nzb.0).bind(generation).fetch_all(pool).await?);
        rows.into_iter()
            .map(
                |(set, file, total, bucket_only, both, failed, last_verified_at)| {
                    let (total, bucket_only, both) =
                        (unsigned(total)?, unsigned(bucket_only)?, unsigned(both)?);
                    Ok(FileCoverage {
                        set: id16(set)?,
                        file: id16(file)?,
                        local_only: total
                            .checked_sub(bucket_only + both)
                            .ok_or(Error::Corrupt("repair coverage counts"))?,
                        both,
                        bucket_only,
                        failed: unsigned(failed)?,
                        last_verified_at,
                    })
                },
            )
            .collect()
    }

    /// Committed repairs that reads of these message IDs may select, across live owners
    /// as [`Db::article_repairs`] finds them, with their copies. At most
    /// [`MAX_FILE_REPAIRS`] rows, else [`Error::RepairBounds`].
    pub async fn article_copies(&self, message_ids: &[&str]) -> Result<Vec<CopyWork>, Error> {
        let mut ids: Vec<&str> = message_ids
            .iter()
            .copied()
            .filter(|id| !id.is_empty())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let mut found = Vec::new();
        for chunk in ids.chunks(ID_BATCH) {
            let mut sql = String::from(concat!(copy_rows!(), live!(), " AND p.message_id IN ("));
            for i in 1..=chunk.len() {
                if i > 1 {
                    sql.push_str(", ");
                }
                let _ = write!(sql, "${i}");
            }
            let limit = MAX_FILE_REPAIRS - found.len() + 1;
            let _ = write!(sql, ") ORDER BY p.id LIMIT {limit}");
            let rows: Vec<CopyRow> = on!(self, pool => {
                let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql)).persistent(false);
                for id in chunk {
                    query = query.bind(*id);
                }
                query.fetch_all(pool).await?
            });
            if found.len() + rows.len() > MAX_FILE_REPAIRS {
                return Err(Error::RepairBounds("file coverage"));
            }
            for row in rows {
                found.push(row.work()?);
            }
        }
        Ok(found)
    }

    /// Committed omitted-article repairs of an unchanged, owned NZB generation, with
    /// their copies. At most [`MAX_FILE_REPAIRS`] rows, else [`Error::RepairBounds`].
    pub async fn omitted_copies(
        &self,
        nzb: BlobId,
        generation: i64,
    ) -> Result<Vec<CopyWork>, Error> {
        let limit = i64::try_from(MAX_FILE_REPAIRS + 1).expect("65537 fits i64");
        let rows: Vec<CopyRow> = on!(self, pool => sqlx::query_as(concat!(copy_rows!(), live!(),
            " AND p.nzb_blob = $1 AND p.generation = $2 AND p.message_id IS NULL ORDER BY p.id LIMIT $3"))
            .bind(nzb.0).bind(generation).bind(limit).fetch_all(pool).await?);
        if rows.len() > MAX_FILE_REPAIRS {
            return Err(Error::RepairBounds("file coverage"));
        }
        rows.into_iter().map(CopyRow::work).collect()
    }

    /// Referenced storage and work at the current destination, read in one snapshot.
    /// Without a binding and without references it reads only the binding row and two
    /// one-row probes.
    pub async fn bucket_summary(&self) -> Result<Summary, Error> {
        const STORED: [&str; 3] = [
            "SELECT COUNT(*), CAST(COALESCE(SUM(encoded_bytes), 0) AS BIGINT) FROM (SELECT DISTINCT \
             object_key, encoded_bytes FROM repair_patch_copies WHERE verified_at IS NOT NULL AND destination = $1) k",
            "SELECT COUNT(*), CAST(COALESCE(SUM(encoded_bytes), 0) AS BIGINT) FROM (SELECT DISTINCT \
             object_key, encoded_bytes FROM repair_bucket_sets WHERE destination = $1) k",
            "SELECT COUNT(*), CAST(COALESCE(SUM(encoded_bytes), 0) AS BIGINT) FROM (SELECT DISTINCT \
             object_key, encoded_bytes FROM repair_bucket_recovery WHERE destination = $1) k",
        ];
        let mut summary = Summary::default();
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_read()).await?;
            let row: Option<BindingRow> = sqlx::query_as(BINDING).fetch_optional(&mut *tx).await?;
            summary.binding = row.map(binding).transpose()?.flatten();
            if summary.binding.is_none() {
                // A recovery packet needs its set, so two probes cover every reference.
                let referenced: i64 = sqlx::query_scalar(
                    "SELECT (SELECT COUNT(*) FROM (SELECT 1 FROM repair_patch_copies LIMIT 1) c) \
                     + (SELECT COUNT(*) FROM (SELECT 1 FROM repair_bucket_sets LIMIT 1) s)")
                    .fetch_one(&mut *tx).await?;
                if referenced == 0 {
                    tx.commit().await?;
                    return Ok(summary);
                }
            }
            // Without a binding nothing is stored, failed or verified at a destination.
            let elsewhere: i64 = if let Some(bound) = &summary.binding {
                let destination = bound.destination.to_vec();
                let mut stored = [Stored::default(); 3];
                for (sql, slot) in STORED.into_iter().zip(&mut stored) {
                    let (objects, bytes): (i64, i64) = sqlx::query_as(sql).bind(&destination).fetch_one(&mut *tx).await?;
                    *slot = Stored { objects: unsigned(objects)?, encoded_bytes: unsigned(bytes)? };
                }
                [summary.patches, summary.indexes, summary.recovery] = stored;
                let pending: i64 = sqlx::query_scalar(concat!(
                    "SELECT COUNT(*) FROM repair_patches p JOIN blobs b ON b.id = p.nzb_blob \
                     LEFT JOIN repair_patch_copies c ON c.patch_id = p.id WHERE ", live!(),
                    " AND (c.patch_id IS NULL OR (c.on_disk AND (c.destination <> $1 OR c.verified_at IS NULL)))"))
                    .bind(&destination).fetch_one(&mut *tx).await?;
                summary.pending = unsigned(pending)?;
                let (failed, elsewhere, last): (i64, i64, Option<i64>) = sqlx::query_as(
                    "SELECT (SELECT COUNT(*) FROM repair_patch_copies WHERE destination = $1 AND error IS NOT NULL), \
                     (SELECT COUNT(*) FROM repair_bucket_sets WHERE destination <> $1) \
                       + (SELECT COUNT(*) FROM repair_bucket_recovery WHERE destination <> $1), \
                     (SELECT MAX(v) FROM (SELECT MAX(verified_at) AS v FROM repair_patch_copies WHERE destination = $1 \
                       UNION ALL SELECT MAX(verified_at) FROM repair_bucket_sets WHERE destination = $1 \
                       UNION ALL SELECT MAX(verified_at) FROM repair_bucket_recovery WHERE destination = $1) m)")
                    .bind(&destination).fetch_one(&mut *tx).await?;
                summary.failed = unsigned(failed)?;
                summary.last_verified_at = last;
                elsewhere
            } else {
                // Every saved index and packet was written at an earlier destination.
                sqlx::query_scalar("SELECT (SELECT COUNT(*) FROM repair_bucket_sets) \
                     + (SELECT COUNT(*) FROM repair_bucket_recovery)")
                    .fetch_one(&mut *tx).await?
            };
            let (remote, sources): (i64, i64) = sqlx::query_as(
                "SELECT COUNT(*), COUNT(DISTINCT p.nzb_blob) FROM repair_patch_copies c \
                 JOIN repair_patches p ON p.id = c.patch_id WHERE NOT c.on_disk")
                .fetch_one(&mut *tx).await?;
            tx.commit().await?;
            summary.elsewhere = unsigned(elsewhere)?;
            summary.bucket_only = unsigned(remote)?;
            summary.bucket_only_sources = unsigned(sources)?;
        });
        Ok(summary)
    }

    /// One page of the stored article message IDs, a superset for cheap read misses,
    /// in ascending order after `after`. Lets the negative cache rebuild within a budget.
    pub async fn repair_message_id_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>, Error> {
        let limit = i64::try_from(limit.clamp(1, MAX_MESSAGE_ID_PAGE)).expect("4096 fits i64");
        Ok(on!(self, pool => match after {
            Some(after) => sqlx::query_scalar(
                "SELECT DISTINCT message_id FROM repair_patches WHERE message_id IS NOT NULL \
                 AND message_id > $1 ORDER BY message_id LIMIT $2")
                .bind(after).bind(limit).fetch_all(pool).await?,
            None => sqlx::query_scalar(
                "SELECT DISTINCT message_id FROM repair_patches WHERE message_id IS NOT NULL \
                 ORDER BY message_id LIMIT $1")
                .bind(limit).fetch_all(pool).await?,
        }))
    }
}

/// The owner still uses this NZB blob at this generation (`$1` NZB, `$2` generation, `$3` owner).
const fn owned_source(owner: Owner) -> &'static str {
    match owner {
        Owner::Item(_) => {
            "SELECT b.generation FROM blobs b WHERE b.id = $1 AND b.generation = $2 \
             AND EXISTS (SELECT 1 FROM items WHERE id = $3 AND nzb_blob = b.id AND kind <> 1)"
        }
        Owner::Queue(_) => {
            "SELECT b.generation FROM blobs b WHERE b.id = $1 AND b.generation = $2 \
             AND EXISTS (SELECT 1 FROM queue WHERE id = $3 AND nzb_blob = b.id)"
        }
    }
}

const fn owner_id(owner: Owner) -> Uuid {
    match owner {
        Owner::Item(id) => id.0,
        Owner::Queue(id) => id.0,
    }
}
