//! Where the repaired articles of one delivered file are kept, and what the repair bucket
//! references overall. Reads only the local catalog and the file's own metadata blob:
//! no bucket I/O, no provider I/O and no scan of other files. Jobs are not coverage.

use std::collections::{HashMap, HashSet};

use infinidysk_core::{BlobId, ByteRange, FileMeta, blob, repair::Omitted};
use infinidysk_db::{
    Db, Error, Item,
    repair_bucket::{Binding, CopyWork, MAX_RECOVERY_PACKETS, Mode, SavedSet, Stored, Summary},
};
use serde::Serialize;
use utoipa::ToSchema;

/// Health's availability check decodes no larger metadata either.
const MAX_META_BYTES: usize = 16_000_000;
const MAX_META_SQL: i64 = 16_000_000;

/// How completely the file's articles were matched against the repair catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mapping {
    /// Every article the file reads was matched.
    Complete,
    /// Some placeholders have no trusted posted range; `unknown_articles` counts them.
    Partial,
    /// The file's layout or its repairs could not be read now. Every count is zero.
    Unknown,
}

/// A current problem with reading the file's repaired articles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoverageIssue {
    /// Some articles exist only at a bucket this install is not bound to now.
    BucketDetached,
    /// Some articles exist only in the bucket, and bucket access is off.
    BucketOff,
    /// The file needs the bound bucket and the server has no active connection.
    BucketUnavailable,
    /// The last upload or check of some bucket copies failed. They are retried.
    CopyFailed,
    /// Two saved repairs of one article differ, so reads of that article fail.
    ConflictingRepairs,
    /// Some articles could not be matched; see `mapping`.
    UnknownMapping,
}

/// Where the private index of one PAR2 set the file reads is saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    /// Verified at the bound bucket.
    Saved,
    /// Saved only at a bucket this install is not bound to now.
    Elsewhere,
    /// Not saved for the file's current NZB.
    Missing,
}

/// Saved PAR2 data of one set, separate from what the file's repairs depend on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct SetCoverage {
    pub index: IndexState,
    pub index_verified_at: Option<i64>,
    /// Recovery packets saved with the index.
    pub recovery_packets: u64,
    /// Packets kept per set at most.
    pub recovery_target: u64,
}

/// The repaired articles one file reads, by where their verified bytes are. Counts each
/// posted article once, including articles of an archive volume the file shares.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct RepairCoverage {
    pub mapping: Mapping,
    pub local_only: u64,
    /// On disk and verified at the bound bucket.
    pub both: u64,
    /// Only at the bound bucket.
    pub bucket_only: u64,
    /// Only at a bucket this install is not bound to now.
    pub detached: u64,
    /// Copies at the bound bucket whose last upload or check failed.
    pub failed: u64,
    /// Placeholders whose repair state is unknown because their posted range is.
    pub unknown_articles: u64,
    /// Reading the whole file needs a bucket.
    pub depends_on_bucket: bool,
    /// Latest complete check of one of these articles at the bound bucket.
    pub last_verified_at: Option<i64>,
    pub issues: Vec<CoverageIssue>,
    /// The PAR2 sets the file reads, in file order.
    pub sets: Vec<SetCoverage>,
    /// Posted files the file reads that name no PAR2 set.
    pub posted_files_without_set: u64,
}

impl RepairCoverage {
    fn unknown() -> Self {
        Self {
            mapping: Mapping::Unknown,
            local_only: 0,
            both: 0,
            bucket_only: 0,
            detached: 0,
            failed: 0,
            unknown_articles: 0,
            depends_on_bucket: false,
            last_verified_at: None,
            issues: vec![CoverageIssue::UnknownMapping],
            sets: Vec::new(),
            posted_files_without_set: 0,
        }
    }
}

/// An article the file reads.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Need<'a> {
    Named(&'a str),
    Omitted(Omitted),
}

/// The articles that overlap the file's bytes and the set of each posted file, in order.
struct Layout<'a> {
    needs: Vec<Need<'a>>,
    unknown: u64,
    sets: Vec<[u8; 16]>,
    without_set: u64,
}

