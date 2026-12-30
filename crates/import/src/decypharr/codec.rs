//! Pure decoder for Decypharr's on-disk NZB `.meta` codec v2 (`0xB1`).
//!
//! Matches `pkg/usenet/nzbcodec.go` in Decypharr `v2.5`–`v2.7.2`:
//! - `[1 byte]` magic `0xB1`
//! - `[uvarint]` len(`zstd(header)`) + `zstd(header)`
//! - `[uvarint]` len(`zstd(segMeta)`) + `zstd(segMeta)`
//! - `[rest]` `zstd(msgIDs)`

use std::io::Read as _;

use infinidysk_core::crypt::{BLOCK, Key};

/// Leading magic byte of codec v2 `.meta` files (`pkg/usenet/nzbcodec.go:codecMagicV2`).
pub const CODEC_MAGIC_V2: u8 = 0xB1;

/// Decypharr v2.4 used windows up to 2^23 bytes. Upgrades retain codec v2 files.
const MAX_ZSTD_WINDOW_LOG: u32 = 23;
const MAX_HEADER_DECODED: usize = 16 << 20;
const MAX_SEGMETA_DECODED: usize = 128 << 20;
const MAX_MSGIDS_DECODED: usize = 128 << 20;
const MAX_FILES: usize = 100_000;
const MAX_GROUPS: usize = 100_000;
pub(super) const MAX_SEGMENTS: usize = 1_000_000;
pub(super) const MAX_MSGID_BYTES: usize = 64 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NzbMeta {
    pub id: String,
    pub name: String,
    pub category: String,
    pub total_size: i64,
    pub date_posted_unix: i64,
    pub added_on_unix: i64,
    pub completed_on_unix: i64,
    pub status: String,
    pub is_bad: bool,
    pub files: Vec<NzbFileMeta>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Encryption {
    Clear,
    Aes256 { key: Key, iv: [u8; BLOCK] },
    Unsupported,
}

impl Encryption {
    fn decode(encrypted: bool, key: &[u8], iv: &[u8]) -> Self {
        // Decypharr may save the archive header key even for clear members.
        if !encrypted {
            return Self::Clear;
        }
        match (key.try_into(), iv.try_into()) {
            (Ok(key), Ok(iv)) => Self::Aes256 {
                key: Key::Aes256(key),
                iv,
            },
            _ => Self::Unsupported,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NzbFileMeta {
    pub name: String,
    pub internal_path: String,
    pub size: i64,
    pub start_offset: i64,
    pub file_type: String,
    pub is_deleted: bool,
    pub is_stored: bool,
    pub segment_size: i64,
    pub encryption: Encryption,
    pub segments: Vec<NzbSegmentMeta>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NzbSegmentMeta {
    pub number: i64,
    pub message_id: String,
    pub bytes: i64,
    pub start_offset: i64,
    pub end_offset: i64,
    pub segment_data_start: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    LegacyProto,
    Corrupt(&'static str),
}

/// Reports whether a raw `.meta` buffer uses codec v2 (`0xB1`).
#[must_use]
pub fn is_codec_v2(data: &[u8]) -> bool {
    data.first() == Some(&CODEC_MAGIC_V2)
}

/// Decodes a full codec v2 `.meta` blob (header + all segment maps).
pub fn decode_v2(data: &[u8]) -> Result<NzbMeta, DecodeError> {
    if data.is_empty() {
        return Err(DecodeError::Corrupt("empty .meta file"));
    }
    if !is_codec_v2(data) {
        return Err(DecodeError::LegacyProto);
    }
    let regions = split_regions(data).map_err(DecodeError::Corrupt)?;
    let header_bytes =
        decompress(regions.header, MAX_HEADER_DECODED).map_err(DecodeError::Corrupt)?;
    let (mut meta, counts) = decode_header(&header_bytes).map_err(DecodeError::Corrupt)?;

    let total: usize = counts
        .iter()
        .try_fold(0usize, |acc, &c| acc.checked_add(c))
        .filter(|&n| n <= MAX_SEGMENTS)
        .ok_or(DecodeError::Corrupt("segment count exceeds limit"))?;

    let seg_meta_bytes =
        decompress(regions.seg_meta, MAX_SEGMETA_DECODED).map_err(DecodeError::Corrupt)?;
    let msg_id_bytes =
        decompress(regions.msg_ids, MAX_MSGIDS_DECODED).map_err(DecodeError::Corrupt)?;
    decode_segments(&mut meta, &counts, total, &seg_meta_bytes, &msg_id_bytes)
        .map_err(DecodeError::Corrupt)?;
    Ok(meta)
}

struct Regions<'a> {
    header: &'a [u8],
    seg_meta: &'a [u8],
    msg_ids: &'a [u8],
}

fn split_regions(data: &[u8]) -> Result<Regions<'_>, &'static str> {
    let mut r = ByteReader::new(&data[1..]);
    let header = r.span()?;
    let seg_meta = r.span()?;
    let msg_ids = r.rest();
    if msg_ids.is_empty() {
        return Err("missing message-id region");
    }
    Ok(Regions {
        header,
        seg_meta,
        msg_ids,
    })
}

fn decompress(compressed: &[u8], limit: usize) -> Result<Vec<u8>, &'static str> {
    let mut dec = zstd::stream::read::Decoder::new(compressed).map_err(|_| "invalid zstd frame")?;
    dec.window_log_max(MAX_ZSTD_WINDOW_LOG)
        .map_err(|_| "invalid zstd decoder window")?;
    let mut out = Vec::new();
    dec.take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| "zstd decompression failed")?;
    if out.len() > limit {
        return Err("decompressed .meta region exceeds limit");
    }
    Ok(out)
}

fn decode_header(buf: &[u8]) -> Result<(NzbMeta, Vec<usize>), &'static str> {
    let mut r = ByteReader::new(buf);
    let id = r.str_copy()?;
    let name = r.str_copy()?;
    r.skip_span()?; // title
    r.skip_span()?; // path
    let total_size = r.varint()?;
    let date_posted_unix = r.varint()?;
    let category = r.str_copy()?;
    skip_strings(&mut r, MAX_GROUPS)?;
    let _downloaded = r.boolean()?;
    let added_on_unix = r.varint()?;
    let _last_activity = r.varint()?;
    let status = r.str_copy()?;
    let _progress = r.f64_bits()?;
    let _percentage = r.f64_bits()?;
    let _size_downloaded = r.varint()?;
    let _eta = r.varint()?;
    let _speed = r.varint()?;
    let completed_on_unix = r.varint()?;
    let is_bad = r.boolean()?;
    r.skip_span()?; // storage
    r.skip_span()?; // fail_message
    r.skip_span()?; // password

    let n_files = usize::try_from(r.uvarint()?)
        .ok()
        .filter(|&n| n <= MAX_FILES)
        .ok_or("file count exceeds limit")?;
    let mut files = Vec::with_capacity(n_files.min(256));
    let mut counts = Vec::with_capacity(n_files.min(256));
    for _ in 0..n_files {
        let fname = r.str_copy()?;
        let internal_path = r.str_copy()?;
        let size = r.varint()?;
        let start_offset = r.varint()?;
        skip_strings(&mut r, MAX_GROUPS)?;
        let file_type = r.str_copy()?;
        r.skip_span()?; // file_password
        let is_deleted = r.boolean()?;
        let is_stored = r.boolean()?;
        let segment_size = r.varint()?;
        let key = r.span()?;
        let iv = r.span()?;
        let encryption = Encryption::decode(r.boolean()?, key, iv);
        let seg_count = usize::try_from(r.uvarint()?)
            .ok()
            .filter(|&n| n <= MAX_SEGMENTS)
            .ok_or("file segment count exceeds limit")?;
        files.push(NzbFileMeta {
            name: fname,
            internal_path,
            size,
            start_offset,
            file_type,
            is_deleted,
            is_stored,
            segment_size,
            encryption,
            segments: Vec::new(),
        });
        counts.push(seg_count);
    }
    if !r.is_empty() {
        return Err("trailing bytes in .meta header");
    }
    Ok((
        NzbMeta {
            id,
            name,
            category,
            total_size,
            date_posted_unix,
            added_on_unix,
            completed_on_unix,
            status,
            is_bad,
            files,
        },
        counts,
    ))
}

fn decode_segments(
    meta: &mut NzbMeta,
    counts: &[usize],
    total: usize,
    seg_meta: &[u8],
    msg_ids: &[u8],
) -> Result<(), &'static str> {
    let mut r = ByteReader::new(seg_meta);
    let group_count = skip_strings(&mut r, MAX_GROUPS)?;

    let mut numbers = Vec::with_capacity(total.min(4096));
    for _ in 0..total {
        numbers.push(r.varint()?);
    }
    let mut bytes_col = Vec::with_capacity(total.min(4096));
    for _ in 0..total {
        bytes_col.push(r.varint()?);
    }
    let mut starts = Vec::with_capacity(total.min(4096));
    for _ in 0..total {
        starts.push(r.varint()?);
    }
    let mut ends = Vec::with_capacity(total.min(4096));
    for _ in 0..total {
        ends.push(r.varint()?);
    }
    let mut data_starts = Vec::with_capacity(total.min(4096));
    for _ in 0..total {
        data_starts.push(r.varint()?);
    }
    for _ in 0..total {
        let idx = usize::try_from(r.uvarint()?).map_err(|_| "group index out of range")?;
        if idx >= group_count {
            return Err("group index out of range");
        }
    }
    if !r.is_empty() {
        return Err("trailing bytes in segment metadata");
    }

    let mut mr = ByteReader::new(msg_ids);
    let mut id_bytes = 0usize;
    let mut offset = 0usize;
    for (file, &count) in meta.files.iter_mut().zip(counts) {
        let mut segs = Vec::with_capacity(count.min(4096));
        for i in offset..offset + count {
            let id = mr.str_copy()?;
            id_bytes = id_bytes
                .checked_add(id.len())
                .filter(|&n| n <= MAX_MSGID_BYTES)
                .ok_or("message-id bytes exceed limit")?;
            segs.push(NzbSegmentMeta {
                number: numbers[i],
                message_id: id,
                bytes: bytes_col[i],
                start_offset: starts[i],
                end_offset: ends[i],
                segment_data_start: data_starts[i],
            });
        }
        file.segments = segs;
        offset += count;
    }
    if !mr.is_empty() {
        return Err("trailing bytes in message-id region");
    }
    Ok(())
}

fn skip_strings(r: &mut ByteReader<'_>, max: usize) -> Result<usize, &'static str> {
    let count = usize::try_from(r.uvarint()?)
        .ok()
        .filter(|&n| n <= max)
        .ok_or("string table exceeds limit")?;
    for _ in 0..count {
        let span = r.span()?;
        if std::str::from_utf8(span).is_err() {
            return Err("invalid UTF-8 in string table");
        }
    }
    Ok(count)
}

struct ByteReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    const fn is_empty(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    /// Go `encoding/binary.Uvarint`: unsigned LEB128, at most 10 bytes, 10th byte `<= 1`.
    fn uvarint(&mut self) -> Result<u64, &'static str> {
        let mut x = 0u64;
        let mut s = 0u32;
        for i in 0..10 {
            let Some(&b) = self.buf.get(self.pos) else {
                return Err("truncated uvarint");
            };
            self.pos += 1;
            if b < 0x80 {
                if i == 9 && b > 1 {
                    return Err("uvarint overflow");
                }
                return Ok(x | (u64::from(b) << s));
            }
            x |= u64::from(b & 0x7f) << s;
            s += 7;
        }
        Err("uvarint overflow")
    }

    /// Go `encoding/binary.Varint`: zigzag-encoded `uvarint`.
    fn varint(&mut self) -> Result<i64, &'static str> {
        let ux = self.uvarint()?;
        let x = (ux >> 1).cast_signed();
        Ok(if ux & 1 != 0 { !x } else { x })
    }

    fn span(&mut self) -> Result<&'a [u8], &'static str> {
        let n = usize::try_from(self.uvarint()?).map_err(|_| "span length overflow")?;
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.buf.len())
            .ok_or("span out of range")?;
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn skip_span(&mut self) -> Result<(), &'static str> {
        let _ = self.span()?;
        Ok(())
    }

    fn str_copy(&mut self) -> Result<String, &'static str> {
        let bytes = self.span()?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| "invalid UTF-8 string")
    }

    fn boolean(&mut self) -> Result<bool, &'static str> {
        let Some(&b) = self.buf.get(self.pos) else {
            return Err("truncated bool");
        };
        self.pos += 1;
        Ok(b != 0)
    }

    fn f64_bits(&mut self) -> Result<u64, &'static str> {
        let end = self
            .pos
            .checked_add(8)
            .filter(|&e| e <= self.buf.len())
            .ok_or("truncated float")?;
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&self.buf[self.pos..end]);
        self.pos = end;
        Ok(u64::from_le_bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_uvarint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push(u8::try_from(v & 0x7f).unwrap() | 0x80);
            v >>= 7;
        }
        out.push(u8::try_from(v).unwrap());
    }

    fn push_varint(out: &mut Vec<u8>, v: i64) {
        let mut ux = v.cast_unsigned() << 1;
        if v < 0 {
            ux = !ux;
        }
        push_uvarint(out, ux);
    }

    fn push_str(out: &mut Vec<u8>, s: &str) {
        push_uvarint(out, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }

    #[test]
    fn only_explicit_member_encryption_with_complete_parameters_is_usable() {
        assert_eq!(
            Encryption::decode(false, &[1; 32], &[2; 16]),
            Encryption::Clear
        );
        for (key, iv) in [(0, 0), (31, 16), (33, 16), (32, 15), (32, 17)] {
            assert_eq!(
                Encryption::decode(true, &vec![1; key], &vec![2; iv]),
                Encryption::Unsupported
            );
        }
    }

    #[test]
    fn zigzag_varint_matches_go_semantics() {
        for v in [
            0i64,
            1,
            -1,
            2,
            -2,
            127,
            -128,
            1_000_000,
            -1_000_000,
            i64::MAX,
            i64::MIN,
        ] {
            let mut buf = Vec::new();
            push_varint(&mut buf, v);
            let mut r = ByteReader::new(&buf);
            assert_eq!(r.varint().unwrap(), v);
            assert!(r.is_empty());
        }
    }

    #[test]
    fn decompress_accepts_older_windows_and_keeps_both_limits() {
        // Zstd magic, flags, 2^23 window, final raw block of one byte, payload.
        let mut frame = [0x28, 0xb5, 0x2f, 0xfd, 0, 0x68, 9, 0, 0, b'x'];
        assert_eq!(decompress(&frame, 1).unwrap(), b"x");
        assert_eq!(
            decompress(&frame, 0),
            Err("decompressed .meta region exceeds limit")
        );

        frame[5] = 0x69; // Next larger window, 2^23 + 2^20 bytes.
        assert_eq!(decompress(&frame, 1), Err("zstd decompression failed"));
    }

    #[test]
    fn rejects_non_v2_as_legacy_and_rejects_trailing_bytes() {
        assert_eq!(decode_v2(b"\x0a\x03abc"), Err(DecodeError::LegacyProto));
        assert_eq!(
            decode_v2(b""),
            Err(DecodeError::Corrupt("empty .meta file"))
        );

        // Build a minimal valid v2 blob, then corrupt trailing bytes in header.
        let mut hdr = Vec::new();
        for s in ["id1", "100", "", ""] {
            push_str(&mut hdr, s);
        }
        push_varint(&mut hdr, 100); // total_size
        push_varint(&mut hdr, 1_700_000_000); // date_posted
        push_str(&mut hdr, "tv");
        push_uvarint(&mut hdr, 0); // groups
        hdr.push(1); // downloaded
        push_varint(&mut hdr, 1_700_000_000); // added_on
        push_varint(&mut hdr, 1_700_000_000); // last_activity
        push_str(&mut hdr, "completed");
        hdr.extend_from_slice(&100.0f64.to_le_bytes()); // progress
        hdr.extend_from_slice(&100.0f64.to_le_bytes()); // percentage
        push_varint(&mut hdr, 100); // size_downloaded
        push_varint(&mut hdr, 0); // eta
        push_varint(&mut hdr, 0); // speed
        push_varint(&mut hdr, 1_700_000_001); // completed_on
        hdr.push(0); // is_bad
        for s in ["", "", ""] {
            push_str(&mut hdr, s);
        }
        push_uvarint(&mut hdr, 0); // 0 files

        let mut seg = Vec::new();
        push_uvarint(&mut seg, 0); // 0 groups
        let msg = Vec::new();

        let pack = |h: &[u8]| {
            let hc = zstd::bulk::compress(h, 0).unwrap();
            let sc = zstd::bulk::compress(&seg, 0).unwrap();
            let mc = zstd::bulk::compress(&msg, 0).unwrap();
            let mut blob = vec![CODEC_MAGIC_V2];
            push_uvarint(&mut blob, hc.len() as u64);
            blob.extend_from_slice(&hc);
            push_uvarint(&mut blob, sc.len() as u64);
            blob.extend_from_slice(&sc);
            blob.extend_from_slice(&mc);
            blob
        };

        let decoded = decode_v2(&pack(&hdr)).unwrap();
        assert_eq!(decoded.id, "id1");
        assert_eq!(decoded.status, "completed");

        hdr.push(0x99);
        assert_eq!(
            decode_v2(&pack(&hdr)),
            Err(DecodeError::Corrupt("trailing bytes in .meta header"))
        );
    }
}
