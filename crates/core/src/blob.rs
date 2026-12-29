//! Blob format for file metadata and original NZBs.
//!
//! ```text
//! offset  size  field
//! 0       3     magic "IDB"
//! 3       1     kind: 1 = file metadata, 2 = NZB
//! 4       2     schema version, little-endian u16
//! 6       ..    one zstd frame
//! ```
//!
//! Metadata uses the postcard wire format (<https://postcard.jamesmunns.com/wire-format>)
//! with the versioned layouts below: field order is the struct field order,
//! integers are varints, enums are a varint variant index. An NZB blob payload is the NZB
//! XML exactly as received.
//!
//! Postcard has no field tags, so any layout change needs a new version. Readers keep
//! decoding every older version (converting to the current types) instead of rewriting
//! old blobs, and may feature-gate on [`Blob::version`].
//!
//! Metadata versions: 1 = no encryption; 2 = adds [`MultipartFile::crypt`]; 3 = v2 layout
//! whose segments may have an empty id (an article the NZB never listed), so older readers
//! refuse it instead of asking providers for ""; 4 = (v2 metadata, recovery-set IDs), with
//! one optional ID per source file/volume; 5 = (metadata with [`FileMeta::Sliced`],
//! recovery-set IDs); 6 = v5 plus original NZB numbers per run (zero means unknown).
//! Versions 2 to 4 decode through a frozen copy of the enum, so a
//! newer variant never passes under an older version. Writers emit the lowest version
//! that holds the data, so files without newer features stay readable by older readers.

use serde::{Deserialize, Serialize};
use std::io::Read as _;

use crate::crypt::BLOCK;
use crate::{FileMeta, FilePart, MultipartFile, NzbFile, SlicedFile};

const MAGIC: &[u8; 3] = b"IDB";
const HEADER_LEN: usize = 6;
/// Current metadata layout.
pub const META_VERSION: u16 = 6;
/// Current NZB layout.
pub const NZB_VERSION: u16 = 1;
const ZSTD_LEVEL: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Meta = 1,
    Nzb = 2,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not a blob (bad magic or truncated header)")]
    Header,
    #[error("unknown blob kind {0}")]
    UnknownKind(u8),
    #[error("expected a {expected:?} blob, found {found:?}")]
    WrongKind { expected: Kind, found: Kind },
    #[error("unsupported {kind:?} blob version {version}")]
    UnsupportedVersion { kind: Kind, version: u16 },
    #[error("zstd failed")]
    Zstd(#[from] std::io::Error),
    #[error("metadata payload is malformed")]
    Payload(#[from] postcard::Error),
    #[error("metadata recovery-set IDs do not match its proofs")]
    RecoverySets,
    #[error("metadata part numbers do not match its segments")]
    PartNumbers,
    #[error("sliced metadata is malformed: {0}")]
    Slices(&'static str),
    #[error("decompressed blob exceeds its {0}-byte allowance")]
    Limit(usize),
}

/// A decoded header plus its still-compressed payload.
#[derive(Debug)]
pub struct Blob<'a> {
    pub kind: Kind,
    pub version: u16,
    payload: &'a [u8],
}

impl<'a> Blob<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let (header, payload) = bytes.split_at_checked(HEADER_LEN).ok_or(Error::Header)?;
        if &header[..3] != MAGIC {
            return Err(Error::Header);
        }
        let kind = match header[3] {
            1 => Kind::Meta,
            2 => Kind::Nzb,
            other => return Err(Error::UnknownKind(other)),
        };
        Ok(Self {
            kind,
            version: u16::from_le_bytes([header[4], header[5]]),
            payload,
        })
    }

    fn expect(&self, kind: Kind, limit: usize) -> Result<Vec<u8>, Error> {
        if self.kind != kind {
            return Err(Error::WrongKind {
                expected: kind,
                found: self.kind,
            });
        }
        let mut payload = Vec::new();
        zstd::stream::read::Decoder::new(self.payload)?
            .take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1))
            .read_to_end(&mut payload)?;
        if payload.len() > limit {
            return Err(Error::Limit(limit));
        }
        Ok(payload)
    }
}

