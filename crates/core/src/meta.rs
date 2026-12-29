use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::ByteRange;
use crate::crypt::Crypt;

/// Streaming metadata for one file, stored as a [`crate::blob`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileMeta {
    Nzb(NzbFile),
    Multipart(MultipartFile),
    /// Blob version 5 only.
    Sliced(SlicedFile),
}

impl FileMeta {
    /// Decoded file size in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        match self {
            Self::Nzb(f) => f.segments.size(),
            Self::Multipart(f) => f.size(),
            Self::Sliced(f) => f.size(),
        }
    }

    /// Whether reads go through AES.
    #[must_use]
    pub const fn encrypted(&self) -> bool {
        matches!(
            self,
            Self::Multipart(MultipartFile { crypt: Some(_), .. }) | Self::Sliced(_)
        )
    }

    /// Whether a segment has an empty id: an article the NZB never listed.
    #[must_use]
    pub fn has_placeholders(&self) -> bool {
        self.segment_lists()
            .iter()
            .any(|s| s.items.iter().any(|s| s.id.is_empty()))
    }

    /// The volume slices in file order; empty for an NZB file, which has none.
    #[must_use]
    pub fn file_parts(&self) -> Vec<&FilePart> {
        match self {
            Self::Nzb(_) => Vec::new(),
            Self::Multipart(f) => f.parts.iter().collect(),
            Self::Sliced(f) => f.slices.iter().flat_map(|s| &s.parts).collect(),
        }
    }

    /// [`Self::file_parts`], mutable.
    pub fn file_parts_mut(&mut self) -> Vec<&mut FilePart> {
        match self {
            Self::Nzb(_) => Vec::new(),
            Self::Multipart(f) => f.parts.iter_mut().collect(),
            Self::Sliced(f) => f.slices.iter_mut().flat_map(|s| &mut s.parts).collect(),
        }
    }

    /// Every posted run of segments in file order, one per volume slice.
    #[must_use]
    pub fn runs(&self) -> Vec<Run<'_>> {
        match self {
            Self::Nzb(f) => vec![Run {
                segments: &f.segments,
                offset: 0,
                data: 0..f.segments.size(),
                proof: f.proof.as_ref(),
            }],
            _ => self
                .file_parts()
                .into_iter()
                .map(|p| Run {
                    segments: &p.segments,
                    offset: p.offset,
                    data: p.data.start..p.data.end,
                    proof: p.proof.as_ref(),
                })
                .collect(),
        }
    }

    /// The segment list of each run, in [`Self::runs`] order.
    #[must_use]
    pub fn segment_lists(&self) -> Vec<&Segments> {
        match self {
            Self::Nzb(f) => vec![&f.segments],
            _ => self.file_parts().into_iter().map(|p| &p.segments).collect(),
        }
    }

    /// [`Self::segment_lists`], mutable.
    pub fn segment_lists_mut(&mut self) -> Vec<&mut Segments> {
        match self {
            Self::Nzb(f) => vec![&mut f.segments],
            _ => self
                .file_parts_mut()
                .into_iter()
                .map(|p| &mut p.segments)
                .collect(),
        }
    }

    /// The PAR2 proof slot of each run, in [`Self::runs`] order.
    pub fn proofs_mut(&mut self) -> Vec<&mut Option<Par2Proof>> {
        match self {
            Self::Nzb(f) => vec![&mut f.proof],
            _ => self
                .file_parts_mut()
                .into_iter()
                .map(|p| &mut p.proof)
                .collect(),
        }
    }
}

/// One posted run of segments and the bytes a file takes from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run<'a> {
    pub segments: &'a Segments,
    /// Volume offset where the first segment starts.
    pub offset: u64,
    /// The file's bytes, as volume offsets inside the segments' span.
    pub data: Range<u64>,
    pub proof: Option<&'a Par2Proof>,
}

/// A file that is exactly the decoded segments of one NZB file entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NzbFile {
    pub segments: Segments,
    pub proof: Option<Par2Proof>,
}

