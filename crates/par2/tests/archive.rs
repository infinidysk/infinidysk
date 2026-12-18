//! Canonical critical sets and exact recovery packets kept after provider parity expires.

use infinidysk_par2::{CriticalSet, Error, OwnedRecovery, Rank, Reader, read};
use md5::{Digest, Md5};

const INDEX: &[u8] = include_bytes!("fixtures/set.par2");
const VOLUME: &[u8] = include_bytes!("fixtures/set.vol0+3.par2");
const ODD: &[u8] = include_bytes!("fixtures/odd.par2");

/// Splits a PAR2 file into its packets, which these fixtures hold back to back.
fn packets(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = usize::try_from(u64::from_le_bytes(
            bytes[at + 8..at + 16].try_into().expect("8-byte length"),
        ))
        .expect("fixture packets fit in memory");
        out.push(&bytes[at..at + len]);
        at += len;
    }
    out
}

fn kind(packet: &[u8]) -> &[u8] {
    &packet[48..64]
}

fn reader(parts: &[&[u8]]) -> Reader {
    let mut reader = Reader::default();
    for part in parts {
        reader.push(part);
        reader.end_volume();
    }
    reader
}

fn set() -> [u8; 16] {
    read(INDEX).set_id.expect("the fixture names its set")
}

#[test]
fn critical_set_is_main_then_each_files_description_and_checksums_in_main_order() {
    let critical = reader(&[INDEX]).critical_set(set(), usize::MAX).unwrap();
    assert_eq!(
        (critical.set(), critical.slice_size(), critical.sources()),
        (set(), 4096, 2)
    );
    let kinds: Vec<_> = packets(critical.as_bytes()).into_iter().map(kind).collect();
    assert_eq!(
        kinds,
        [
            b"PAR 2.0\0Main\0\0\0\0".as_slice(),
            b"PAR 2.0\0FileDesc",
            b"PAR 2.0\0IFSC\0\0\0\0",
            b"PAR 2.0\0FileDesc",
            b"PAR 2.0\0IFSC\0\0\0\0",
        ]
    );
    // Each file's two packets name the same file, in Main's order.
    let main = packets(critical.as_bytes())[0];
    let ids: Vec<_> = main[76..].chunks(16).collect();
    for (i, pair) in packets(critical.as_bytes())[1..].chunks(2).enumerate() {
        assert_eq!(&pair[0][64..80], ids[i]);
        assert_eq!(&pair[1][64..80], ids[i]);
    }
    // Repeats across volumes and the posting's own packet order do not change the bytes.
    let again = reader(&[VOLUME, INDEX, VOLUME])
        .critical_set(set(), usize::MAX)
        .unwrap();
    assert_eq!(again, critical);
    assert_eq!(
        CriticalSet::parse(critical.as_bytes(), set()).unwrap(),
        critical
    );
    // A seed parsed from the copy plans the same repair set as the posting.
    let seeded = reader(&[critical.as_bytes()]);
    let posted = reader(&[INDEX]);
    let (a, b) = (
        seeded.repair_set(set()).unwrap(),
        posted.repair_set(set()).unwrap(),
    );
    assert_eq!(a.inputs().unwrap().len(), b.inputs().unwrap().len());
    assert_eq!(a.sources()[1].file, b.sources()[1].file);
}

#[test]
fn critical_set_needs_complete_metadata_and_a_byte_allowance() {
    let posted = packets(INDEX);
    let without_ifsc: Vec<u8> = posted
        .iter()
        .filter(|p| kind(p) != b"PAR 2.0\0IFSC\0\0\0\0")
        .flat_map(|p| p.iter().copied())
        .collect();
    assert!(
        reader(&[&without_ifsc])
            .critical_set(set(), usize::MAX)
            .is_err()
    );
    let without_main: Vec<u8> = posted[1..].concat();
    assert!(
        reader(&[&without_main])
            .critical_set(set(), usize::MAX)
            .is_err()
    );
    let full = reader(&[INDEX]).critical_set(set(), usize::MAX).unwrap();
    let length = full.as_bytes().len();
    assert_eq!(
        reader(&[INDEX]).critical_set(set(), length - 1),
        Err(Error::Memory {
            required: length,
            limit: length - 1
        })
    );
}