fn layout(meta: &FileMeta, source: Option<(BlobId, i64)>) -> Layout<'_> {
    let mut seen = HashSet::new();
    let mut out = Layout {
        needs: Vec::new(),
        unknown: 0,
        sets: Vec::new(),
        without_set: 0,
    };
    for run in meta.runs() {
        match run.proof.and_then(|proof| proof.set_id) {
            Some(set) if !out.sets.contains(&set) => out.sets.push(set),
            Some(_) => {}
            None => out.without_set += 1,
        }
        // The reader places segments arithmetically from the run offset, as here.
        let mut at = run.offset;
        for segment in &run.segments.items {
            let start = at;
            at = at.saturating_add(u64::from(segment.size));
            if segment.size == 0 || at <= run.data.start || start >= run.data.end {
                continue;
            }
            let need = if segment.id.is_empty() {
                let begin = run.segments.sizes_trusted.then_some(start);
                // No source, offset or set identifies it, or its range is invalid.
                let Ok(Some(key)) = Omitted::for_segment(source, segment, begin, run.proof) else {
                    out.unknown += 1;
                    continue;
                };
                Need::Omitted(key)
            } else {
                Need::Named(&segment.id)
            };
            if seen.insert(need.clone()) {
                out.needs.push(need);
            }
        }
    }
    out
}

fn same_body(a: &CopyWork, b: &CopyWork) -> bool {
    let (a, b) = (&a.patch, &b.patch);
    a.sha256 == b.sha256
        && a.source.message_id == b.source.message_id
        && a.source.range == b.source.range
        && a.source.file_length == b.source.file_length
        && a.source.part == b.source.part
        && a.source.total == b.source.total
}

type OmittedKey = ([u8; 16], [u8; 16], ByteRange);

/// Counts the file's articles by where the copies a read may select are.
fn tally(
    layout: &Layout<'_>,
    named: &[CopyWork],
    omitted: &[CopyWork],
    binding: Option<&Binding>,
    saved: &[SavedSet],
) -> RepairCoverage {
    let mut by_id: HashMap<&str, Vec<&CopyWork>> = HashMap::new();
    for work in named {
        if let Some(id) = work.patch.source.message_id.as_deref() {
            by_id.entry(id).or_default().push(work);
        }
    }
    let mut by_range: HashMap<OmittedKey, Vec<&CopyWork>> = HashMap::new();
    for work in omitted {
        let source = &work.patch.source;
        by_range
            .entry((source.set, source.file, source.range))
            .or_default()
            .push(work);
    }
    let destination = binding.map(|b| b.destination);
    let mut coverage = RepairCoverage {
        mapping: if layout.unknown == 0 {
            Mapping::Complete
        } else {
            Mapping::Partial
        },
        local_only: 0,
        both: 0,
        bucket_only: 0,
        detached: 0,
        failed: 0,
        unknown_articles: layout.unknown,
        depends_on_bucket: false,
        last_verified_at: None,
        issues: Vec::new(),
        sets: Vec::new(),
        posted_files_without_set: layout.without_set,
    };
    let mut conflicts = false;
    for need in &layout.needs {
        let candidates = match need {
            Need::Named(id) => by_id.get(id),
            Need::Omitted(key) => by_range.get(&(key.set, key.file, key.range)),
        };
        let Some(candidates) = candidates.filter(|c| !c.is_empty()) else {
            continue;
        };
        // Reads refuse disagreeing repairs, and an omitted repair must match its proof.
        conflicts |= candidates.iter().any(|c| !same_body(candidates[0], c))
            || matches!(need, Need::Omitted(key)
                if candidates.iter().any(|c| c.patch.source.file_length != key.file_length));
        let (mut local, mut remote, mut failed) = (false, false, false);
        for candidate in candidates {
            let Some(copy) = &candidate.copy else {
                local = true;
                continue;
            };
            local |= copy.on_disk;
            if Some(copy.destination) != destination {
                continue;
            }
            failed |= copy.error.is_some();
            if let Some(at) = copy.verified_at {
                remote = true;
                coverage.last_verified_at = coverage.last_verified_at.max(Some(at));
            }
        }
        coverage.failed += u64::from(failed);
        match (local, remote) {
            (true, false) => coverage.local_only += 1,
            (true, true) => coverage.both += 1,
            (false, true) => coverage.bucket_only += 1,
            (false, false) => coverage.detached += 1,
        }
    }
    coverage.depends_on_bucket = coverage.bucket_only + coverage.detached > 0;
    for (present, issue) in [
        (coverage.detached > 0, CoverageIssue::BucketDetached),
        (
            coverage.bucket_only > 0 && binding.is_some_and(|b| b.mode == Mode::Off),
            CoverageIssue::BucketOff,
        ),
        (coverage.failed > 0, CoverageIssue::CopyFailed),
        (conflicts, CoverageIssue::ConflictingRepairs),
        (layout.unknown > 0, CoverageIssue::UnknownMapping),
    ] {
        if present {
            coverage.issues.push(issue);
        }
    }
    coverage.sets = layout
        .sets
        .iter()
        .map(|set| {
            let target = MAX_RECOVERY_PACKETS as u64;
            saved.iter().find(|s| s.set == *set).map_or(
                SetCoverage {
                    index: IndexState::Missing,
                    index_verified_at: None,
                    recovery_packets: 0,
                    recovery_target: target,
                },
                |s| SetCoverage {
                    index: if Some(s.destination) == destination {
                        IndexState::Saved
                    } else {
                        IndexState::Elsewhere
                    },
                    index_verified_at: Some(s.verified_at),
                    recovery_packets: s.recovery.len() as u64,
                    recovery_target: target,
                },
            )
        })
        .collect();
    coverage
}

