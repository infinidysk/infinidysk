#![no_main]

use arbitrary::Arbitrary;
use infinidysk_par2::{Id, Rank, Reader, Recovery, Repair, Slice, read};
use libfuzzer_sys::fuzz_target;

const MAGIC: &[u8; 8] = b"PAR2\0PKT";
const MAIN: &[u8; 16] = b"PAR 2.0\0Main\0\0\0\0";
const FILE_DESC: &[u8; 16] = b"PAR 2.0\0FileDesc";
const IFSC: &[u8; 16] = b"PAR 2.0\0IFSC\0\0\0\0";
const RECOVERY: &[u8; 16] = b"PAR 2.0\0RecvSlic";
const UNICODE_NAME: &[u8; 16] = b"PAR 2.0\0UniFileN";

#[derive(Arbitrary, Debug)]
enum RawKind {
    Main,
    FileDesc,
    Ifsc,
    UnicodeName,
    Recovery,
    Custom([u8; 16]),
}

impl RawKind {
    fn tag(&self) -> &[u8; 16] {
        match self {
            Self::Main => MAIN,
            Self::FileDesc => FILE_DESC,
            Self::Ifsc => IFSC,
            Self::UnicodeName => UNICODE_NAME,
            Self::Recovery => RECOVERY,
            Self::Custom(tag) => tag,
        }
    }
}

#[derive(Arbitrary, Debug)]
enum PacketBody {
    /// Arbitrary bytes inside a valid MD5 packet envelope.
    Raw { kind: RawKind, body: Vec<u8> },
    /// Structured Main packet referencing shared file-ID slots.
    Main {
        slice_size_quads: u8,
        recovery_slots: Vec<u8>,
        non_recovery_slots: Vec<u8>,
    },
    /// Structured FileDesc packet referencing a shared file-ID slot.
    FileDesc {
        file_slot: u8,
        hash_full: [u8; 16],
        hash_16k: [u8; 16],
        length: u16,
        name: Vec<u8>,
    },
    /// Structured IFSC packet referencing a shared file-ID slot.
    Ifsc {
        file_slot: u8,
        slice_count: u8,
        seed: u8,
    },
    /// Structured UnicodeName packet referencing a shared file-ID slot.
    UnicodeName { file_slot: u8, utf16: Vec<u16> },
    /// Structured Recovery slice packet with 4-byte aligned length.
    Recovery {
        exponent: u16,
        size_quads: u8,
        seed: u8,
    },
}

#[derive(Arbitrary, Debug)]
struct FuzzedPacket {
    /// Pick from a small pool of recovery set IDs so packets group into sets.
    set_slot: u8,
    body: PacketBody,
    /// Optional trailing garbage between packets to exercise resync alongside valid packets.
    gap: Vec<u8>,
}

#[derive(Arbitrary, Debug)]
struct CoherentSet {
    slice_size_quads: u8,
    file_lengths: Vec<u16>,
    recovery_exponents: Vec<u16>,
    recovery_seed: u8,
}

#[derive(Arbitrary, Debug)]
struct Par2Input {
    sets: [[u8; 16]; 2],
    files: [[u8; 16]; 4],
    coherent: Option<CoherentSet>,
    packets: Vec<FuzzedPacket>,
    chunk_size: u8,
    recovery_slice_size: u16,
    missing_mask: u16,
    article_sizes: Vec<u16>,
}

fn encode_packet(set: &Id, kind: &[u8; 16], body: &[u8]) -> Vec<u8> {
    let body = &body[..body.len().min(16_384)];
    let mut rest = Vec::with_capacity(32 + body.len().next_multiple_of(4));
    rest.extend_from_slice(set);
    rest.extend_from_slice(kind);
    rest.extend_from_slice(body);
    rest.resize(rest.len().next_multiple_of(4), 0);

    let len = 32 + rest.len() as u64;
    let mut out = Vec::with_capacity(32 + rest.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&len.to_le_bytes());
    let hash = Slice::checksum(rest.len() as u64, &rest)
        .expect("packet payload length equals slice_size")
        .md5;
    out.extend_from_slice(&hash);
    out.extend_from_slice(&rest);
    out
}

