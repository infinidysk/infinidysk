use infinidysk_par2::{Error, Input, Recovery, Repair, read};
use md5::{Digest, Md5};

const INDEX: &[u8] = include_bytes!("fixtures/set.par2");
const VOLUME: &[u8] = include_bytes!("fixtures/set.vol0+3.par2");
const LIMIT: usize = 2_000_000;

#[test]
fn cancellation_during_checksum_padding_stops_and_poisons_feed() {
    use std::cell::Cell;
    let input = Input {
        length: 1,
        checksum: infinidysk_par2::Slice {
            md5: [0; 16],
            crc32: 0,
        },
    };
    let inputs = [input];
    let mut repair = Repair::new(8_388_608, &inputs, &[], &[], 1, || false).unwrap();
    let calls = Cell::new(0);
    let result = repair.feed(0, b"a", || {
        calls.set(calls.get() + 1);
        calls.get() >= 4
    });
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert!(matches!(
        repair.feed(0, b"a", || false),
        Err(Error::Cancelled)
    ));
}

#[test]
fn chunked_checksums_preserve_padded_hashes_and_cancel_data_hashing() {
    use infinidysk_par2::Slice;
    use std::cell::Cell;
    let data = vec![0x5a; 131_071];
    let mut padded = data.clone();
    padded.resize(139_264, 0);
    let expected = Slice {
        md5: Md5::digest(&padded).into(),
        crc32: simd_yenc::crc32(0, &padded),
    };
    assert_eq!(Slice::checksum(padded.len() as u64, &data), Some(expected));
    let inputs = [Input {
        length: data.len(),
        checksum: expected,
    }];
    let mut repair = Repair::new(padded.len(), &inputs, &[], &[], 1, || false).unwrap();
    repair.feed(0, &data, || false).unwrap();
    repair.finish(|| false).unwrap();
    let mut repair = Repair::new(padded.len(), &inputs, &[], &[], 1, || false).unwrap();
    let calls = Cell::new(0);
    assert!(matches!(
        repair.feed(0, &data, || {
            calls.set(calls.get() + 1);
            calls.get() == 3
        }),
        Err(Error::Cancelled)
    ));
}

fn packets() -> Vec<&'static [u8]> {
    packets_from(VOLUME)
}