/// `None` when no repair, saved set or bucket binding could apply to the file, so
/// files of an install without them never decode their metadata here.
pub(super) async fn file_coverage(db: &Db, item: &Item) -> Option<RepairCoverage> {
    match read(db, item).await {
        Ok(coverage) => coverage,
        Err(error @ Error::RepairBounds(_)) => {
            tracing::debug!(reason = %error, "repair coverage is too large to list");
            Some(RepairCoverage::unknown())
        }
        Err(error) => {
            tracing::warn!(reason = %error, "repair coverage could not be read");
            Some(RepairCoverage::unknown())
        }
    }
}

async fn read(db: &Db, item: &Item) -> Result<Option<RepairCoverage>, Error> {
    let Some(meta_id) = item.meta_blob else {
        return Ok(None);
    };
    let binding = db.repair_bucket().await?;
    let (source, saved) = match item.nzb_blob {
        Some(nzb) => {
            let Some((generation, _)) = db.repair_generations(item.id, meta_id, nzb).await? else {
                return Ok(Some(RepairCoverage::unknown()));
            };
            (
                Some((nzb, generation)),
                db.bucket_sets(nzb, generation).await?,
            )
        }
        None => (None, Vec::new()),
    };
    let repairs = db.may_have_repairs();
    if binding.is_none() && !repairs && saved.is_empty() {
        return Ok(None);
    }
    let raw = match source {
        // Placeholder ranges belong to the NZB generation read with the metadata.
        Some((nzb, generation)) => match db
            .repair_metadata_limited(item.id, meta_id, nzb, MAX_META_SQL)
            .await?
        {
            Some((current, raw)) if current == generation => raw,
            _ => return Ok(Some(RepairCoverage::unknown())),
        },
        None => match db.repair_blob(meta_id, MAX_META_SQL).await? {
            Some(raw) => raw,
            None => return Ok(Some(RepairCoverage::unknown())),
        },
    };
    let Ok(meta) = blob::decode_meta_limited(&raw, MAX_META_BYTES) else {
        return Ok(Some(RepairCoverage::unknown()));
    };
    let layout = layout(&meta, source);
    let (mut named, mut omitted) = (Vec::new(), Vec::new());
    if repairs {
        let ids: Vec<&str> = layout
            .needs
            .iter()
            .filter_map(|need| match need {
                Need::Named(id) => Some(*id),
                Need::Omitted(_) => None,
            })
            .collect();
        named = db.article_copies(&ids).await?;
        if let Some((nzb, generation)) = source
            && layout.needs.iter().any(|n| matches!(n, Need::Omitted(_)))
        {
            omitted = db.omitted_copies(nzb, generation).await?;
        }
    }
    Ok(Some(tally(
        &layout,
        &named,
        &omitted,
        binding.as_ref(),
        &saved,
    )))
}

