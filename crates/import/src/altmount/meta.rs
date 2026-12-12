//! altmount `.meta` files: reading both formats and turning one into a [`FileMeta`].
//!
//! v1 is a raw `FileMetadata` with its segments inline. v3 starts with [`MAGIC_V3`] and
//! points at a release's shared zstd [`NzbStore`] through refs and runs. Both list the
//! file's segments in order, each with the inclusive range of its decoded bytes the
//! file uses.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::hash::{Hash as _, Hasher as _};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use infinidysk_core::crypt::{BLOCK, ChainError, Chains, Crypt, Key};
use infinidysk_core::{
    ByteRange, FileMeta, FilePart, MultipartFile, NzbFile, Segment, Segments, Slice, SlicedFile,
};
use infinidysk_nntp::{Body, Client, Workload};
use prost::Message as _;

use super::proto::{
    ENCRYPTION_AES, ENCRYPTION_HEADERS, ENCRYPTION_NONE, ENCRYPTION_RCLONE, FileMetadata,
    NestedSegmentSource, NzbStore, SegmentData, SegmentRef, SegmentRun,
};
use super::{MAX_FILE, Paths, read_limited};

/// Starts every v3 `.meta`. Its first byte is no valid protobuf tag, so v1 never does.
const MAGIC_V3: [u8; 5] = [0, b'A', b'M', b'3', 1];
/// Message-ID prefix of a segment standing in for an article the NZB never listed.
const PLACEHOLDER: &str = "altmount-gap-";
/// Largest decompressed store.
const MAX_STORE: usize = 512 << 20;
/// Maximum segments allowed in a single file after expanding runs.
const MAX_SEGMENTS: usize = 1_000_000;
/// Maximum protobuf fields decoded per message tree before rejecting as oversized.
const MAX_PROTO_FIELDS: usize = MAX_SEGMENTS + 4096;
/// Maximum aggregate Message-ID bytes cloned while expanding a single file.
const MAX_ID_BYTES: usize = 64 << 20;
/// Maximum article probe attempts per segment run before treating a dead file as unreadable.
const MAX_PROBE_ATTEMPTS: usize = 5;
/// Maximum decoded article bodies cached during a single file's probe pass.
const MAX_BODY_CACHE: usize = 8;

/// Counts fields in a protobuf wire buffer (and optionally one nested level of given
/// length-delimited tags) without allocating, rejecting inputs past `MAX_PROTO_FIELDS`.
fn check_proto_budget(mut buf: &[u8], nested_tags: &[u32]) -> Result<(), &'static str> {
    let mut fields = 0usize;
    let ctx = prost::encoding::DecodeContext::default();
    while !buf.is_empty() {
        let (tag, wire_type) =
            prost::encoding::decode_key(&mut buf).map_err(|_| "unreadable metadata")?;
        fields += 1;
        if fields > MAX_PROTO_FIELDS {
            return Err("the file has too many segments");
        }
        if nested_tags.contains(&tag) && wire_type == prost::encoding::WireType::LengthDelimited {
            let len = prost::encoding::decode_varint(&mut buf)
                .ok()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n <= buf.len())
                .ok_or("unreadable metadata")?;
            let (mut inner, rest) = buf.split_at(len);
            buf = rest;
            while !inner.is_empty() {
                let (inner_tag, inner_wt) =
                    prost::encoding::decode_key(&mut inner).map_err(|_| "unreadable metadata")?;
                fields += 1;
                if fields > MAX_PROTO_FIELDS {
                    return Err("the file has too many segments");
                }
                prost::encoding::skip_field(inner_wt, inner_tag, &mut inner, ctx.clone())
                    .map_err(|_| "unreadable metadata")?;
            }
        } else {
            prost::encoding::skip_field(wire_type, tag, &mut buf, ctx.clone())
                .map_err(|_| "unreadable metadata")?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    V1,
    V3,
}

/// Why a file is not carried over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Skip {
    RcloneCrypt,
    HeaderEncryption,
    MixedNested,
    Clips,
}

impl Skip {
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::RcloneCrypt => "rclone crypt",
            Self::HeaderEncryption => "header encryption",
            Self::MixedNested => "archive mixing encrypted and unencrypted nested sources",
            Self::Clips => "disc image joined from several clips",
        }
    }
}

/// What a `.meta` file becomes.
#[derive(Debug)]
pub enum Outcome {
    /// Ready to write.
    File(FileMeta),
    /// altmount did not record the decoded segment sizes, or where a run of segments
    /// starts in its volume. One article header per run tells the import.
    Probe,
    Skipped(Skip),
    /// The file cannot be carried over; the reason names no file.
    Failed(&'static str),
    /// A read error that may clear (such as `PermissionDenied` on the shared store), so a
    /// later try may carry the file over; the reason names no file.
    Unavailable(&'static str),
}

/// Why resolving a v3 file's shared store failed.
enum StoreError {
    /// The store or the file is broken; retrying does not help.
    Bad(&'static str),
    /// The store could not be read now; a later try may succeed.
    Io(&'static str),
}

impl From<&'static str> for StoreError {
    fn from(reason: &'static str) -> Self {
        Self::Bad(reason)
    }
}

/// `NotFound` and oversized files are permanent; other I/O errors may clear.
fn store_io(err: &std::io::Error, reason: &'static str) -> StoreError {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::NotFound | ErrorKind::InvalidData => StoreError::Bad(reason),
        _ => StoreError::Io(reason),
    }
}

/// One segment as the `.meta` lists it.
#[derive(Clone, Debug)]
struct Seg {
    id: String,
    size: u32,
    /// Inclusive range of the decoded bytes the file uses.
    start: u64,
    end: u64,
    /// v3: `(file entry, index in it)` in the store.
    at: Option<(u32, u32)>,
    /// Whether `size` is the decoded size rather than the NZB's encoded `bytes`.
    decoded: bool,
}

impl Seg {
    fn new(id: String, size: i64, start: i64, end: i64) -> Result<Self, &'static str> {
        const RANGE: &str = "a segment size or range is out of bounds";
        let size = u32::try_from(size).map_err(|_| RANGE)?;
        let start = u64::try_from(start).map_err(|_| RANGE)?;
        let end = u64::try_from(end).map_err(|_| RANGE)?;
        if size == 0 || start > end || end >= u64::from(size) {
            return Err(RANGE);
        }
        Ok(Self {
            id,
            size,
            start,
            end,
            at: None,
            decoded: true,
        })
    }

    fn whole(&self) -> bool {
        self.start == 0 && self.end + 1 == u64::from(self.size)
    }

    fn len(&self) -> u64 {
        self.end + 1 - self.start
    }
}

/// A store's segments in flat order, with their place in its file entries.
struct Flat {
    /// `(message-id, encoded bytes, file entry, index in it)`.
    segments: Vec<(String, i64, u32, u32)>,
    /// Segments in each file entry.
    entries: Vec<u32>,
}

impl Flat {
    fn new(store: NzbStore) -> Result<Self, &'static str> {
        const LARGE: &str = "the shared store is too large";
        let (mut segments, mut entries) = (Vec::new(), Vec::new());
        for (entry, file) in store.files.into_iter().enumerate() {
            let entry = u32::try_from(entry).map_err(|_| LARGE)?;
            entries.push(u32::try_from(file.segments.len()).map_err(|_| LARGE)?);
            for (i, s) in file.segments.into_iter().enumerate() {
                let i = u32::try_from(i).map_err(|_| LARGE)?;
                segments.push((s.id, s.bytes, entry, i));
            }
        }
        Ok(Self { segments, entries })
    }

    fn get(&self, index: i64, decoded: i64, id_bytes: &mut usize) -> Result<Seg, &'static str> {
        let (id, bytes, entry, i) = usize::try_from(index)
            .ok()
            .and_then(|i| self.segments.get(i))
            .ok_or("a segment points outside its shared store")?;
        let next_bytes = id_bytes
            .checked_add(id.len())
            .filter(|&n| n <= MAX_ID_BYTES)
            .ok_or("the file has too many segments")?;
        *id_bytes = next_bytes;
        let size = if decoded == 0 { *bytes } else { decoded };
        let end = size
            .checked_sub(1)
            .ok_or("a segment size or range is out of bounds")?;
        let mut seg = Seg::new(id.clone(), size, 0, end)?;
        seg.at = Some((*entry, *i));
        seg.decoded = decoded != 0;
        Ok(seg)
    }

    fn entry_len(&self, entry: u32) -> usize {
        usize::try_from(entry)
            .ok()
            .and_then(|e| self.entries.get(e))
            .and_then(|&n| usize::try_from(n).ok())
            .unwrap_or(0)
    }

    fn by_ref(&self, r: &SegmentRef, id_bytes: &mut usize) -> Result<Seg, &'static str> {
        let whole = self.get(r.store_index, r.decoded_bytes, id_bytes)?;
        let mut seg = Seg::new(
            whole.id,
            i64::from(whole.size),
            r.start_offset,
            r.end_offset,
        )?;
        seg.at = whole.at;
        seg.decoded = whole.decoded;
        Ok(seg)
    }

    fn by_run(
        &self,
        run: &SegmentRun,
        out: &mut Vec<(i64, Seg)>,
        id_bytes: &mut usize,
    ) -> Result<(), &'static str> {
        let count = usize::try_from(run.count)
            .ok()
            .filter(|_| run.base_store_index >= 0)
            .ok_or("a segment points outside its shared store")?;
        let end = run
            .base_store_index
            .checked_add(run.count)
            .filter(|&end| usize::try_from(end).is_ok_and(|e| e <= self.segments.len()))
            .ok_or("a segment points outside its shared store")?;
        if out
            .len()
            .checked_add(count)
            .is_none_or(|total| total > MAX_SEGMENTS)
        {
            return Err("the file has too many segments");
        }
        for index in run.base_store_index..end {
            out.push((index, self.get(index, run.decoded_bytes, id_bytes)?));
        }
        Ok(())
    }
}

/// The last store read: the `.meta` files of one release sit together.
// ponytail: one entry. A walk that interleaves releases rereads stores; keep a small LRU
// if a survey of a large library shows it.
#[derive(Default)]
pub struct Stores {
    last: Option<(PathBuf, Arc<Flat>)>,
}

impl Stores {
    fn get(&mut self, path: &Path) -> Result<Arc<Flat>, StoreError> {
        const MISSING: &str = "its shared store is missing or unreadable";
        if let Some((p, flat)) = &self.last
            && p == path
        {
            return Ok(Arc::clone(flat));
        }
        let compressed = read_limited(path, MAX_FILE).map_err(|e| store_io(&e, MISSING))?;
        let raw = decompress(&compressed, MAX_STORE).ok_or(MISSING)?;
        check_proto_budget(&raw, &[1]).map_err(|_| "the shared store is too large")?;
        let store = NzbStore::decode(raw.as_slice()).map_err(|_| MISSING)?;
        let flat = Arc::new(Flat::new(store)?);
        self.last = Some((path.to_owned(), Arc::clone(&flat)));
        Ok(flat)
    }
}

/// `compressed` decoded, or `None` when it is no zstd frame or decodes past `limit` bytes.
fn decompress(compressed: &[u8], limit: usize) -> Option<Vec<u8>> {
    let mut raw = Vec::new();
    zstd::stream::read::Decoder::new(compressed)
        .ok()?
        .take(u64::try_from(limit).ok()? + 1)
        .read_to_end(&mut raw)
        .ok()?;
    (raw.len() <= limit).then_some(raw)
}

fn slices_eq(a: &[&[u8]], b: &[&[u8]]) -> bool {
    let a_len: usize = a.iter().map(|s| s.len()).sum();
    let b_len: usize = b.iter().map(|s| s.len()).sum();
    if a_len != b_len {
        return false;
    }
    let (mut ai, mut ao) = (0usize, 0usize);
    let (mut bi, mut bo) = (0usize, 0usize);
    while ai < a.len() && bi < b.len() {
        if ao == a[ai].len() {
            ai += 1;
            ao = 0;
            continue;
        }
        if bo == b[bi].len() {
            bi += 1;
            bo = 0;
            continue;
        }
        let sa = &a[ai][ao..];
        let sb = &b[bi][bo..];
        let n = sa.len().min(sb.len());
        if sa[..n] != sb[..n] {
            return false;
        }
        ao += n;
        bo += n;
    }
    true
}

fn hash_outer_key(seg_slices: &[&[u8]], aes_key: &[u8], aes_iv: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    let total_len: usize = seg_slices.iter().map(|s| s.len()).sum();
    total_len.hash(&mut hasher);
    for s in seg_slices {
        hasher.write(s);
    }
    aes_key.hash(&mut hasher);
    aes_iv.hash(&mut hasher);
    hasher.finish()
}

