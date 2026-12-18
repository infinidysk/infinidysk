//! Version 1 bucket objects: a deterministic envelope around one repaired article,
//! one set index or one PAR2 recovery packet, and the object key below the prefix.
//!
//! The same posted bytes give the same object and key on every installation. Keys and
//! headers hold no message ID, local ID, filename, timestamp or writer identity. Index
//! and recovery payloads are opaque here; the PAR2 parser validates their packets.
//!
//! Header layout, little-endian, fixed width per kind:
//!
//! | Offset | Size | Field |
//! | --- | --- | --- |
//! | 0 | 4 | magic `IDBK` |
//! | 4 | 2 | schema version (1) |
//! | 6 | 1 | kind: 1 patch, 2 index, 3 recovery |
//! | 7 | 1 | flags (0) |
//! | 8 | 2 | header length, this table included |
//! | 10 | 8 | payload length |
//! | 18 | 32 | payload SHA-256 |
//! | 50 | 16 | PAR2 set ID |
//! | 66 | 40 | patch: file ID (16), file length, start, end (u64 each) |
//! | 66 | 8 | index: slice size (u64) |
//! | 66 | 12 | recovery: slice size (u64), exponent (u32) |
//!
//! The payload follows the header and ends the object.

use std::fmt::Write as _;

use infinidysk_core::ByteRange;
use infinidysk_core::repair::Patch;
use sha2::{Digest as _, Sha256};

const MAGIC: &[u8; 4] = b"IDBK";
pub const VERSION: u16 = 1;
const COMMON_LEN: usize = 66;
const PATCH_LEN: usize = COMMON_LEN + 40;
const INDEX_LEN: usize = COMMON_LEN + 8;
const RECOVERY_LEN: usize = COMMON_LEN + 12;
/// The longest version 1 header. A streaming reader can parse the header from this
/// many leading bytes, or from the whole object if it is shorter.
pub const MAX_HEADER_LEN: usize = PATCH_LEN;
/// `Patch::validate` bounds one article to `u32::MAX` bytes.
pub const MAX_PATCH_PAYLOAD: u64 = u32::MAX as u64;
/// `Main`, `FileDesc` and `IFSC` packets for one set. The PAR2 parser caps each such packet
/// at 16 MiB; a set index beyond this is treated as damage.
pub const MAX_INDEX_PAYLOAD: u64 = 64_000_000;
/// One recovery packet must fit the repair worker's 256 MB memory ceiling.
pub const MAX_RECOVERY_PAYLOAD: u64 = 256_000_000;

