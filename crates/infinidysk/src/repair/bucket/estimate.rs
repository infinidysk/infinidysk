//! `GET /api/v1/health/par2/bucket/estimate`: what bucket storage would move, read from
//! the catalog alone. No bucket, Usenet or repair-folder I/O, so it answers before any
//! connection and while bucket access is off.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use infinidysk_db::repair_bucket::Estimate;
use serde::Serialize;
use utoipa::ToSchema;

use super::format;
use crate::admin::{Admin, ApiError, Fail};

/// Header bytes of one repaired-article bucket object. The patch header is the longest
/// version 1 header; a test checks it against [`format::Header::object_len`].
const PATCH_HEADER_BYTES: u64 = format::MAX_HEADER_LEN as u64;

/// Which repairs the upload estimate covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UploadScope {
    /// Repairs without a verified copy at the bound bucket, whatever its mode.
    BoundBucket,
    /// No bucket is bound: every repair still on disk.
    AllLocal,
}

/// Uploads a bucket would still need for the repairs in use. An upper bound: an object
/// that is already present is read, not written again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct UploadEstimate {
    pub scope: UploadScope,
    pub articles: u64,
    /// Encoded object bytes the uploads send (PUT request bodies), headers included.
    pub put_bytes: u64,
    /// Bytes the complete read-back that verifies each upload downloads (GET).
    pub verify_get_bytes: u64,
}

/// Repairs whose only copy is in a bucket, bound or not. Turning bucket access off makes
/// them unreadable; detaching or switching buckets first brings them back to disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct BucketOnlyEstimate {
    pub articles: u64,
    /// Bytes one complete GET of each object downloads.
    pub get_bytes: u64,
    /// Local repair storage they take back on disk, local headers included.
    pub local_bytes: u64,
}

/// A manual or scheduled SQLite backup embeds every repair the catalog references. The
/// estimate counts bucket-only repairs as fetched from the bucket into the copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct BackupEstimate {
    pub articles: u64,
    /// Repaired bytes embedded in the copy, bucket-only repairs included.
    pub repair_payload_bytes: u64,
    /// Bytes fetching the bucket-only repairs would download (GET).
    pub get_bytes: u64,
    /// Free space the backup folder needs, as the check before a backup computes it: the
    /// database's used pages plus the embedded repairs. `null` on PostgreSQL, which backs
    /// up with its own tools.
    pub sqlite_file_bytes: Option<u64>,
}

/// What enabling, switching off or backing up bucket storage would move. Counts
/// references in the local catalog only; the bucket may hold, and bill for, more.
/// Decimal bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct BucketEstimate {
    pub upload: UploadEstimate,
    pub bucket_only: BucketOnlyEstimate,
    pub backup: BackupEstimate,
}

/// Estimates bucket uploads, bucket-only repairs and the next SQLite backup from the local
/// catalog. Never contacts the bucket or Usenet and works without the `par2-bucket`
/// experiment, so it answers before a bucket is set up, while access is off and before a
/// manual backup.
#[utoipa::path(get, path = "/api/v1/health/par2/bucket/estimate", tag = "health",
    responses((status = 200, body = BucketEstimate), (status = 500, body = ApiError)))]
pub async fn get_bucket_estimate(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<BucketEstimate>, Fail> {
    let db = admin.queue.db();
    let counts = db.bucket_estimate().await?;
    let used = db
        .sqlite_stats()
        .await?
        .map(|stats| stats.size_bytes.saturating_sub(stats.free_bytes));
    estimate(&counts, used).map(Json).ok_or_else(|| {
        tracing::warn!(reason = "a total overflows", "bucket estimate failed");
        Fail::Internal
    })
}

/// `None` when a total does not fit: an unknown size is not shown as a number.
fn estimate(counts: &Estimate, sqlite_used_bytes: Option<u64>) -> Option<BucketEstimate> {
    let pending = &counts.pending;
    let put_bytes = PATCH_HEADER_BYTES
        .checked_mul(pending.count)?
        .checked_add(pending.payload_bytes)?;
    let all = counts.all.payload_bytes;
    let sqlite_file_bytes = match sqlite_used_bytes {
        Some(used) => Some(used.checked_add(all)?),
        None => None,
    };
    Some(BucketEstimate {
        upload: UploadEstimate {
            scope: if counts.binding.is_some() {
                UploadScope::BoundBucket
            } else {
                UploadScope::AllLocal
            },
            articles: pending.count,
            put_bytes,
            verify_get_bytes: put_bytes,
        },
        bucket_only: BucketOnlyEstimate {
            articles: counts.bucket_only.count,
            get_bytes: counts.bucket_only_encoded_bytes,
            local_bytes: counts
                .bucket_only
                .payload_bytes
                .checked_add(counts.bucket_only_header_bytes)?,
        },
        backup: BackupEstimate {
            articles: counts.all.count,
            repair_payload_bytes: all,
            get_bytes: counts.bucket_only_encoded_bytes,
            sqlite_file_bytes,
        },
    })
}

#[cfg(test)]
mod tests {
    use infinidysk_core::repair::{Patch, Source};
    use infinidysk_core::{ByteRange, PatchId};
    use infinidysk_db::repair_bucket::{Articles, Binding, Mode};

    use super::*;

    #[test]
    fn patch_header_matches_the_object_format() {
        let patch = Patch {
            id: PatchId::new(),
            source: Source {
                set: [1; 16],
                file: [2; 16],
                range: ByteRange { start: 0, end: 700 },
                file_length: 1000,
                message_id: Some("a@test".into()),
                part: Some(1),
                total: None,
            },
            sha256: [3; 32],
        };
        let header = format::Header::patch(&patch).unwrap();
        assert_eq!(header.object_len(), PATCH_HEADER_BYTES + 700);
    }

    #[test]
    fn totals_add_headers_and_keep_unknown_sizes_unknown() {
        let mut counts = Estimate {
            pending: Articles {
                count: 2,
                payload_bytes: 1000,
            },
            all: Articles {
                count: 5,
                payload_bytes: 4000,
            },
            bucket_only: Articles {
                count: 1,
                payload_bytes: 600,
            },
            bucket_only_encoded_bytes: 706,
            bucket_only_header_bytes: 90,
            ..Estimate::default()
        };
        let view = estimate(&counts, Some(50_000)).unwrap();
        assert_eq!(view.upload.scope, UploadScope::AllLocal);
        assert_eq!(
            (view.upload.articles, view.upload.put_bytes),
            (2, 2 * PATCH_HEADER_BYTES + 1000)
        );
        assert_eq!(view.upload.verify_get_bytes, view.upload.put_bytes);
        assert_eq!(
            view.bucket_only,
            BucketOnlyEstimate {
                articles: 1,
                get_bytes: 706,
                local_bytes: 690
            }
        );
        assert_eq!(
            view.backup,
            BackupEstimate {
                articles: 5,
                repair_payload_bytes: 4000,
                get_bytes: 706,
                sqlite_file_bytes: Some(54_000)
            }
        );
        assert_eq!(
            estimate(&counts, None).unwrap().backup.sqlite_file_bytes,
            None
        );
        assert_eq!(estimate(&counts, Some(u64::MAX)), None);

        counts.binding = Some(Binding {
            destination: [7; 32],
            marker_key: "v1/marker/1".into(),
            marker_sha256: [8; 32],
            mode: Mode::Off,
            revision: 0,
            bound_at: 1,
        });
        let view = estimate(&counts, None).unwrap();
        assert_eq!(view.upload.scope, UploadScope::BoundBucket);
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("marker") && !json.contains("destination"));
    }
}