/// Bucket access as the catalog records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BucketMode {
    Off,
    Paused,
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct StoredObjects {
    pub objects: u64,
    pub encoded_bytes: u64,
}

impl From<Stored> for StoredObjects {
    fn from(stored: Stored) -> Self {
        Self {
            objects: stored.objects,
            encoded_bytes: stored.encoded_bytes,
        }
    }
}

/// Referenced bucket storage and copy work from the local catalog. The provider may
/// bill more, such as old versions and objects no row references.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct BucketStorage {
    /// `None` while no bucket is bound; references to an earlier one remain.
    pub mode: Option<BucketMode>,
    pub bound_at: Option<i64>,
    /// Distinct repaired-article objects verified at the bound bucket.
    pub patches: StoredObjects,
    /// Distinct PAR2 set indexes saved at the bound bucket.
    pub indexes: StoredObjects,
    /// Distinct recovery packets saved at the bound bucket.
    pub recovery: StoredObjects,
    /// Repairs in use without a verified copy at the bound bucket.
    pub pending_uploads: u64,
    /// Copies at the bound bucket whose last upload or check failed.
    pub failed_copies: u64,
    /// Repairs whose only copy is in a bucket, bound or not.
    pub bucket_only_articles: u64,
    /// NZB sources with a bucket-only repair. One source can hold many files; files
    /// are not counted, since that needs every file's metadata.
    pub bucket_only_sources: u64,
    /// Set indexes and recovery packets saved only at an earlier bucket.
    pub references_elsewhere: u64,
    pub last_verified_at: Option<i64>,
}

/// `None` while unbound with no repair or saved PAR2 data at an earlier bucket.
pub(super) fn storage(summary: &Summary) -> Option<BucketStorage> {
    if *summary == Summary::default() {
        return None;
    }
    let binding = summary.binding.as_ref();
    Some(BucketStorage {
        mode: binding.map(|b| match b.mode {
            Mode::Off => BucketMode::Off,
            Mode::Paused => BucketMode::Paused,
            Mode::Active => BucketMode::Active,
        }),
        bound_at: binding.map(|b| b.bound_at),
        patches: summary.patches.into(),
        indexes: summary.indexes.into(),
        recovery: summary.recovery.into(),
        pending_uploads: summary.pending,
        failed_copies: summary.failed,
        bucket_only_articles: summary.bucket_only,
        bucket_only_sources: summary.bucket_only_sources,
        references_elsewhere: summary.elsewhere,
        last_verified_at: summary.last_verified_at,
    })
}

#[cfg(test)]
mod tests {
    use infinidysk_core::{
        FilePart, MultipartFile, Par2Proof, PatchId, Segment, Segments,
        repair::{Patch, Source},
    };
    use infinidysk_db::repair_bucket::{Object, PatchCopy, SavedRecovery};

    use super::*;

    const SET: [u8; 16] = [1; 16];
    const HERE: [u8; 32] = [0xa; 32];
    const OLD: [u8; 32] = [0xb; 32];

    fn segment(id: &str) -> Segment {
        Segment {
            id: id.into(),
            size: 10,
            number: None,
            fallbacks: Vec::new(),
        }
    }

    fn proof(file: u8) -> Par2Proof {
        Par2Proof {
            set_id: Some(SET),
            file_length: 30,
            slice_size: 4,
            slice_md5: Vec::new(),
            slice_crc32: Vec::new(),
            file_id: [file; 16],
            file_md5: [0; 16],
            md5_16k: [0; 16],
        }
    }

    fn part(ids: &[&str], data: (u64, u64), proof: Option<Par2Proof>) -> FilePart {
        FilePart {
            segments: Segments {
                items: ids.iter().map(|id| segment(id)).collect(),
                sizes_trusted: true,
                ..Segments::default()
            },
            offset: 0,
            data: ByteRange {
                start: data.0,
                end: data.1,
            },
            split_after: false,
            proof,
        }
    }