/// Decodes a `FileMetadata` protobuf body while enforcing `MAX_PROTO_FIELDS` on unique
/// fields and deduplicating repeated inline `segments` (tag 1) / `segment_refs` (tag 8)
/// lists across `nested_sources` (tag 15) into `shared_outer_sources` (tag 16).
///
/// altmount's v3 writer explicitly dissolves `shared_outer_sources` and repeats the full
/// outer `segment_refs` list on every encrypted extent; deduplicating at wire level avoids
/// both blowing `MAX_PROTO_FIELDS` and allocating repeated copies of the same segment list.
fn decode_meta(body: &[u8]) -> Result<FileMetadata, &'static str> {
    const BAD: &str = "unreadable metadata";
    const TOO_MANY: &str = "the file has too many segments";
    struct DedupEntry<'a> {
        seg_slices: Vec<&'a [u8]>,
        /// 0-based index into `meta.shared_outer_sources`.
        shared_idx: usize,
    }

    let mut fields = 0usize;
    let mut meta = FileMetadata::default();
    let mut nested_raw: Vec<&[u8]> = Vec::new();
    let ctx = prost::encoding::DecodeContext::default();

    let mut buf = body;
    let mut merge_start = body;
    while !buf.is_empty() {
        let field_start = buf;
        let (tag, wire_type) = prost::encoding::decode_key(&mut buf).map_err(|_| BAD)?;
        fields += 1;
        if fields > MAX_PROTO_FIELDS {
            return Err(TOO_MANY);
        }
        if tag == 15 && wire_type == prost::encoding::WireType::LengthDelimited {
            let chunk_len = merge_start.len() - field_start.len();
            if chunk_len > 0 {
                meta.merge(&merge_start[..chunk_len]).map_err(|_| BAD)?;
            }
            let len = prost::encoding::decode_varint(&mut buf)
                .ok()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n <= buf.len())
                .ok_or(BAD)?;
            let (inner, rest) = buf.split_at(len);
            buf = rest;
            merge_start = rest;
            nested_raw.push(inner);
        } else if tag == 16 && wire_type == prost::encoding::WireType::LengthDelimited {
            let len = prost::encoding::decode_varint(&mut buf)
                .ok()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n <= buf.len())
                .ok_or(BAD)?;
            let (mut inner, rest) = buf.split_at(len);
            buf = rest;
            while !inner.is_empty() {
                let (inner_tag, inner_wt) =
                    prost::encoding::decode_key(&mut inner).map_err(|_| BAD)?;
                fields += 1;
                if fields > MAX_PROTO_FIELDS {
                    return Err(TOO_MANY);
                }
                prost::encoding::skip_field(inner_wt, inner_tag, &mut inner, ctx.clone())
                    .map_err(|_| BAD)?;
            }
        } else {
            prost::encoding::skip_field(wire_type, tag, &mut buf, ctx.clone()).map_err(|_| BAD)?;
        }
    }
    if !merge_start.is_empty() {
        meta.merge(merge_start).map_err(|_| BAD)?;
    }

    if nested_raw.is_empty() {
        return Ok(meta);
    }

    // All existing `shared_outer_sources` (tag 16) are already decoded above, so appending
    // deduplicated inline outers preserves all existing 1-based `shared_outer_source_index`
    // values.
    let mut entries: Vec<DedupEntry<'_>> = Vec::new();
    let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    // An explicit index must point into the table as written, never at an entry appended
    // below for another extent's inline outer source.
    let written_shared = meta.shared_outer_sources.len();
    meta.nested_sources.reserve(nested_raw.len());

    for raw_ns in nested_raw {
        let mut ns = NestedSegmentSource::default();
        let mut seg_ranges: Vec<(usize, usize)> = Vec::new();
        let mut seg_fields = 0usize;
        let mut inner = raw_ns;
        let mut offset = 0usize;
        while !inner.is_empty() {
            let field_start = inner;
            let (tag, wire_type) = prost::encoding::decode_key(&mut inner).map_err(|_| BAD)?;
            prost::encoding::skip_field(wire_type, tag, &mut inner, ctx.clone())
                .map_err(|_| BAD)?;
            let field_len = field_start.len() - inner.len();
            let field_end = offset + field_len;
            if (tag == 1 || tag == 8) && wire_type == prost::encoding::WireType::LengthDelimited {
                seg_fields += 1;
                if let Some(last) = seg_ranges.last_mut()
                    && last.1 == offset
                {
                    last.1 = field_end;
                } else {
                    seg_ranges.push((offset, field_end));
                }
            } else {
                fields += 1;
                if fields > MAX_PROTO_FIELDS {
                    return Err(TOO_MANY);
                }
                ns.merge(&raw_ns[offset..field_end]).map_err(|_| BAD)?;
            }
            offset = field_end;
        }

        if ns.shared_outer_source_index != 0 {
            if !usize::try_from(ns.shared_outer_source_index)
                .is_ok_and(|i| (1..=written_shared).contains(&i))
            {
                return Err("nested source references missing shared outer source");
            }
            meta.nested_sources.push(ns);
            continue;
        }
        if seg_fields == 0 {
            meta.nested_sources.push(ns);
            continue;
        }

        let seg_slices: Vec<&[u8]> = seg_ranges.iter().map(|&(s, e)| &raw_ns[s..e]).collect();
        let key_hash = hash_outer_key(&seg_slices, &ns.aes_key, &ns.aes_iv);
        let found = buckets.get(&key_hash).and_then(|idxs| {
            idxs.iter().find_map(|&entry_idx| {
                let entry = &entries[entry_idx];
                let shared = &meta.shared_outer_sources[entry.shared_idx];
                (shared.aes_key == ns.aes_key
                    && shared.aes_iv == ns.aes_iv
                    && slices_eq(&entry.seg_slices, &seg_slices))
                .then_some(entry.shared_idx)
            })
        });

        let shared_idx = if let Some(idx) = found {
            ns.aes_key.clear();
            ns.aes_iv.clear();
            idx
        } else {
            fields = fields
                .checked_add(seg_fields)
                .filter(|&n| n <= MAX_PROTO_FIELDS)
                .ok_or(TOO_MANY)?;
            let mut outer = NestedSegmentSource {
                aes_key: std::mem::take(&mut ns.aes_key),
                aes_iv: std::mem::take(&mut ns.aes_iv),
                ..NestedSegmentSource::default()
            };
            for slice in &seg_slices {
                outer.merge(*slice).map_err(|_| BAD)?;
            }
            let idx = meta.shared_outer_sources.len();
            meta.shared_outer_sources.push(outer);
            let entry_idx = entries.len();
            entries.push(DedupEntry {
                seg_slices,
                shared_idx: idx,
            });
            buckets.entry(key_hash).or_default().push(entry_idx);
            idx
        };

        ns.shared_outer_source_index =
            i32::try_from(shared_idx.saturating_add(1)).map_err(|_| TOO_MANY)?;
        meta.nested_sources.push(ns);
    }

    Ok(meta)
}

/// Reads a `.meta` file.
pub fn read(path: &Path) -> Result<(Format, FileMetadata), &'static str> {
    const BAD: &str = "unreadable metadata";
    let bytes = read_limited(path, MAX_FILE).map_err(|_| BAD)?;
    let (format, body) = match bytes.strip_prefix(&MAGIC_V3) {
        Some(body) => (Format::V3, body),
        None => (Format::V1, bytes.as_slice()),
    };
    let meta = decode_meta(body)?;
    Ok((format, meta))
}

fn parse_aes_key(bytes: &[u8]) -> Result<Key, &'static str> {
    match bytes.len() {
        16 => Ok(Key::Aes128(bytes.try_into().expect("length checked == 16"))),
        32 => Ok(Key::Aes256(bytes.try_into().expect("length checked == 32"))),
        _ => Err("unsupported AES key size"),
    }
}

fn parse_aes_iv(bytes: &[u8]) -> Result<[u8; BLOCK], &'static str> {
    bytes
        .try_into()
        .map_err(|_| "invalid AES initialization vector size")
}

/// One resolved outer segment list for nested archives, stored once even when many
/// `nested_sources` share it via `shared_outer_source_index`.
struct OuterSource {
    segs: Vec<Seg>,
    /// Strictly increasing cumulative usable-byte end offset of each segment in `segs`.
    prefix_ends: Vec<u64>,
    /// Uniformity of the full outer segment list against the v3 store, computed before any
    /// per-extent slicing so nonuniform outer volumes cannot look uniform on a smaller slice.
    v3_part: V3Part,
    /// Per store file entry, length of the contiguous decoded non-placeholder prefix starting
    /// at article index 0 present in `segs`. A nested run starting at `(entry, at)` with
    /// `at > 0` can only derive its offset offline when all preceding articles `0..at` are
    /// present here (pre-sliced extents omit earlier articles and must probe).
    contiguous_from_zero: HashMap<u32, u32>,
}

impl OuterSource {
    fn new(segs: Vec<Seg>, flat: Option<&Flat>) -> Result<Self, &'static str> {
        const BOUNDS: &str = "nested source range exceeds outer segments";
        if segs.is_empty() {
            return Err("the file has no segments");
        }
        let mut prefix_ends = Vec::with_capacity(segs.len());
        let mut contiguous_from_zero: HashMap<u32, u32> = HashMap::new();
        let mut pos = 0u64;
        for s in &segs {
            pos = pos.checked_add(s.len()).ok_or(BOUNDS)?;
            prefix_ends.push(pos);
            if s.decoded
                && !s.id.starts_with(PLACEHOLDER)
                && let Some((entry, idx)) = s.at
            {
                let next = contiguous_from_zero.entry(entry).or_insert(0);
                if idx == *next {
                    *next = next.saturating_add(1);
                }
            }
        }
        let v3_part = match flat {
            Some(flat) => uniform_v3_part(&segs, flat),
            None => V3Part::Probe,
        };
        Ok(Self {
            segs,
            prefix_ends,
            v3_part,
            contiguous_from_zero,
        })
    }

    fn total_len(&self) -> u64 {
        self.prefix_ends.last().copied().unwrap_or(0)
    }

    /// Returns the inclusive `(first, last)` segment indices covering `[start..end)` and
    /// checks the slice against the aggregate output segment and message-ID byte budgets.
    fn slice_range(
        &self,
        start: u64,
        end: u64,
        out_segs: &mut usize,
        out_id_bytes: &mut usize,
    ) -> Result<(usize, usize), &'static str> {
        const BOUNDS: &str = "nested source range exceeds outer segments";
        if start >= end || end > self.total_len() {
            return Err(BOUNDS);
        }
        let first = self.prefix_ends.partition_point(|&e| e <= start);
        let last = self.prefix_ends.partition_point(|&e| e < end);
        let count = last - first + 1;
        *out_segs = out_segs
            .checked_add(count)
            .filter(|&n| n <= MAX_SEGMENTS)
            .ok_or("the file has too many segments")?;
        for s in &self.segs[first..=last] {
            *out_id_bytes = out_id_bytes
                .checked_add(s.id.len())
                .filter(|&n| n <= MAX_ID_BYTES)
                .ok_or("the file has too many segments")?;
        }
        Ok((first, last))
    }

    /// Slices `self.segs` to the half-open usable-byte range `[start..end)` within the
    /// aggregate output segment and message-ID byte budgets.
    fn slice_with_budget(
        &self,
        start: u64,
        end: u64,
        out_segs: &mut usize,
        out_id_bytes: &mut usize,
    ) -> Result<Vec<Seg>, &'static str> {
        let (first, last) = self.slice_range(start, end, out_segs, out_id_bytes)?;
        let mut out = Vec::with_capacity(last - first + 1);
        let mut pos = if first == 0 {
            0
        } else {
            self.prefix_ends[first - 1]
        };
        for i in first..=last {
            let s = &self.segs[i];
            let next = self.prefix_ends[i];
            let len = next - pos;
            let lo = start.saturating_sub(pos);
            let hi = (end - pos).min(len);
            let mut cut = s.clone();
            cut.start = s.start + lo;
            cut.end = s.start + hi - 1;
            out.push(cut);
            pos = next;
        }
        Ok(out)
    }
}

#[derive(Clone, Copy)]
enum OuterRef {
    Shared(usize),
    Inline(usize),
}

/// One validated `NestedSegmentSource` pointing at its deduplicated [`OuterSource`].
struct ResolvedNested {
    outer: OuterRef,
    crypt: Option<(Key, [u8; BLOCK])>,
    inner_offset: u64,
    inner_length: u64,
}

struct ExpandedNested {
    shared: Vec<Option<OuterSource>>,
    inline: Vec<OuterSource>,
    sources: Vec<ResolvedNested>,
    flat: Option<Arc<Flat>>,
}

impl ExpandedNested {
    fn outer(&self, r: OuterRef) -> &OuterSource {
        match r {
            OuterRef::Shared(i) => self.shared[i]
                .as_ref()
                .expect("shared outer source was resolved when referenced"),
            OuterRef::Inline(i) => &self.inline[i],
        }
    }
}

fn load_store(
    meta: &FileMetadata,
    stores: &mut Stores,
    paths: &Paths,
) -> Result<Arc<Flat>, StoreError> {
    const OUTSIDE: &str = "its shared store is outside the altmount folder";
    let path = paths
        .resolve_local(&meta.store_ref)
        .map_err(|e| store_io(&e, "its shared store could not be read"))?
        .ok_or(OUTSIDE)?;
    stores.get(&path)
}

fn resolve_outer_source(
    raw_segs: &[SegmentData],
    raw_refs: &[SegmentRef],
    flat: Option<&Flat>,
    total_segs: &mut usize,
    id_bytes: &mut usize,
) -> Result<OuterSource, &'static str> {
    let segs = if raw_refs.is_empty() {
        *total_segs = total_segs
            .checked_add(raw_segs.len())
            .filter(|&n| n <= MAX_SEGMENTS)
            .ok_or("the file has too many segments")?;
        inline_with_budget(raw_segs, id_bytes)?
    } else {
        let flat_ref = flat.ok_or("nested segment refs require a shared store")?;
        *total_segs = total_segs
            .checked_add(raw_refs.len())
            .filter(|&n| n <= MAX_SEGMENTS)
            .ok_or("the file has too many segments")?;
        let mut segs = Vec::with_capacity(raw_refs.len());
        for r in raw_refs {
            segs.push(flat_ref.by_ref(r, id_bytes)?);
        }
        segs
    };
    OuterSource::new(segs, flat)
}

