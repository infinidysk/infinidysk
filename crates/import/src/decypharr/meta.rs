//! Validation and classification of Decypharr `.meta` file segment maps into native
//! [`FileMeta`] layouts.
//!
//! Shared by the read-only survey and (in later phases) the apply path so survey counts
//! match what apply imports.

use std::collections::HashSet;

use infinidysk_core::{ByteRange, FileMeta, FilePart, MultipartFile, Segment, Segments};

use super::codec::NzbFileMeta;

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

struct ValidSeg<'a> {
    number: i64,
    id: &'a str,
    bytes: u32,
    data_start: u64,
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

/// Validates and classifies one [`NzbFileMeta`] from a decoded codec v2 `.meta` file.
#[must_use]
pub fn classify(file: &NzbFileMeta) -> Outcome {
    let is_archive = match file.file_type.as_str() {
        "media" => false,
        "rar" | "7z" | "zip" => true,
        _ => return Outcome::Skipped(Skip::UnsupportedFileType),
    };

    if file.is_encrypted {
        return Outcome::Skipped(Skip::Encrypted);
    }
    // Decypharr's processMediaFile leaves IsStored = false on plain media files.
    // Only archive members carry compression state in IsStored.
    if is_archive && !file.is_stored {
        return Outcome::Skipped(Skip::CompressedArchive);
    }

    if file.segments.is_empty() {
        return Outcome::Failed("file has no segments");
    }
    let Some(file_size) = u64::try_from(file.size).ok().filter(|&n| n > 0) else {
        return Outcome::Failed("file size is out of bounds");
    };

    let mut segs = Vec::with_capacity(file.segments.len());
    let mut cursor = 0u64;
    for raw in &file.segments {
        let Some(id) = normalize_message_id(&raw.message_id) else {
            return Outcome::Failed("segment has invalid message-id");
        };
        let Some(bytes) = u32::try_from(raw.bytes).ok().filter(|&n| n > 0) else {
            return Outcome::Failed("segment size or range is out of bounds");
        };
        let Ok(start_offset) = u64::try_from(raw.start_offset) else {
            return Outcome::Failed("segment size or range is out of bounds");
        };
        let Ok(end_offset) = u64::try_from(raw.end_offset) else {
            return Outcome::Failed("segment size or range is out of bounds");
        };
        let Ok(data_start) = u64::try_from(raw.segment_data_start) else {
            return Outcome::Failed("segment size or range is out of bounds");
        };
        if start_offset != cursor {
            return Outcome::Failed("segment ranges are not contiguous");
        }
        let expected_end = start_offset
            .checked_add(u64::from(bytes))
            .and_then(|e| e.checked_sub(1));
        if expected_end != Some(end_offset) {
            return Outcome::Failed("segment length disagrees with byte range");
        }
        if data_start
            .checked_add(u64::from(bytes))
            .is_none_or(|end| u32::try_from(end).is_err())
        {
            return Outcome::Failed("segment size or range is out of bounds");
        }
        let Some(next) = cursor.checked_add(u64::from(bytes)) else {
            return Outcome::Failed("segment ranges overflow file size");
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
        return Outcome::Failed("segment ranges do not add up to the file size");
    }

    let single_unclipped_post = !is_archive
        && (segs[0].number == 0 || segs[0].number == 1)
        && segs.iter().all(|s| s.data_start == 0)
        && segs
            .windows(2)
            .all(|w| w[1].number == w[0].number.saturating_add(1) && w[1].id != w[0].id);

    if single_unclipped_post {
        return classify_plain(&segs);
    }

    classify_multipart(&segs, file.segment_size, is_archive)
}

fn classify_plain(segs: &[ValidSeg<'_>]) -> Outcome {
    if segs.len() == 1 {
        // A single segment cannot distinguish an exact yEnc size from a 0.97 estimate.
        return Outcome::Probe {
            estimated_probes: 1,
        };
    }

    // Decypharr's `getNZBSegments` can fall back to `0.97 * encoded` on the final segment
    // even when preceding segments are uniform, and sets `file.size` from the same sum.
    // Probing the last segment (1 probe) verifies both `(n-1) * part_size` via `=ypart`
    // and the exact final segment length; non-uniform runs probe first + last (2 probes).
    let part_size = segs[0].bytes;
    let last = &segs[segs.len() - 1];
    let uniform =
        segs[..segs.len() - 1].iter().all(|s| s.bytes == part_size) && last.bytes <= part_size;
    Outcome::Probe {
        estimated_probes: if uniform { 1 } else { 2 },
    }
}

fn classify_multipart(segs: &[ValidSeg<'_>], hint_segment_size: i64, is_archive: bool) -> Outcome {
    let runs = split_runs(segs);
    let mut parts = Vec::with_capacity(runs.len());
    let mut probes_needed = 0u64;

    for (idx, run) in runs.iter().enumerate() {
        let split_after = idx + 1 < runs.len();
        if is_archive && let Some(part) = offline_part(run, hint_segment_size, split_after) {
            parts.push(part);
        } else {
            // Joined plain media has no archive header to confirm each volume's tail, so
            // every run requires probing (1 probe if uniform/single-segment, else 2).
            let uniform_run = run.len() >= 2
                && run[0].data_start == 0
                && run[..run.len() - 1]
                    .iter()
                    .all(|s| s.data_start == 0 && s.bytes == run[0].bytes)
                && run[run.len() - 1].data_start == 0
                && run[run.len() - 1].bytes <= run[0].bytes;
            probes_needed =
                probes_needed.saturating_add(if run.len() == 1 || (!is_archive && uniform_run) {
                    1
                } else {
                    2
                });
        }
    }

    if probes_needed > 0 {
        return Outcome::Probe {
            estimated_probes: probes_needed,
        };
    }

    Outcome::OfflineUntrustedTail(FileMeta::Multipart(MultipartFile { parts, crypt: None }))
}

/// Splits a validated segment list into runs whenever part numbers stop advancing by 1,
/// a segment clips its start (`data_start > 0`), a message-id repeats, or the preceding
/// non-initial segment was shorter than the run's established part size (tail clip).
fn split_runs<'a>(segs: &'a [ValidSeg<'a>]) -> Vec<&'a [ValidSeg<'a>]> {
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
            || (run_len >= 2 && run_part.is_some_and(|p| prev.bytes < p));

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

    if m >= 3 {
        if !run[1..m - 1]
            .iter()
            .all(|s| s.data_start == 0 && s.bytes == part_size)
        {
            return None;
        }
    } else if last.bytes != part_size && hint_segment_size != i64::from(part_size) {
        // With only two segments and a shorter tail, require the file's recorded
        // segment_size to corroborate `part_size` before trusting it offline.
        return None;
    }

    // One article cannot occupy two positions in the same posted volume.
    let mut seen_ids = HashSet::with_capacity(m);
    if !run.iter().all(|s| seen_ids.insert(s.id)) {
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
                estimated_probes: 2
            }
        );

        // Non-adjacent duplicate IDs (A, B, A) in one volume run must also probe, not go offline.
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
            Outcome::Probe {
                estimated_probes: 2
            }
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