    fn repair(message_id: Option<&str>, file: u8, start: u64, copy: Option<PatchCopy>) -> CopyWork {
        CopyWork {
            patch: Patch {
                id: PatchId::new(),
                source: Source {
                    set: SET,
                    file: [file; 16],
                    range: ByteRange {
                        start,
                        end: start + 10,
                    },
                    file_length: 30,
                    message_id: message_id.map(Into::into),
                    part: message_id.map(|_| u32::try_from(start / 10 + 1).unwrap()),
                    total: None,
                },
                sha256: [3; 32],
            },
            nzb: BlobId::new(),
            generation: 0,
            copy,
        }
    }

    fn copy(destination: [u8; 32], on_disk: bool, verified_at: Option<i64>) -> PatchCopy {
        PatchCopy {
            destination,
            object: Object {
                key: "v1/patch/k".into(),
                sha256: [0; 32],
                encoded_bytes: 1,
            },
            verified_at,
            on_disk,
            attempts: 0,
            retry_at: None,
            error: None,
        }
    }

    fn binding(mode: Mode) -> Binding {
        Binding {
            destination: HERE,
            marker_key: "v1/marker/1".into(),
            marker_sha256: [0; 32],
            mode,
            revision: 1,
            bound_at: 1,
        }
    }

    /// A member that ends in a volume shared with the next member, then a volume of its
    /// own with an omitted article, and a volume without a PAR2 set.
    fn meta() -> FileMeta {
        FileMeta::Multipart(MultipartFile {
            parts: vec![
                // The volume is shared: `a` holds only the previous member's bytes.
                part(&["a", "b", "c"], (15, 30), Some(proof(1))),
                part(&["d", "", "e"], (0, 30), Some(proof(2))),
                part(&["f"], (0, 10), None),
            ],
            crypt: None,
        })
    }

    #[test]
    fn counts_the_articles_a_member_reads_by_where_their_bytes_are() {
        let meta = meta();
        let source = Some((BlobId::new(), 4));
        let layout = layout(&meta, source);
        // `a` lies before the member, and the placeholder is matched by its range.
        assert_eq!(
            layout
                .needs
                .iter()
                .filter_map(|need| match need {
                    Need::Named(id) => Some(*id),
                    Need::Omitted(_) => None,
                })
                .collect::<Vec<_>>(),
            ["b", "c", "d", "e", "f"]
        );
        assert_eq!(
            (layout.unknown, layout.sets.as_slice(), layout.without_set),
            (0, [SET].as_slice(), 1)
        );

        let mut failed = copy(HERE, true, None);
        failed.error = Some("timeout".into());
        let named = [
            // A repair outside the file never counts.
            repair(Some("a"), 1, 0, Some(copy(HERE, false, Some(9)))),
            repair(Some("b"), 1, 10, None),
            // Two sources repaired `c`; a read prefers the local copy. `d` has no repair.
            repair(Some("c"), 1, 20, Some(copy(HERE, false, Some(5)))),
            repair(Some("c"), 1, 20, Some(copy(HERE, true, Some(7)))),
            repair(Some("e"), 2, 20, Some(failed)),
            repair(Some("f"), 3, 0, Some(copy(OLD, false, Some(8)))),
        ];
        let omitted = [repair(None, 2, 10, Some(copy(HERE, false, Some(6))))];
        let saved = [SavedSet {
            set: SET,
            slice_size: 4,
            destination: HERE,
            index: Object {
                key: "v1/index/k".into(),
                sha256: [0; 32],
                encoded_bytes: 1,
            },
            verified_at: 3,
            recovery: vec![SavedRecovery {
                exponent: 0,
                destination: HERE,
                object: Object {
                    key: "v1/recovery/k".into(),
                    sha256: [0; 32],
                    encoded_bytes: 1,
                },
                verified_at: 3,
            }],
        }];
        let bound = binding(Mode::Off);
        let coverage = tally(&layout, &named, &omitted, Some(&bound), &saved);
        assert_eq!(coverage.mapping, Mapping::Complete);
        assert_eq!(
            (
                coverage.local_only,
                coverage.both,
                coverage.bucket_only,
                coverage.detached,
                coverage.failed
            ),
            (2, 1, 1, 1, 1)
        );
        assert!(coverage.depends_on_bucket);
        assert_eq!(coverage.last_verified_at, Some(7));
        assert_eq!(
            coverage.issues,
            [
                CoverageIssue::BucketDetached,
                CoverageIssue::BucketOff,
                CoverageIssue::CopyFailed
            ]
        );
        assert_eq!(
            coverage.sets,
            [SetCoverage {
                index: IndexState::Saved,
                index_verified_at: Some(3),
                recovery_packets: 1,
                recovery_target: 16,
            }]
        );
        assert_eq!(coverage.posted_files_without_set, 1);

        // Unbound: every bucket copy is detached and the index is elsewhere.
        let coverage = tally(&layout, &named, &omitted, None, &saved);
        assert_eq!(
            (coverage.local_only, coverage.both, coverage.detached),
            (3, 0, 2)
        );
        assert_eq!(coverage.failed, 0);
        assert_eq!(coverage.sets[0].index, IndexState::Elsewhere);
        assert_eq!(coverage.last_verified_at, None);
    }