/// Expands `meta.nested_sources`, resolving each referenced `shared_outer_sources` entry at
/// most once so multi-extent encrypted archives stay within the segment budget, and validates
/// byte bounds against `meta.file_size` and `inner_volume_size`.
fn expand_nested_sources(
    format: Format,
    meta: &FileMetadata,
    stores: &mut Stores,
    paths: &Paths,
) -> Result<ExpandedNested, StoreError> {
    const SIZE: &str = "nested source ranges do not add up to the file size";
    const OUTER: &str = "nested source references missing shared outer source";
    let file_size = u64::try_from(meta.file_size).map_err(|_| SIZE)?;

    // Only extents with bytes resolve segments, so only their sources decide whether the
    // store is needed; an unused shared source must not make an inline-only file depend on it.
    let needs_store = format == Format::V3
        && !meta.store_ref.is_empty()
        && meta.nested_sources.iter().any(|ns| {
            if ns.inner_length <= 0 {
                return false;
            }
            match ns.shared_outer_source_index {
                0 => !ns.segment_refs.is_empty(),
                i => usize::try_from(i)
                    .ok()
                    .and_then(|i| i.checked_sub(1))
                    .and_then(|i| meta.shared_outer_sources.get(i))
                    .is_some_and(|s| !s.segment_refs.is_empty()),
            }
        });
    let flat = if needs_store {
        Some(load_store(meta, stores, paths)?)
    } else {
        None
    };

    let mut shared: Vec<Option<OuterSource>> = std::iter::repeat_with(|| None)
        .take(meta.shared_outer_sources.len())
        .collect();
    let mut inline_outers: Vec<OuterSource> = Vec::new();
    let mut total_segs = 0usize;
    let mut id_bytes = 0usize;
    let mut total_len = 0u64;
    let mut sources = Vec::with_capacity(meta.nested_sources.len());

    for ns in &meta.nested_sources {
        let inner_offset = u64::try_from(ns.inner_offset).map_err(|_| SIZE)?;
        let inner_length = u64::try_from(ns.inner_length).map_err(|_| SIZE)?;
        if inner_length == 0 {
            continue;
        }
        let shared_idx = if ns.shared_outer_source_index == 0 {
            None
        } else {
            let idx = usize::try_from(ns.shared_outer_source_index)
                .ok()
                .and_then(|i| i.checked_sub(1))
                .filter(|&i| i < meta.shared_outer_sources.len())
                .ok_or(OUTER)?;
            Some(idx)
        };
        let (aes_key, aes_iv, vol_size_raw) = match shared_idx {
            Some(idx) => {
                let s = &meta.shared_outer_sources[idx];
                (
                    &s.aes_key,
                    &s.aes_iv,
                    if ns.inner_volume_size == 0 {
                        s.inner_volume_size
                    } else {
                        ns.inner_volume_size
                    },
                )
            }
            None => (&ns.aes_key, &ns.aes_iv, ns.inner_volume_size),
        };
        // Check the key and IV sizes before resolving segments: many sources can share one
        // oversized pair. An empty key marks a plain source; its IV is not used.
        let crypt = if aes_key.is_empty() {
            None
        } else {
            Some((parse_aes_key(aes_key)?, parse_aes_iv(aes_iv)?))
        };
        let plain_end = inner_offset.checked_add(inner_length).ok_or(SIZE)?;
        if vol_size_raw < 0 {
            return Err(SIZE.into());
        }
        if vol_size_raw > 0 {
            let vol_size = u64::try_from(vol_size_raw).map_err(|_| SIZE)?;
            if plain_end > vol_size {
                return Err(SIZE.into());
            }
        }
        let outer = if let Some(idx) = shared_idx {
            if shared[idx].is_none() {
                let s = &meta.shared_outer_sources[idx];
                shared[idx] = Some(resolve_outer_source(
                    &s.segments,
                    &s.segment_refs,
                    flat.as_deref(),
                    &mut total_segs,
                    &mut id_bytes,
                )?);
            }
            OuterRef::Shared(idx)
        } else {
            let resolved = resolve_outer_source(
                &ns.segments,
                &ns.segment_refs,
                flat.as_deref(),
                &mut total_segs,
                &mut id_bytes,
            )?;
            let idx = inline_outers.len();
            inline_outers.push(resolved);
            OuterRef::Inline(idx)
        };
        total_len = total_len.checked_add(inner_length).ok_or(SIZE)?;
        sources.push(ResolvedNested {
            outer,
            crypt,
            inner_offset,
            inner_length,
        });
    }
    if sources.is_empty() {
        return Err("the file has no segments".into());
    }
    if total_len != file_size {
        return Err(SIZE.into());
    }
    Ok(ExpandedNested {
        shared,
        inline: inline_outers,
        sources,
        flat,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum V3Part {
    Uniform(u32),
    TrailingOnly,
    Probe,
}

/// Uniform article size of `segs` against `flat` (all non-last segments equal `part`, all
/// last segments `<= part`), or [`V3Part::Probe`] if probing is needed.
fn uniform_v3_part(segs: &[Seg], flat: &Flat) -> V3Part {
    if !segs.iter().all(|s| s.decoded && s.at.is_some()) {
        return V3Part::Probe;
    }
    let last = |s: &Seg| {
        s.at.is_some_and(|(e, i)| usize::try_from(i).is_ok_and(|i| i + 1 == flat.entry_len(e)))
    };
    let mut parts_sizes = segs.iter().filter(|s| !last(s)).map(|s| s.size);
    let part = parts_sizes.next();
    if part.is_some_and(|p| parts_sizes.any(|s| s != p))
        || segs
            .iter()
            .any(|s| last(s) && part.is_some_and(|p| s.size > p))
    {
        return V3Part::Probe;
    }
    match part {
        Some(p) => V3Part::Uniform(p),
        None => V3Part::TrailingOnly,
    }
}

/// Builds offline v3 [`FilePart`]s from `segs` using the precomputed outer-volume
/// uniformity `v3_part`. When `complete_prefix` is supplied (nested sources), a run starting
/// at `(entry, at)` with `at > 0` also requires that all preceding articles `0..at` of
/// `entry` were observed as decoded non-placeholder segments in the outer source.
/// Returns `None` when probing is required.
fn build_v3_parts(
    segs: &[Seg],
    missing: &[u32],
    v3_part: V3Part,
    complete_prefix: Option<&HashMap<u32, u32>>,
) -> Option<Vec<FilePart>> {
    let part = match v3_part {
        V3Part::Uniform(p) => Some(p),
        V3Part::TrailingOnly => None,
        V3Part::Probe => return None,
    };
    let mut runs: Vec<Vec<(usize, &Seg)>> = Vec::new();
    for (i, s) in segs.iter().enumerate() {
        let joins = runs.last().and_then(|r| r.last()).is_some_and(|(_, prev)| {
            s.start == 0
                && prev.end + 1 == u64::from(prev.size)
                && matches!((prev.at, s.at), (Some((pe, pi)), Some((e, si))) if pe == e && pi + 1 == si)
        });
        match runs.last_mut() {
            Some(run) if joins => run.push((i, s)),
            _ => runs.push(vec![(i, s)]),
        }
    }
    let count = runs.len();
    let mut parts = Vec::with_capacity(count);
    let mut missing_cursor = 0usize;
    for (n, run) in runs.into_iter().enumerate() {
        let (first_index, first) = run[0];
        let (entry, at) = first.at?;
        if at > 0
            && let Some(prefixes) = complete_prefix
            && prefixes.get(&entry).copied().unwrap_or(0) < at
        {
            return None;
        }
        let offset = match part {
            Some(p) => u64::from(at) * u64::from(p),
            None if at == 0 => 0,
            None => return None,
        };
        let span: u64 = run.iter().map(|(_, s)| u64::from(s.size)).sum();
        let tail = run.last().map_or(0, |(_, s)| u64::from(s.size) - s.end - 1);
        let run_end = first_index + run.len();
        while missing_cursor < missing.len()
            && usize::try_from(missing[missing_cursor]).is_ok_and(|i| i < first_index)
        {
            missing_cursor += 1;
        }
        let mut run_missing = Vec::new();
        while missing_cursor < missing.len()
            && usize::try_from(missing[missing_cursor]).is_ok_and(|i| i < run_end)
        {
            if let Ok(idx) = usize::try_from(missing[missing_cursor])
                && let Ok(local) = u32::try_from(idx - first_index)
            {
                run_missing.push(local);
            }
            missing_cursor += 1;
        }
        parts.push(FilePart {
            segments: Segments {
                items: run.iter().map(|(_, s)| segment(s)).collect(),
                sizes_trusted: true,
                missing: run_missing,
                corrupt: Vec::new(),
            },
            offset,
            data: ByteRange {
                start: offset + first.start,
                end: offset + span - tail,
            },
            split_after: n + 1 < count,
            proof: None,
        });
    }
    Some(parts)
}

fn placeholder_missing(segs: &[Seg]) -> Vec<u32> {
    segs.iter()
        .enumerate()
        .filter(|(_, s)| s.id.starts_with(PLACEHOLDER))
        .filter_map(|(i, _)| u32::try_from(i).ok())
        .collect()
}

/// Offline conversion of a `.meta` with `nested_sources`.
fn convert_nested(
    format: Format,
    meta: &FileMetadata,
    stores: &mut Stores,
    paths: &Paths,
) -> Outcome {
    let expanded = match expand_nested_sources(format, meta, stores, paths) {
        Ok(res) => res,
        Err(StoreError::Io(reason)) => return Outcome::Unavailable(reason),
        Err(StoreError::Bad(reason)) => return Outcome::Failed(reason),
    };
    let any_aes = expanded.sources.iter().any(|s| s.crypt.is_some());
    let all_aes = expanded.sources.iter().all(|s| s.crypt.is_some());
    if any_aes && !all_aes {
        return Outcome::Skipped(Skip::MixedNested);
    }
    if !any_aes {
        let mut parts = Vec::new();
        let mut out_segs = 0usize;
        let mut out_id_bytes = 0usize;
        let mut needs_probe = false;
        for src in &expanded.sources {
            let outer = expanded.outer(src.outer);
            let Ok(end) = src.inner_offset.checked_add(src.inner_length).ok_or(()) else {
                return Outcome::Failed("nested source ranges do not add up to the file size");
            };
            if needs_probe || outer.v3_part == V3Part::Probe {
                if let Err(reason) =
                    outer.slice_range(src.inner_offset, end, &mut out_segs, &mut out_id_bytes)
                {
                    return Outcome::Failed(reason);
                }
                needs_probe = true;
                continue;
            }
            let sliced = match outer.slice_with_budget(
                src.inner_offset,
                end,
                &mut out_segs,
                &mut out_id_bytes,
            ) {
                Ok(s) => s,
                Err(reason) => return Outcome::Failed(reason),
            };
            let missing = placeholder_missing(&sliced);
            let Some(src_parts) = build_v3_parts(
                &sliced,
                &missing,
                outer.v3_part,
                Some(&outer.contiguous_from_zero),
            ) else {
                needs_probe = true;
                continue;
            };
            parts.extend(src_parts);
        }
        if needs_probe {
            return Outcome::Probe;
        }
        let count = parts.len();
        for (i, part) in parts.iter_mut().enumerate() {
            part.split_after = i + 1 < count;
        }
        return Outcome::File(FileMeta::Multipart(MultipartFile { parts, crypt: None }));
    }

    // All-AES nested archive: FileMeta::Sliced (blob v5).
    let block = BLOCK as u64;
    let mut slices = Vec::with_capacity(expanded.sources.len());
    let mut out_segs = 0usize;
    let mut out_id_bytes = 0usize;
    let mut needs_probe = false;
    for src in &expanded.sources {
        let (key, iv) = src
            .crypt
            .clone()
            .expect("all_aes checked before building encrypted slices");
        let outer = expanded.outer(src.outer);
        let block_start = (src.inner_offset / block) * block;
        let skip = u8::try_from(src.inner_offset % block).expect("mod 16 fits u8");
        let Some(plain_end) = src.inner_offset.checked_add(src.inner_length) else {
            return Outcome::Failed("nested source ranges do not add up to the file size");
        };
        let Some(slice_plain_size) = u64::from(skip).checked_add(src.inner_length) else {
            return Outcome::Failed("nested source ranges do not add up to the file size");
        };
        let Some(cipher_end) = plain_end.checked_next_multiple_of(block) else {
            return Outcome::Failed("nested source ranges do not add up to the file size");
        };
        if needs_probe || block_start > 0 || outer.v3_part == V3Part::Probe {
            if let Err(reason) =
                outer.slice_range(block_start, cipher_end, &mut out_segs, &mut out_id_bytes)
            {
                return Outcome::Failed(reason);
            }
            // Mid-chain CBC slice needs one article fetch for the preceding ciphertext
            // block; nonuniform or v1 outer volumes probe their segment run offsets.
            needs_probe = true;
            continue;
        }
        let sliced = match outer.slice_with_budget(
            block_start,
            cipher_end,
            &mut out_segs,
            &mut out_id_bytes,
        ) {
            Ok(s) => s,
            Err(reason) => return Outcome::Failed(reason),
        };
        let slice_missing = placeholder_missing(&sliced);
        let Some(parts) = build_v3_parts(
            &sliced,
            &slice_missing,
            outer.v3_part,
            Some(&outer.contiguous_from_zero),
        ) else {
            needs_probe = true;
            continue;
        };
        slices.push(Slice {
            parts,
            crypt: Crypt {
                key,
                iv,
                size: slice_plain_size,
            },
            skip,
        });
    }
    if needs_probe {
        return Outcome::Probe;
    }
    if let Err(err) = Chains::from_slices(&slices) {
        return Outcome::Failed(err.reason());
    }
    Outcome::File(FileMeta::Sliced(SlicedFile { slices }))
}

/// What `meta` becomes; `stores` and `paths` resolve a v3 store.
pub fn convert(format: Format, meta: &FileMetadata, stores: &mut Stores, paths: &Paths) -> Outcome {
    match meta.encryption {
        ENCRYPTION_NONE | ENCRYPTION_AES => {}
        ENCRYPTION_RCLONE => return Outcome::Skipped(Skip::RcloneCrypt),
        ENCRYPTION_HEADERS => return Outcome::Skipped(Skip::HeaderEncryption),
        _ => return Outcome::Failed("unknown encryption"),
    }
    if meta.clip_boundaries.len() > 1 {
        return Outcome::Skipped(Skip::Clips);
    }
    if !meta.nested_sources.is_empty() {
        return convert_nested(format, meta, stores, paths);
    }
    let crypt = if meta.encryption == ENCRYPTION_AES {
        let Ok(size) = u64::try_from(meta.file_size) else {
            return Outcome::Failed("the segment ranges do not add up to the file size");
        };
        let key = match parse_aes_key(&meta.aes_key) {
            Ok(k) => k,
            Err(reason) => return Outcome::Failed(reason),
        };
        let iv = match parse_aes_iv(&meta.aes_iv) {
            Ok(iv) => iv,
            Err(reason) => return Outcome::Failed(reason),
        };
        Some(Crypt { key, iv, size })
    } else {
        None
    };
    let resolved = match format {
        Format::V1 => inline(&meta.segment_data).map(|s| (s, None)),
        Format::V3 => match resolve(meta, stores, paths) {
            Ok((s, flat)) => Ok((s, Some(flat))),
            Err(StoreError::Io(reason)) => return Outcome::Unavailable(reason),
            Err(StoreError::Bad(reason)) => Err(reason),
        },
    };
    match resolved.and_then(|(segs, flat)| layout(meta, &segs, flat.as_deref(), crypt)) {
        Ok(outcome) => outcome,
        Err(reason) => Outcome::Failed(reason),
    }
}

fn inline(segments: &[SegmentData]) -> Result<Vec<Seg>, &'static str> {
    if segments.len() > MAX_SEGMENTS {
        return Err("the file has too many segments");
    }
    let mut id_bytes = 0usize;
    inline_with_budget(segments, &mut id_bytes)
}

fn inline_with_budget(
    segments: &[SegmentData],
    id_bytes: &mut usize,
) -> Result<Vec<Seg>, &'static str> {
    segments
        .iter()
        .map(|s| {
            *id_bytes = id_bytes
                .checked_add(s.id.len())
                .filter(|&n| n <= MAX_ID_BYTES)
                .ok_or("the file has too many segments")?;
            Seg::new(s.id.clone(), s.segment_size, s.start_offset, s.end_offset)
        })
        .collect()
}

/// v3 segments in file order. Refs alone and runs alone keep their order; altmount writes
/// both only for strictly increasing store indices, so a mix merges by index.
fn resolve(
    meta: &FileMetadata,
    stores: &mut Stores,
    paths: &Paths,
) -> Result<(Vec<Seg>, Arc<Flat>), StoreError> {
    const OUTSIDE: &str = "its shared store is outside the altmount folder";
    if meta.segment_refs.len() > MAX_SEGMENTS {
        return Err("the file has too many segments".into());
    }
    let path = paths
        .resolve_local(&meta.store_ref)
        .map_err(|e| store_io(&e, "its shared store could not be read"))?
        .ok_or(OUTSIDE)?;
    let flat = stores.get(&path)?;
    let mut id_bytes = 0usize;
    let mut indexed = Vec::with_capacity(meta.segment_refs.len());
    for r in &meta.segment_refs {
        indexed.push((r.store_index, flat.by_ref(r, &mut id_bytes)?));
    }
    if !meta.segment_runs.is_empty() {
        for run in &meta.segment_runs {
            flat.by_run(run, &mut indexed, &mut id_bytes)?;
        }
        if !meta.segment_refs.is_empty() {
            indexed.sort_by_key(|(index, _)| *index);
        }
    }
    Ok((indexed.into_iter().map(|(_, s)| s).collect(), flat))
}

/// Missing segment indices: placeholders and recorded holes.
fn missing(meta: &FileMetadata, segs: &[Seg]) -> Result<Vec<u32>, &'static str> {
    const HOLE: &str = "a recorded hole lies outside the file's segments";
    let mut is_missing: Vec<bool> = segs.iter().map(|s| s.id.starts_with(PLACEHOLDER)).collect();
    let mut ranges = Vec::with_capacity(meta.known_holes.len());
    for hole in &meta.known_holes {
        let start = usize::try_from(hole.start_segment).map_err(|_| HOLE)?;
        let count = usize::try_from(hole.count).map_err(|_| HOLE)?;
        let end = start.checked_add(count).ok_or(HOLE)?;
        if end > segs.len() {
            return Err(HOLE);
        }
        if start < end {
            ranges.push((start, end));
        }
    }
    ranges.sort_unstable();
    let mut cursor = 0;
    for (start, end) in ranges {
        let from = start.max(cursor);
        if from < end {
            is_missing[from..end].fill(true);
            cursor = end;
        }
    }
    is_missing
        .into_iter()
        .enumerate()
        .filter(|&(_, m)| m)
        .map(|(i, _)| u32::try_from(i).map_err(|_| HOLE))
        .collect()
}