const SET_DOMAIN: &[u8] = b"infinidysk/bucket/v1/set";
const FILE_DOMAIN: &[u8] = b"infinidysk/bucket/v1/file";

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("not a bucket object")]
    Magic,
    #[error("unsupported bucket object version {0}")]
    Version(u16),
    #[error("malformed bucket object: {0}")]
    Malformed(&'static str),
    #[error("bucket object digest mismatch")]
    Digest,
    #[error("bucket object does not match the local record: {0}")]
    Mismatch(&'static str),
    #[error("invalid bucket object input: {0}")]
    Invalid(&'static str),
}

/// Kind-specific identity stored in the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// One repaired article: `range` of the posted file before extraction or decryption.
    Patch {
        file: [u8; 16],
        file_length: u64,
        range: ByteRange,
    },
    /// `Main`, `FileDesc` and `IFSC` packets of one set.
    Index { slice_size: u64 },
    /// One complete recovery packet.
    Recovery { slice_size: u64, exponent: u32 },
}

impl Kind {
    const fn code(&self) -> u8 {
        match self {
            Self::Patch { .. } => 1,
            Self::Index { .. } => 2,
            Self::Recovery { .. } => 3,
        }
    }

    const fn header_len(&self) -> usize {
        match self {
            Self::Patch { .. } => PATCH_LEN,
            Self::Index { .. } => INDEX_LEN,
            Self::Recovery { .. } => RECOVERY_LEN,
        }
    }

    const fn max_payload(&self) -> u64 {
        match self {
            Self::Patch { .. } => MAX_PATCH_PAYLOAD,
            Self::Index { .. } => MAX_INDEX_PAYLOAD,
            Self::Recovery { .. } => MAX_RECOVERY_PAYLOAD,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub set: [u8; 16],
    pub kind: Kind,
    pub payload_len: u64,
    pub payload_sha256: [u8; 32],
}

impl Header {
    /// The header a committed local descriptor expects, before any bytes are read.
    /// Its `object_len` caps a streamed GET; its `key` names the object.
    pub fn patch(patch: &Patch) -> Result<Self, Error> {
        patch
            .validate()
            .map_err(|_| Error::Invalid("patch descriptor"))?;
        let source = &patch.source;
        Ok(Self {
            set: source.set,
            kind: Kind::Patch {
                file: source.file,
                file_length: source.file_length,
                range: source.range,
            },
            payload_len: source.range.len(),
            payload_sha256: patch.sha256,
        })
    }

    /// The complete object length: header plus payload.
    #[must_use]
    pub const fn object_len(&self) -> u64 {
        // Lossless cast: header lengths are at most MAX_HEADER_LEN.
        (self.kind.header_len() as u64).saturating_add(self.payload_len)
    }

    /// The object key relative to the configured prefix, for the complete object's digest.
    #[must_use]
    pub fn key(&self, digest: &[u8; 32]) -> String {
        let mut key = String::with_capacity(256);
        match self.kind {
            Kind::Patch { file, range, .. } => {
                key.push_str("v1/patch/");
                push_id(&mut key, SET_DOMAIN, &self.set);
                key.push('/');
                push_id(&mut key, FILE_DOMAIN, &file);
                write!(key, "/{}-{}.", range.start, range.end)
                    .expect("writing to a String is infallible");
            }
            Kind::Index { .. } => {
                key.push_str("v1/index/");
                push_id(&mut key, SET_DOMAIN, &self.set);
                key.push('/');
            }
            Kind::Recovery { exponent, .. } => {
                key.push_str("v1/recovery/");
                push_id(&mut key, SET_DOMAIN, &self.set);
                write!(key, "/{exponent}.").expect("writing to a String is infallible");
            }
        }
        push_hex(&mut key, digest);
        key
    }

    /// Parse and validate the header at the start of `bytes`, which may also hold
    /// payload. Returns the header and its length. Checks no digest.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), Error> {
        let mut r = Reader(bytes);
        if r.take::<4>()? != *MAGIC {
            return Err(Error::Magic);
        }
        let version = u16::from_le_bytes(r.take()?);
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let [code] = r.take()?;
        let [flags] = r.take()?;
        if flags != 0 {
            return Err(Error::Malformed("flags"));
        }
        let header_len = usize::from(u16::from_le_bytes(r.take()?));
        let payload_len = u64::from_le_bytes(r.take()?);
        let payload_sha256 = r.take()?;
        let set = r.take()?;
        let kind = match code {
            1 => Kind::Patch {
                file: r.take()?,
                file_length: u64::from_le_bytes(r.take()?),
                range: ByteRange {
                    start: u64::from_le_bytes(r.take()?),
                    end: u64::from_le_bytes(r.take()?),
                },
            },
            2 => Kind::Index {
                slice_size: u64::from_le_bytes(r.take()?),
            },
            3 => Kind::Recovery {
                slice_size: u64::from_le_bytes(r.take()?),
                exponent: u32::from_le_bytes(r.take()?),
            },
            _ => return Err(Error::Malformed("kind")),
        };
        if header_len != kind.header_len() {
            return Err(Error::Malformed("header length"));
        }
        let header = Self {
            set,
            kind,
            payload_len,
            payload_sha256,
        };
        header.check().map_err(Error::Malformed)?;
        Ok((header, header_len))
    }

    fn check(&self) -> Result<(), &'static str> {
        if self.payload_len == 0 || self.payload_len > self.kind.max_payload() {
            return Err("payload length");
        }
        match self.kind {
            Kind::Patch {
                file_length, range, ..
            } => {
                if range.is_empty() || range.end > file_length || range.len() != self.payload_len {
                    return Err("patch range");
                }
            }
            Kind::Index { slice_size } | Kind::Recovery { slice_size, .. } => {
                if slice_size == 0 || slice_size % 4 != 0 {
                    return Err("slice size");
                }
            }
        }
        Ok(())
    }

    fn encode(&self) -> [u8; MAX_HEADER_LEN] {
        let mut out = [0; MAX_HEADER_LEN];
        let mut w = Writer(&mut out, 0);
        w.put(MAGIC);
        w.put(&VERSION.to_le_bytes());
        w.put(&[self.kind.code(), 0]);
        w.put(
            &u16::try_from(self.kind.header_len())
                .expect("header lengths are at most MAX_HEADER_LEN")
                .to_le_bytes(),
        );
        w.put(&self.payload_len.to_le_bytes());
        w.put(&self.payload_sha256);
        w.put(&self.set);
        match self.kind {
            Kind::Patch {
                file,
                file_length,
                range,
            } => {
                w.put(&file);
                w.put(&file_length.to_le_bytes());
                w.put(&range.start.to_le_bytes());
                w.put(&range.end.to_le_bytes());
            }
            Kind::Index { slice_size } => w.put(&slice_size.to_le_bytes()),
            Kind::Recovery {
                slice_size,
                exponent,
            } => {
                w.put(&slice_size.to_le_bytes());
                w.put(&exponent.to_le_bytes());
            }
        }
        debug_assert_eq!(w.1, self.kind.header_len());
        out
    }
}

/// One encoded object. Upload `header_bytes()` followed by the unchanged payload.
#[derive(Clone, Debug)]
pub struct Envelope {
    header: Header,
    bytes: [u8; MAX_HEADER_LEN],
    digest: [u8; 32],
}

impl Envelope {
    /// Wrap one article's verified posted bytes. The bytes must match the committed
    /// descriptor's length and SHA-256.
    pub fn patch(patch: &Patch, article: &[u8]) -> Result<Self, Error> {
        let header = Header::patch(patch)?;
        if article.len() as u64 != header.payload_len {
            return Err(Error::Invalid("article length"));
        }
        if <[u8; 32]>::from(Sha256::digest(article)) != patch.sha256 {
            return Err(Error::Invalid("article digest"));
        }
        Self::seal(header, article)
    }

    /// Wrap the set's `Main`, `FileDesc` and `IFSC` packets, already canonicalized.
    pub fn index(set: [u8; 16], slice_size: u64, packets: &[u8]) -> Result<Self, Error> {
        Self::opaque(set, Kind::Index { slice_size }, packets)
    }

    /// Wrap one complete raw recovery packet.
    pub fn recovery(
        set: [u8; 16],
        slice_size: u64,
        exponent: u32,
        packet: &[u8],
    ) -> Result<Self, Error> {
        Self::opaque(
            set,
            Kind::Recovery {
                slice_size,
                exponent,
            },
            packet,
        )
    }

    fn opaque(set: [u8; 16], kind: Kind, payload: &[u8]) -> Result<Self, Error> {
        let header = Header {
            set,
            kind,
            payload_len: payload.len() as u64,
            payload_sha256: Sha256::digest(payload).into(),
        };
        Self::seal(header, payload)
    }

    fn seal(header: Header, payload: &[u8]) -> Result<Self, Error> {
        header.check().map_err(Error::Invalid)?;
        let bytes = header.encode();
        let digest = Sha256::new()
            .chain_update(&bytes[..header.kind.header_len()])
            .chain_update(payload)
            .finalize()
            .into();
        Ok(Self {
            header,
            bytes,
            digest,
        })
    }

    #[must_use]
    pub const fn header(&self) -> &Header {
        &self.header
    }

    #[must_use]
    pub fn header_bytes(&self) -> &[u8] {
        &self.bytes[..self.header.kind.header_len()]
    }

    /// SHA-256 of the complete object. Record it locally as the verification authority.
    #[must_use]
    pub const fn digest(&self) -> &[u8; 32] {
        &self.digest
    }

    #[must_use]
    pub const fn object_len(&self) -> u64 {
        self.header.object_len()
    }

    #[must_use]
    pub fn key(&self) -> String {
        self.header.key(&self.digest)
    }
}

/// Validate a complete object against its trusted digest. Rejects unknown versions,
/// flags and kinds, inconsistent lengths, trailing data and a wrong payload hash.
/// Returns the header and the payload, borrowed from `object`.
pub fn decode<'a>(object: &'a [u8], digest: &[u8; 32]) -> Result<(Header, &'a [u8]), Error> {
    let (header, header_len) = Header::decode(object)?;
    if object.len() as u64 != header.object_len() {
        return Err(Error::Malformed("object length"));
    }
    if <[u8; 32]>::from(Sha256::digest(object)) != *digest {
        return Err(Error::Digest);
    }
    let payload = &object[header_len..];
    if <[u8; 32]>::from(Sha256::digest(payload)) != header.payload_sha256 {
        return Err(Error::Malformed("payload digest"));
    }
    Ok((header, payload))
}

