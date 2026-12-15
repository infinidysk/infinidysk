//! Validation and classification of Decypharr `.meta` file segment maps into native
//! [`FileMeta`] layouts.
//!
//! The survey and playback conversion use the same validation and run boundaries.

use std::collections::HashSet;

use infinidysk_core::{ByteRange, FileMeta, FilePart, MultipartFile, Segment, Segments};

use super::codec::{MAX_MSGID_BYTES, MAX_SEGMENTS, NzbFileMeta};
use super::convert::{ConversionError, MAX_PROBES};

/// Maximum Usenet message-id length accepted by `infinidysk-nntp` (without angle brackets).
const MAX_MESSAGE_ID_LEN: usize = 250;

/// Why a Decypharr file is not carried over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Skip {
    CompressedArchive,
    Encrypted,
    UnsupportedFileType,
    UnexpectedByteRange,
    LocalDownload,
    LegacyMetaFormat,
    IncompleteJob,
}

impl Skip {
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::CompressedArchive => "compressed archive member",
            Self::Encrypted => "encrypted archive member",
            Self::UnsupportedFileType => "unsupported file type",
            Self::UnexpectedByteRange => "entry has unexpected byte range",
            Self::LocalDownload => "entry uses local download action",
            Self::LegacyMetaFormat => "legacy protobuf .meta format",
            Self::IncompleteJob => "job is not completed",
        }
    }
}

/// Classification of one visible Decypharr NZB file.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Multi-volume or clipped stored archive whose run geometry is provably sound offline
    /// with untrusted tail sizing (`sizes_trusted = false`).
    OfflineUntrustedTail(FileMeta),
    /// Valid file whose exact segment sizes or volume start offsets require bounded NNTP
    /// probes at import time.
    Probe { estimated_probes: u64 },
    /// Deliberately excluded with a user-facing reason.
    Skipped(Skip),
    /// Corrupt or inconsistent segment map; the reason names no file.
    Failed(&'static str),
}

pub(super) struct ValidSeg<'a> {
    number: i64,
    pub(super) id: &'a str,
    pub(super) bytes: u32,
    pub(super) data_start: u64,
}

/// Strips a single outer `<...>` pair if present and validates against `infinidysk-nntp`'s
/// message-id rules (non-empty, `<= 250` bytes, ASCII graphic, no angle brackets).
fn normalize_message_id(raw: &str) -> Option<&str> {
    let trimmed = raw
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(raw);
    if trimmed.is_empty() || trimmed.len() > MAX_MESSAGE_ID_LEN {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'<' && b != b'>')
    {
        return None;
    }
    Some(trimmed)
}

