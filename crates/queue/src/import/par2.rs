//! PAR2 index files of a release: the names, sizes and hashes they give its files.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use infinidysk_core::Par2Proof;

use super::articles::{Sample, discover};
use super::{
    Error, First, HEAD, Held, Job, PAR2_MAGIC, PAR2_MAX_ARTICLES, PAR2_MAX_BYTES,
    PAR2_TOTAL_ARTICLES, PAR2_TOTAL_BYTES,
};
use crate::names::{self, Kind};
use crate::nzb::Nzb;

/// File descriptions recovered from PAR2 metadata, plus which NZB entries are confirmed
/// PAR2 postings from their already-fetched bytes.
pub(super) struct Par2 {
    pub(super) files: Vec<(Option<infinidysk_par2::Id>, u64, infinidysk_par2::File)>,
    pub(super) parity: Vec<bool>,
    /// Files whose interior bodies already contradict uniform placement.
    pub(super) nonuniform: HashSet<usize>,
    /// Prefix hashes completed by reading more than one article for metadata.
    pub(super) split_hashes: HashMap<usize, infinidysk_par2::Id>,
}

/// Files described by every PAR2 index file of the release, with their set's slice size;
/// the smallest recovery volume stands in when no index file describes any.
pub(super) async fn read_par2(
    job: &Job,
    nzb: &Nzb,
    firsts: &[Option<First>],
) -> Result<Par2, Error> {
    // PAR2 bodies are held whole.
    let par2 = |i: usize| {
        let first = firsts[i].as_ref().filter(|b| b.offset == 0)?;
        let data = first
            .pending
            .as_ref()
            .map(|p| p.data.clone())
            .or_else(|| {
                job.bodies()
                    .entries
                    .get(&nzb.files[i].segments[0].id)
                    .and_then(Held::data)
                    .cloned()
            })
            .filter(|data| data.starts_with(PAR2_MAGIC))?;
        Some((data, first.file_size))
    };
    let mut candidates: Vec<usize> = (0..firsts.len()).filter(|&i| par2(i).is_some()).collect();
    candidates.sort_by_key(|&i| {
        let file = &nzb.files[i];
        (
            file.name().to_ascii_lowercase().contains(".vol"),
            file.segments.len(),
        )
    });
    let mut files: Vec<(Option<infinidysk_par2::Id>, u64, infinidysk_par2::File)> = Vec::new();
    let mut parity = vec![false; nzb.files.len()];
    let mut split_hashes = HashMap::new();
    let mut nonuniform = HashSet::new();
    let mut seen: HashMap<_, usize> = HashMap::new();
    let (mut articles, mut bytes) = (0, 0);
    let mut skipped = Vec::new();
    for i in candidates {
        let vol = nzb.files[i].name().to_ascii_lowercase().contains(".vol");
        if vol && !files.is_empty() {
            skipped.push(i);
            continue;
        }
        let Some((data, file_size)) = par2(i) else {
            continue;
        };
        let data = if firsts[i]
            .as_ref()
            .is_some_and(|b| b.len != data.len() as u64)
        {
            match discover(job, &nzb.files[i].segments[0].id).await {
                Ok(Some(Sample::Numbered(p)))
                    if p.part == 1 && p.file_size == file_size && p.data.starts_with(&data) =>
                {
                    p.data
                }
                Ok(Some(Sample::Placed(b)))
                    if b.offset == 0 && b.file_size == file_size && b.data.starts_with(&data) =>
                {
                    b.data
                }
                Ok(_) | Err(Error::Unresolved) => continue,
                Err(e) => return Err(e),
            }
        } else {
            data
        };
        let max_size = file_size.max(nzb.files[i].bytes());
        let mut reader = infinidysk_par2::Reader::default();
        let limit = PAR2_MAX_BYTES.min(PAR2_TOTAL_BYTES - bytes);
        if !reader.push_bounded(&data, limit) {
            if names::classify(nzb.files[i].name()) != Kind::Par2 {
                parity[i] =
                    par2_prefix_set(&data, nzb.files[i].segments.len() > 1, max_size).is_some();
            }
            continue;
        }
        // A protected source can itself contain PAR2 packets. Complete its prefix
        // only from contiguous bytes the index reader already needs.
        let mut prefix = Cow::Borrowed(data.as_ref());
        let mut segments_read = 1usize;
        let mut end = data.len() as u64;
        for segment in nzb.files[i]
            .segments
            .iter()
            .skip(1)
            .take(PAR2_MAX_ARTICLES - 1)
        {
            if reader.reached_recovery()
                || reader.buffered() >= PAR2_MAX_BYTES
                || articles >= PAR2_TOTAL_ARTICLES
            {
                break;
            }
            let (offset, bytes) = match discover(job, &segment.id).await {
                Ok(Some(Sample::Placed(b))) => (b.offset, b.data),
                Ok(Some(Sample::Numbered(p)))
                    if p.part as usize == segments_read + 1
                        && p.file_size == file_size
                        && p.total
                            .is_none_or(|n| n as usize == nzb.files[i].segments.len()) =>
                {
                    (end, p.data)
                }
                Ok(_) | Err(Error::Unresolved) => break,
                Err(e) => return Err(e),
            };
            if offset != end {
                nonuniform.insert(i);
                break;
            }
            end = end.saturating_add(bytes.len() as u64);
            articles += 1;
            if segments_read + 1 < nzb.files[i].segments.len()
                && (offset != (segments_read * data.len()) as u64 || bytes.len() != data.len())
            {
                nonuniform.insert(i);
            }
            if !reader.push_bounded(&bytes, limit) {
                break;
            }
            if prefix.len() < HEAD && offset == prefix.len() as u64 {
                let take = bytes.len().min(HEAD - prefix.len());
                prefix.to_mut().extend_from_slice(&bytes[..take]);
            }
            segments_read += 1;
        }
        if let Cow::Owned(prefix) = prefix
            && (prefix.len() == HEAD || prefix.len() as u64 == file_size)
        {
            split_hashes.insert(i, infinidysk_par2::hash_16k(&prefix));
        }
        let has_unread = segments_read < nzb.files[i].segments.len();
        parity[i] = reader.volume_set(0).is_some()
            || truncated_header_set(&data, reader.buffered(), has_unread, max_size).is_some();
        bytes += reader.buffered();
        let index = reader.index();
        for f in index.files {
            let key = (index.set_id, f.id);
            if let Some(&at) = seen.get(&key) {
                let previous = &mut files[at];
                // A copy without the IFSC or Main packet lacks slices or their size;
                // it does not disagree. The file ID binds the FileDesc name, so names
                // differ only by an optional UniFileN packet.
                let p = &previous.2;
                let compatible =
                    (previous.1 == index.slice_size || previous.1 == 0 || index.slice_size == 0)
                        && (p.hash, p.hash_16k, p.length) == (f.hash, f.hash_16k, f.length)
                        && (f.slices.is_empty() || p.slices.is_empty() || f.slices == p.slices);
                if compatible {
                    previous.1 = previous.1.max(index.slice_size);
                    if previous.2.slices.is_empty() {
                        previous.2.slices = f.slices;
                    }
                } else {
                    previous.0 = None;
                }
            } else {
                seen.insert(key, files.len());
                files.push((index.set_id, index.slice_size, f));
            }
        }
    }
    // A skipped recovery volume of a set no index described may describe a matching
    // file too; its already buffered header shows the set without a download.
    let known: Vec<_> = files.iter().filter_map(|f| f.0).collect();
    let mut unread = false;
    for i in skipped {
        let Some((data, file_size)) = par2(i) else {
            continue;
        };
        let set = if names::classify(nzb.files[i].name()) == Kind::Par2 {
            data.get(32..48)
                .and_then(|set| infinidysk_par2::Id::try_from(set).ok())
        } else {
            let max_size = file_size.max(nzb.files[i].bytes());
            let set = par2_prefix_set(&data, nzb.files[i].segments.len() > 1, max_size);
            parity[i] = set.is_some();
            set
        };
        if set.is_some_and(|set| !known.contains(&set)) {
            unread = true;
        }
    }
    if unread {
        for file in &mut files {
            file.0 = None;
        }
    }
    Ok(Par2 {
        files,
        parity,
        nonuniform,
        split_hashes,
    })
}