/// Verify a fetched article against the committed local descriptor and the recorded
/// object digest. Returns exactly the article's posted bytes.
pub fn verify_patch<'a>(
    object: &'a [u8],
    patch: &Patch,
    digest: &[u8; 32],
) -> Result<&'a [u8], Error> {
    let expected = Header::patch(patch)?;
    let (header, payload) = decode(object, digest)?;
    compare(&header, &expected)?;
    Ok(payload)
}

/// Verify a fetched set index against the locally recorded set, slice size and digest.
/// Returns the packets for the PAR2 parser.
pub fn verify_index<'a>(
    object: &'a [u8],
    set: &[u8; 16],
    slice_size: u64,
    digest: &[u8; 32],
) -> Result<&'a [u8], Error> {
    let (header, payload) = decode(object, digest)?;
    compare_opaque(&header, set, Kind::Index { slice_size })?;
    Ok(payload)
}

/// Verify a fetched recovery packet against the locally recorded set, slice size,
/// exponent and digest. Returns the raw packet for the PAR2 parser.
pub fn verify_recovery<'a>(
    object: &'a [u8],
    set: &[u8; 16],
    slice_size: u64,
    exponent: u32,
    digest: &[u8; 32],
) -> Result<&'a [u8], Error> {
    let (header, payload) = decode(object, digest)?;
    compare_opaque(
        &header,
        set,
        Kind::Recovery {
            slice_size,
            exponent,
        },
    )?;
    Ok(payload)
}