/// Whether every size but the last is one size `part` and the last is no larger.
fn uniform(sizes: &[u32]) -> Option<u32> {
    let (&last, body) = sizes.split_last()?;
    let part = body.first().copied().unwrap_or(last);
    (body.iter().all(|&s| s == part) && last <= part).then_some(part)
}

fn segment(s: &Seg) -> Segment {
    Segment {
        id: if s.id.starts_with(PLACEHOLDER) {
            String::new()
        } else {
            s.id.clone()
        },
        size: s.size,
        fallbacks: Vec::new(),
    }
}

fn layout(
    meta: &FileMetadata,
    segs: &[Seg],
    flat: Option<&Flat>,
    crypt: Option<Crypt>,
) -> Result<Outcome, &'static str> {
    const SIZE: &str = "the segment ranges do not add up to the file size";
    let size = u64::try_from(meta.file_size).map_err(|_| SIZE)?;
    if segs.is_empty() {
        return Err("the file has no segments");
    }
    let missing = missing(meta, segs)?;
    let used: u64 = segs.iter().map(Seg::len).sum();
    let whole_entry = match flat {
        // One whole file entry, in order.
        Some(flat) => {
            segs.iter().enumerate().all(|(i, s)| {
                s.at.is_some_and(|(entry, at)| {
                    entry == segs[0].at.map_or(u32::MAX, |a| a.0)
                        && usize::try_from(at).is_ok_and(|at| at == i)
                })
            }) && segs[0]
                .at
                .is_some_and(|(entry, _)| flat.entry_len(entry) == segs.len())
        }
        None => true,
    };
    if crypt.is_none() && whole_entry && segs.iter().all(Seg::whole) {
        if used != size || !segs.iter().all(|s| s.decoded) {
            return Ok(Outcome::Probe);
        }
        let sizes: Vec<u32> = segs.iter().map(|s| s.size).collect();
        let segments = Segments {
            items: segs.iter().map(segment).collect(),
            sizes_trusted: uniform(&sizes).is_some(),
            missing,
            corrupt: Vec::new(),
        };
        return Ok(Outcome::File(FileMeta::Nzb(NzbFile {
            segments,
            proof: None,
        })));
    }
    let size_ok = |used: u64| -> Result<(), &'static str> {
        if let Some(c) = &crypt {
            Chains::single(c, used)
                .map(|_| ())
                .map_err(ChainError::reason)
        } else if used == size {
            Ok(())
        } else {
            Err(SIZE)
        }
    };
    // An archive member (plain or AES): split where a segment is cut or the volume changes.
    let Some(flat) = flat else {
        size_ok(used)?;
        // v1 never recorded where a run starts in its volume.
        return Ok(Outcome::Probe);
    };
    if !segs.iter().all(|s| s.decoded) {
        return Ok(Outcome::Probe);
    }
    size_ok(used)?;
    let v3_part = uniform_v3_part(segs, flat);
    let Some(parts) = build_v3_parts(segs, &missing, v3_part, None) else {
        return Ok(Outcome::Probe);
    };
    Ok(Outcome::File(FileMeta::Multipart(MultipartFile {
        parts,
        crypt,
    })))
}

/// Regenerates valid NZB XML from an altmount v3 `.nzbz` store file so PAR2 files and
/// original segment metadata stay available for repair.
pub(super) fn read_store_nzb_xml(path: &Path) -> Result<Vec<u8>, &'static str> {
    const MISSING: &str = "its shared store is missing or unreadable";
    let compressed = read_limited(path, MAX_FILE).map_err(|_| MISSING)?;
    let raw = decompress(&compressed, MAX_STORE).ok_or(MISSING)?;
    check_proto_budget(&raw, &[1]).map_err(|_| "the shared store is too large")?;
    let store = NzbStore::decode(raw.as_slice()).map_err(|_| MISSING)?;
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\">\n",
    );
    for file in &store.files {
        let _ = write!(xml, "  <file poster=\"");
        push_xml_escaped(&mut xml, &file.poster);
        let _ = write!(xml, "\" date=\"{}\" subject=\"", file.date);
        push_xml_escaped(&mut xml, &file.subject);
        xml.push_str("\">\n    <groups>\n");
        for group in &file.groups {
            xml.push_str("      <group>");
            push_xml_escaped(&mut xml, group);
            xml.push_str("</group>\n");
        }
        xml.push_str("    </groups>\n    <segments>\n");
        for seg in &file.segments {
            let _ = write!(
                xml,
                "      <segment bytes=\"{}\" number=\"{}\">",
                seg.bytes.max(0),
                seg.number
            );
            push_xml_escaped(&mut xml, &seg.id);
            xml.push_str("</segment>\n");
        }
        xml.push_str("    </segments>\n  </file>\n");
    }
    xml.push_str("</nzb>\n");
    Ok(xml.into_bytes())
}

fn push_xml_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
}

/// Why probing an [`Outcome::Probe`] file failed.
#[derive(Debug)]
pub(super) struct ProbeError {
    pub(super) reason: String,
    /// True when a provider-side error, or a read error on the shared store, prevented
    /// probing from finishing, so a later try may succeed.
    pub(super) provider_error: bool,
}

impl ProbeError {
    fn permanent(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            provider_error: false,
        }
    }
}

struct FetchError {
    message: String,
    is_provider: bool,
}

async fn fetch_article(
    client: &Client,
    id: &str,
    fetched: &mut u64,
    provider_errors: &mut u64,
) -> Result<Body, FetchError> {
    use infinidysk_nntp::Error as E;
    *fetched += 1;
    let res = client.body(id, Workload::Queue, None).await;
    match res {
        Ok(body) => Ok(body),
        Err(error) => {
            let is_provider = !matches!(
                error,
                E::NotFound
                    | E::Yenc(_)
                    | E::CrcMismatch { .. }
                    | E::TooLarge
                    | E::Placement(_)
                    | E::InvalidArgument(_)
            );
            if is_provider {
                *provider_errors += 1;
            }
            Err(FetchError {
                message: format!("probing article failed: {error}"),
                is_provider,
            })
        }
    }
}

/// Fetches `id` once per file, reusing `cache` when the same article supplies both a
/// nested-AES IV block and a run's probed volume offset.
async fn fetch_article_cached<'a>(
    client: &Client,
    id: &str,
    cache: &'a mut HashMap<String, Body>,
    fetched: &mut u64,
    provider_errors: &mut u64,
) -> Result<&'a Body, FetchError> {
    if !cache.contains_key(id) {
        let body = fetch_article(client, id, fetched, provider_errors).await?;
        if cache.len() >= MAX_BODY_CACHE {
            cache.clear();
        }
        cache.insert(id.to_owned(), body);
    }
    Ok(cache
        .get(id)
        .expect("body was just inserted or already present"))
}

/// Fetches the 16-byte ciphertext block starting at `byte_pos` in `outer` (1 article, or
/// 2 adjacent articles if the block straddles a segment seam), validating that every
/// fetched article's decoded length matches its recorded segment size.
async fn fetch_ciphertext_block(
    outer: &OuterSource,
    byte_pos: u64,
    client: &Client,
    cache: &mut HashMap<String, Body>,
    fetched: &mut u64,
    provider_errors: &mut u64,
) -> Result<[u8; BLOCK], ProbeError> {
    let end_pos = byte_pos
        .checked_add(BLOCK as u64)
        .ok_or_else(|| ProbeError::permanent("ciphertext IV offset overflow"))?;
    if end_pos > outer.total_len() {
        return Err(ProbeError::permanent(
            "outer segments do not cover nested AES IV block",
        ));
    }
    let first = outer.prefix_ends.partition_point(|&e| e <= byte_pos);
    let last = outer.prefix_ends.partition_point(|&e| e < end_pos);
    let mut iv = [0u8; BLOCK];
    let mut filled = 0usize;
    let mut pos = if first == 0 {
        0
    } else {
        outer.prefix_ends[first - 1]
    };
    for i in first..=last {
        let s = &outer.segs[i];
        let next = outer.prefix_ends[i];
        let len = next - pos;
        if s.id.starts_with(PLACEHOLDER) {
            return Err(ProbeError::permanent(
                "nested AES IV block lies in a missing placeholder segment",
            ));
        }
        let body = fetch_article_cached(client, &s.id, cache, fetched, provider_errors)
            .await
            .map_err(|err| ProbeError {
                reason: err.message,
                provider_error: err.is_provider,
            })?;
        if body.data.len() as u64 != u64::from(s.size) {
            return Err(ProbeError::permanent(
                "probed article size does not match recorded segment size",
            ));
        }
        let lo = byte_pos.saturating_sub(pos);
        let hi = (end_pos - pos).min(len);
        let from = usize::try_from(s.start + lo)
            .map_err(|_| ProbeError::permanent("ciphertext IV slice out of range"))?;
        let to = usize::try_from(s.start + hi)
            .map_err(|_| ProbeError::permanent("ciphertext IV slice out of range"))?;
        let chunk = body
            .data
            .get(from..to)
            .ok_or_else(|| ProbeError::permanent("ciphertext IV slice out of range"))?;
        iv[filled..filled + chunk.len()].copy_from_slice(chunk);
        filled += chunk.len();
        pos = next;
    }
    if filled != BLOCK {
        return Err(ProbeError::permanent(
            "outer segments do not cover nested AES IV block",
        ));
    }
    Ok(iv)
}

/// Resolves a file whose offline conversion returned [`Outcome::Probe`] by reading one
/// article header per segment run (and, for mid-chain nested AES slices, the single
/// preceding ciphertext block as IV).
pub(super) async fn probe_convert(
    format: Format,
    meta: &FileMetadata,
    stores: &mut Stores,
    paths: &Paths,
    client: &Client,
    fetched: &mut u64,
    provider_errors: &mut u64,
) -> Result<FileMeta, ProbeError> {
    if !meta.nested_sources.is_empty() {
        return probe_nested(
            format,
            meta,
            stores,
            paths,
            client,
            fetched,
            provider_errors,
        )
        .await;
    }
    let crypt = if meta.encryption == ENCRYPTION_AES {
        let size = u64::try_from(meta.file_size)
            .map_err(|_| ProbeError::permanent("the file size is out of bounds"))?;
        let key = parse_aes_key(&meta.aes_key).map_err(ProbeError::permanent)?;
        let iv = parse_aes_iv(&meta.aes_iv).map_err(ProbeError::permanent)?;
        Some(Crypt { key, iv, size })
    } else {
        None
    };
    let (segs, flat) = match format {
        Format::V1 => inline(&meta.segment_data)
            .map(|s| (s, None))
            .map_err(ProbeError::permanent)?,
        Format::V3 => match resolve(meta, stores, paths) {
            Ok((s, flat)) => (s, Some(flat)),
            Err(StoreError::Bad(reason)) => return Err(ProbeError::permanent(reason)),
            Err(StoreError::Io(reason)) => {
                return Err(ProbeError {
                    reason: reason.to_owned(),
                    provider_error: true,
                });
            }
        },
    };
    let file_size = u64::try_from(meta.file_size)
        .map_err(|_| ProbeError::permanent("the file size is out of bounds"))?;
    if segs.is_empty() {
        return Err(ProbeError::permanent("the file has no segments"));
    }
    let missing = missing(meta, &segs).map_err(ProbeError::permanent)?;
    let whole_entry = match flat.as_deref() {
        Some(flat) => {
            segs.iter().enumerate().all(|(i, s)| {
                s.at.is_some_and(|(entry, at)| {
                    entry == segs[0].at.map_or(u32::MAX, |a| a.0)
                        && usize::try_from(at).is_ok_and(|at| at == i)
                })
            }) && segs[0]
                .at
                .is_some_and(|(entry, _)| flat.entry_len(entry) == segs.len())
        }
        None => true,
    };
    if crypt.is_none() && whole_entry && segs.iter().all(Seg::whole) {
        return probe_plain(&segs, file_size, missing, client, fetched, provider_errors).await;
    }
    let mut cache = HashMap::new();
    let (parts, total_data) = probe_multipart_parts(
        &segs,
        flat.is_some(),
        &missing,
        client,
        &mut cache,
        fetched,
        provider_errors,
    )
    .await?;
    if let Some(c) = crypt {
        Chains::single(&c, total_data).map_err(|e| ProbeError::permanent(e.reason()))?;
        Ok(FileMeta::Multipart(MultipartFile {
            parts,
            crypt: Some(c),
        }))
    } else {
        if total_data != file_size {
            return Err(ProbeError::permanent(
                "probed slices do not add up to the file size",
            ));
        }
        Ok(FileMeta::Multipart(MultipartFile { parts, crypt: None }))
    }
}

async fn probe_nested(
    format: Format,
    meta: &FileMetadata,
    stores: &mut Stores,
    paths: &Paths,
    client: &Client,
    fetched: &mut u64,
    provider_errors: &mut u64,
) -> Result<FileMeta, ProbeError> {
    let expanded = match expand_nested_sources(format, meta, stores, paths) {
        Ok(res) => res,
        Err(StoreError::Bad(reason)) => return Err(ProbeError::permanent(reason)),
        Err(StoreError::Io(reason)) => {
            return Err(ProbeError {
                reason: reason.to_owned(),
                provider_error: true,
            });
        }
    };
    let file_size = u64::try_from(meta.file_size)
        .map_err(|_| ProbeError::permanent("the file size is out of bounds"))?;
    let any_aes = expanded.sources.iter().any(|s| s.crypt.is_some());
    let all_aes = expanded.sources.iter().all(|s| s.crypt.is_some());
    if any_aes && !all_aes {
        return Err(ProbeError::permanent(Skip::MixedNested.reason()));
    }
    let mut cache = HashMap::new();
    let mut out_segs = 0usize;
    let mut out_id_bytes = 0usize;
    if !any_aes {
        // Probe each source on its own: two sources can pick articles from different
        // volumes that look adjacent, and one probe run would treat them as one volume.
        let mut all_parts = Vec::new();
        let mut total_data = 0u64;
        for src in &expanded.sources {
            let outer = expanded.outer(src.outer);
            let end = src
                .inner_offset
                .checked_add(src.inner_length)
                .ok_or_else(|| ProbeError::permanent("nested source offset overflow"))?;
            let sliced = outer
                .slice_with_budget(src.inner_offset, end, &mut out_segs, &mut out_id_bytes)
                .map_err(ProbeError::permanent)?;
            let slice_missing = placeholder_missing(&sliced);
            let (src_parts, src_data) = if let Some(parts) = build_v3_parts(
                &sliced,
                &slice_missing,
                outer.v3_part,
                Some(&outer.contiguous_from_zero),
            ) {
                (parts, src.inner_length)
            } else {
                let has_store = expanded.flat.is_some() && sliced.iter().all(|s| s.at.is_some());
                probe_multipart_parts(
                    &sliced,
                    has_store,
                    &slice_missing,
                    client,
                    &mut cache,
                    fetched,
                    provider_errors,
                )
                .await?
            };
            total_data = total_data
                .checked_add(src_data)
                .ok_or_else(|| ProbeError::permanent("file size overflow"))?;
            all_parts.extend(src_parts);
        }
        if total_data != file_size {
            return Err(ProbeError::permanent(
                "probed slices do not add up to the file size",
            ));
        }
        let count = all_parts.len();
        for (i, part) in all_parts.iter_mut().enumerate() {
            part.split_after = i + 1 < count;
        }
        return Ok(FileMeta::Multipart(MultipartFile {
            parts: all_parts,
            crypt: None,
        }));
    }

    let block = BLOCK as u64;
    let mut slices = Vec::with_capacity(expanded.sources.len());
    for src in &expanded.sources {
        let (key, orig_iv) = src
            .crypt
            .clone()
            .expect("all_aes checked before probing encrypted slices");
        let outer = expanded.outer(src.outer);
        let block_start = (src.inner_offset / block) * block;
        let skip = u8::try_from(src.inner_offset % block).expect("mod 16 fits u8");
        let plain_end = src
            .inner_offset
            .checked_add(src.inner_length)
            .ok_or_else(|| ProbeError::permanent("nested source offset overflow"))?;
        let slice_plain_size = u64::from(skip)
            .checked_add(src.inner_length)
            .ok_or_else(|| ProbeError::permanent("nested source size overflow"))?;
        let cipher_end = plain_end
            .checked_next_multiple_of(block)
            .ok_or_else(|| ProbeError::permanent("nested source size overflow"))?;
        let sliced = outer
            .slice_with_budget(block_start, cipher_end, &mut out_segs, &mut out_id_bytes)
            .map_err(ProbeError::permanent)?;
        let iv = if block_start == 0 {
            orig_iv
        } else {
            fetch_ciphertext_block(
                outer,
                block_start - block,
                client,
                &mut cache,
                fetched,
                provider_errors,
            )
            .await?
        };
        let slice_missing = placeholder_missing(&sliced);
        let parts = if let Some(parts) = build_v3_parts(
            &sliced,
            &slice_missing,
            outer.v3_part,
            Some(&outer.contiguous_from_zero),
        ) {
            parts
        } else {
            let has_store = expanded.flat.is_some() && sliced.iter().all(|s| s.at.is_some());
            probe_multipart_parts(
                &sliced,
                has_store,
                &slice_missing,
                client,
                &mut cache,
                fetched,
                provider_errors,
            )
            .await?
            .0
        };
        slices.push(Slice {
            parts,
            crypt: Crypt {
                key,
                iv,
                size: slice_plain_size,
            },
            skip,
        });
    }
    let chains = Chains::from_slices(&slices).map_err(|e| ProbeError::permanent(e.reason()))?;
    if chains.size != file_size {
        return Err(ProbeError::permanent(
            "probed slices do not add up to the file size",
        ));
    }
    Ok(FileMeta::Sliced(SlicedFile { slices }))
}