/// Version 1 layout: [`FileMeta`] before multipart encryption.
#[derive(Serialize, Deserialize)]
enum MetaV1 {
    Nzb(NzbFile),
    Multipart { parts: Vec<FilePart> },
}

/// Versions 2 to 4 layout: [`FileMeta`] before sliced files. Generic so writers can
/// borrow; the wire bytes match [`FileMeta`]'s first two variants.
#[derive(Serialize, Deserialize)]
enum MetaV2<N, M> {
    Nzb(N),
    Multipart(M),
}

type OwnedV2 = MetaV2<NzbFile, MultipartFile>;

impl From<OwnedV2> for FileMeta {
    fn from(meta: OwnedV2) -> Self {
        match meta {
            MetaV2::Nzb(f) => Self::Nzb(f),
            MetaV2::Multipart(f) => Self::Multipart(f),
        }
    }
}

pub fn encode_meta(meta: &FileMeta) -> Result<Vec<u8>, Error> {
    let sets: Vec<_> = meta
        .runs()
        .iter()
        .map(|r| r.proof.and_then(|p| p.set_id))
        .collect();
    if let FileMeta::Sliced(f) = meta {
        check_slices(f)?;
    }
    let runs = meta.segment_lists();
    if runs
        .iter()
        .any(|r| r.items.iter().any(|s| s.number.is_some()))
    {
        let mut numbers = Vec::with_capacity(runs.len());
        for run in runs {
            let mut row = Vec::with_capacity(run.items.len());
            for segment in &run.items {
                if segment.id.is_empty() && segment.number.is_some() {
                    return Err(Error::PartNumbers);
                }
                row.push(segment.number.map_or(0, std::num::NonZeroU32::get));
            }
            numbers.push(row);
        }
        return encode(Kind::Meta, 6, &postcard::to_stdvec(&(meta, sets, numbers))?);
    }
    let v2 = match meta {
        FileMeta::Nzb(f) => MetaV2::Nzb(f),
        FileMeta::Multipart(f) => MetaV2::Multipart(f),
        FileMeta::Sliced(_) => {
            return encode(Kind::Meta, 5, &postcard::to_stdvec(&(meta, sets))?);
        }
    };
    if sets.iter().any(Option::is_some) {
        return encode(Kind::Meta, 4, &postcard::to_stdvec(&(v2, sets))?);
    }
    if meta.has_placeholders() {
        return encode(Kind::Meta, 3, &postcard::to_stdvec(&v2)?);
    }
    let v1 = match meta {
        FileMeta::Nzb(f) => Some(MetaV1::Nzb(f.clone())),
        FileMeta::Multipart(MultipartFile { parts, crypt: None }) => Some(MetaV1::Multipart {
            parts: parts.clone(),
        }),
        _ => None,
    };
    match v1 {
        Some(v1) => encode(Kind::Meta, 1, &postcard::to_stdvec(&v1)?),
        None => encode(Kind::Meta, 2, &postcard::to_stdvec(&v2)?),
    }
}

pub fn decode_meta(bytes: &[u8]) -> Result<FileMeta, Error> {
    decode_meta_limited(bytes, usize::MAX)
}

pub fn decode_meta_limited(bytes: &[u8], limit: usize) -> Result<FileMeta, Error> {
    let blob = Blob::parse(bytes)?;
    let payload = blob.expect(Kind::Meta, limit)?;
    match blob.version {
        1 => Ok(match postcard::from_bytes(&payload)? {
            MetaV1::Nzb(f) => FileMeta::Nzb(f),
            MetaV1::Multipart { parts } => {
                FileMeta::Multipart(MultipartFile { parts, crypt: None })
            }
        }),
        2 | 3 => Ok(postcard::from_bytes::<OwnedV2>(&payload)?.into()),
        4 => {
            let (meta, sets): (OwnedV2, Vec<Option<[u8; 16]>>) = postcard::from_bytes(&payload)?;
            with_sets(meta.into(), sets)
        }
        5 | 6 => {
            let ((mut meta, sets), rest) =
                postcard::take_from_bytes::<(FileMeta, Vec<Option<[u8; 16]>>)>(&payload)?;
            if blob.version == 6 {
                read_numbers(&mut meta, rest)?;
            }
            if let FileMeta::Sliced(f) = &meta {
                check_slices(f)?;
            }
            with_sets(meta, sets)
        }
        version => Err(Error::UnsupportedVersion {
            kind: Kind::Meta,
            version,
        }),
    }
}