/// Recovery set ID proven from an already-fetched PAR2 prefix: a checksum-validated packet
/// when one fits, or a strict 64-byte PAR2 packet header when unread segments remain.
fn par2_prefix_set(data: &[u8], has_unread: bool, max_size: u64) -> Option<infinidysk_par2::Id> {
    let mut probe = infinidysk_par2::Reader::with_recovery_limit(0);
    probe.push(data);
    probe
        .volume_set(0)
        .or_else(|| truncated_header_set(data, data.len(), has_unread, max_size))
}

/// Recovery set ID from a PAR2 2.0 packet header at byte 0 whose packet extends past the
/// `buffered` bytes read so far, fits within `max_size`, and still has unread segments.
fn truncated_header_set(
    head: &[u8],
    buffered: usize,
    has_unread: bool,
    max_size: u64,
) -> Option<infinidysk_par2::Id> {
    const HEADER: usize = 64;
    const MAX_PACKET: u64 = 16 << 20;
    const MAIN: &[u8; 16] = b"PAR 2.0\0Main\0\0\0\0";
    const FILE_DESC: &[u8; 16] = b"PAR 2.0\0FileDesc";
    const IFSC: &[u8; 16] = b"PAR 2.0\0IFSC\0\0\0\0";
    const RECOVERY: &[u8; 16] = b"PAR 2.0\0RecvSlic";
    const UNICODE_NAME: &[u8; 16] = b"PAR 2.0\0UniFileN";
    const CREATOR: &[u8; 16] = b"PAR 2.0\0Creator\0";

    if !has_unread || head.len() < HEADER || !head.starts_with(PAR2_MAGIC) {
        return None;
    }
    let len = u64::from_le_bytes(head[8..16].try_into().ok()?);
    let buffered = u64::try_from(buffered).ok()?;
    if len < HEADER as u64 || !len.is_multiple_of(4) || len <= buffered || len > max_size {
        return None;
    }
    let kind: &[u8; 16] = head[48..64].try_into().ok()?;
    let valid_len = match kind {
        RECOVERY => len >= 72,
        MAIN => len >= 76 && (len - 76).is_multiple_of(16) && len <= MAX_PACKET,
        FILE_DESC => (120..=MAX_PACKET).contains(&len),
        IFSC => len >= 80 && (len - 80).is_multiple_of(20) && len <= MAX_PACKET,
        UNICODE_NAME => (80..=MAX_PACKET).contains(&len),
        CREATOR => len <= MAX_PACKET,
        _ => false,
    };
    valid_len.then(|| head[32..48].try_into().ok()).flatten()
}

pub(super) fn proof(
    set_id: Option<infinidysk_par2::Id>,
    slice_size: u64,
    f: &infinidysk_par2::File,
) -> Option<Par2Proof> {
    Some(Par2Proof {
        set_id,
        file_length: f.length,
        slice_size: u32::try_from(slice_size).ok()?,
        slice_md5: f.slices.iter().map(|s| s.md5).collect(),
        slice_crc32: f.slices.iter().map(|s| s.crc32).collect(),
        file_id: f.id,
        file_md5: f.hash,
        md5_16k: f.hash_16k,
    })
}