async fn probe_plain(
    segs: &[Seg],
    file_size: u64,
    missing: Vec<u32>,
    client: &Client,
    fetched: &mut u64,
    provider_errors: &mut u64,
) -> Result<FileMeta, ProbeError> {
    let n = segs.len();
    let mut probed = None;
    let mut attempts = 0usize;
    let mut had_provider_error = false;
    for (i, s) in segs.iter().enumerate() {
        if s.id.starts_with(PLACEHOLDER) {
            continue;
        }
        if attempts >= MAX_PROBE_ATTEMPTS {
            break;
        }
        attempts += 1;
        match fetch_article(client, &s.id, fetched, provider_errors).await {
            Ok(body) => {
                probed = Some((i, body));
                break;
            }
            Err(err) => {
                had_provider_error |= err.is_provider;
            }
        }
    }
    let Some((idx, body)) = probed else {
        return Err(ProbeError {
            reason: "no readable article found to learn segment sizes".to_owned(),
            provider_error: had_provider_error,
        });
    };
    let len =
        u64::try_from(body.data.len()).map_err(|_| ProbeError::permanent("article too large"))?;
    if len == 0 {
        return Err(ProbeError::permanent("probed article is empty"));
    }
    if n == 1 {
        if len != file_size || body.offset != 0 {
            return Err(ProbeError::permanent(
                "probed article size does not match file size",
            ));
        }
        let mut item = segment(&segs[0]);
        item.size = u32::try_from(len).map_err(|_| ProbeError::permanent("article too large"))?;
        return Ok(FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: vec![item],
                sizes_trusted: true,
                missing,
                corrupt: Vec::new(),
            },
            proof: None,
        }));
    }
    if idx + 1 == n {
        return Err(ProbeError {
            reason: "only the last article is readable; uniform segment size unknown".to_owned(),
            provider_error: had_provider_error,
        });
    }
    let part = len;
    let expected_offset = (idx as u64)
        .checked_mul(part)
        .ok_or_else(|| ProbeError::permanent("segment offset overflow"))?;
    if body.offset != expected_offset {
        return Err(ProbeError::permanent(
            "probed article offset does not match uniform layout",
        ));
    }
    let body_bytes = ((n - 1) as u64)
        .checked_mul(part)
        .ok_or_else(|| ProbeError::permanent("file size overflow"))?;
    let last = file_size
        .checked_sub(body_bytes)
        .filter(|&l| l > 0 && l <= part)
        .ok_or_else(|| {
            ProbeError::permanent("probed segment sizes do not add up to the file size")
        })?;
    let part_u32 = u32::try_from(part).map_err(|_| ProbeError::permanent("article too large"))?;
    let last_u32 = u32::try_from(last).map_err(|_| ProbeError::permanent("article too large"))?;
    let mut items: Vec<Segment> = segs.iter().map(segment).collect();
    for (i, item) in items.iter_mut().enumerate() {
        item.size = if i + 1 == n { last_u32 } else { part_u32 };
    }
    Ok(FileMeta::Nzb(NzbFile {
        segments: Segments {
            items,
            sizes_trusted: true,
            missing,
            corrupt: Vec::new(),
        },
        proof: None,
    }))
}

