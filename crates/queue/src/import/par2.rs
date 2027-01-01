//! PAR2 index files of a release: the names, sizes and hashes they give its files.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use infinidysk_core::{Par2Proof, media};
use infinidysk_nntp::Body;

use super::articles::fetch;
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
    /// Where each set's description of a file is in `files`, also when an unread volume
    /// cleared the set there. Descriptions of one set that disagree are left out.
    pub(super) by_id: HashMap<(Option<infinidysk_par2::Id>, infinidysk_par2::Id), usize>,
    pub(super) parity: Vec<bool>,
    /// Every set seen was described in full, so `files` lists all the files they protect.
    pub(super) complete: bool,
    /// Files whose interior bodies already contradict uniform placement.
    pub(super) nonuniform: HashSet<usize>,
    /// Prefix hashes completed by reading more than one article for metadata.
    pub(super) split_hashes: HashMap<usize, infinidysk_par2::Id>,
}

/// Files described by every PAR2 index file of the release, with their set's slice size;
/// the smallest recovery volume stands in when no index file describes any. A volume is also
/// read, past its recovery slices, while its set has not described a file of that set in
/// `repaired`, or while its set is not described in full and the files read so far show a
/// part of it or a file of an unknown kind lost its first article: an index may be lost or
/// cut short.
pub(super) async fn read_par2(
    job: &Job,
    nzb: &Nzb,
    firsts: &[Option<First>],
    repaired: &HashSet<(infinidysk_par2::Id, infinidysk_par2::Id)>,
) -> Result<Par2, Error> {
    // PAR2 bodies are held whole.
    let par2 = |i: usize| {
        let first = firsts[i].as_ref().filter(|b| b.offset == 0)?;
        let data = job
            .bodies()
            .entries
            .get(&nzb.files[i].segments[first.index].id)
            .and_then(Held::data)
            .filter(|data| data.starts_with(PAR2_MAGIC))
            .cloned()?;
        Some((data, first.file_size, first.index))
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
    let mut by_id: HashMap<_, usize> = HashMap::new();
    let (mut articles, mut bytes) = (0, 0);
    let mut skipped = Vec::new();
    // The sets seen, and those of which one PAR2 file described every file.
    let (mut sets, mut full) = (HashSet::new(), HashSet::new());
    // A file whose first article is lost and whose name says nothing needs the whole list.
    let unknown_lost = nzb.files.iter().zip(firsts).any(|(file, first)| {
        let name = file.name();
        first.is_none()
            && names::classify(name) == Kind::Plain
            && media::kind(name).is_none()
            && !names::is_sidecar(name)
            && !job.blocks(name)
    });
    for i in candidates {
        let vol = nzb.files[i].name().to_ascii_lowercase().contains(".vol");
        let Some((data, file_size, start)) = par2(i) else {
            continue;
        };
        let wanted = repaired.iter().filter(|(set, file)| {
            data.get(32..48) == Some(&set[..]) && !by_id.contains_key(&(Some(*set), *file))
        });
        let wanted: Vec<_> = wanted.map(|(_, file)| *file).collect();
        let partial = data
            .get(32..48)
            .and_then(|set| infinidysk_par2::Id::try_from(set).ok())
            .filter(|set| {
                !full.contains(set) && (unknown_lost || by_id.keys().any(|(s, _)| *s == Some(*set)))
            });
        if vol && !files.is_empty() && wanted.is_empty() && partial.is_none() {
            skipped.push(i);
            continue;
        }
        let max_size = file_size.max(nzb.files[i].bytes());
        let mut reader = infinidysk_par2::Reader::default();
        let limit = PAR2_MAX_BYTES.min(PAR2_TOTAL_BYTES - bytes);
        if !reader.push_bounded(&data, limit) {
            let set = par2_prefix_set(&data, nzb.files[i].segments.len() > 1, max_size);
            sets.extend(set);
            if names::classify(nzb.files[i].name()) != Kind::Par2 {
                parity[i] = set.is_some();
            }
            continue;
        }
        // A protected source can itself contain PAR2 packets. Complete its prefix
        // only from contiguous bytes the index reader already needs.
        let mut prefix = Cow::Borrowed(data.as_ref());
        let mut segments_read = 1usize;
        let posting = &nzb.files[i].segments;
        // Header discovery has already tried every entry through `start`.
        let mut remaining = posting[..start]
            .iter()
            .chain(&posting[start + 1..])
            .take(PAR2_MAX_ARTICLES.saturating_sub(start + 1));
        let mut pending: HashMap<u64, Body> = HashMap::new();
        let mut admitted = data.len();
        loop {
            let described = || {
                let index = reader.index();
                let whole = |id| {
                    let mut files = index.files.iter();
                    files.any(|f| f.id == id && !f.slices.is_empty())
                };
                index.slice_size != 0 && wanted.iter().all(|&id| whole(id))
            };
            if (reader.reached_recovery()
                && (wanted.is_empty() || described())
                && partial.is_none_or(|set| reader.verification_set(set).is_ok()))
                || reader.buffered() >= limit
            {
                break;
            }
            // The entry before a displaced header can be the next part,
            // a later part or a repost. Feed only contiguous bytes to the
            // packet reader. Waiting articles share its byte limit.
            let at = reader.buffered() as u64;
            let body = if let Some(body) = pending.remove(&at) {
                body
            } else {
                if articles >= PAR2_TOTAL_ARTICLES || admitted >= limit {
                    break;
                }
                let Some(segment) = remaining.next() else {
                    break;
                };
                articles += 1;
                let Some(body) = fetch(job, &segment.id, None).await? else {
                    if start != 0 {
                        continue;
                    }
                    break;
                };
                if body.data.len() > limit - admitted {
                    break;
                }
                admitted += body.data.len();
                if start != 0 && body.offset != at {
                    // Prefer the posting's width when two copies are
                    // waiting at the same offset. Keep the first on ties.
                    if body.offset > at
                        && pending.get(&body.offset).is_none_or(|saved| {
                            saved.data.len() != data.len() && body.data.len() == data.len()
                        })
                    {
                        pending.insert(body.offset, body);
                    }
                    continue;
                }
                body
            };
            if segments_read + 1 < posting.len()
                && (body.offset != (segments_read * data.len()) as u64
                    || body.data.len() != data.len())
            {
                nonuniform.insert(i);
            }
            if !reader.push_bounded(&body.data, limit) {
                break;
            }
            if prefix.len() < HEAD && body.offset == prefix.len() as u64 {
                let take = body.data.len().min(HEAD - prefix.len());
                prefix.to_mut().extend_from_slice(&body.data[..take]);
            }
            segments_read += 1;
        }
        if let Cow::Owned(prefix) = prefix
            && (prefix.len() == HEAD || prefix.len() as u64 == file_size)
        {
            split_hashes.insert(i, infinidysk_par2::hash_16k(&prefix));
        }
        let has_unread = segments_read < posting.len();
        let set = reader
            .volume_set(0)
            .or_else(|| truncated_header_set(&data, reader.buffered(), has_unread, max_size));
        parity[i] = set.is_some();
        sets.extend(set);
        bytes += admitted;
        let index = reader.index();
        full.extend(
            index
                .set_id
                .filter(|&set| reader.verification_set(set).is_ok()),
        );
        for f in index.files {
            let key = (index.set_id, f.id);
            if let Some(&at) = by_id.get(&key) {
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
                by_id.insert(key, files.len());
                files.push((index.set_id, index.slice_size, f));
            }
        }
    }
    by_id.retain(|_, at| files[*at].0.is_some());
    // A skipped recovery volume of a set no index described may describe a matching
    // file too; its already buffered header shows the set without a download.
    let known: Vec<_> = files.iter().filter_map(|f| f.0).collect();
    let mut unread = false;
    for i in skipped {
        let Some((data, file_size, _)) = par2(i) else {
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
    // A set ID cleared above marks a description that was contradicted or left unread.
    let complete =
        !files.is_empty() && files.iter().all(|f| f.0.is_some()) && sets.is_subset(&full);
    Ok(Par2 {
        files,
        by_id,
        parity,
        complete,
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