#[test]
fn a_stored_critical_set_must_be_exactly_canonical() {
    let critical = reader(&[INDEX]).critical_set(set(), usize::MAX).unwrap();
    let bytes = critical.as_bytes();
    let parts = packets(bytes);
    let creator = packets(INDEX)
        .into_iter()
        .find(|p| kind(p) == b"PAR 2.0\0Creator\0")
        .unwrap();
    let recovery = packets(VOLUME)[0];
    let mut flipped = bytes.to_vec();
    flipped[200] ^= 1;
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("trailing byte", [bytes, &[0]].concat()),
        ("trailing zero padding", [bytes, &[0; 64]].concat()),
        ("leading garbage", [&[7u8; 9], bytes].concat()),
        ("repeated packet", [bytes, parts[1]].concat()),
        ("creator packet", [bytes, creator].concat()),
        ("recovery packet", [bytes, recovery].concat()),
        ("posted order", INDEX[..1064].to_vec()),
        (
            "swapped description and checksums",
            [parts[0], parts[2], parts[1], parts[3], parts[4]].concat(),
        ),
        ("missing last file", parts[..3].concat()),
        ("corrupt packet", flipped),
        ("truncated", bytes[..bytes.len() - 4].to_vec()),
        ("empty", Vec::new()),
        ("another set", ODD.to_vec()),
    ];
    for (name, case) in cases {
        assert!(
            CriticalSet::parse(&case, set()).is_err(),
            "{name} was accepted"
        );
    }
    let other = read(ODD).set_id.unwrap();
    assert!(
        CriticalSet::parse(bytes, other).is_err(),
        "wrong expected set"
    );
}

#[test]
fn recovery_packets_round_trip_exactly_and_reject_damage() {
    let reader = reader(&[INDEX, VOLUME, VOLUME]);
    let kept = reader.recovery_packets(set(), 4096).unwrap();
    let posted: Vec<_> = packets(VOLUME)
        .into_iter()
        .filter(|p| kind(p) == b"PAR 2.0\0RecvSlic")
        .collect();
    assert_eq!(kept, posted, "each exponent once, exactly as posted");
    for packet in &kept {
        let row = OwnedRecovery::from_packet(packet.to_vec(), set(), 4096).unwrap();
        assert_eq!(row.to_packet().unwrap(), *packet);
        assert_eq!(row.data(), &packet[68..]);
        assert!(!reader.contradicts(&row.as_recovery()));
        // The same exponent with another payload contradicts what the reader saw.
        let mut other = packet.to_vec();
        other[68] ^= 1;
        other[64..68].copy_from_slice(&(row.exponent() + 65_535).to_le_bytes());
        let digest: [u8; 16] = Md5::digest(&other[32..]).into();
        other[16..32].copy_from_slice(&digest);
        let other = OwnedRecovery::from_packet(other, set(), 4096).unwrap();
        assert!(reader.contradicts(&other.as_recovery()));
    }
    assert!(reader.recovery_packets(set(), 4097).is_err());
    assert_eq!(reader.recovery_packets(set(), 8192).unwrap().len(), 0);
    let mut corrupt = posted[0].to_vec();
    corrupt[100] ^= 1;
    assert!(OwnedRecovery::from_packet(corrupt, set(), 4096).is_err());
    assert!(OwnedRecovery::from_packet(posted[0].to_vec(), [9; 16], 4096).is_err());
    assert!(OwnedRecovery::from_packet(posted[0].to_vec(), set(), 4092).is_err());
    assert!(OwnedRecovery::from_packet(posted[0][..100].to_vec(), set(), 4096).is_err());
}

#[test]
fn a_collecting_reader_keeps_only_new_rows_of_its_set_up_to_its_limit() {
    let mut collecting = Reader::collecting(set(), 4096, 1, &[65_535]);
    collecting.push(INDEX);
    collecting.end_volume();
    collecting.push(VOLUME);
    collecting.end_volume();
    assert!(collecting.complete());
    assert_eq!(collecting.collected(), 1);
    let kept = collecting.recovery_packets(set(), 4096).unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        &kept[0][64..68],
        1u32.to_le_bytes(),
        "exponent 0 was skipped"
    );
    // Metadata is still read, so the collector can name the set it found.
    assert!(collecting.critical_set(set(), usize::MAX).is_ok());
    let buffer = kept[0].as_ptr();
    // Even if the next volume will not fit, return the original allocation.
    let limit = collecting.retained_bytes();
    assert!(collecting.push_retained(VOLUME, limit).is_err());
    assert_eq!(collecting.into_collected().unwrap()[0].as_ptr(), buffer);
    let mut other = Reader::collecting([3; 16], 4096, 16, &[]);
    other.push(VOLUME);
    other.end_volume();
    assert_eq!(other.collected(), 0);
    assert_eq!(other.recovery_packets(set(), 4096).unwrap().len(), 0);
}

#[test]
fn rank_checks_a_row_before_it_is_read() {
    let missing = [0, 1];
    let mut rank = Rank::new(&missing).unwrap();
    assert!(rank.adds(0));
    assert!(rank.adds(0), "a check leaves the rank unchanged");
    let reader = reader(&[INDEX, VOLUME]);
    let rows = reader.recovery_slices(set(), 4096).unwrap();
    assert!(rank.add(&rows[0]));
    assert!(!rank.adds(rows[0].exponent()));
    assert!(!rank.adds(rows[0].exponent() + 65_535));
    assert!(rank.adds(rows[1].exponent()));
}