#[allow(
    clippy::too_many_lines,
    reason = "multipart run probing keeps volume-boundary splits and probe-cap accounting together"
)]
async fn probe_multipart_parts(
    segs: &[Seg],
    has_store: bool,
    missing: &[u32],
    client: &Client,
    cache: &mut HashMap<String, Body>,
    fetched: &mut u64,
    provider_errors: &mut u64,
) -> Result<(Vec<FilePart>, u64), ProbeError> {
    let mut initial: Vec<Vec<(usize, &Seg)>> = Vec::new();
    for (i, s) in segs.iter().enumerate() {
        let joins = initial
            .last()
            .and_then(|r| r.last())
            .is_some_and(|(_, prev)| {
                let seam_clear = s.start == 0 && prev.end + 1 == u64::from(prev.size);
                if has_store {
                    seam_clear
                        && matches!(
                            (prev.at, s.at),
                            (Some((pe, pi)), Some((e, si))) if pe == e && pi + 1 == si
                        )
                } else {
                    seam_clear
                }
            });
        match initial.last_mut() {
            Some(run) if joins => run.push((i, s)),
            _ => initial.push(vec![(i, s)]),
        }
    }
    let mut runs: VecDeque<Vec<(usize, &Seg)>> = VecDeque::from(initial);
    let mut parts = Vec::with_capacity(runs.len());
    let mut missing_cursor = 0usize;
    let mut total_data = 0u64;
    while let Some(mut run) = runs.pop_front() {
        let mut probed = None;
        let mut attempts = 0usize;
        let mut head_provider_error = false;
        for (k, (_, s)) in run.iter().enumerate() {
            if s.id.starts_with(PLACEHOLDER) {
                continue;
            }
            if attempts >= MAX_PROBE_ATTEMPTS {
                break;
            }
            attempts += 1;
            match fetch_article_cached(client, &s.id, cache, fetched, provider_errors).await {
                Ok(body) => {
                    probed = Some((k, body.data.len(), body.offset, body.file_size, body.total));
                    break;
                }
                Err(err) => {
                    head_provider_error |= err.is_provider;
                }
            }
        }
        let Some((k, body_len, body_offset, body_file_size, body_total)) = probed else {
            return Err(ProbeError {
                reason: "no readable article found to learn volume offset".to_owned(),
                provider_error: head_provider_error,
            });
        };
        let probed_len =
            u64::try_from(body_len).map_err(|_| ProbeError::permanent("article too large"))?;
        if probed_len == 0 {
            return Err(ProbeError::permanent("probed article is empty"));
        }
        // v1 metadata has no volume identity, so adjacent full-size articles from different
        // volumes can land in one candidate run. Split at the probed volume's end first.
        if !has_store && run.len() > 1 {
            if k + 1 == run.len() {
                return Err(ProbeError {
                    reason: "cannot learn volume article size from last segment alone".to_owned(),
                    provider_error: head_provider_error,
                });
            }
            let part = probed_len;
            // When an earlier article failed with a provider error, the probed one may sit
            // in the next volume; the offset cannot be inferred, but a retry can read it.
            let run_offset = body_offset
                .checked_sub((k as u64).saturating_mul(part))
                .ok_or_else(|| ProbeError {
                    reason: "probed volume offset underflow".to_owned(),
                    provider_error: head_provider_error,
                })?;
            if body_file_size > 0 {
                let vol_rem = body_file_size
                    .checked_sub(run_offset)
                    .filter(|&r| r > 0)
                    .ok_or_else(|| {
                        ProbeError::permanent("probed volume size does not fit segment")
                    })?;
                let max_in_vol = vol_rem.div_ceil(part);
                if let Ok(split) = usize::try_from(max_in_vol)
                    && split < run.len()
                {
                    if split == 0 || k >= split {
                        return Err(ProbeError {
                            reason: "v1 segment run crosses a volume boundary".to_owned(),
                            provider_error: head_provider_error,
                        });
                    }
                    let rest = run.split_off(split);
                    runs.push_front(rest);
                }
            }
        }

        let (first_index, first) = run[0];
        let last_seg = run.last().map_or(first, |(_, s)| *s);
        let (offset, items, span, tail) = if run.len() == 1 {
            let size = u32::try_from(probed_len)
                .map_err(|_| ProbeError::permanent("article too large"))?;
            // A whole article uses every byte the fetch returned; its recorded end may be
            // the NZB's encoded size, which is larger than the decoded article.
            let tail = if first.whole() {
                0
            } else {
                if first.end >= probed_len {
                    return Err(ProbeError::permanent(
                        "probed article is shorter than recorded slice",
                    ));
                }
                probed_len - first.end - 1
            };
            let mut item = segment(first);
            item.size = size;
            (body_offset, vec![item], probed_len, tail)
        } else {
            if k + 1 == run.len() {
                return Err(ProbeError {
                    reason: "cannot learn volume article size from last segment alone".to_owned(),
                    provider_error: head_provider_error,
                });
            }
            let part = probed_len;
            // v3 keeps every decoded size altmount recorded; only unknown sizes take the
            // probed article's size. v1 sizes are not decoded sizes, so they all take it.
            let sizes: Vec<u64> = run[..run.len() - 1]
                .iter()
                .map(|(_, s)| {
                    if has_store && s.decoded {
                        u64::from(s.size)
                    } else {
                        part
                    }
                })
                .collect();
            if sizes[k] != part {
                return Err(ProbeError::permanent(
                    "probed article does not match its recorded decoded size",
                ));
            }
            let before = |n: usize| {
                sizes[..n]
                    .iter()
                    .try_fold(0u64, |sum, &size| sum.checked_add(size))
                    .ok_or_else(|| ProbeError::permanent("volume span overflow"))
            };
            let run_offset = body_offset
                .checked_sub(before(k)?)
                .ok_or_else(|| ProbeError::permanent("probed volume offset underflow"))?;
            let last_offset = run_offset
                .checked_add(before(sizes.len())?)
                .ok_or_else(|| ProbeError::permanent("volume span overflow"))?;
            if !has_store {
                // Verify the last non-placeholder segment in the run stays in the same
                // volume; never skip an unreadable trailing article to accept an earlier one.
                if let Some(j) = (k + 1..run.len())
                    .rev()
                    .find(|&idx| !run[idx].1.id.starts_with(PLACEHOLDER))
                {
                    if attempts >= MAX_PROBE_ATTEMPTS {
                        return Err(ProbeError {
                            reason:
                                "probe attempt limit reached before verifying end of v1 segment run"
                                    .to_owned(),
                            provider_error: head_provider_error,
                        });
                    }
                    let (_, s) = run[j];
                    let trail =
                        fetch_article_cached(client, &s.id, cache, fetched, provider_errors)
                            .await
                            .map_err(|err| ProbeError {
                                reason: "could not verify end of v1 segment run".to_owned(),
                                provider_error: head_provider_error || err.is_provider,
                            })?;
                    let expected_off = (j as u64)
                        .checked_mul(part)
                        .and_then(|d| run_offset.checked_add(d));
                    if Some(trail.offset) != expected_off
                        || trail.file_size != body_file_size
                        || trail.total != body_total
                    {
                        return Err(ProbeError::permanent(
                            "v1 segment run crosses an unknown volume boundary",
                        ));
                    }
                }
            }
            let last_size = if run.iter().all(|(_, s)| s.decoded) || last_seg.decoded {
                u64::from(last_seg.size)
            } else if last_seg.id.starts_with(PLACEHOLDER) {
                if body_file_size > 0 {
                    body_file_size
                        .checked_sub(last_offset)
                        .filter(|&r| r > 0)
                        .map(|r| r.min(part))
                        .ok_or_else(|| {
                            ProbeError::permanent(
                                "probed trailing placeholder does not fit volume size",
                            )
                        })?
                } else {
                    u64::from(last_seg.size).min(part)
                }
            } else {
                if attempts >= MAX_PROBE_ATTEMPTS {
                    return Err(ProbeError {
                        reason: "probe attempt limit reached before reading trailing segment"
                            .to_owned(),
                        provider_error: head_provider_error,
                    });
                }
                let last_body =
                    fetch_article_cached(client, &last_seg.id, cache, fetched, provider_errors)
                        .await
                        .map_err(|err| ProbeError {
                            reason: err.message,
                            provider_error: head_provider_error || err.is_provider,
                        })?;
                u64::try_from(last_body.data.len())
                    .map_err(|_| ProbeError::permanent("article too large"))?
            };
            // A v3 decoded size is what altmount recorded for that article, so it may be
            // larger than the probed head; only sizes we derived must fit the head's size.
            let known_size = has_store && last_seg.decoded;
            if last_size == 0 || (!known_size && last_size > part) {
                return Err(ProbeError::permanent(
                    "probed trailing article does not fit recorded slice",
                ));
            }
            let tail = if last_seg.whole() {
                0
            } else {
                if last_seg.end >= last_size {
                    return Err(ProbeError::permanent(
                        "probed trailing article does not fit recorded slice",
                    ));
                }
                last_size - last_seg.end - 1
            };
            let mut items: Vec<Segment> = run.iter().map(|(_, s)| segment(s)).collect();
            for (item, &size) in items
                .iter_mut()
                .zip(sizes.iter().chain(std::iter::once(&last_size)))
            {
                item.size =
                    u32::try_from(size).map_err(|_| ProbeError::permanent("article too large"))?;
            }
            let span = last_offset
                .checked_sub(run_offset)
                .and_then(|b| b.checked_add(last_size))
                .ok_or_else(|| ProbeError::permanent("volume span overflow"))?;
            (run_offset, items, span, tail)
        };
        let data_start = offset + first.start;
        let data_end = offset
            .checked_add(span)
            .and_then(|e| e.checked_sub(tail))
            .filter(|&e| e >= data_start)
            .ok_or_else(|| ProbeError::permanent("probed slice bounds overflow"))?;
        total_data = total_data
            .checked_add(data_end - data_start)
            .ok_or_else(|| ProbeError::permanent("file size overflow"))?;

        let run_end = first_index + run.len();
        while missing_cursor < missing.len()
            && usize::try_from(missing[missing_cursor]).is_ok_and(|i| i < first_index)
        {
            missing_cursor += 1;
        }
        let mut run_missing = Vec::new();
        while missing_cursor < missing.len()
            && usize::try_from(missing[missing_cursor]).is_ok_and(|i| i < run_end)
        {
            if let Ok(idx) = usize::try_from(missing[missing_cursor])
                && let Ok(local) = u32::try_from(idx - first_index)
            {
                run_missing.push(local);
            }
            missing_cursor += 1;
        }
        parts.push(FilePart {
            segments: Segments {
                items,
                sizes_trusted: true,
                missing: run_missing,
                corrupt: Vec::new(),
            },
            offset,
            data: ByteRange {
                start: data_start,
                end: data_end,
            },
            split_after: !runs.is_empty(),
            proof: None,
        });
    }
    Ok((parts, total_data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::altmount::proto::{HoleRun, NzbFileEntry, NzbSeg};

    fn dir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("infinidysk-altmount-meta-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".nzbs")).unwrap();
        dir
    }

    fn paths(dir: &Path) -> Paths {
        Paths {
            dir: dir.to_owned(),
            seen_as: PathBuf::from("/config"),
        }
    }

    fn write_store(dir: &Path, sizes: &[i64]) {
        let store = NzbStore {
            files: vec![NzbFileEntry {
                subject: String::new(),
                poster: String::new(),
                date: 0,
                groups: Vec::new(),
                segments: sizes
                    .iter()
                    .enumerate()
                    .map(|(i, &bytes)| NzbSeg {
                        id: format!("s-{i}@test"),
                        number: i32::try_from(i + 1).unwrap(),
                        bytes,
                    })
                    .collect(),
            }],
        };
        let bytes = zstd::bulk::compress(&store.encode_to_vec(), 3).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), bytes).unwrap();
    }

    fn v3(refs: Vec<SegmentRef>, runs: Vec<SegmentRun>, size: i64) -> FileMetadata {
        FileMetadata {
            file_size: size,
            store_ref: "/config/.nzbs/1.nzbz".to_owned(),
            segment_refs: refs,
            segment_runs: runs,
            ..FileMetadata::default()
        }
    }

    fn failed(format: Format, meta: &FileMetadata, dir: &Path) -> &'static str {
        match convert(format, meta, &mut Stores::default(), &paths(dir)) {
            Outcome::Failed(reason) => reason,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unreadable_metadata_fails_alone() {
        let dir = dir();
        for (name, bytes) in [
            ("a.meta", b"\xff\xff\xff".as_slice()),
            ("b.meta", b"\0AM3\x01\xff\xff".as_slice()),
        ] {
            std::fs::write(dir.join(name), bytes).unwrap();
            assert_eq!(read(&dir.join(name)).unwrap_err(), "unreadable metadata");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_store_outside_the_folder_or_missing_fails() {
        let dir = dir();
        let mut meta = v3(
            Vec::new(),
            vec![SegmentRun {
                base_store_index: 0,
                count: 1,
                decoded_bytes: 10,
            }],
            10,
        );
        assert_eq!(
            failed(Format::V3, &meta, &dir),
            "its shared store is missing or unreadable"
        );
        meta.store_ref = "/elsewhere/1.nzbz".to_owned();
        assert_eq!(
            failed(Format::V3, &meta, &dir),
            "its shared store is outside the altmount folder"
        );
        meta.store_ref = "/config/../1.nzbz".to_owned();
        assert_eq!(
            failed(Format::V3, &meta, &dir),
            "its shared store is outside the altmount folder"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_store_folder_is_retryable() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = dir();
        write_store(&dir, &[10]);
        let meta = v3(
            Vec::new(),
            vec![SegmentRun {
                base_store_index: 0,
                count: 1,
                decoded_bytes: 10,
            }],
            10,
        );
        let nzbs = dir.join(".nzbs");
        std::fs::set_permissions(&nzbs, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root ignores folder permissions; the check only holds for other users.
        let root = std::fs::read_dir(&nzbs).is_ok();
        let outcome = convert(Format::V3, &meta, &mut Stores::default(), &paths(&dir));
        std::fs::set_permissions(&nzbs, std::fs::Permissions::from_mode(0o755)).unwrap();
        if root {
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        assert!(matches!(outcome, Outcome::Unavailable(_)), "{outcome:?}");
        assert!(matches!(
            convert(Format::V3, &meta, &mut Stores::default(), &paths(&dir)),
            Outcome::File(_)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_store_that_decodes_past_the_limit_is_refused() {
        let bomb = zstd::bulk::compress(&vec![0; 1 << 20], 19).unwrap();
        assert!(bomb.len() < 1 << 10);
        assert!(decompress(&bomb, 1 << 19).is_none());
        assert_eq!(decompress(&bomb, 1 << 20).unwrap().len(), 1 << 20);
        assert!(decompress(b"not zstd", 1 << 20).is_none());
    }

    #[test]
    fn indices_outside_the_store_fail_without_looping() {
        let dir = dir();
        write_store(&dir, &[100, 100]);
        let run = |base, count| SegmentRun {
            base_store_index: base,
            count,
            decoded_bytes: 10,
        };
        for runs in [
            vec![run(0, i64::MAX)],
            vec![run(i64::MAX, 2)],
            vec![run(1, 2)],
            vec![run(0, -1)],
        ] {
            assert_eq!(
                failed(Format::V3, &v3(Vec::new(), runs, 20), &dir),
                "a segment points outside its shared store"
            );
        }
        let r = SegmentRef {
            store_index: 2,
            start_offset: 0,
            end_offset: 9,
            decoded_bytes: 10,
        };
        assert_eq!(
            failed(Format::V3, &v3(vec![r], Vec::new(), 10), &dir),
            "a segment points outside its shared store"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bad_ranges_holes_and_sizes_fail() {
        const RANGE: &str = "a segment size or range is out of bounds";
        let dir = dir();
        let seg = |size, start, end| SegmentData {
            segment_size: size,
            start_offset: start,
            end_offset: end,
            id: "a@test".to_owned(),
        };
        let v1 = |segments: Vec<SegmentData>, size| FileMetadata {
            file_size: size,
            segment_data: segments,
            ..FileMetadata::default()
        };
        assert_eq!(failed(Format::V1, &v1(vec![seg(-1, 0, 0)], 1), &dir), RANGE);
        assert_eq!(
            failed(Format::V1, &v1(vec![seg(10, 0, 10)], 10), &dir),
            RANGE
        );
        assert_eq!(
            failed(Format::V1, &v1(vec![seg(10, 5, 4)], 10), &dir),
            RANGE
        );
        assert_eq!(
            failed(Format::V1, &v1(Vec::new(), 0), &dir),
            "the file has no segments"
        );
        let mut holed = v1(vec![seg(10, 0, 9)], 10);
        holed.known_holes = vec![HoleRun {
            start_segment: 0,
            count: 2,
        }];
        assert_eq!(
            failed(Format::V1, &holed, &dir),
            "a recorded hole lies outside the file's segments"
        );
        holed.known_holes = vec![HoleRun {
            start_segment: i64::MAX,
            count: 2,
        }];
        assert_eq!(
            failed(Format::V1, &holed, &dir),
            "a recorded hole lies outside the file's segments"
        );
        // A cut segment whose ranges miss the file size.
        assert_eq!(
            failed(Format::V1, &v1(vec![seg(10, 2, 9)], 10), &dir),
            "the segment ranges do not add up to the file size"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mixed_refs_and_runs_merge_by_store_index() {
        let dir = dir();
        write_store(&dir, &[200, 200, 200, 200]);
        // Runs for whole segments 0..2, a cut ref for segment 2 written first.
        let meta = v3(
            vec![SegmentRef {
                store_index: 2,
                start_offset: 0,
                end_offset: 49,
                decoded_bytes: 100,
            }],
            vec![SegmentRun {
                base_store_index: 0,
                count: 2,
                decoded_bytes: 100,
            }],
            250,
        );
        let Outcome::File(FileMeta::Multipart(file)) =
            convert(Format::V3, &meta, &mut Stores::default(), &paths(&dir))
        else {
            panic!()
        };
        let ids: Vec<_> = file.parts[0]
            .segments
            .items
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(ids, ["s-0@test", "s-1@test", "s-2@test"]);
        assert_eq!(file.parts[0].data, ByteRange { start: 0, end: 250 });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hostile_min_size_run_expansion_and_overlapping_holes_fail_safely() {
        let dir = dir();
        write_store(&dir, &[i64::MIN, 100]);
        // Store bytes = i64::MIN with decoded_bytes = 0 must not panic on size - 1.
        let min_store = v3(
            Vec::new(),
            vec![SegmentRun {
                base_store_index: 0,
                count: 1,
                decoded_bytes: 0,
            }],
            100,
        );
        assert_eq!(
            failed(Format::V3, &min_store, &dir),
            "a segment size or range is out of bounds"
        );
        // decoded_bytes = i64::MIN on a valid store entry must not panic either.
        let min_decoded = v3(
            Vec::new(),
            vec![SegmentRun {
                base_store_index: 1,
                count: 1,
                decoded_bytes: i64::MIN,
            }],
            100,
        );
        assert_eq!(
            failed(Format::V3, &min_decoded, &dir),
            "a segment size or range is out of bounds"
        );
        // Combined run expansion past MAX_SEGMENTS fails before allocating.
        let runs = vec![
            SegmentRun {
                base_store_index: 1,
                count: 1,
                decoded_bytes: 100,
            };
            MAX_SEGMENTS + 1
        ];
        assert_eq!(
            failed(Format::V3, &v3(Vec::new(), runs, 100), &dir),
            "the file has too many segments"
        );
        // Overlapping and duplicate holes merge cleanly without quadratic expansion.
        let holed = FileMetadata {
            file_size: 40,
            segment_data: (0..4)
                .map(|i| SegmentData {
                    segment_size: 10,
                    start_offset: 0,
                    end_offset: 9,
                    id: format!("s-{i}@test"),
                })
                .collect(),
            known_holes: vec![
                HoleRun {
                    start_segment: 1,
                    count: 2,
                },
                HoleRun {
                    start_segment: 0,
                    count: 3,
                },
                HoleRun {
                    start_segment: 1,
                    count: 2,
                },
            ],
            ..FileMetadata::default()
        };
        let Outcome::File(FileMeta::Nzb(file)) =
            convert(Format::V1, &holed, &mut Stores::default(), &paths(&dir))
        else {
            panic!()
        };
        assert_eq!(file.segments.missing, [0, 1, 2]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn proto_object_budget_and_expanded_id_bytes_are_bounded() {
        // Repeated empty SegmentData (tag 9, length 0) past MAX_PROTO_FIELDS fails before decode.
        let mut wire = Vec::with_capacity((MAX_PROTO_FIELDS + 1) * 2);
        for _ in 0..=MAX_PROTO_FIELDS {
            wire.extend_from_slice(&[0x4a, 0x00]);
        }
        assert_eq!(
            check_proto_budget(&wire, &[]),
            Err("the file has too many segments")
        );

        // One 1 MiB ID referenced 65 times exceeds MAX_ID_BYTES (64 MiB) before cloning.
        let dir = dir();
        let store = NzbStore {
            files: vec![NzbFileEntry {
                segments: vec![NzbSeg {
                    id: "x".repeat(1 << 20),
                    number: 1,
                    bytes: 100,
                }],
                ..NzbFileEntry::default()
            }],
        };
        let raw = store.encode_to_vec();
        let compressed = zstd::bulk::compress(&raw, 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed).unwrap();
        let refs = vec![
            SegmentRef {
                store_index: 0,
                start_offset: 0,
                end_offset: 9,
                decoded_bytes: 10,
            };
            65
        ];
        assert_eq!(
            failed(Format::V3, &v3(refs, Vec::new(), 650), &dir),
            "the file has too many segments"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn loopback_client(server: &infinidysk_testkit::LoopbackServer) -> Client {
        use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use std::time::Duration;
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Downloads::new(32)).unwrap();
        Client::new([Provider {
            pool,
            key: String::new(),
            name: "loopback".to_owned(),
            priority: 0,
            backbone: None,
        }])
    }

    #[tokio::test]
    async fn probe_v1_splits_cross_volume_full_article_seam_and_rejects_hidden_boundary() {
        use infinidysk_testkit::{Corpus, LoopbackServer, post};
        const ART: usize = 4096;
        const ART_I64: i64 = 4096;
        let vol1 = Corpus::generate(10, 3, ART).data[..3 * ART].to_vec();
        let vol2 = Corpus::generate(11, 4, ART).data[..4 * ART].to_vec();
        let server = LoopbackServer::start(
            [
                post("v1a", "a.r00", &vol1, ART),
                post("v1b", "a.r01", &vol2, ART),
            ]
            .concat(),
        )
        .await
        .unwrap();
        let client = loopback_client(&server);
        let dir = dir();

        // v1 member spans vol1[37..] + vol2[..vol2.len() - 3]: both articles at the seam
        // are full-size (end + 1 == size and start == 0).
        let seg = |id: &str, start: i64, end: i64| SegmentData {
            id: id.to_owned(),
            segment_size: ART_I64,
            start_offset: start,
            end_offset: end,
        };
        let cross = FileMetadata {
            file_size: 3 * ART_I64 - 37 + 4 * ART_I64 - 3,
            segment_data: vec![
                seg("v1a-0@loopback", 37, ART_I64 - 1),
                seg("v1a-1@loopback", 0, ART_I64 - 1),
                seg("v1a-2@loopback", 0, ART_I64 - 1),
                seg("v1b-0@loopback", 0, ART_I64 - 1),
                seg("v1b-1@loopback", 0, ART_I64 - 1),
                seg("v1b-2@loopback", 0, ART_I64 - 1),
                seg("v1b-3@loopback", 0, ART_I64 - 4),
            ],
            ..FileMetadata::default()
        };
        let (mut fetched, mut pe) = (0, 0);
        let meta = probe_convert(
            Format::V1,
            &cross,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap();
        let FileMeta::Multipart(mp) = meta else {
            panic!("expected multipart");
        };
        assert_eq!(mp.parts.len(), 2, "must split at the volume boundary");
        assert_eq!(mp.parts[0].offset, 0);
        assert_eq!(mp.parts[0].segments.items.len(), 3);
        assert_eq!(mp.parts[1].offset, 0);
        assert_eq!(mp.parts[1].segments.items.len(), 4);

        // Hidden boundary before vol1 ends (only 2 of vol1's 3 articles, then 2 of vol2):
        // trailing verification catches the mismatched offset/volume and refuses the import.
        let hidden = FileMetadata {
            file_size: 2 * ART_I64 - 37 + 2 * ART_I64 - 3,
            segment_data: vec![
                seg("v1a-0@loopback", 37, ART_I64 - 1),
                seg("v1a-1@loopback", 0, ART_I64 - 1),
                seg("v1b-0@loopback", 0, ART_I64 - 1),
                seg("v1b-1@loopback", 0, ART_I64 - 4),
            ],
            ..FileMetadata::default()
        };
        let err = probe_convert(
            Format::V1,
            &hidden,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap_err();
        assert!(!err.provider_error);
        assert!(err.reason.contains("volume boundary"), "{}", err.reason);

        // Unreadable trailing article (A0, A1, missing B0) must not fall back to A1 and
        // accept an unverified trailing segment as trusted.
        let unverified_tail = FileMetadata {
            file_size: 3 * ART_I64 - 37,
            segment_data: vec![
                seg("v1a-0@loopback", 37, ART_I64 - 1),
                seg("v1a-1@loopback", 0, ART_I64 - 1),
                seg("missing-b0@loopback", 0, ART_I64 - 1),
            ],
            ..FileMetadata::default()
        };
        let err = probe_convert(
            Format::V1,
            &unverified_tail,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap_err();
        assert!(!err.provider_error);
        assert!(err.reason.contains("verify end"), "{}", err.reason);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn probe_v3_whole_undecoded_singleton_uses_the_fetched_length() {
        use infinidysk_testkit::{Corpus, LoopbackServer, post};
        const ART: usize = 4096;
        let vol_a = Corpus::generate(14, 2, ART).data;
        let vol_b = Corpus::generate(15, 2, ART).data;
        let mut posts = post("va", "a.r00", &vol_a, ART);
        posts.extend(post("vb", "a.r01", &vol_b, ART));
        let server = LoopbackServer::start(posts).await.unwrap();
        let client = loopback_client(&server);
        let dir = dir();
        let entry = |prefix: &str| NzbFileEntry {
            segments: (0..2)
                .map(|i| NzbSeg {
                    id: format!("{prefix}-{i}@loopback"),
                    number: i + 1,
                    bytes: 4200,
                })
                .collect(),
            ..NzbFileEntry::default()
        };
        let store = NzbStore {
            files: vec![entry("va"), entry("vb")],
        };
        let compressed = zstd::bulk::compress(&store.encode_to_vec(), 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed).unwrap();
        // The member is the whole last article of one volume, then 100 bytes of the next.
        let meta_in = v3(
            vec![
                SegmentRef {
                    store_index: 1,
                    start_offset: 0,
                    end_offset: 4199,
                    decoded_bytes: 0,
                },
                SegmentRef {
                    store_index: 2,
                    start_offset: 0,
                    end_offset: 99,
                    decoded_bytes: 0,
                },
            ],
            Vec::new(),
            4096 + 100,
        );
        let (mut fetched, mut pe) = (0, 0);
        let meta = probe_convert(
            Format::V3,
            &meta_in,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap();
        let FileMeta::Multipart(mp) = meta else {
            panic!("expected multipart");
        };
        assert_eq!(mp.parts.len(), 2);
        assert_eq!(mp.parts[0].data.start, 4096);
        assert_eq!(mp.parts[0].data.end, 8192);
        assert_eq!(mp.parts[0].segments.items[0].size, 4096);
        assert_eq!((mp.parts[1].data.start, mp.parts[1].data.end), (0, 100));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn probe_v3_keeps_recorded_nonuniform_decoded_sizes() {
        use infinidysk_testkit::{Corpus, LoopbackServer, post};
        const ART: usize = 4096;
        let vol = Corpus::generate(16, 5, ART).data;
        let server = LoopbackServer::start(post("nu", "a.r00", &vol, ART))
            .await
            .unwrap();
        let client = loopback_client(&server);
        let dir = dir();
        let store = NzbStore {
            files: vec![NzbFileEntry {
                segments: (0..5)
                    .map(|i| NzbSeg {
                        id: format!("nu-{i}@loopback"),
                        number: i + 1,
                        bytes: 6000,
                    })
                    .collect(),
                ..NzbFileEntry::default()
            }],
        };
        let compressed = zstd::bulk::compress(&store.encode_to_vec(), 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed).unwrap();
        let decoded = [4096i64, 3072, 5120, 4096];
        let meta_in = v3(
            decoded
                .iter()
                .enumerate()
                .map(|(i, &d)| SegmentRef {
                    store_index: i64::try_from(i).unwrap(),
                    start_offset: 0,
                    end_offset: d - 1,
                    decoded_bytes: d,
                })
                .collect(),
            Vec::new(),
            decoded.iter().sum(),
        );
        let (mut fetched, mut pe) = (0, 0);
        let meta = probe_convert(
            Format::V3,
            &meta_in,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap();
        let FileMeta::Multipart(mp) = meta else {
            panic!("expected multipart");
        };
        let sizes: Vec<u32> = mp.parts[0].segments.items.iter().map(|s| s.size).collect();
        assert_eq!(sizes, [4096, 3072, 5120, 4096]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn probe_v3_keeps_a_recorded_trailing_size_larger_than_the_head() {
        use infinidysk_testkit::{Corpus, LoopbackServer, placed};
        // The member takes the first two articles of a three-article entry. The probed
        // head is smaller than the recorded decoded size of the trailing article.
        let decoded = [3072i64, 4096];
        let vol = Corpus::generate(17, 9, 1024).data;
        let server = LoopbackServer::start([
            placed("lt-0@loopback", 1, 3, vol.len(), 0, &vol[..3072]),
            placed("lt-1@loopback", 2, 3, vol.len(), 3072, &vol[3072..7168]),
        ])
        .await
        .unwrap();
        let client = loopback_client(&server);
        let dir = dir();
        let store = NzbStore {
            files: vec![NzbFileEntry {
                segments: (0..3)
                    .map(|i| NzbSeg {
                        id: format!("lt-{i}@loopback"),
                        number: i + 1,
                        bytes: 6000,
                    })
                    .collect(),
                ..NzbFileEntry::default()
            }],
        };
        let compressed = zstd::bulk::compress(&store.encode_to_vec(), 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed).unwrap();
        let meta_in = v3(
            decoded
                .iter()
                .enumerate()
                .map(|(i, &d)| SegmentRef {
                    store_index: i64::try_from(i).unwrap(),
                    start_offset: 0,
                    end_offset: d - 1,
                    decoded_bytes: d,
                })
                .collect(),
            Vec::new(),
            decoded.iter().sum(),
        );
        let (mut fetched, mut pe) = (0, 0);
        let meta = probe_convert(
            Format::V3,
            &meta_in,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap();
        let FileMeta::Multipart(mp) = meta else {
            panic!("expected multipart");
        };
        let sizes: Vec<u32> = mp.parts[0].segments.items.iter().map(|s| s.size).collect();
        assert_eq!(sizes, [3072, 4096]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn probe_v3_skips_trailing_placeholder_and_respects_probe_cap() {
        use infinidysk_testkit::{Corpus, LoopbackServer, post};
        const ART: usize = 4096;
        const ART_I64: i64 = 4096;
        const ART_U32: u32 = 4096;
        let vol = Corpus::generate(12, 3, ART).data[..3 * ART - 25].to_vec();
        let server = LoopbackServer::start(post("ph", "a.r00", &vol, ART))
            .await
            .unwrap();
        let client = loopback_client(&server);
        let dir = dir();

        // Store has 3 segments where segment 2 is an altmount-gap placeholder and
        // decoded_bytes is 0 (undecoded).
        let store = NzbStore {
            files: vec![NzbFileEntry {
                segments: vec![
                    NzbSeg {
                        id: "ph-0@loopback".to_owned(),
                        number: 1,
                        bytes: 4200,
                    },
                    NzbSeg {
                        id: "ph-1@loopback".to_owned(),
                        number: 2,
                        bytes: 4200,
                    },
                    NzbSeg {
                        id: "altmount-gap-3-salt".to_owned(),
                        number: 3,
                        bytes: 4200,
                    },
                ],
                ..NzbFileEntry::default()
            }],
        };
        let compressed = zstd::bulk::compress(&store.encode_to_vec(), 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed).unwrap();
        let meta_in = v3(
            vec![
                SegmentRef {
                    store_index: 0,
                    start_offset: 20,
                    end_offset: 4199,
                    decoded_bytes: 0,
                },
                SegmentRef {
                    store_index: 1,
                    start_offset: 0,
                    end_offset: 4199,
                    decoded_bytes: 0,
                },
                SegmentRef {
                    store_index: 2,
                    start_offset: 0,
                    end_offset: 4199,
                    decoded_bytes: 0,
                },
            ],
            Vec::new(),
            3 * ART_I64 - 25 - 20,
        );
        let (mut fetched, mut pe) = (0, 0);
        let meta = probe_convert(
            Format::V3,
            &meta_in,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap();
        assert_eq!(fetched, 1, "must not fetch placeholder trailing segment");
        assert!(
            !server.body_counts().contains_key("altmount-gap-3-salt"),
            "placeholder must never be fetched"
        );
        let FileMeta::Multipart(mp) = meta else {
            panic!("expected multipart");
        };
        assert_eq!(mp.parts[0].segments.missing, [2]);
        assert_eq!(mp.parts[0].segments.items[2].size, ART_U32 - 25);

        // A 6-article undecoded v3 run where the first 4 segments miss, the 5th returns
        // a usable head article, and the 6th is a readable non-placeholder tail must stop
        // at 5 attempts and never fetch the 6th article.
        let vol6 = Corpus::generate(13, 6, ART).data[..6 * ART - 17].to_vec();
        let all_posts = post("cap", "b.r00", &vol6, ART);
        let server6 = LoopbackServer::start(vec![all_posts[4].clone(), all_posts[5].clone()])
            .await
            .unwrap();
        let client6 = loopback_client(&server6);
        let store6 = NzbStore {
            files: vec![NzbFileEntry {
                segments: (0..6)
                    .map(|i| NzbSeg {
                        id: format!("cap-{i}@loopback"),
                        number: i + 1,
                        bytes: 4200,
                    })
                    .collect(),
                ..NzbFileEntry::default()
            }],
        };
        let compressed6 = zstd::bulk::compress(&store6.encode_to_vec(), 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed6).unwrap();
        let meta6 = v3(
            (0..6)
                .map(|i| SegmentRef {
                    store_index: i,
                    start_offset: if i == 0 { 15 } else { 0 },
                    end_offset: 4199,
                    decoded_bytes: 0,
                })
                .collect(),
            Vec::new(),
            6 * ART_I64 - 17 - 15,
        );
        let (mut fetched6, mut pe6) = (0, 0);
        let err = probe_convert(
            Format::V3,
            &meta6,
            &mut Stores::default(),
            &paths(&dir),
            &client6,
            &mut fetched6,
            &mut pe6,
        )
        .await
        .unwrap_err();
        assert!(!err.provider_error);
        assert!(err.reason.contains("attempt limit"), "{}", err.reason);
        assert_eq!(fetched6, 5);
        assert_eq!(server6.body_commands(), 5);
        assert!(
            !server6.body_counts().contains_key("cap-5@loopback"),
            "{:?}",
            server6.body_counts()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shared_outer_source_supports_many_extents_within_output_budget() {
        const OUTER_SEGS: usize = 10_000;
        const EXTENTS: usize = 101;
        const ART: i64 = 4096;

        let dir = dir();
        let store = NzbStore {
            files: vec![NzbFileEntry {
                segments: (0..OUTER_SEGS)
                    .map(|i| NzbSeg {
                        id: format!("iso-{i}@test"),
                        number: i32::try_from(i + 1).unwrap(),
                        bytes: 4200,
                    })
                    .collect(),
                ..NzbFileEntry::default()
            }],
        };
        let compressed = zstd::bulk::compress(&store.encode_to_vec(), 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed).unwrap();

        let shared = NestedSegmentSource {
            segment_refs: (0..OUTER_SEGS)
                .map(|i| SegmentRef {
                    store_index: i64::try_from(i).unwrap(),
                    start_offset: 0,
                    end_offset: ART - 1,
                    decoded_bytes: ART,
                })
                .collect(),
            aes_key: (0u8..16).collect(),
            aes_iv: (16u8..32).collect(),
            inner_volume_size: i64::try_from(OUTER_SEGS).unwrap() * ART,
            ..NestedSegmentSource::default()
        };

        // 101 extents over a 10,000-segment shared outer source would be 1,010,000 segments
        // (> MAX_SEGMENTS) if expanded per extent before slicing, but only 101 output segments
        // once shared outer sources are resolved once.
        let extents: Vec<NestedSegmentSource> = (0..EXTENTS)
            .map(|i| NestedSegmentSource {
                shared_outer_source_index: 1,
                inner_offset: i64::try_from(i).unwrap() * 2 * ART + 32,
                inner_length: 1024,
                ..NestedSegmentSource::default()
            })
            .collect();
        let meta_in = FileMetadata {
            file_size: i64::try_from(EXTENTS).unwrap() * 1024,
            store_ref: "/config/.nzbs/1.nzbz".to_owned(),
            nested_sources: extents,
            shared_outer_sources: vec![shared.clone()],
            ..FileMetadata::default()
        };
        let outcome = convert(Format::V3, &meta_in, &mut Stores::default(), &paths(&dir));
        assert!(
            matches!(outcome, Outcome::Probe),
            "101 non-overlapping extents over 10,000 shared segments must pass budget, got {outcome:?}"
        );

        // Conversely, 101 extents that each claim all 10,000 segments still exceed the output
        // MAX_SEGMENTS budget and fail fast without probing.
        let full_len = i64::try_from(OUTER_SEGS).unwrap() * ART;
        let hostile_extents: Vec<NestedSegmentSource> = (0..EXTENTS)
            .map(|_| NestedSegmentSource {
                shared_outer_source_index: 1,
                inner_offset: 0,
                inner_length: full_len,
                ..NestedSegmentSource::default()
            })
            .collect();
        let hostile = FileMetadata {
            file_size: i64::try_from(EXTENTS).unwrap() * full_len,
            store_ref: "/config/.nzbs/1.nzbz".to_owned(),
            nested_sources: hostile_extents,
            shared_outer_sources: vec![shared],
            ..FileMetadata::default()
        };
        assert_eq!(
            failed(Format::V3, &hostile, &dir),
            "the file has too many segments"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn nonuniform_outer_volume_nested_slice_probes_real_offset() {
        use infinidysk_testkit::{Corpus, LoopbackServer, placed};

        // Volume article sizes [4096, 2048, 4096]: article 1 sits at byte offset 4096, not
        // 1 * 2048 = 2048. A slice inside article 1 must keep the outer volume's nonuniform
        // classification and probe the real yEnc offset.
        let decoded = [4096usize, 2048, 4096];
        let total: usize = decoded.iter().sum();
        let vol = Corpus::generate(19, 4, 4096).data[..total].to_vec();
        let server = LoopbackServer::start(vec![
            placed("nu-0@loopback", 1, 3, total, 0, &vol[0..4096]),
            placed("nu-1@loopback", 2, 3, total, 4096, &vol[4096..6144]),
            placed("nu-2@loopback", 3, 3, total, 6144, &vol[6144..10240]),
        ])
        .await
        .unwrap();
        let client = loopback_client(&server);
        let dir = dir();

        let store = NzbStore {
            files: vec![NzbFileEntry {
                segments: (0..3)
                    .map(|i| NzbSeg {
                        id: format!("nu-{i}@loopback"),
                        number: i + 1,
                        bytes: 6000,
                    })
                    .collect(),
                ..NzbFileEntry::default()
            }],
        };
        let compressed = zstd::bulk::compress(&store.encode_to_vec(), 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed).unwrap();

        let outer_refs: Vec<SegmentRef> = decoded
            .iter()
            .enumerate()
            .map(|(i, &d)| SegmentRef {
                store_index: i64::try_from(i).unwrap(),
                start_offset: 0,
                end_offset: i64::try_from(d - 1).unwrap(),
                decoded_bytes: i64::try_from(d).unwrap(),
            })
            .collect();

        // 1. Plain nested slice landing solely inside article 1 ([4096..5096)).
        let plain_meta = FileMetadata {
            file_size: 1000,
            store_ref: "/config/.nzbs/1.nzbz".to_owned(),
            nested_sources: vec![NestedSegmentSource {
                segment_refs: outer_refs.clone(),
                inner_offset: 4096,
                inner_length: 1000,
                inner_volume_size: i64::try_from(total).unwrap(),
                ..NestedSegmentSource::default()
            }],
            ..FileMetadata::default()
        };
        assert!(
            matches!(
                convert(
                    Format::V3,
                    &plain_meta,
                    &mut Stores::default(),
                    &paths(&dir)
                ),
                Outcome::Probe
            ),
            "plain slice from nonuniform outer volume must require probing"
        );
        let (mut fetched, mut pe) = (0, 0);
        let FileMeta::Multipart(mp) = probe_convert(
            Format::V3,
            &plain_meta,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap() else {
            panic!("expected multipart");
        };
        assert_eq!(mp.parts.len(), 1);
        assert_eq!(mp.parts[0].offset, 4096);
        assert_eq!(
            mp.parts[0].data,
            ByteRange {
                start: 4096,
                end: 5096
            }
        );

        // 2. AES nested slice landing solely inside article 1 ([4096..5096)): IV comes from
        // article 0 [4080..4096) and the slice itself must still probe article 1's offset 4096
        // instead of miscomputing 1 * 2048 = 2048 in build_v3_parts.
        let key_material = Corpus::generate(20, 1, 64).data;
        let aes_meta = FileMetadata {
            file_size: 1000,
            store_ref: "/config/.nzbs/1.nzbz".to_owned(),
            nested_sources: vec![NestedSegmentSource {
                shared_outer_source_index: 1,
                inner_offset: 4096,
                inner_length: 1000,
                ..NestedSegmentSource::default()
            }],
            shared_outer_sources: vec![NestedSegmentSource {
                segment_refs: outer_refs,
                aes_key: key_material[..16].to_vec(),
                aes_iv: key_material[16..32].to_vec(),
                inner_volume_size: i64::try_from(total).unwrap(),
                ..NestedSegmentSource::default()
            }],
            ..FileMetadata::default()
        };
        assert!(
            matches!(
                convert(Format::V3, &aes_meta, &mut Stores::default(), &paths(&dir)),
                Outcome::Probe
            ),
            "AES slice from nonuniform outer volume must require probing"
        );
        let (mut fetched_aes, mut pe_aes) = (0, 0);
        let FileMeta::Sliced(sliced) = probe_convert(
            Format::V3,
            &aes_meta,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched_aes,
            &mut pe_aes,
        )
        .await
        .unwrap() else {
            panic!("expected sliced");
        };
        assert_eq!(sliced.slices.len(), 1);
        assert_eq!(sliced.slices[0].parts.len(), 1);
        assert_eq!(sliced.slices[0].parts[0].offset, 4096);
        assert_eq!(
            sliced.slices[0].parts[0].data,
            ByteRange {
                start: 4096,
                end: 5104
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn probe_v1_plain_nested_preserves_source_boundaries() {
        use infinidysk_testkit::{Corpus, LoopbackServer, placed};

        // Two distinct v1 plain nested sources each pick one whole 4096-byte article at
        // offset 0 of a different 3-article volume. Probing must keep each source separate
        // rather than merging both into one run and failing trailing offset verification.
        let vol_a = Corpus::generate(21, 3, 4096).data[..3 * 4096].to_vec();
        let vol_b = Corpus::generate(22, 3, 4096).data[..3 * 4096].to_vec();
        let server = LoopbackServer::start(vec![
            placed("v1a-0@loopback", 1, 3, vol_a.len(), 0, &vol_a[..4096]),
            placed("v1b-0@loopback", 1, 3, vol_b.len(), 0, &vol_b[..4096]),
        ])
        .await
        .unwrap();
        let client = loopback_client(&server);
        let dir = dir();

        let meta_in = FileMetadata {
            file_size: 8192,
            nested_sources: vec![
                NestedSegmentSource {
                    segments: vec![SegmentData {
                        id: "v1a-0@loopback".to_owned(),
                        segment_size: 4096,
                        start_offset: 0,
                        end_offset: 4095,
                    }],
                    inner_offset: 0,
                    inner_length: 4096,
                    inner_volume_size: 4096,
                    ..NestedSegmentSource::default()
                },
                NestedSegmentSource {
                    segments: vec![SegmentData {
                        id: "v1b-0@loopback".to_owned(),
                        segment_size: 4096,
                        start_offset: 0,
                        end_offset: 4095,
                    }],
                    inner_offset: 0,
                    inner_length: 4096,
                    inner_volume_size: 4096,
                    ..NestedSegmentSource::default()
                },
            ],
            ..FileMetadata::default()
        };
        let (mut fetched, mut pe) = (0, 0);
        let FileMeta::Multipart(mp) = probe_convert(
            Format::V1,
            &meta_in,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap() else {
            panic!("expected multipart");
        };
        assert_eq!(mp.parts.len(), 2);
        assert_eq!(mp.parts[0].offset, 0);
        assert!(mp.parts[0].split_after);
        assert_eq!(mp.parts[1].offset, 0);
        assert!(!mp.parts[1].split_after);
        assert_eq!(mp.parts[0].segments.items[0].id, "v1a-0@loopback");
        assert_eq!(mp.parts[1].segments.items[0].id, "v1b-0@loopback");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn v3_repeated_nested_segment_refs_deduplicate_on_read() {
        const OUTER_SEGS: usize = 10_000;
        const EXTENTS: usize = 101;
        const ART: i64 = 4096;

        let dir = dir();
        let store = NzbStore {
            files: vec![NzbFileEntry {
                segments: (0..OUTER_SEGS)
                    .map(|i| NzbSeg {
                        id: format!("rep-{i}@test"),
                        number: i32::try_from(i + 1).unwrap(),
                        bytes: 4200,
                    })
                    .collect(),
                ..NzbFileEntry::default()
            }],
        };
        let compressed = zstd::bulk::compress(&store.encode_to_vec(), 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed).unwrap();

        // Build the exact on-disk v3 layout altmount's WriteFileMetadataV3 writes:
        // shared_outer_sources dissolved, so every extent repeats all 10,000 segment_refs.
        let refs_proto: Vec<u8> = {
            let ns = NestedSegmentSource {
                segment_refs: (0..OUTER_SEGS)
                    .map(|i| SegmentRef {
                        store_index: i64::try_from(i).unwrap(),
                        start_offset: 0,
                        end_offset: ART - 1,
                        decoded_bytes: ART,
                    })
                    .collect(),
                aes_key: (0u8..16).collect(),
                aes_iv: (16u8..32).collect(),
                inner_volume_size: i64::try_from(OUTER_SEGS).unwrap() * ART,
                ..NestedSegmentSource::default()
            };
            ns.encode_to_vec()
        };
        let mut wire = MAGIC_V3.to_vec();
        let header = FileMetadata {
            file_size: i64::try_from(EXTENTS).unwrap() * 1024,
            store_ref: "/config/.nzbs/1.nzbz".to_owned(),
            ..FileMetadata::default()
        };
        wire.extend_from_slice(&header.encode_to_vec());
        for i in 0..EXTENTS {
            let mut extent_bytes = NestedSegmentSource {
                inner_offset: i64::try_from(i).unwrap() * 2 * ART + 32,
                inner_length: 1024,
                ..NestedSegmentSource::default()
            }
            .encode_to_vec();
            extent_bytes.extend_from_slice(&refs_proto);
            prost::encoding::bytes::encode(15, &extent_bytes, &mut wire);
        }
        let meta_path = dir.join("repeated.meta");
        std::fs::write(&meta_path, &wire).unwrap();

        let (format, meta) = read(&meta_path).expect("repeated v3 refs must deduplicate on read");
        assert_eq!(format, Format::V3);
        assert_eq!(meta.shared_outer_sources.len(), 1);
        assert_eq!(meta.shared_outer_sources[0].segment_refs.len(), OUTER_SEGS);
        assert_eq!(meta.nested_sources.len(), EXTENTS);
        assert!(
            meta.nested_sources
                .iter()
                .all(|ns| ns.shared_outer_source_index == 1 && ns.segment_refs.is_empty())
        );
        let outcome = convert(Format::V3, &meta, &mut Stores::default(), &paths(&dir));
        assert!(
            matches!(outcome, Outcome::Probe),
            "deduplicated repeated v3 extents must reach Probe, got {outcome:?}"
        );

        // Distinct non-identical segment_refs lists must still be capped by MAX_PROTO_FIELDS.
        let mut distinct_wire = MAGIC_V3.to_vec();
        distinct_wire.extend_from_slice(&header.encode_to_vec());
        for i in 0..EXTENTS {
            // Put refs_proto first so the trailing per-extent aes_key overrides the shared
            // key and forces each extent to be a distinct 10,000-ref entry.
            let mut ns_bytes = refs_proto.clone();
            ns_bytes.extend_from_slice(
                &NestedSegmentSource {
                    inner_offset: 0,
                    inner_length: 1024,
                    aes_key: vec![u8::try_from(i).unwrap(); 16],
                    aes_iv: (16u8..32).collect(),
                    ..NestedSegmentSource::default()
                }
                .encode_to_vec(),
            );
            prost::encoding::bytes::encode(15, &ns_bytes, &mut distinct_wire);
        }
        let distinct_path = dir.join("distinct.meta");
        std::fs::write(&distinct_path, &distinct_wire).unwrap();
        assert_eq!(
            read(&distinct_path).unwrap_err(),
            "the file has too many segments"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_shared_index_cannot_reach_a_deduplicated_inline_source() {
        // No shared table on the wire: index 1 is invalid, even though the inline extent
        // after it is appended to the table in slot 1 on read.
        let mut wire = MAGIC_V3.to_vec();
        let header = FileMetadata {
            file_size: 2048,
            store_ref: "/config/.nzbs/1.nzbz".to_owned(),
            ..FileMetadata::default()
        };
        wire.extend_from_slice(&header.encode_to_vec());
        let explicit = NestedSegmentSource {
            shared_outer_source_index: 1,
            inner_length: 1024,
            ..NestedSegmentSource::default()
        };
        let inline = NestedSegmentSource {
            inner_length: 1024,
            segment_refs: vec![SegmentRef {
                store_index: 0,
                start_offset: 0,
                end_offset: 4095,
                decoded_bytes: 4096,
            }],
            ..NestedSegmentSource::default()
        };
        for ns in [explicit, inline] {
            prost::encoding::bytes::encode(15, &ns.encode_to_vec(), &mut wire);
        }
        assert_eq!(
            decode_meta(&wire[MAGIC_V3.len()..]).unwrap_err(),
            "nested source references missing shared outer source"
        );
    }

    #[test]
    fn inline_only_nested_file_does_not_need_an_unused_shared_store() {
        let dir = dir();
        // The store file does not exist; only the unused shared source refers to it.
        let meta = FileMetadata {
            file_size: 1024,
            store_ref: "/config/.nzbs/missing.nzbz".to_owned(),
            shared_outer_sources: vec![NestedSegmentSource {
                segment_refs: vec![SegmentRef {
                    store_index: 0,
                    start_offset: 0,
                    end_offset: 4095,
                    decoded_bytes: 4096,
                }],
                ..NestedSegmentSource::default()
            }],
            nested_sources: vec![NestedSegmentSource {
                segments: vec![SegmentData {
                    segment_size: 4096,
                    start_offset: 0,
                    end_offset: 4095,
                    id: "inline-0@test".to_owned(),
                }],
                inner_length: 1024,
                ..NestedSegmentSource::default()
            }],
            ..FileMetadata::default()
        };
        let outcome = convert(Format::V3, &meta, &mut Stores::default(), &paths(&dir));
        assert!(
            matches!(outcome, Outcome::Probe),
            "an inline-only file must not load the store, got {outcome:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn presliced_plain_nested_extent_starting_mid_volume_probes_real_offset() {
        use infinidysk_testkit::{Corpus, LoopbackServer, placed};

        // Volume has nonuniform article sizes [4096, 2048, 4096] at real offsets [0, 4096, 6144].
        // AltMount pre-slices unencrypted ISO extents so nested_sources[0] contains ONLY article 1
        // (omitting article 0). Without article 0's size, offline offset inference cannot prove
        // offset = 1 * 2048 and must probe article 1 to learn its real offset 4096.
        let decoded = [4096usize, 2048, 4096];
        let total: usize = decoded.iter().sum();
        let vol = Corpus::generate(23, 4, 4096).data[..total].to_vec();
        let server = LoopbackServer::start(vec![
            placed("pre-0@loopback", 1, 3, total, 0, &vol[0..4096]),
            placed("pre-1@loopback", 2, 3, total, 4096, &vol[4096..6144]),
            placed("pre-2@loopback", 3, 3, total, 6144, &vol[6144..10240]),
        ])
        .await
        .unwrap();
        let client = loopback_client(&server);
        let dir = dir();

        let store = NzbStore {
            files: vec![NzbFileEntry {
                segments: (0..3)
                    .map(|i| NzbSeg {
                        id: format!("pre-{i}@loopback"),
                        number: i + 1,
                        bytes: 6000,
                    })
                    .collect(),
                ..NzbFileEntry::default()
            }],
        };
        let compressed = zstd::bulk::compress(&store.encode_to_vec(), 1).unwrap();
        std::fs::write(dir.join(".nzbs/1.nzbz"), compressed).unwrap();

        let presliced_meta = FileMetadata {
            file_size: 1000,
            store_ref: "/config/.nzbs/1.nzbz".to_owned(),
            nested_sources: vec![NestedSegmentSource {
                segment_refs: vec![SegmentRef {
                    store_index: 1,
                    start_offset: 0,
                    end_offset: 999,
                    decoded_bytes: 2048,
                }],
                inner_offset: 0,
                inner_length: 1000,
                inner_volume_size: 1000,
                ..NestedSegmentSource::default()
            }],
            ..FileMetadata::default()
        };
        assert!(
            matches!(
                convert(
                    Format::V3,
                    &presliced_meta,
                    &mut Stores::default(),
                    &paths(&dir)
                ),
                Outcome::Probe
            ),
            "pre-sliced extent omitting preceding articles must require probing"
        );
        let (mut fetched, mut pe) = (0, 0);
        let FileMeta::Multipart(mp) = probe_convert(
            Format::V3,
            &presliced_meta,
            &mut Stores::default(),
            &paths(&dir),
            &client,
            &mut fetched,
            &mut pe,
        )
        .await
        .unwrap() else {
            panic!("expected multipart");
        };
        assert_eq!(fetched, 1);
        assert_eq!(mp.parts.len(), 1);
        assert_eq!(mp.parts[0].offset, 4096);
        assert_eq!(
            mp.parts[0].data,
            ByteRange {
                start: 4096,
                end: 5096
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