/// A file stitched from byte ranges of several volumes, in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartFile {
    pub parts: Vec<FilePart>,
    /// Set when the parts hold AES ciphertext (blob version 2).
    pub crypt: Option<Crypt>,
}

impl MultipartFile {
    /// Plaintext size in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        match &self.crypt {
            Some(c) => c.size,
            None => self.parts.iter().map(|p| p.data.len()).sum(),
        }
    }
}

/// A file joined from plaintext slices of separately encrypted members, such as stored
/// RAR volumes that are each an encrypted 7z member (blob version 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlicedFile {
    pub slices: Vec<Slice>,
}

impl SlicedFile {
    /// Plaintext size in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.slices.iter().map(Slice::size).sum()
    }
}

/// Plaintext bytes `skip..crypt.size` of one CBC chain. `parts` hold its ciphertext from
/// a block boundary, so `crypt.iv` is the ciphertext block before them (or the member's
/// IV at its start) and no read needs a block outside the slice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slice {
    pub parts: Vec<FilePart>,
    pub crypt: Crypt,
    /// Plaintext bytes before the slice's data in its first block; under 16.
    pub skip: u8,
}

impl Slice {
    /// Plaintext bytes the slice adds to the file.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.crypt.size.saturating_sub(u64::from(self.skip))
    }

    /// Ciphertext bytes in `parts`.
    #[must_use]
    pub fn posted(&self) -> u64 {
        self.parts.iter().map(|p| p.data.len()).sum()
    }
}

/// The slice of one volume that belongs to a multipart file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePart {
    /// The volume segments that cover [`Self::data`], not necessarily the whole volume.
    pub segments: Segments,
    /// Volume offset where the first of [`Self::segments`] starts.
    pub offset: u64,
    /// The member's bytes, as volume offsets inside the segments' span.
    pub data: ByteRange,
    /// The member continues in the next volume.
    pub split_after: bool,
    /// PAR2 entry of the whole volume.
    pub proof: Option<Par2Proof>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segments {
    pub items: Vec<Segment>,
    /// Sizes come from validated yEnc part headers, so seeks may compute offsets
    /// arithmetically instead of probing.
    pub sizes_trusted: bool,
    /// Ascending indices missing on every provider.
    pub missing: Vec<u32>,
    /// Ascending indices that decoded corrupt on every provider.
    pub corrupt: Vec<u32>,
}

impl Segments {
    #[must_use]
    pub fn size(&self) -> u64 {
        self.items.iter().map(|s| u64::from(s.size)).sum()
    }

    /// Whether stored index `i` names one of the items.
    #[must_use]
    pub fn holds(&self, i: u32) -> bool {
        usize::try_from(i).is_ok_and(|i| i < self.items.len())
    }

    /// Whether every stored missing and corrupt index names one of the items.
    #[must_use]
    pub fn damage_in_range(&self) -> bool {
        self.missing
            .iter()
            .chain(&self.corrupt)
            .all(|&i| self.holds(i))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    /// Message-ID without angle brackets.
    pub id: String,
    /// Decoded size in bytes.
    pub size: u32,
    /// Original positive NZB number in this source file, stored separately in blob v6.
    #[serde(skip)]
    pub number: Option<std::num::NonZeroU32>,
    /// Alternate message-ids carried over from imported metadata. Neither playback nor
    /// health reads them; a segment is judged by `id` alone.
    pub fallbacks: Vec<String>,
}

/// PAR2 description of a whole file, enough to verify it slice by slice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Par2Proof {
    /// Stored separately by metadata blob v4; legacy proof bytes stay unchanged.
    #[serde(skip)]
    pub set_id: Option<[u8; 16]>,
    pub file_length: u64,
    pub slice_size: u32,
    pub slice_md5: Vec<[u8; 16]>,
    pub slice_crc32: Vec<u32>,
    pub file_id: [u8; 16],
    pub file_md5: [u8; 16],
    pub md5_16k: [u8; 16],
}