fn materialize(files: &[[u8; 16]; 4], body: &PacketBody) -> (&'static [u8; 16], Vec<u8>, bool) {
    match body {
        PacketBody::Raw { kind, body } => {
            // Raw::Custom uses its own tag; handled separately in the caller.
            let is_rec = matches!(kind, RawKind::Recovery);
            (MAIN, body.clone(), is_rec)
        }
        PacketBody::Main {
            slice_size_quads,
            recovery_slots,
            non_recovery_slots,
        } => {
            let slice_size = u64::from((*slice_size_quads).max(1)) * 4;
            let rec_count = recovery_slots.len().min(8);
            let mut out =
                Vec::with_capacity(12 + (rec_count + non_recovery_slots.len().min(4)) * 16);
            out.extend_from_slice(&slice_size.to_le_bytes());
            out.extend_from_slice(&(rec_count as u32).to_le_bytes());
            for &slot in recovery_slots.iter().take(8) {
                out.extend_from_slice(&files[usize::from(slot & 3)]);
            }
            for &slot in non_recovery_slots.iter().take(4) {
                out.extend_from_slice(&files[usize::from(slot & 3)]);
            }
            (MAIN, out, false)
        }
        PacketBody::FileDesc {
            file_slot,
            hash_full,
            hash_16k,
            length,
            name,
        } => {
            let name = &name[..name.len().min(128)];
            let mut out = Vec::with_capacity(56 + name.len());
            out.extend_from_slice(&files[usize::from(file_slot & 3)]);
            out.extend_from_slice(hash_full);
            out.extend_from_slice(hash_16k);
            out.extend_from_slice(&u64::from(*length).to_le_bytes());
            out.extend_from_slice(name);
            (FILE_DESC, out, false)
        }
        PacketBody::Ifsc {
            file_slot,
            slice_count,
            seed,
        } => {
            let count = usize::from((*slice_count).min(32));
            let mut out = Vec::with_capacity(16 + count * 20);
            out.extend_from_slice(&files[usize::from(file_slot & 3)]);
            for i in 0..count {
                let tag = seed.wrapping_add(i as u8);
                out.extend_from_slice(&[tag; 16]);
                out.extend_from_slice(&u32::from(tag).to_le_bytes());
            }
            (IFSC, out, false)
        }
        PacketBody::UnicodeName { file_slot, utf16 } => {
            let mut out = Vec::with_capacity(16 + utf16.len().min(64) * 2);
            out.extend_from_slice(&files[usize::from(file_slot & 3)]);
            for &unit in utf16.iter().take(64) {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            (UNICODE_NAME, out, false)
        }
        PacketBody::Recovery {
            exponent,
            size_quads,
            seed,
        } => {
            let len = usize::from(*size_quads) * 4;
            let mut out = Vec::with_capacity(4 + len);
            out.extend_from_slice(&u32::from(*exponent).to_le_bytes());
            out.resize(4 + len, *seed);
            (RECOVERY, out, true)
        }
    }
}

fuzz_target!(|input: Par2Input| {
    let mut wire = Vec::new();
    let mut raw_packets = Vec::new();

    if let Some(cs) = &input.coherent
        && !cs.file_lengths.is_empty()
    {
        let set = &input.sets[0];
        let slice_size = usize::from(cs.slice_size_quads.clamp(1, 64)) * 4;
        let file_count = cs.file_lengths.len().min(4);
        let mut main = Vec::with_capacity(12 + file_count * 16);
        main.extend_from_slice(&(slice_size as u64).to_le_bytes());
        main.extend_from_slice(&(file_count as u32).to_le_bytes());
        for i in 0..file_count {
            main.extend_from_slice(&input.files[i]);
        }
        wire.extend_from_slice(&encode_packet(set, MAIN, &main));

        for i in 0..file_count {
            let len = usize::from(cs.file_lengths[i]).min(slice_size * 8);
            let mut desc = Vec::with_capacity(56 + 8);
            desc.extend_from_slice(&input.files[i]);
            desc.extend_from_slice(&[i as u8; 16]);
            desc.extend_from_slice(&[i as u8; 16]);
            desc.extend_from_slice(&(len as u64).to_le_bytes());
            desc.extend_from_slice(b"file.bin");
            wire.extend_from_slice(&encode_packet(set, FILE_DESC, &desc));

            let slices = len.div_ceil(slice_size);
            let mut ifsc = Vec::with_capacity(16 + slices * 20);
            ifsc.extend_from_slice(&input.files[i]);
            for s in 0..slices {
                let tag = cs.recovery_seed.wrapping_add(s as u8);
                ifsc.extend_from_slice(&[tag; 16]);
                ifsc.extend_from_slice(&u32::from(tag).to_le_bytes());
            }
            wire.extend_from_slice(&encode_packet(set, IFSC, &ifsc));
        }

        for &exp in cs.recovery_exponents.iter().take(8) {
            let mut rec = Vec::with_capacity(4 + slice_size);
            rec.extend_from_slice(&u32::from(exp).to_le_bytes());
            rec.resize(4 + slice_size, cs.recovery_seed ^ (exp as u8));
            let encoded = encode_packet(set, RECOVERY, &rec);
            raw_packets.push((*set, encoded.clone()));
            wire.extend_from_slice(&encoded);
        }
    }

    for pkt in input.packets.iter().take(32) {
        let set = &input.sets[usize::from(pkt.set_slot & 1)];
        let (encoded, is_recovery) = match &pkt.body {
            PacketBody::Raw { kind, body } => (
                encode_packet(set, kind.tag(), body),
                matches!(kind, RawKind::Recovery),
            ),
            other => {
                let (tag, body, is_rec) = materialize(&input.files, other);
                (encode_packet(set, tag, &body), is_rec)
            }
        };
        if is_recovery {
            raw_packets.push((*set, encoded.clone()));
        }
        wire.extend_from_slice(&encoded);
        wire.extend_from_slice(&pkt.gap[..pkt.gap.len().min(64)]);
    }

    let whole = read(&wire);
    let chunk_size = usize::from(input.chunk_size).max(1);
    let mut reader = Reader::default();
    for chunk in wire.chunks(chunk_size) {
        reader.push(chunk);
    }
    let chunked = reader.index();
    assert_eq!(chunked.set_id, whole.set_id);
    assert_eq!(chunked.slice_size, whole.slice_size);
    assert_eq!(chunked.files, whole.files);
    assert_eq!(chunked.reached_recovery, whole.reached_recovery);
    assert_eq!(chunked.truncated, whole.truncated);
    assert_eq!(chunked.rescan_limited, whole.rescan_limited);

    let slice_size = (usize::from(input.recovery_slice_size) % 2048).next_multiple_of(4);
    for (set, pkt) in &raw_packets {
        if slice_size > 0 {
            let _ = Recovery::read(pkt, *set, slice_size);
        }
    }

    let article_sizes: Vec<u32> = input
        .article_sizes
        .iter()
        .take(16)
        .map(|&s| u32::from(s))
        .collect();

    for set in reader.sets() {
        let _ = reader.verification_set(set);
        let repair_set = reader.repair_set(set);
        let effective_slice = repair_set
            .as_ref()
            .ok()
            .map(|rs| rs.slice_size())
            .filter(|&s| s > 0 && s <= 4096)
            .or_else(|| {
                usize::try_from(whole.slice_size)
                    .ok()
                    .filter(|&s| s > 0 && s <= 4096 && s.is_multiple_of(4))
            })
            .unwrap_or(slice_size);
        if effective_slice == 0 {
            continue;
        }
        let _ = reader.recovery_slices(set, effective_slice);

        let missing: Vec<usize> = (0..16)
            .filter(|bit| (input.missing_mask >> bit) & 1 == 1)
            .collect();
        if !missing.is_empty()
            && let Ok(mut rank) = Rank::new(&missing)
        {
            let _ = reader.recovery_rank(set, effective_slice, 0, &mut rank);
        }

        if let Ok(rs) = repair_set {
            let _ = rs.source(0);
            if !article_sizes.is_empty() {
                let _ = rs.articles(0, &article_sizes);
            }
            if rs.slice_size() <= 4096
                && let Some(inputs) = rs.inputs()
                && !inputs.is_empty()
                && inputs.len() <= 32
            {
                let missing: Vec<usize> =
                    missing.into_iter().filter(|&i| i < inputs.len()).collect();
                if !missing.is_empty()
                    && let Ok(mut repair) = Repair::new(
                        rs.slice_size(),
                        inputs,
                        &missing,
                        rs.recovery(),
                        1 << 20,
                        || false,
                    )
                {
                    let zeros = vec![0u8; rs.slice_size()];
                    for (idx, inp) in inputs.iter().enumerate() {
                        if !missing.contains(&idx) {
                            let _ =
                                repair
                                    .feed(idx, &zeros[..inp.length.min(rs.slice_size())], || false);
                        }
                    }
                    let _ = repair.finish(|| false);
                }
            }
        }
    }
});