pub(super) fn validate(file: &NzbFileMeta) -> Result<Vec<ValidSeg<'_>>, ConversionError> {
    const RANGE_ERROR: ConversionError =
        ConversionError::Invalid("segment size or range is out of bounds");
    if file.is_deleted {
        return Err(ConversionError::Invalid("file is deleted"));
    }
    let is_archive = match file.file_type.as_str() {
        "media" => false,
        "rar" | "7z" | "zip" => true,
        _ => return Err(ConversionError::Skipped(Skip::UnsupportedFileType)),
    };

    if file.is_encrypted {
        return Err(ConversionError::Skipped(Skip::Encrypted));
    }
    // Decypharr's processMediaFile leaves IsStored = false on plain media files.
    // Only archive members carry compression state in IsStored.
    if is_archive && !file.is_stored {
        return Err(ConversionError::Skipped(Skip::CompressedArchive));
    }

    if file.segments.is_empty() {
        return Err(ConversionError::Invalid("file has no segments"));
    }
    if file.segments.len() > MAX_SEGMENTS {
        return Err(ConversionError::Invalid("too many file segments"));
    }
    let Some(file_size) = u64::try_from(file.size).ok().filter(|&n| n > 0) else {
        return Err(ConversionError::Invalid("file size is out of bounds"));
    };

    let mut segs = Vec::with_capacity(file.segments.len());
    let mut cursor = 0u64;
    let mut id_budget = MAX_MSGID_BYTES;
    for raw in &file.segments {
        let Some(id) = normalize_message_id(&raw.message_id) else {
            return Err(ConversionError::Invalid("segment has invalid message-id"));
        };
        id_budget = id_budget
            .checked_sub(id.len())
            .ok_or(ConversionError::Invalid("too many message-id bytes"))?;
        let bytes = u32::try_from(raw.bytes)
            .ok()
            .filter(|&n| n > 0)
            .ok_or(RANGE_ERROR)?;
        let start_offset = u64::try_from(raw.start_offset).map_err(|_| RANGE_ERROR)?;
        let end_offset = u64::try_from(raw.end_offset).map_err(|_| RANGE_ERROR)?;
        let data_start = u64::try_from(raw.segment_data_start).map_err(|_| RANGE_ERROR)?;
        if start_offset != cursor {
            return Err(ConversionError::Invalid(
                "segment ranges are not contiguous",
            ));
        }
        let expected_end = start_offset
            .checked_add(u64::from(bytes))
            .and_then(|e| e.checked_sub(1));
        if expected_end != Some(end_offset) {
            return Err(ConversionError::Invalid(
                "segment length disagrees with byte range",
            ));
        }
        if data_start
            .checked_add(u64::from(bytes))
            .is_none_or(|end| u32::try_from(end).is_err())
        {
            return Err(RANGE_ERROR);
        }
        let Some(next) = cursor.checked_add(u64::from(bytes)) else {
            return Err(ConversionError::Invalid(
                "segment ranges overflow file size",
            ));
        };
        cursor = next;
        segs.push(ValidSeg {
            number: raw.number,
            id,
            bytes,
            data_start,
        });
    }

    if cursor != file_size {
        return Err(ConversionError::Invalid(
            "segment ranges do not add up to the file size",
        ));
    }

    Ok(segs)
}

/// A run borrows the validated map. Only the conversion path resolves probes.
pub(super) enum Run<'a> {
    Offline(Box<FilePart>),
    Plain {
        segments: &'a [ValidSeg<'a>],
        probe_head: bool,
    },
    Slice(&'a [ValidSeg<'a>]),
}

/// Both callers validate the entire file before any provider work. The estimate
/// counts distinct required articles. A bad plain stride may need one more.
pub(super) struct Plan<'a> {
    pub(super) runs: Vec<Run<'a>>,
    estimated_probes: u64,
}

pub(super) fn plan<'a>(
    file: &NzbFileMeta,
    segs: &'a [ValidSeg<'a>],
) -> Result<Plan<'a>, ConversionError> {
    let plain = file.file_type == "media" && segs.iter().all(|s| s.data_start == 0);
    let groups = split_runs(segs, plain);
    let count = groups.len();
    let mut runs = Vec::new();
    let mut probes = HashSet::new();
    for (idx, run) in groups.into_iter().enumerate() {
        let first = &run[0];
        let (last, body) = run.split_last().expect("runs are nonempty");
        if run.len() > 2 {
            // Adjacent repeats already form separate runs.
            let mut ids = HashSet::with_capacity(run.len());
            if !run.iter().all(|s| ids.insert(s.id)) {
                return Err(ConversionError::Invalid(
                    "article repeats within one posted run",
                ));
            }
            // The first slice must reach the end of its article. The probe checks
            // that length. Check every interior stride too, since errors can cancel.
            let stride = first.data_start + u64::from(first.bytes);
            if !plain && body[1..].iter().any(|s| u64::from(s.bytes) != stride) {
                return Err(ConversionError::Invalid(
                    "archive middle segment disagrees with article size",
                ));
            }
        }
        if plain {
            // A single full segment cannot establish a repeated stride.
            let probe_head = body.len() == 1
                || last.bytes > first.bytes
                || body.iter().any(|s| s.bytes != first.bytes);
            if probe_head {
                probes.insert(first.id);
            }
            runs.push(Run::Plain {
                segments: run,
                probe_head,
            });
        } else if file.file_type != "media"
            && let Some(part) = offline_part(run, file.segment_size, idx + 1 < count)
        {
            runs.push(Run::Offline(Box::new(part)));
            continue;
        } else {
            probes.insert(first.id);
            runs.push(Run::Slice(run));
        }
        probes.insert(last.id);
        if probes.len() > MAX_PROBES {
            return Err(ConversionError::ProbeLimit);
        }
    }
    Ok(Plan {
        runs,
        estimated_probes: probes.len() as u64,
    })
}

