//! altmount `.meta` files: reading both formats and turning one into a [`FileMeta`].
//!
//! v1 is a raw `FileMetadata` with its segments inline. v3 starts with [`MAGIC_V3`] and
//! points at a release's shared zstd [`NzbStore`] through refs and runs. Both list the
//! file's segments in order, each with the inclusive range of its decoded bytes the
//! file uses.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use infinidysk_core::{ByteRange, FileMeta, FilePart, MultipartFile, NzbFile, Segment, Segments};
use infinidysk_nntp::{Body, Client, Workload};
use prost::Message as _;

use super::proto::{
    ENCRYPTION_AES, ENCRYPTION_HEADERS, ENCRYPTION_NONE, ENCRYPTION_RCLONE, FileMetadata, NzbStore,
    SegmentData, SegmentRef, SegmentRun,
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

/// Counts fields in a protobuf wire buffer (and optionally one nested level of a given
/// length-delimited tag) without allocating, rejecting inputs past `MAX_PROTO_FIELDS`.
fn check_proto_budget(mut buf: &[u8], nested_tag: Option<u32>) -> Result<(), &'static str> {
    let mut fields = 0usize;
    let ctx = prost::encoding::DecodeContext::default();
    while !buf.is_empty() {
        let (tag, wire_type) =
            prost::encoding::decode_key(&mut buf).map_err(|_| "unreadable metadata")?;
        fields += 1;
        if fields > MAX_PROTO_FIELDS {
            return Err("the file has too many segments");
        }
        if nested_tag == Some(tag) && wire_type == prost::encoding::WireType::LengthDelimited {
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

/// Why a file is not carried over yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Skip {
    RcloneCrypt,
    HeaderEncryption,
    Aes,
    Nested,
    Clips,
}

impl Skip {
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::RcloneCrypt => "rclone crypt",
            Self::HeaderEncryption => "header encryption",
            Self::Aes => "AES-encrypted archive member (not yet supported)",
            Self::Nested => "archive inside an archive (not yet supported)",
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
        check_proto_budget(&raw, Some(1)).map_err(|_| "the shared store is too large")?;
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

/// Reads a `.meta` file.
pub fn read(path: &Path) -> Result<(Format, FileMetadata), &'static str> {
    const BAD: &str = "unreadable metadata";
    let bytes = read_limited(path, MAX_FILE).map_err(|_| BAD)?;
    let (format, body) = match bytes.strip_prefix(&MAGIC_V3) {
        Some(body) => (Format::V3, body),
        None => (Format::V1, bytes.as_slice()),
    };
    check_proto_budget(body, None)?;
    let meta = FileMetadata::decode(body).map_err(|_| BAD)?;
    Ok((format, meta))
}

/// What `meta` becomes; `stores` and `paths` resolve a v3 store.
pub fn convert(format: Format, meta: &FileMetadata, stores: &mut Stores, paths: &Paths) -> Outcome {
    match meta.encryption {
        ENCRYPTION_NONE => {}
        ENCRYPTION_RCLONE => return Outcome::Skipped(Skip::RcloneCrypt),
        ENCRYPTION_HEADERS => return Outcome::Skipped(Skip::HeaderEncryption),
        ENCRYPTION_AES => return Outcome::Skipped(Skip::Aes),
        _ => return Outcome::Failed("unknown encryption"),
    }
    if !meta.nested_sources.is_empty() {
        return Outcome::Skipped(Skip::Nested);
    }
    if meta.clip_boundaries.len() > 1 {
        return Outcome::Skipped(Skip::Clips);
    }
    let resolved = match format {
        Format::V1 => inline(&meta.segment_data).map(|s| (s, None)),
        Format::V3 => match resolve(meta, stores, paths) {
            Ok((s, flat)) => Ok((s, Some(flat))),
            Err(StoreError::Io(reason)) => return Outcome::Unavailable(reason),
            Err(StoreError::Bad(reason)) => Err(reason),
        },
    };
    match resolved.and_then(|(segs, flat)| layout(meta, &segs, flat.as_deref())) {
        Ok(outcome) => outcome,
        Err(reason) => Outcome::Failed(reason),
    }
}

fn inline(segments: &[SegmentData]) -> Result<Vec<Seg>, &'static str> {
    if segments.len() > MAX_SEGMENTS {
        return Err("the file has too many segments");
    }
    let mut id_bytes = 0usize;
    segments
        .iter()
        .map(|s| {
            id_bytes = id_bytes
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

fn layout(meta: &FileMetadata, segs: &[Seg], flat: Option<&Flat>) -> Result<Outcome, &'static str> {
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
    if whole_entry && segs.iter().all(Seg::whole) {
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
    // An archive member: split where a segment is cut or the volume changes.
    let Some(flat) = flat else {
        if used != size {
            return Err(SIZE);
        }
        // v1 never recorded where a run starts in its volume.
        return Ok(Outcome::Probe);
    };
    if !segs.iter().all(|s| s.decoded) {
        return Ok(Outcome::Probe);
    }
    if used != size {
        return Err(SIZE);
    }
    // altmount posts every article of a release at one size; the last of each volume
    // may be shorter.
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
        return Ok(Outcome::Probe);
    }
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
        let at = first.at.map_or(0, |a| a.1);
        let offset = match part {
            Some(p) => u64::from(at) * u64::from(p),
            None if at == 0 => 0,
            None => return Ok(Outcome::Probe),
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
    Ok(Outcome::File(FileMeta::Multipart(MultipartFile {
        parts,
        crypt: None,
    })))
}

/// Regenerates valid NZB XML from an altmount v3 `.nzbz` store file so PAR2 files and
/// original segment metadata stay available for repair.
pub(super) fn read_store_nzb_xml(path: &Path) -> Result<Vec<u8>, &'static str> {
    const MISSING: &str = "its shared store is missing or unreadable";
    let compressed = read_limited(path, MAX_FILE).map_err(|_| MISSING)?;
    let raw = decompress(&compressed, MAX_STORE).ok_or(MISSING)?;
    check_proto_budget(&raw, Some(1)).map_err(|_| "the shared store is too large")?;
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

/// Resolves a file whose offline conversion returned [`Outcome::Probe`] by reading one
/// article header per segment run to learn its true decoded article size and volume offset.
pub(super) async fn probe_convert(
    format: Format,
    meta: &FileMetadata,
    stores: &mut Stores,
    paths: &Paths,
    client: &Client,
    fetched: &mut u64,
    provider_errors: &mut u64,
) -> Result<FileMeta, ProbeError> {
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
    if whole_entry && segs.iter().all(Seg::whole) {
        return probe_plain(&segs, file_size, missing, client, fetched, provider_errors).await;
    }
    probe_multipart(
        &segs,
        flat.is_some(),
        file_size,
        &missing,
        client,
        fetched,
        provider_errors,
    )
    .await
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
async fn probe_multipart(
    segs: &[Seg],
    has_store: bool,
    file_size: u64,
    missing: &[u32],
    client: &Client,
    fetched: &mut u64,
    provider_errors: &mut u64,
) -> Result<FileMeta, ProbeError> {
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
            match fetch_article(client, &s.id, fetched, provider_errors).await {
                Ok(body) => {
                    probed = Some((k, body));
                    break;
                }
                Err(err) => {
                    head_provider_error |= err.is_provider;
                }
            }
        }
        let Some((k, body)) = probed else {
            return Err(ProbeError {
                reason: "no readable article found to learn volume offset".to_owned(),
                provider_error: head_provider_error,
            });
        };
        let probed_len = u64::try_from(body.data.len())
            .map_err(|_| ProbeError::permanent("article too large"))?;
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
            let run_offset = body
                .offset
                .checked_sub((k as u64).saturating_mul(part))
                .ok_or_else(|| ProbeError::permanent("probed volume offset underflow"))?;
            if body.file_size > 0 {
                let vol_rem = body
                    .file_size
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
                        return Err(ProbeError::permanent(
                            "v1 segment run crosses a volume boundary",
                        ));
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
            (body.offset, vec![item], probed_len, tail)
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
            let run_offset = body
                .offset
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
                    let trail = fetch_article(client, &s.id, fetched, provider_errors)
                        .await
                        .map_err(|err| ProbeError {
                            reason: "could not verify end of v1 segment run".to_owned(),
                            provider_error: head_provider_error || err.is_provider,
                        })?;
                    let expected_off = (j as u64)
                        .checked_mul(part)
                        .and_then(|d| run_offset.checked_add(d));
                    if Some(trail.offset) != expected_off
                        || trail.file_size != body.file_size
                        || trail.total != body.total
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
                if body.file_size > 0 {
                    body.file_size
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
                let last_body = fetch_article(client, &last_seg.id, fetched, provider_errors)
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
    if total_data != file_size {
        return Err(ProbeError::permanent(
            "probed slices do not add up to the file size",
        ));
    }
    Ok(FileMeta::Multipart(MultipartFile { parts, crypt: None }))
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
            check_proto_budget(&wire, None),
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
}