fn packets_from(mut bytes: &'static [u8]) -> Vec<&'static [u8]> {
    let mut packets = Vec::new();
    while !bytes.is_empty() {
        let len = usize::try_from(u64::from_le_bytes(
            bytes[8..16]
                .try_into()
                .expect("fixture has a complete packet header"),
        ))
        .expect("fixture packet length fits usize");
        packets.push(&bytes[..len]);
        bytes = &bytes[len..];
    }
    packets
}

fn fixture() -> (usize, Vec<Input>, Vec<Vec<u8>>, Vec<Recovery<'static>>) {
    fixture_from(INDEX, VOLUME)
}

fn fixture_from(
    index_bytes: &[u8],
    volume: &'static [u8],
) -> (usize, Vec<Input>, Vec<Vec<u8>>, Vec<Recovery<'static>>) {
    let index = read(index_bytes);
    let size = usize::try_from(index.slice_size).expect("fixture slice size fits usize");
    let mut inputs = Vec::new();
    let mut slices = Vec::new();
    for file in &index.files {
        let bytes: Vec<u8> = (0..usize::try_from(file.length).expect("fixture length fits usize"))
            .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
            .collect();
        for (data, checksum) in bytes.chunks(size).zip(&file.slices) {
            inputs.push(Input {
                length: data.len(),
                checksum: *checksum,
            });
            slices.push(data.to_vec());
        }
    }
    let rows = packets_from(volume)
        .into_iter()
        .filter(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .map(|p| {
            Recovery::read(p, index.set_id.expect("fixture has a recovery set"), size)
                .expect("fixture recovery packet is valid")
        })
        .collect();
    (size, inputs, slices, rows)
}

fn recover(missing: &[usize]) {
    let (size, inputs, slices, rows) = fixture();
    let mut repair = Repair::new(size, &inputs, missing, &rows, LIMIT, || false)
        .expect("fixture has sufficient recovery data and workspace");
    for (index, bytes) in slices.iter().enumerate().rev() {
        if !missing.contains(&index) {
            repair
                .feed(index, bytes, || false)
                .expect("fixture source matches checksums");
        }
    }
    let output = repair
        .finish(|| false)
        .expect("fixture reconstructs with valid checksums");
    assert_eq!(output.len(), missing.len());
    for (actual, &index) in output.iter().zip(missing) {
        assert_eq!(actual.index, index);
        assert_eq!(actual.data, slices[index]);
    }
}

#[test]
fn reconstructs_independent_par2cmdline_fixture() {
    let (_, inputs, _, _) = fixture();
    for first in 0..inputs.len() {
        recover(&[first]);
        for second in first + 1..inputs.len() {
            recover(&[first, second]);
        }
    }
    recover(&[0, 13, 26]);
}

#[test]
fn rejects_invalid_dimensions_and_insufficient_workspace() {
    let (size, inputs, _, rows) = fixture();
    assert!(matches!(
        Repair::new(size, &inputs, &[0], &rows, 0, || false),
        Err(Error::Memory { .. })
    ));
    assert!(Repair::new(0, &inputs, &[0], &rows, LIMIT, || false).is_err());
    assert!(Repair::new(3, &inputs, &[0], &rows, LIMIT, || false).is_err());
    assert!(Repair::new(size, &inputs, &[1, 0], &rows, LIMIT, || false).is_err());
    assert!(Repair::new(size, &inputs, &[0, 0], &rows, LIMIT, || false).is_err());
    assert!(Repair::new(size, &inputs, &[inputs.len()], &rows, LIMIT, || false).is_err());
    let too_many = vec![inputs[0]; 32_769];
    assert!(Repair::new(size, &too_many, &[0], &rows, LIMIT, || false).is_err());
    assert!(matches!(
        Repair::new(size, &inputs, &[0], &[], LIMIT, || false),
        Err(Error::InsufficientRecovery)
    ));
}

#[test]
fn rejects_damage_before_changing_reconstruction_state() {
    let (size, inputs, slices, rows) = fixture();
    let mut repair = Repair::new(size, &inputs, &[0], &rows, LIMIT, || false).unwrap();
    assert!(repair.feed(inputs.len(), &slices[1], || false).is_err());
    assert!(repair.feed(0, &slices[0], || false).is_err());
    assert!(repair.feed(1, &slices[1][..size - 1], || false).is_err());
    let mut corrupt = slices[1].clone();
    corrupt[0] ^= 1;
    assert!(repair.feed(1, &corrupt, || false).is_err());
    for (index, bytes) in slices.iter().enumerate().skip(1) {
        repair.feed(index, bytes, || false).unwrap();
    }
    assert!(repair.feed(1, &slices[1], || false).is_err());
    assert_eq!(repair.finish(|| false).unwrap()[0].data, slices[0]);
}

#[test]
fn cancellation_never_returns_partial_reconstruction() {
    let (size, inputs, slices, rows) = fixture();
    assert!(matches!(
        Repair::new(size, &inputs, &[0], &rows, LIMIT, || true),
        Err(Error::Cancelled)
    ));
    let mut repair = Repair::new(size, &inputs, &[0], &rows, LIMIT, || false).unwrap();
    assert!(matches!(
        repair.feed(1, &slices[1], || true),
        Err(Error::Cancelled)
    ));
    assert!(matches!(repair.finish(|| false), Err(Error::Cancelled)));
    let repair = Repair::new(size, &inputs, &[0], &rows, LIMIT, || false).unwrap();
    assert!(matches!(repair.finish(|| true), Err(Error::Cancelled)));
}

#[test]
fn incomplete_reconstruction_cannot_finish() {
    let (size, inputs, _, rows) = fixture();
    let repair = Repair::new(size, &inputs, &[0], &rows, LIMIT, || false).unwrap();
    assert!(matches!(
        repair.finish(|| false),
        Err(Error::Incomplete { .. })
    ));
}

#[test]
fn recovery_packets_require_matching_identity_size_and_checksum() {
    let index = read(INDEX);
    let size = usize::try_from(index.slice_size).unwrap();
    let packet = packets()
        .into_iter()
        .find(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .unwrap();
    for length in 0..packet.len() {
        assert!(Recovery::read(&packet[..length], index.set_id.unwrap(), size).is_err());
    }
    assert!(Recovery::read(packet, [0; 16], size).is_err());
    assert!(Recovery::read(packet, index.set_id.unwrap(), size + 4).is_err());
    let mut damaged = packet.to_vec();
    damaged[68] ^= 1;
    assert!(Recovery::read(&damaged, index.set_id.unwrap(), size).is_err());
}

#[test]
fn reconstructs_odd_final_slices_with_nonzero_exponents() {
    // Same data generator as the original fixture; par2 create -s128 -c3 -n1 -f5.
    let (size, inputs, slices, rows) = fixture_from(
        include_bytes!("fixtures/odd.par2"),
        include_bytes!("fixtures/odd.vol5+3.par2"),
    );
    assert!(inputs.iter().any(|input| !input.length.is_multiple_of(2)));
    for first in 0..inputs.len() {
        for last in first..inputs.len() {
            let missing: Vec<_> = if first == last {
                vec![first]
            } else {
                vec![first, last]
            };
            let mut repair = Repair::new(size, &inputs, &missing, &rows, LIMIT, || false).unwrap();
            for (i, bytes) in slices.iter().enumerate() {
                if !missing.contains(&i) {
                    repair.feed(i, bytes, || false).unwrap();
                }
            }
            let output = repair.finish(|| false).unwrap();
            assert_eq!(output.iter().map(|o| o.index).collect::<Vec<_>>(), missing);
            for output in output {
                assert_eq!(output.data, slices[output.index]);
            }
        }
    }
}

fn rehash(packet: &mut [u8]) {
    let hash = Md5::digest(&packet[32..]);
    packet[16..32].copy_from_slice(&hash);
}

#[test]
fn a_reconstructed_short_slice_must_have_zero_padding() {
    use infinidysk_par2::Slice;
    let set = [7; 16];
    let row = |data: &[u8; 4]| {
        let mut packet = b"PAR2\0PKT".to_vec();
        packet.extend_from_slice(&72u64.to_le_bytes());
        packet.extend_from_slice(&[0; 16]);
        packet.extend_from_slice(&set);
        packet.extend_from_slice(b"PAR 2.0\0RecvSlic");
        packet.extend_from_slice(&0u32.to_le_bytes());
        packet.extend_from_slice(data);
        rehash(&mut packet);
        packet
    };
    let finish = |packet: &[u8], checksum| {
        let rows = [Recovery::read(packet, set, 4).unwrap()];
        let inputs = [Input {
            length: 1,
            checksum,
        }];
        Repair::new(4, &inputs, &[0], &rows, LIMIT, || false)
            .unwrap()
            .finish(|| false)
    };
    // Checksums that cover the padding bytes cannot hide them.
    let unpadded = Slice {
        md5: Md5::digest(b"abcd").into(),
        crc32: simd_yenc::crc32(0, b"abcd"),
    };
    assert!(matches!(
        finish(&row(b"abcd"), unpadded),
        Err(Error::Slice { index: 0, .. })
    ));
    let padded = Slice::checksum(4, b"a").unwrap();
    assert!(matches!(
        finish(&row(b"abcd"), padded),
        Err(Error::Slice { .. })
    ));
    assert_eq!(finish(&row(b"a\0\0\0"), padded).unwrap()[0].data, b"a");
}

#[test]
fn selects_independent_spares_after_a_dependent_row() {
    let (size, inputs, slices, rows) = fixture();
    let index = read(INDEX);
    let original = packets()
        .into_iter()
        .find(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .unwrap();
    assert_eq!(&original[64..68], &0u32.to_le_bytes());
    let mut equivalent = original.to_vec();
    equivalent[64..68].copy_from_slice(&65_535u32.to_le_bytes());
    rehash(&mut equivalent);
    let dependent = Recovery::read(&equivalent, index.set_id.unwrap(), size).unwrap();
    let rows = [rows[0], dependent, rows[1]];
    let mut repair = Repair::new(size, &inputs, &[0, 1], &rows, LIMIT, || false).unwrap();
    for (i, data) in slices.iter().enumerate().skip(2) {
        repair.feed(i, data, || false).unwrap();
    }
    let output = repair.finish(|| false).unwrap();
    assert_eq!(output.iter().map(|o| o.index).collect::<Vec<_>>(), [0, 1]);
    for output in output {
        assert_eq!(output.data, slices[output.index]);
    }
    assert!(matches!(
        Repair::new(size, &inputs, &[0, 1], &rows[..2], LIMIT, || false),
        Err(Error::InsufficientRecovery)
    ));
}

#[test]
fn verifies_reconstructed_bytes_even_when_packet_md5_is_valid() {
    let (size, inputs, slices, _) = fixture();
    let index = read(INDEX);
    let mut packet = packets()
        .into_iter()
        .find(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .unwrap()
        .to_vec();
    packet[68] ^= 1;
    rehash(&mut packet);
    let rows = [Recovery::read(&packet, index.set_id.unwrap(), size).unwrap()];
    let mut repair = Repair::new(size, &inputs, &[0], &rows, LIMIT, || false).unwrap();
    for (i, data) in slices.iter().enumerate().skip(1) {
        repair.feed(i, data, || false).unwrap();
    }
    assert!(matches!(
        repair.finish(|| false),
        Err(Error::Slice { index: 0, .. })
    ));
}

#[test]
fn cancellation_after_a_partial_feed_prevents_reuse() {
    let (size, inputs, slices, rows) = fixture();
    let mut repair = Repair::new(size, &inputs, &[0, 1], &rows, LIMIT, || false).unwrap();
    assert_eq!((size, slices[2].len()), (4096, 4096));
    let calls = std::cell::Cell::new(0);
    // Calls: feed, checksum, first row entry and chunk, then the second row entry.
    let result = repair.feed(2, &slices[2], || {
        let count = calls.get();
        calls.set(count + 1);
        count >= 4
    });
    assert!(matches!(result, Err(Error::Cancelled)));
    assert!(matches!(
        repair.feed(2, &slices[2], || false),
        Err(Error::Cancelled)
    ));
    assert!(matches!(repair.finish(|| false), Err(Error::Cancelled)));
}

#[test]
fn workspace_limit_is_checked_before_reconstruction() {
    let (size, inputs, _, rows) = fixture();
    let Err(Error::Memory { required, .. }) =
        Repair::new(size, &inputs, &[0, 1], &rows, 0, || false)
    else {
        panic!("expected workspace limit");
    };
    assert!(Repair::new(size, &inputs, &[0, 1], &rows, required, || false).is_ok());
    assert!(matches!(
        Repair::new(size, &inputs, &[0, 1], &rows, required - 1, || false),
        Err(Error::Memory { .. })
    ));
    assert!(
        Repair::new(4, &[], &[], &[], 0, || false)
            .unwrap()
            .finish(|| false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_panicking_callback_cannot_leave_partial_rows_reusable() {
    let (size, inputs, slices, rows) = fixture();
    let mut repair = Repair::new(size, &inputs, &[0, 1], &rows, LIMIT, || false).unwrap();
    assert_eq!((size, slices[2].len()), (4096, 4096));
    let calls = std::cell::Cell::new(0);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = repair.feed(2, &slices[2], || {
            let count = calls.get();
            calls.set(count + 1);
            assert!(count < 4, "callback failure after the first row");
            false
        });
    }));
    assert!(result.is_err());
    assert!(matches!(repair.finish(|| false), Err(Error::Cancelled)));
}

#[test]
fn packets_from_different_recovery_sets_cannot_be_combined() {
    let (size, inputs, _, rows) = fixture();
    let mut packet = packets()
        .into_iter()
        .find(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .unwrap()
        .to_vec();
    packet[32..48].copy_from_slice(&[9; 16]);
    rehash(&mut packet);
    let foreign = Recovery::read(&packet, [9; 16], size).unwrap();
    assert!(matches!(
        Repair::new(size, &inputs, &[0], &[rows[0], foreign], LIMIT, || false),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn in_place_striped_finish_and_from_owned_reconstruct_multi_stripe_and_fixture_slices() {
    // Multi-slice par2cmdline fixture through `Repair::from_owned`.
    let (size, inputs, slices, rows) = fixture();
    let owned: Vec<_> = rows.iter().map(|r| r.to_owned_row().unwrap()).collect();
    let missing = [0, 13, 26];
    let mut repair = Repair::from_owned(size, &inputs, &missing, owned, LIMIT, || false).unwrap();
    for (index, bytes) in slices.iter().enumerate() {
        if !missing.contains(&index) {
            repair.feed(index, bytes, || false).unwrap();
        }
    }
    let output = repair.finish(|| false).unwrap();
    for (actual, &index) in output.iter().zip(&missing) {
        assert_eq!(actual.index, index);
        assert_eq!(actual.data, slices[index]);
    }

    // Multi-stripe slice (200,004 bytes = 3 x 64 KiB + 3,396 trailing bytes) with an odd
    // final slice, proving workspace stays well below 2x slice_size.
    let big = 200_004usize;
    let s0: Vec<u8> = (0..big).map(|i| (i * 17 + 3).to_le_bytes()[0]).collect();
    let s1: Vec<u8> = (0..big).map(|i| (i * 29 + 11).to_le_bytes()[0]).collect();
    let s2: Vec<u8> = (0..big - 5)
        .map(|i| (i * 43 + 7).to_le_bytes()[0])
        .collect();
    let mut xor = vec![0u8; big];
    for i in 0..big {
        xor[i] = s0[i] ^ s1[i] ^ s2.get(i).copied().unwrap_or(0);
    }
    let set = [42u8; 16];
    let mut rest = [
        set.as_slice(),
        b"PAR 2.0\0RecvSlic",
        &0u32.to_le_bytes(),
        &xor,
    ]
    .concat();
    let mut pkt = [
        b"PAR2\0PKT".as_slice(),
        &(32 + rest.len() as u64).to_le_bytes(),
        &Md5::digest(&rest),
        &rest,
    ]
    .concat();
    rest.clear();
    let rec = Recovery::read(&pkt, set, big)
        .unwrap()
        .to_owned_row()
        .unwrap();
    pkt.clear();
    let big_inputs = [
        Input {
            length: s0.len(),
            checksum: infinidysk_par2::Slice::checksum(big as u64, &s0).unwrap(),
        },
        Input {
            length: s1.len(),
            checksum: infinidysk_par2::Slice::checksum(big as u64, &s1).unwrap(),
        },
        Input {
            length: s2.len(),
            checksum: infinidysk_par2::Slice::checksum(big as u64, &s2).unwrap(),
        },
    ];
    let mut repair = Repair::from_owned(big, &big_inputs, &[2], vec![rec], big + 100_000, || false)
        .expect("in-place striped finish fits well below 2x slice_size");
    assert!(repair.workspace_bytes() < 2 * big);
    repair.feed(0, &s0, || false).unwrap();
    repair.feed(1, &s1, || false).unwrap();
    let recovered = repair.finish(|| false).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].index, 2);
    assert_eq!(recovered[0].data, s2);
}