/// Decode the nested vectors in place. Never allocate from an unverified count.
fn read_numbers(meta: &mut FileMeta, bytes: &[u8]) -> Result<(), Error> {
    let (count, mut rest) = postcard::take_from_bytes::<usize>(bytes)?;
    let runs = meta.segment_lists_mut();
    if count != runs.len() {
        return Err(Error::PartNumbers);
    }
    for run in runs {
        let (len, tail) = postcard::take_from_bytes::<usize>(rest)?;
        if len != run.items.len() {
            return Err(Error::PartNumbers);
        }
        rest = tail;
        for segment in &mut run.items {
            let (number, tail) = postcard::take_from_bytes::<u32>(rest)?;
            if number != 0 && segment.id.is_empty() {
                return Err(Error::PartNumbers);
            }
            segment.number = std::num::NonZeroU32::new(number);
            rest = tail;
        }
    }
    if !rest.is_empty() {
        return Err(Error::PartNumbers);
    }
    Ok(())
}

/// Puts one recovery-set ID per run back on its proof.
fn with_sets(mut meta: FileMeta, sets: Vec<Option<[u8; 16]>>) -> Result<FileMeta, Error> {
    let proofs = meta.proofs_mut();
    if proofs.len() != sets.len() {
        return Err(Error::RecoverySets);
    }
    for (proof, set) in proofs.into_iter().zip(sets) {
        match proof {
            Some(proof) => proof.set_id = set,
            None if set.is_some() => return Err(Error::RecoverySets),
            None => {}
        }
    }
    Ok(meta)
}

/// Every slice starts its plaintext in its first block, holds the ciphertext its
/// plaintext needs, and maps parts inside their segments.
fn check_slices(file: &SlicedFile) -> Result<(), Error> {
    let block = BLOCK as u64;
    let mut size = 0u64;
    for slice in &file.slices {
        if u64::from(slice.skip) >= block {
            return Err(Error::Slices("skip is a whole block or more"));
        }
        if slice.crypt.size <= u64::from(slice.skip) {
            return Err(Error::Slices("a slice has no plaintext"));
        }
        let mut posted = 0u64;
        for part in &slice.parts {
            let span = part
                .offset
                .checked_add(part.segments.size())
                .ok_or(Error::Slices("part offset overflows"))?;
            if part.data.start > part.data.end
                || part.data.start < part.offset
                || part.data.end > span
            {
                return Err(Error::Slices("part data lies outside its segments"));
            }
            if !part.segments.damage_in_range() {
                return Err(Error::Slices("a damage index names no segment"));
            }
            posted = posted
                .checked_add(part.data.len())
                .ok_or(Error::Slices("ciphertext size overflows"))?;
        }
        let needed = slice
            .crypt
            .size
            .checked_next_multiple_of(block)
            .ok_or(Error::Slices("plaintext size overflows"))?;
        if posted < needed {
            return Err(Error::Slices("ciphertext is shorter than the slice"));
        }
        size = size
            .checked_add(slice.size())
            .ok_or(Error::Slices("file size overflows"))?;
    }
    Ok(())
}

pub fn encode_nzb(xml: &[u8]) -> Result<Vec<u8>, Error> {
    encode(Kind::Nzb, NZB_VERSION, xml)
}

pub fn decode_nzb(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    decode_nzb_limited(bytes, usize::MAX)
}

pub fn decode_nzb_limited(bytes: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let blob = Blob::parse(bytes)?;
    let payload = blob.expect(Kind::Nzb, limit)?;
    match blob.version {
        1 => Ok(payload),
        version => Err(Error::UnsupportedVersion {
            kind: Kind::Nzb,
            version,
        }),
    }
}

