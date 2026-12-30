use infinidysk_core::{FileMeta, Par2Proof, Segment, Segments};
use infinidysk_par2::RepairSet;

use super::{Error, Layout};

/// Restore only ranges observed in yEnc headers. PAR2 identity must match fresh packets.
pub(super) fn restore(
    meta: Option<&FileMeta>,
    slots: &mut super::layout::Slots,
    sources: &[infinidysk_par2::File],
    set: infinidysk_par2::Id,
    slice_size: usize,
    budget: &mut super::Budget,
) -> Result<Option<usize>, Error> {
    let plain = match meta {
        Some(FileMeta::Nzb(file)) => Some((&file.segments, file.proof.as_ref(), 0)),
        _ => None,
    };
    let parts = meta.map_or_else(Vec::new, FileMeta::file_parts);
    let mut matched = None;
    for (segments, proof, offset) in plain.into_iter().chain(
        parts
            .iter()
            .map(|part| (&part.segments, part.proof.as_ref(), part.offset)),
    ) {
        if !segments.sizes_trusted {
            continue;
        }
        let Some((first, segment)) = segments
            .items
            .iter()
            .enumerate()
            .find(|(_, s)| !s.id.is_empty())
        else {
            continue;
        };
        let mut at = None;
        for i in 0..slots.len() {
            budget.comparison()?;
            if slots.id(i) == Some(segment.id.as_str()) {
                at = i.checked_sub(first);
                break;
            }
        }
        let Some(start) = at else {
            continue;
        };
        let Some(end) = start.checked_add(segments.items.len()) else {
            continue;
        };
        let mut identities_match = true;
        for (i, known) in (start..end).zip(&segments.items) {
            budget.comparison()?;
            identities_match &= slots.id(i).unwrap_or_default() == known.id;
        }
        if !identities_match {
            continue;
        }
        let mut candidate = None;
        if let Some(proof) = proof {
            for (i, source) in sources.iter().enumerate() {
                budget.comparison()?;
                if same_file(proof, source, set, slice_size) && candidate.replace(i).is_some() {
                    return Err(Error::Ambiguous("stored source identity is not unique"));
                }
            }
            if candidate.is_none() {
                continue;
            }
        }
        // Only validated identities may extend the NZB's trailing omitted slots.
        slots.grow(end, budget)?;
        let mut position = offset;
        for (i, known) in (start..end).zip(&segments.items) {
            if known.size == 0 || known.size as usize > infinidysk_nntp::MAX_DECODED_LEN {
                return Err(Error::Unavailable("stored article size is invalid"));
            }
            let next = position
                .checked_add(u64::from(known.size))
                .ok_or(Error::Unavailable("stored article range overflow"))?;
            if candidate.is_some_and(|source| next > sources[source].length) {
                return Err(Error::Unavailable(
                    "stored article range exceeds its protected source",
                ));
            }
            slots.remember(i, position..next)?;
            position = next;
        }
        if let Some(candidate) = candidate {
            if matched.is_some_and(|old| old != candidate) {
                return Err(Error::Ambiguous("stored source identities conflict"));
            }
            matched = Some(candidate);
        }
    }
    Ok(matched)
}

fn same_file(
    proof: &Par2Proof,
    source: &infinidysk_par2::File,
    set: infinidysk_par2::Id,
    size: usize,
) -> bool {
    proof.set_id.is_none_or(|old| old == set)
        && proof.file_id == source.id
        && proof.file_length == source.length
        && proof.file_md5 == source.hash
        && proof.md5_16k == source.hash_16k
        && usize::try_from(proof.slice_size).ok() == Some(size)
}

/// Complete posted-file metadata, emitted only after full slice and file verification.
pub struct VerifiedSource {
    pub proof: Par2Proof,
    pub segments: Segments,
    // Stored uniform layouts may still have the original listing at these offsets.
    // Kept only for reordered files, never serialized.
    listed: Vec<String>,
}