fn compare(found: &Header, expected: &Header) -> Result<(), Error> {
    if found.set != expected.set {
        return Err(Error::Mismatch("set"));
    }
    if found.kind != expected.kind {
        return Err(Error::Mismatch(match (found.kind, expected.kind) {
            (Kind::Patch { file: a, .. }, Kind::Patch { file: b, .. }) if a != b => "file",
            (Kind::Patch { file_length: a, .. }, Kind::Patch { file_length: b, .. }) if a != b => {
                "file length"
            }
            (Kind::Patch { .. }, Kind::Patch { .. }) => "range",
            (Kind::Index { .. }, Kind::Index { .. }) => "slice size",
            (Kind::Recovery { slice_size: a, .. }, Kind::Recovery { slice_size: b, .. })
                if a != b =>
            {
                "slice size"
            }
            (Kind::Recovery { .. }, Kind::Recovery { .. }) => "exponent",
            _ => "kind",
        }));
    }
    if found.payload_len != expected.payload_len {
        return Err(Error::Mismatch("length"));
    }
    if found.payload_sha256 != expected.payload_sha256 {
        return Err(Error::Mismatch("payload hash"));
    }
    Ok(())
}

fn compare_opaque(found: &Header, set: &[u8; 16], kind: Kind) -> Result<(), Error> {
    compare(
        found,
        &Header {
            set: *set,
            kind,
            payload_len: found.payload_len,
            payload_sha256: found.payload_sha256,
        },
    )
}

/// Lowercase hex SHA-256 of `domain`, a zero byte, then the raw 16-byte PAR2 ID.
fn push_id(out: &mut String, domain: &[u8], id: &[u8; 16]) {
    let hash = Sha256::new()
        .chain_update(domain)
        .chain_update([0])
        .chain_update(id)
        .finalize();
    push_hex(out, &hash);
}

fn push_hex(out: &mut String, bytes: &[u8]) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for &b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0xf)]));
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let (head, tail) = self
            .0
            .split_first_chunk::<N>()
            .ok_or(Error::Malformed("truncated header"))?;
        self.0 = tail;
        Ok(*head)
    }
}

struct Writer<'a>(&'a mut [u8; MAX_HEADER_LEN], usize);

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) {
        self.0[self.1..self.1 + bytes.len()].copy_from_slice(bytes);
        self.1 += bytes.len();
    }
}

#[cfg(test)]
mod tests;