fn encode(kind: Kind, version: u16, payload: &[u8]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len() / 4);
    out.extend_from_slice(MAGIC);
    out.push(kind as u8);
    out.extend_from_slice(&version.to_le_bytes());
    zstd::stream::copy_encode(payload, &mut out, ZSTD_LEVEL)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypt::{Crypt, Key};
    use crate::{ByteRange, Par2Proof, Segment, Segments, SlicedFile};

    #[test]
    fn repair_decoding_stops_at_its_decompressed_allowance() {
        let encoded = encode_nzb(&vec![b' '; 100_000]).unwrap();
        assert!(decode_nzb_limited(&encoded, 1024).is_err());
        assert_eq!(
            decode_nzb_limited(&encoded, 100_000).unwrap().len(),
            100_000
        );
    }

    fn segments(n: u32) -> Segments {
        Segments {
            items: (0..n)
                .map(|i| Segment {
                    id: format!("part{i}of{n}.abc@example"),
                    size: 768_000,
                    number: None,
                    fallbacks: if i == 1 {
                        vec!["alt@example".into()]
                    } else {
                        vec![]
                    },
                })
                .collect(),
            sizes_trusted: true,
            missing: vec![2],
            corrupt: vec![],
        }
    }

    #[test]
    fn recovery_set_identity_survives_restart() {
        let mut meta = FileMeta::Nzb(NzbFile {
            segments: segments(4),
            proof: Some(Par2Proof {
                set_id: Some([9; 16]),
                file_length: 3_072_000,
                slice_size: 768_000,
                slice_md5: vec![[7; 16]; 4],
                slice_crc32: vec![1, 2, 3, 4],
                file_id: [1; 16],
                file_md5: [2; 16],
                md5_16k: [3; 16],
            }),
        });
        let bytes = encode_meta(&meta).expect("encode recovery set");
        assert_eq!(Blob::parse(&bytes).expect("header").version, 4);
        assert_eq!(decode_meta(&bytes).expect("decode recovery set"), meta);
        let FileMeta::Nzb(file) = &meta else {
            unreachable!()
        };
        let part = FilePart {
            segments: file.segments.clone(),
            offset: 0,
            data: ByteRange {
                start: 0,
                end: file.segments.size(),
            },
            split_after: true,
            proof: file.proof.clone(),
        };
        let mut unknown = part.clone();
        unknown.proof.as_mut().unwrap().set_id = None;
        let mut no_proof = part.clone();
        no_proof.proof = None;
        let multipart = FileMeta::Multipart(MultipartFile {
            parts: vec![part, unknown, no_proof],
            crypt: Some(Crypt {
                key: Key::Aes256([5; 32]),
                iv: [6; 16],
                size: 37,
            }),
        });
        let bytes = encode_meta(&multipart).unwrap();
        assert_eq!(Blob::parse(&bytes).unwrap().version, 4);
        assert_eq!(decode_meta(&bytes).unwrap(), multipart);
        let FileMeta::Nzb(file) = &mut meta else {
            unreachable!()
        };
        file.proof.as_mut().expect("proof").set_id = None;
        let bytes = encode_meta(&meta).expect("encode legacy proof");
        assert_eq!(Blob::parse(&bytes).expect("header").version, 1);
        assert_eq!(decode_meta(&bytes).expect("decode legacy proof"), meta);
    }

    #[test]
    fn recovery_set_ids_must_have_one_slot_per_source_and_a_proof() {
        let meta = FileMeta::Nzb(NzbFile {
            segments: segments(1),
            proof: None,
        });
        for sets in [vec![], vec![Some([1; 16])], vec![None, None]] {
            let bytes =
                encode(Kind::Meta, 4, &postcard::to_stdvec(&(&meta, sets)).unwrap()).unwrap();
            assert!(matches!(decode_meta(&bytes), Err(Error::RecoverySets)));
        }
    }

    #[test]
    fn legacy_proof_wire_bytes_have_no_recovery_set_field() {
        let mut payload = vec![0, 1, 1, b'a', 4, 0, 1, 0, 0, 1, 4, 4, 1];
        payload.extend([1; 16]);
        payload.extend([1, 1]);
        payload.extend([2; 16]);
        payload.extend([3; 16]);
        payload.extend([4; 16]);
        for version in [1, 2, 3] {
            let bytes = encode(Kind::Meta, version, &payload).unwrap();
            let meta = decode_meta(&bytes).expect("legacy proof layout");
            let FileMeta::Nzb(file) = &meta else {
                unreachable!()
            };
            assert_eq!(file.proof.as_ref().unwrap().set_id, None);
            assert_eq!(file.proof.as_ref().unwrap().file_id, [2; 16]);
            let current = encode_meta(&meta).unwrap();
            assert_eq!(
                Blob::parse(&current)
                    .unwrap()
                    .expect(Kind::Meta, usize::MAX)
                    .unwrap(),
                payload
            );
        }
    }

    #[test]
    fn metadata_round_trips_and_pins_its_header() {
        let metas = [
            FileMeta::Nzb(NzbFile {
                segments: segments(4),
                proof: Some(Par2Proof {
                    set_id: None,
                    file_length: 3_072_000,
                    slice_size: 768_000,
                    slice_md5: vec![[7; 16]; 4],
                    slice_crc32: vec![1, 2, 3, 4],
                    file_id: [1; 16],
                    file_md5: [2; 16],
                    md5_16k: [3; 16],
                }),
            }),
            FileMeta::Multipart(MultipartFile {
                parts: vec![FilePart {
                    segments: segments(3),
                    offset: 768_000,
                    data: ByteRange {
                        start: 768_100,
                        end: 3_072_000,
                    },
                    split_after: true,
                    proof: None,
                }],
                crypt: None,
            }),
        ];
        for meta in metas {
            let bytes = encode_meta(&meta).expect("encodes");
            assert_eq!(
                &bytes[..6],
                b"IDB\x01\x01\x00",
                "header layout is part of the format"
            );
            assert_eq!(decode_meta(&bytes).expect("decodes"), meta);
        }
        let encrypted = FileMeta::Multipart(MultipartFile {
            parts: vec![],
            crypt: Some(Crypt {
                key: Key::Aes256([5; 32]),
                iv: [6; 16],
                size: 37,
            }),
        });
        let bytes = encode_meta(&encrypted).expect("encodes");
        assert_eq!(&bytes[..6], b"IDB\x01\x02\x00", "encryption needs v2");
        assert_eq!(decode_meta(&bytes).expect("decodes"), encrypted);
        assert_eq!(encrypted.size(), 37);

        let mut gap = segments(4);
        gap.items[2].id.clear();
        let gap = FileMeta::Nzb(NzbFile {
            segments: gap,
            proof: None,
        });
        let bytes = encode_meta(&gap).expect("encodes");
        assert_eq!(&bytes[..6], b"IDB\x01\x03\x00", "placeholders need v3");
        assert_eq!(decode_meta(&bytes).expect("decodes"), gap);
    }

    fn sliced() -> FileMeta {
        let proof = |set| Par2Proof {
            set_id: set,
            file_length: 1_536_000,
            slice_size: 768_000,
            slice_md5: vec![[7; 16]; 2],
            slice_crc32: vec![1, 2],
            file_id: [1; 16],
            file_md5: [2; 16],
            md5_16k: [3; 16],
        };
        let part = |start, end, set| FilePart {
            segments: segments(3),
            offset: 0,
            data: ByteRange { start, end },
            split_after: false,
            proof: Some(proof(set)),
        };
        let crypt = |iv, size| Crypt {
            key: Key::Aes256([5; 32]),
            iv: [iv; 16],
            size,
        };
        FileMeta::Sliced(SlicedFile {
            slices: vec![
                crate::Slice {
                    parts: vec![part(32, 1_000_032, Some([8; 16]))],
                    crypt: crypt(1, 999_990),
                    skip: 7,
                },
                crate::Slice {
                    parts: vec![part(0, 16, None), part(0, 500_000, Some([9; 16]))],
                    crypt: crypt(2, 500_001),
                    skip: 0,
                },
            ],
        })
    }

    #[test]
    fn sliced_files_need_v5_and_keep_recovery_sets_in_slice_order() {
        let meta = sliced();
        assert_eq!(meta.size(), 999_983 + 500_001);
        assert!(meta.encrypted());
        let bytes = encode_meta(&meta).unwrap();
        assert_eq!(&bytes[..6], b"IDB\x01\x05\x00");
        assert_eq!(decode_meta(&bytes).unwrap(), meta);
        let sets: Vec<_> = meta
            .runs()
            .iter()
            .map(|r| r.proof.unwrap().set_id)
            .collect();
        assert_eq!(sets, [Some([8; 16]), None, Some([9; 16])]);
    }

    #[test]
    fn numbers_follow_each_sliced_run_and_reject_invalid_tables() {
        let mut meta = sliced();
        let old = encode_meta(&meta).unwrap();
        for (run, number) in meta.segment_lists_mut().into_iter().zip([47, 1, 3]) {
            run.items[1].number = std::num::NonZeroU32::new(number);
        }
        let bytes = encode_meta(&meta).unwrap();
        assert_eq!(Blob::parse(&bytes).unwrap().version, 6);
        assert_eq!(decode_meta(&bytes).unwrap(), meta);
        assert_eq!(decode_meta(&old).unwrap(), sliced());
        let sets = vec![None::<[u8; 16]>; 3];
        for bad in [vec![], vec![vec![1_u32; 2]; 3]] {
            let raw = postcard::to_stdvec(&(&meta, &sets, bad)).unwrap();
            let blob = encode(Kind::Meta, 6, &raw).unwrap();
            assert!(matches!(decode_meta(&blob), Err(Error::PartNumbers)));
        }
        meta.segment_lists_mut()[0].items[1].id.clear();
        assert!(matches!(encode_meta(&meta), Err(Error::PartNumbers)));
        let raw = postcard::to_stdvec(&(&meta, sets, vec![vec![1_u32; 3]; 3])).unwrap();
        let blob = encode(Kind::Meta, 6, &raw).unwrap();
        assert!(matches!(decode_meta(&blob), Err(Error::PartNumbers)));
    }

    #[test]
    fn older_versions_never_decode_a_sliced_file() {
        let meta = sliced();
        let sets: Vec<Option<[u8; 16]>> = vec![None; 3];
        for (version, payload) in [
            (2, postcard::to_stdvec(&meta).unwrap()),
            (3, postcard::to_stdvec(&meta).unwrap()),
            (4, postcard::to_stdvec(&(&meta, &sets)).unwrap()),
        ] {
            let bytes = encode(Kind::Meta, version, &payload).unwrap();
            assert!(
                matches!(decode_meta(&bytes), Err(Error::Payload(_))),
                "v{version}"
            );
        }
    }

    #[test]
    fn malformed_slices_are_refused_both_ways() {
        let cases: [fn(&mut crate::Slice); 6] = [
            |s| s.skip = 16,
            |s| s.crypt.size = u64::from(s.skip),
            |s| s.crypt.size = 1_000_001,
            |s| s.parts[0].data.end = 3 * 768_000 + 1,
            |s| s.parts[0].offset = u64::MAX,
            |s| s.parts[0].segments.corrupt = vec![3],
        ];
        for (i, case) in cases.iter().enumerate() {
            let mut meta = sliced();
            let FileMeta::Sliced(file) = &mut meta else {
                unreachable!()
            };
            case(&mut file.slices[0]);
            assert!(
                matches!(encode_meta(&meta), Err(Error::Slices(_))),
                "case {i}"
            );
            let sets: Vec<Option<[u8; 16]>> = vec![None; 3];
            let bytes =
                encode(Kind::Meta, 5, &postcard::to_stdvec(&(&meta, sets)).unwrap()).unwrap();
            assert!(
                matches!(decode_meta(&bytes), Err(Error::Slices(_))),
                "case {i}"
            );
        }
    }

    #[test]
    fn readers_reject_foreign_kinds_and_future_versions() {
        let nzb = encode_nzb(b"<nzb/>").expect("encodes");
        assert_eq!(decode_nzb(&nzb).expect("decodes"), b"<nzb/>");
        assert!(matches!(decode_meta(&nzb), Err(Error::WrongKind { .. })));

        let mut future = nzb;
        future[4] = 9;
        assert!(matches!(
            decode_nzb(&future),
            Err(Error::UnsupportedVersion { version: 9, .. })
        ));
        assert!(matches!(decode_meta(b"ID"), Err(Error::Header)));
    }
}