impl VerifiedSource {
    fn original<'a>(layout: &Layout, nzb: &'a crate::nzb::Nzb) -> &'a [crate::nzb::Segment] {
        let listed = &nzb.files[layout.file()].segments;
        if listed.len() == layout.articles().len()
            && listed
                .iter()
                .zip(layout.articles())
                .any(|(entry, part)| part.id.as_ref() != Some(&entry.id))
        {
            listed
        } else {
            &[]
        }
    }

    /// Heap bytes `new` allocates for this layout: segment records, message IDs and the
    /// per-slice checksum vectors.
    pub(super) fn heap_bytes(
        set: &RepairSet<'_>,
        layout: &Layout,
        nzb: &crate::nzb::Nzb,
    ) -> Option<usize> {
        let slices = set.sources()[layout.source()]
            .file
            .slices
            .len()
            .checked_mul(size_of::<[u8; 16]>() + size_of::<u32>())?;
        let bytes = Self::original(layout, nzb)
            .iter()
            .try_fold(slices, |n, s| {
                n.checked_add(size_of::<String>())?.checked_add(s.id.len())
            })?;
        layout.articles().iter().try_fold(bytes, |total, article| {
            total
                .checked_add(size_of::<Segment>())?
                .checked_add(article.id.as_ref().map_or(0, String::len))
        })
    }

    pub(super) fn new(
        set: &RepairSet<'_>,
        layout: &Layout,
        nzb: &crate::nzb::Nzb,
    ) -> Result<Self, Error> {
        let file = &set.sources()[layout.source()].file;
        let proof = Par2Proof {
            set_id: Some(set.id()),
            file_length: file.length,
            slice_size: u32::try_from(set.slice_size())
                .map_err(|_| Error::Limit("stored slice size"))?,
            slice_md5: file.slices.iter().map(|slice| slice.md5).collect(),
            slice_crc32: file.slices.iter().map(|slice| slice.crc32).collect(),
            file_id: file.id,
            file_md5: file.hash,
            md5_16k: file.hash_16k,
        };
        let items = layout
            .articles()
            .iter()
            .map(|article| {
                Ok(Segment {
                    id: article.id.clone().unwrap_or_default(),
                    size: u32::try_from(article.range.end - article.range.start)
                        .map_err(|_| Error::Limit("stored article size"))?,
                    number: article.number,
                    fallbacks: Vec::new(),
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            proof,
            listed: Self::original(layout, nzb)
                .iter()
                .map(|s| s.id.clone())
                .collect(),
            segments: Segments {
                items,
                sizes_trusted: true,
                missing: Vec::new(),
                corrupt: Vec::new(),
            },
        })
    }
}

/// Upgrade only exact posted identities. Preserve playable ranges, encryption and paths.
pub fn refresh_metadata(
    meta: &mut FileMeta,
    sources: &[VerifiedSource],
    covered: &mut Vec<bool>,
) -> bool {
    refresh_metadata_bounded(meta, sources, covered, usize::MAX)
        .expect("proof buffers of a materialized file fit the address space")
}

/// Admit replacement proofs before copying them. On failure the caller must discard
/// the private metadata snapshot, including any parts refreshed earlier in this pass.
pub fn refresh_metadata_bounded(
    meta: &mut FileMeta,
    sources: &[VerifiedSource],
    covered: &mut Vec<bool>,
    available: usize,
) -> Result<bool, Error> {
    let mut refresh = Refresh {
        sources,
        available,
        changed: false,
    };
    if let FileMeta::Nzb(file) = meta {
        let end = file.segments.size();
        covered.resize(1, false);
        covered[0] |= refresh.apply(&mut file.segments, &mut file.proof, 0, end, true)?;
    } else {
        // Multipart and sliced sizes depend on playable ranges and encryption,
        // which this operation never changes.
        let mut index = 0;
        let visit = |part: &mut infinidysk_core::FilePart| -> Result<(), Error> {
            if index == covered.len() {
                covered.push(false);
            }
            covered[index] |= refresh.apply(
                &mut part.segments,
                &mut part.proof,
                part.offset,
                part.data.end,
                false,
            )?;
            index += 1;
            Ok(())
        };
        match meta {
            FileMeta::Multipart(file) => file.parts.iter_mut().try_for_each(visit)?,
            FileMeta::Sliced(file) => file
                .slices
                .iter_mut()
                .flat_map(|s| &mut s.parts)
                .try_for_each(visit)?,
            FileMeta::Nzb(_) => unreachable!("handled above"),
        }
        covered.truncate(index);
    }
    Ok(refresh.changed)
}

struct Refresh<'a> {
    sources: &'a [VerifiedSource],
    available: usize,
    changed: bool,
}