    #[test]
    fn untrusted_placeholders_and_disagreeing_repairs_are_reported_not_guessed() {
        let mut meta = meta();
        if let FileMeta::Multipart(file) = &mut meta {
            file.parts[1].segments.sizes_trusted = false;
        }
        let layout = layout(&meta, Some((BlobId::new(), 0)));
        assert_eq!(layout.unknown, 1);
        let mut other = repair(Some("b"), 1, 10, None);
        other.patch.sha256 = [4; 32];
        let named = [repair(Some("b"), 1, 10, None), other];
        let coverage = tally(&layout, &named, &[], None, &[]);
        assert_eq!(coverage.mapping, Mapping::Partial);
        assert_eq!((coverage.unknown_articles, coverage.local_only), (1, 1));
        assert!(!coverage.depends_on_bucket);
        assert_eq!(
            coverage.issues,
            [
                CoverageIssue::ConflictingRepairs,
                CoverageIssue::UnknownMapping
            ]
        );
        assert_eq!(coverage.sets[0].index, IndexState::Missing);

        // Without the NZB source no placeholder can be identified.
        assert_eq!(super::layout(&self::meta(), None).unknown, 1);
    }

    #[tokio::test]
    async fn file_coverage_reads_the_file_layout_only_once_repairs_exist() {
        use infinidysk_core::{ItemId, ItemKind};
        use infinidysk_db::repair::Owner;

        let db = Db::connect("sqlite::memory:").await.unwrap();
        let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let mut file = Item::child(&root, "member.bin", ItemKind::NzbFile).unwrap();
        let (nzb, meta_id) = (BlobId::new(), BlobId::new());
        file.nzb_blob = Some(nzb);
        file.meta_blob = Some(meta_id);
        let raw = blob::encode_meta(&meta()).unwrap();
        db.insert(
            &[file.clone()],
            &[(nzb, b"nzb".as_slice()), (meta_id, &raw)],
        )
        .await
        .unwrap();
        assert_eq!(file_coverage(&db, &file).await, None);

        let source = db
            .repair_source(Owner::Item(file.id))
            .await
            .unwrap()
            .unwrap();
        let (named, omitted) = (repair(Some("b"), 1, 10, None), repair(None, 2, 10, None));
        let published = [named.patch, omitted.patch];
        assert!(db.publish_patches((), &source, &published).await.unwrap());
        let coverage = file_coverage(&db, &file).await.unwrap();
        assert_eq!(coverage.mapping, Mapping::Complete);
        assert_eq!((coverage.local_only, coverage.bucket_only), (2, 0));
        assert!(!coverage.depends_on_bucket && coverage.issues.is_empty());
        assert_eq!(coverage.sets[0].index, IndexState::Missing);
        db.close().await;
    }

    #[test]
    fn storage_is_absent_until_a_bucket_is_used_and_hides_the_destination() {
        assert_eq!(storage(&Summary::default()), None);
        let view = storage(&Summary {
            binding: Some(binding(Mode::Paused)),
            ..Summary::default()
        })
        .unwrap();
        assert_eq!(view.mode, Some(BucketMode::Paused));
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("marker") && !json.contains("destination"));
        let detached = storage(&Summary {
            elsewhere: 2,
            ..Summary::default()
        })
        .unwrap();
        assert_eq!((detached.mode, detached.references_elsewhere), (None, 2));
    }
}