/// Classify without contacting providers.
pub fn classify(file: &NzbFileMeta) -> Outcome {
    let result = validate(file).and_then(|segs| {
        let plan = plan(file, &segs)?;
        if plan.estimated_probes > 0 {
            return Ok(Outcome::Probe {
                estimated_probes: plan.estimated_probes,
            });
        }
        let parts = plan
            .runs
            .into_iter()
            .filter_map(|run| match run {
                Run::Offline(part) => Some(*part),
                _ => None,
            })
            .collect();
        Ok(Outcome::OfflineUntrustedTail(FileMeta::Multipart(
            MultipartFile { parts, crypt: None },
        )))
    });
    match result {
        Ok(outcome) => outcome,
        Err(ConversionError::Skipped(skip)) => Outcome::Skipped(skip),
        Err(error) => Outcome::Failed(error.reason()),
    }
}

/// Splits a validated segment list into runs whenever part numbers stop advancing by 1,
/// a segment clips its start (`data_start > 0`), a message-id repeats, or the preceding
/// non-initial segment was shorter than the run's established part size (tail clip).
fn split_runs<'a>(segs: &'a [ValidSeg<'a>], plain: bool) -> Vec<&'a [ValidSeg<'a>]> {
    let mut runs = Vec::new();
    let mut start = 0usize;
    let mut run_part: Option<u32> = None;

    for i in 1..segs.len() {
        let prev = &segs[i - 1];
        let cur = &segs[i];
        let run_len = i - start;

        if run_len == 2 && prev.data_start == 0 {
            run_part = Some(prev.bytes);
        }

        let boundary = cur.number != prev.number.saturating_add(1)
            || cur.data_start > 0
            || cur.id == prev.id
            || (!plain && run_len >= 2 && run_part.is_some_and(|p| prev.bytes < p));

        if boundary {
            runs.push(&segs[start..i]);
            start = i;
            run_part = None;
        }
    }
    runs.push(&segs[start..]);
    runs
}

/// Builds an offline [`FilePart`] when a run's posted volume geometry is unambiguous:
/// starts at article 0 or 1 (`offset = 0`), has at least 2 segments, has a confirmed
/// uniform `part_size` matching `first.data_start + first.bytes`, uniform middle segments,
/// and an unclipped-start last segment `<= part_size`.
fn offline_part(
    run: &[ValidSeg<'_>],
    hint_segment_size: i64,
    split_after: bool,
) -> Option<FilePart> {
    if run.len() < 2 {
        return None;
    }
    let first = &run[0];
    if first.number != 0 && first.number != 1 {
        return None;
    }

    let part_size_u64 = first.data_start.checked_add(u64::from(first.bytes))?;
    let part_size = u32::try_from(part_size_u64).ok().filter(|&p| p > 0)?;

    let m = run.len();
    let last = &run[m - 1];
    if last.data_start != 0 || last.bytes > part_size {
        return None;
    }

    if m == 2 && last.bytes != part_size && hint_segment_size != i64::from(part_size) {
        // With only two segments and a shorter tail, require the file's recorded
        // segment_size to corroborate `part_size` before trusting it offline.
        return None;
    }

    let mut items = Vec::with_capacity(m);
    for seg in &run[..m - 1] {
        items.push(Segment {
            id: seg.id.to_owned(),
            size: part_size,
            fallbacks: Vec::new(),
        });
    }
    items.push(Segment {
        id: last.id.to_owned(),
        size: last.bytes,
        fallbacks: Vec::new(),
    });

    let data_end = u64::try_from(m - 1)
        .ok()?
        .checked_mul(u64::from(part_size))?
        .checked_add(u64::from(last.bytes))?;

    Some(FilePart {
        segments: Segments {
            items,
            sizes_trusted: false,
            missing: Vec::new(),
            corrupt: Vec::new(),
        },
        offset: 0,
        data: ByteRange {
            start: first.data_start,
            end: data_end,
        },
        split_after,
        proof: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decypharr::codec::NzbSegmentMeta;

    fn seg(
        number: i64,
        id: &str,
        bytes: i64,
        start_offset: i64,
        segment_data_start: i64,
    ) -> NzbSegmentMeta {
        NzbSegmentMeta {
            number,
            message_id: id.to_owned(),
            bytes,
            start_offset,
            end_offset: start_offset + bytes - 1,
            segment_data_start,
        }
    }

    fn base_file(file_type: &str, is_stored: bool, segments: Vec<NzbSegmentMeta>) -> NzbFileMeta {
        let size = segments.iter().map(|s| s.bytes).sum();
        NzbFileMeta {
            name: "1.mkv".to_owned(),
            internal_path: String::new(),
            size,
            start_offset: 0,
            file_type: file_type.to_owned(),
            is_deleted: false,
            is_stored,
            segment_size: 0,
            is_encrypted: false,
            segments,
        }
    }

    fn outcome_kind(outcome: &Outcome) -> &'static str {
        match outcome {
            Outcome::OfflineUntrustedTail(_) => "OfflineUntrustedTail",
            Outcome::Probe { .. } => "Probe",
            Outcome::Skipped(_) => "Skipped",
            Outcome::Failed(_) => "Failed",
        }
    }

    #[test]
    fn plain_uniform_media_with_is_stored_false_requires_single_tail_probe() {
        let file = base_file(
            "media",
            false,
            vec![
                seg(1, "m1@test", 750_000, 0, 0),
                seg(2, "m2@test", 750_000, 750_000, 0),
                seg(3, "m3@test", 250_000, 1_500_000, 0),
            ],
        );
        assert_eq!(
            classify(&file),
            Outcome::Probe {
                estimated_probes: 1
            }
        );
    }

    #[test]
    fn joined_plain_media_never_trusts_offline_tails() {
        let file = base_file(
            "media",
            false,
            vec![
                seg(1, "j1a@test", 750_000, 0, 0),
                seg(2, "j1b@test", 750_000, 750_000, 0),
                seg(3, "j1c@test", 250_000, 1_500_000, 0),
                seg(1, "j2a@test", 750_000, 1_750_000, 0),
                seg(2, "j2b@test", 750_000, 2_500_000, 0),
                seg(3, "j2c@test", 100_000, 3_250_000, 0),
            ],
        );
        assert_eq!(
            classify(&file),
            Outcome::Probe {
                estimated_probes: 2
            }
        );
    }

    #[test]
    fn plain_estimated_non_uniform_media_requires_probe() {
        let file = base_file(
            "media",
            false,
            vec![
                seg(1, "e1@test", 751_200, 0, 0),
                seg(2, "e2@test", 749_800, 751_200, 0),
                seg(3, "e3@test", 200_000, 1_501_000, 0),
            ],
        );
        assert_eq!(
            classify(&file),
            Outcome::Probe {
                estimated_probes: 2
            }
        );
    }

    #[test]
    fn multivolume_stored_rar_with_clipped_head_and_tail_is_offline_untrusted_tail() {
        const PART: u32 = 750_000;
        let p = i64::from(PART);
        let file = base_file(
            "rar",
            true,
            vec![
                // Volume 1: head clipped by 128 bytes, middle full, tail clipped to 400_000.
                seg(1, "v1a@test", p - 128, 0, 128),
                seg(2, "v1b@test", p, p - 128, 0),
                seg(3, "v1c@test", 400_000, 2 * p - 128, 0),
                // Volume 2: head clipped by 64 bytes, middle full, tail 100_000.
                seg(1, "v2a@test", p - 64, 2 * p - 128 + 400_000, 64),
                seg(2, "v2b@test", p, 3 * p - 192 + 400_000, 0),
                seg(3, "v2c@test", 100_000, 4 * p - 192 + 400_000, 0),
            ],
        );
        match classify(&file) {
            Outcome::OfflineUntrustedTail(FileMeta::Multipart(mp)) => {
                assert!(mp.crypt.is_none());
                assert_eq!(mp.parts.len(), 2);
                assert_eq!(mp.size(), u64::try_from(file.size).unwrap());

                let p0 = &mp.parts[0];
                assert!(!p0.segments.sizes_trusted);
                assert_eq!(p0.offset, 0);
                assert_eq!(
                    p0.data,
                    ByteRange {
                        start: 128,
                        end: 2 * u64::from(PART) + 400_000
                    }
                );
                assert_eq!(p0.segments.items[0].size, PART);
                assert_eq!(p0.segments.items[1].size, PART);
                assert_eq!(p0.segments.items[2].size, 400_000);
                assert!(p0.split_after);

                let p1 = &mp.parts[1];
                assert!(!p1.segments.sizes_trusted);
                assert_eq!(p1.offset, 0);
                assert_eq!(
                    p1.data,
                    ByteRange {
                        start: 64,
                        end: 2 * u64::from(PART) + 100_000
                    }
                );
                assert!(!p1.split_after);
            }
            other => panic!(
                "expected OfflineUntrustedTail, got {}",
                outcome_kind(&other)
            ),
        }
    }

    #[test]
    fn rar_in_7z_repeated_message_id_and_mid_volume_cut_requires_probe() {
        let file = base_file(
            "rar",
            true,
            vec![
                seg(1, "shared@test", 300_000, 0, 100),
                seg(2, "shared@test", 200_000, 300_000, 400_000),
            ],
        );
        assert_eq!(
            classify(&file),
            Outcome::Probe {
                estimated_probes: 1
            }
        );

        // A non-adjacent repeat within a run would place one article at two offsets.
        let p = 750_000;
        let non_adjacent = base_file(
            "rar",
            true,
            vec![
                seg(1, "dup@test", p - 64, 0, 64),
                seg(2, "mid@test", p, p - 64, 0),
                seg(3, "dup@test", 200_000, 2 * p - 64, 0),
            ],
        );
        assert_eq!(
            classify(&non_adjacent),
            Outcome::Failed("article repeats within one posted run")
        );
    }

    #[test]
    fn compressed_7z_and_encrypted_rar_are_skipped() {
        let compressed = base_file("7z", false, vec![seg(1, "c1@test", 1000, 0, 0)]);
        assert_eq!(
            classify(&compressed),
            Outcome::Skipped(Skip::CompressedArchive)
        );

        let mut encrypted = base_file("rar", true, vec![seg(1, "e1@test", 1000, 0, 0)]);
        encrypted.is_encrypted = true;
        assert_eq!(classify(&encrypted), Outcome::Skipped(Skip::Encrypted));
    }

    #[test]
    fn invalid_ranges_and_gaps_fail() {
        let mut gap = base_file(
            "media",
            false,
            vec![seg(1, "g1@test", 100, 0, 0), seg(2, "g2@test", 100, 101, 0)],
        );
        gap.size = 200;
        assert_eq!(
            classify(&gap),
            Outcome::Failed("segment ranges are not contiguous")
        );

        let bad_id = base_file("media", false, vec![seg(1, "bad id@test", 100, 0, 0)]);
        assert_eq!(
            classify(&bad_id),
            Outcome::Failed("segment has invalid message-id")
        );
    }
}