impl Refresh<'_> {
    fn apply(
        &mut self,
        segments: &mut Segments,
        proof: &mut Option<Par2Proof>,
        offset: u64,
        end: u64,
        whole: bool,
    ) -> Result<bool, Error> {
        let mut matches = self.sources.iter().filter_map(|source| {
            if whole && source.segments.items.len() != segments.items.len() {
                return None;
            }
            let mut at = 0;
            let start = source.segments.items.iter().position(|segment| {
                let found = at == offset;
                at += u64::from(segment.size);
                found
            })?;
            let end = start.checked_add(segments.items.len())?;
            let items = source.segments.items.get(start..end)?;
            // A repaired member may lie entirely in the omission. Its exact
            // set and file proof must then identify the source on a later pass.
            let exact = (items.iter().any(|s| !s.id.is_empty())
                || (segments.sizes_trusted
                    && proof
                        .as_ref()
                        .is_some_and(|p| p.set_id.is_some() && p == &source.proof)))
                && items.iter().zip(&segments.items).all(|(a, b)| a.id == b.id);
            // Only replace the exact NZB sequence at the same proven boundaries.
            // A sliced member may lie entirely inside an omitted part.
            let listed = segments.sizes_trusted
                && source.listed.get(start..end).is_some_and(|ids| {
                    ids.iter()
                        .zip(&segments.items)
                        .zip(items)
                        .all(|((id, old), new)| {
                            *id == old.id && old.size == new.size && old.fallbacks.is_empty()
                        })
                });
            ((exact || listed)
                && proof.as_ref().is_none_or(|p| {
                    p.file_id == source.proof.file_id
                        && p.file_length == source.proof.file_length
                        // Committed omitted patches are keyed to the stored set.
                        && p.set_id.is_none_or(|set| source.proof.set_id == Some(set))
                }))
            .then_some((source, items))
        });
        let (Some((source, items)), None) = (matches.next(), matches.next()) else {
            return Ok(false);
        };
        let reach = offset.saturating_add(items.iter().map(|s| u64::from(s.size)).sum::<u64>());
        if reach < end || (whole && reach != end) {
            return Ok(false);
        }
        if proof.as_ref() != Some(&source.proof) {
            let required = source
                .proof
                .slice_md5
                .len()
                .saturating_mul(16)
                .saturating_add(source.proof.slice_crc32.len().saturating_mul(4));
            self.available = self.available.checked_sub(required).ok_or(Error::Memory {
                required,
                available: self.available,
            })?;
            let old = proof.replace(source.proof.clone());
            if let Some(old) = old {
                self.available = self
                    .available
                    .saturating_add(old.slice_md5.capacity() * 16)
                    .saturating_add(old.slice_crc32.capacity() * 4);
            }
            self.changed = true;
        }
        for (current, verified) in segments.items.iter_mut().zip(items) {
            let replaced = current.id != verified.id;
            if replaced {
                let required = verified.id.len();
                self.available = self.available.checked_sub(required).ok_or(Error::Memory {
                    required,
                    available: self.available,
                })?;
                let old = std::mem::replace(&mut current.id, verified.id.clone());
                self.available = self.available.saturating_add(old.capacity());
                self.changed = true;
            }
            // A discarded repost can invalidate numbers even on unchanged IDs.
            // Leave unnumbered entries alone unless their source changed.
            if replaced || current.number.is_some() {
                self.changed |= current.number != verified.number;
                current.number = verified.number;
            }
            self.changed |= current.size != verified.size;
            current.size = verified.size;
        }
        self.changed |=
            !segments.sizes_trusted || !segments.missing.is_empty() || !segments.corrupt.is_empty();
        segments.sizes_trusted = true;
        segments.missing.clear();
        segments.corrupt.clear();
        Ok(true)
    }
}
