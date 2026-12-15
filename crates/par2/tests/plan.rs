use infinidysk_par2::{Reader, Repair, hash_16k, read};
use md5::{Digest, Md5};

const INDEX: &[u8] = include_bytes!("fixtures/set.par2");
const VOLUME: &[u8] = include_bytes!("fixtures/set.vol0+3.par2");

fn reader() -> Reader {
    let mut reader = Reader::default();
    reader.push(INDEX);
    reader.push(VOLUME);
    reader
}

#[test]
fn verification_without_first_file_checksums_keeps_global_source_indices() {
    let complete = reader();
    let id = read(INDEX).set_id.unwrap();
    let full = complete.repair_set(id).unwrap();
    let first = &full.sources()[0];
    let second_start = first.slices.end;
    let mut reader = Reader::default();
    for p in packets(INDEX) {
        if &p[48..64] == b"PAR 2.0\0IFSC\0\0\0\0" && p[64..80] == first.file.id {
            continue;
        }
        reader.push(p);
    }
    let set = reader.verification_set(id).unwrap();
    assert!(set.inputs().is_none());
    assert_eq!(set.source(0), full.source(0));
    assert_eq!(set.source(second_start), full.source(second_start));
    assert_eq!(set.sources()[0].slices, first.slices);
}

#[test]
fn a_damaged_recovery_header_does_not_hide_later_packets_in_the_volume() {
    let at = VOLUME
        .windows(16)
        .position(|w| w == b"PAR 2.0\0RecvSlic")
        .unwrap()
        - 48;
    let mut header = VOLUME[at..at + 64].to_vec();
    header[8..16].copy_from_slice(&(1u64 << 40).to_le_bytes());
    let mut volume = header;
    volume.extend_from_slice(INDEX);
    let mut damaged = Reader::default();
    damaged.push(&volume);
    damaged.end_volume();
    let id = read(INDEX).set_id.unwrap();
    assert_eq!(damaged.verification_set(id).unwrap().sources().len(), 2);
    damaged.push(VOLUME);
    let set = damaged.repair_set(id).unwrap();
    assert_eq!(set.inputs().unwrap().len(), 27);
    assert_eq!(set.recovery().len(), 3);
}

#[test]
fn plans_and_reconstructs_a_complete_independent_set() {
    let reader = reader();
    let set = reader.repair_set(read(INDEX).set_id.unwrap()).unwrap();
    assert_eq!(set.sources().len(), 2);
    assert_eq!(set.inputs().unwrap().len(), 27);
    assert_eq!(set.recovery().len(), 3);
    let mut repair = Repair::new(
        set.slice_size(),
        set.inputs().unwrap(),
        &[0, 26],
        set.recovery(),
        2_000_000,
        || false,
    )
    .unwrap();
    for (i, input) in set.inputs().unwrap().iter().enumerate() {
        let (source, range) = set.source(i).unwrap();
        assert_eq!(range.end - range.start, input.length as u64);
        let data: Vec<u8> = (range.start..range.end)
            .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
            .collect();
        assert!(range.end <= set.sources()[source].file.length);
        if i != 0 && i != 26 {
            repair.feed(i, &data, || false).unwrap();
        }
    }
    let recovered = repair.finish(|| false).unwrap();
    assert_eq!(
        recovered.iter().map(|r| r.index).collect::<Vec<_>>(),
        [0, 26]
    );
    for recovered in recovered {
        let (_, range) = set.source(recovered.index).unwrap();
        let expected: Vec<u8> = (range.start..range.end)
            .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
            .collect();
        assert_eq!(recovered.data, expected);
    }
    assert!(set.source(27).is_none());
}

#[test]
fn maps_slice_crossings_to_whole_source_article_ranges() {
    let reader = reader();
    let set = reader.repair_set(read(INDEX).set_id.unwrap()).unwrap();
    let source = &set.sources()[0];
    let mut lengths = vec![3000; usize::try_from(source.file.length / 3000).unwrap()];
    let tail = u32::try_from(source.file.length % 3000).unwrap();
    if tail != 0 {
        lengths.push(tail);
    }
    let parts = set.articles(source.slices.start + 1, &lengths).unwrap();
    assert_eq!(parts, [(1, 1096..3000), (2, 0..2192)]);
    assert!(set.articles(source.slices.start, &[1]).is_err());
}

#[test]
fn source_identity_uses_the_par2_description() {
    let reader = reader();
    let set = reader.repair_set(read(INDEX).set_id.unwrap()).unwrap();
    for source in set.sources() {
        let data: Vec<u8> = (0..source.file.length.min(16_384))
            .map(|i| ((i * 31 + i / 251) % 256).to_le_bytes()[0])
            .collect();
        assert_eq!(source.file.hash_16k, hash_16k(&data));
    }
}

fn packets(mut data: &[u8]) -> Vec<&[u8]> {
    let mut result = Vec::new();
    while !data.is_empty() {
        let size = usize::try_from(u64::from_le_bytes(
            data[8..16].try_into().expect("complete fixture header"),
        ))
        .expect("small fixture packet");
        result.push(&data[..size]);
        data = &data[size..];
    }
    result
}

fn packet(set: [u8; 16], kind: &[u8; 16], body: &[u8]) -> Vec<u8> {
    let mut rest = [set.as_slice(), kind, body].concat();
    rest.resize(rest.len().next_multiple_of(4), 0);
    [
        b"PAR2\0PKT".as_slice(),
        &(32 + rest.len() as u64).to_le_bytes(),
        &Md5::digest(&rest),
        &rest,
    ]
    .concat()
}

fn rehash(packet: &mut [u8]) {
    let hash = Md5::digest(&packet[32..]);
    packet[16..32].copy_from_slice(&hash);
}

#[test]
fn bounded_reader_admits_minimum_size_packets_up_to_the_limit() {
    let data = packet([1; 16], &[0; 16], &[]).repeat(33);
    let mut reader = Reader::default();
    for chunk in data.chunks(63) {
        assert!(reader.push_bounded(chunk, data.len()));
    }
    assert!(!reader.push_bounded(&[0], data.len()));
    assert_eq!(reader.buffered(), data.len());
    assert_eq!(reader.sets(), [[1; 16]]);
}

fn main_packet() -> &'static [u8] {
    packets(INDEX)
        .into_iter()
        .find(|p| &p[48..64] == b"PAR 2.0\0Main\0\0\0\0")
        .expect("fixture Main packet")
}

#[test]
fn recovery_packets_do_not_imply_that_metadata_is_complete() {
    let set = read(INDEX).set_id.unwrap();
    let mut reader = Reader::default();
    for p in packets(VOLUME).into_iter().rev() {
        reader.push(p);
    }
    assert!(reader.reached_recovery());
    // Omit descriptors first; recover them from a different volume afterwards.
    let mut partial = Reader::default();
    for p in packets(VOLUME) {
        if &p[48..64] != b"PAR 2.0\0FileDesc" {
            partial.push(p);
        }
    }
    assert!(partial.reached_recovery());
    assert!(partial.repair_set(set).is_err());
    for p in packets(INDEX).into_iter().rev() {
        for bytes in p.chunks(7) {
            partial.push(bytes);
        }
    }
    let complete = partial.repair_set(set).unwrap();
    assert_eq!(complete.inputs().unwrap().len(), 27);
    assert_eq!(complete.recovery().len(), 3);
    assert_eq!(reader.repair_set(set).unwrap().inputs().unwrap().len(), 27);
}

#[test]
fn non_recoverable_files_do_not_shift_global_slice_indices() {
    let set = read(INDEX).set_id.unwrap();
    let mut main = main_packet().to_vec();
    main[72..76].copy_from_slice(&1u32.to_le_bytes());
    rehash(&mut main);
    let mut reader = Reader::default();
    reader.push(&main);
    for p in packets(INDEX) {
        if &p[48..64] != b"PAR 2.0\0Main\0\0\0\0" {
            reader.push(p);
        }
    }
    let plan = reader.repair_set(set).unwrap();
    assert_eq!(reader.index().files.len(), 2);
    assert_eq!(plan.sources().len(), 1);
    assert_eq!(plan.sources()[0].file.id.as_slice(), &main[76..92]);
    assert_eq!(plan.sources()[0].slices, 0..plan.inputs().unwrap().len());
    assert!(plan.recovery().is_empty());
}

#[test]
fn empty_source_files_need_no_ifsc_or_global_slice() {
    let set = read(INDEX).set_id.unwrap();
    let empty_id = [42; 16];
    let original = main_packet();
    let body = [
        &original[64..72],
        &3u32.to_le_bytes(),
        &empty_id,
        &original[76..],
    ]
    .concat();
    let empty = [
        empty_id.as_slice(),
        Md5::digest(b"").as_slice(),
        Md5::digest(b"").as_slice(),
        &0u64.to_le_bytes(),
        b"empty.bin",
    ]
    .concat();
    let mut reader = Reader::default();
    reader.push(&packet(set, b"PAR 2.0\0Main\0\0\0\0", &body));
    reader.push(&packet(set, b"PAR 2.0\0FileDesc", &empty));
    for p in packets(INDEX) {
        if &p[48..64] != b"PAR 2.0\0Main\0\0\0\0" {
            reader.push(p);
        }
    }
    let plan = reader.repair_set(set).unwrap();
    assert_eq!(plan.sources()[0].slices, 0..0);
    assert_eq!(plan.source(0).unwrap().0, 1);
    assert_eq!(plan.inputs().unwrap().len(), 27);
}

#[test]
fn conflicting_descriptions_and_slice_checksums_are_rejected() {
    let set = read(INDEX).set_id.unwrap();
    for kind in [b"PAR 2.0\0FileDesc", b"PAR 2.0\0IFSC\0\0\0\0"] {
        let mut conflicting = packets(INDEX)
            .into_iter()
            .find(|p| &p[48..64] == kind)
            .unwrap()
            .to_vec();
        conflicting[80] ^= 1;
        rehash(&mut conflicting);
        let mut reader = reader();
        reader.push(&conflicting);
        assert!(reader.repair_set(set).is_err());
    }
}

#[test]
fn missing_or_malformed_metadata_cannot_be_used_for_repair() {
    let set = read(INDEX).set_id.unwrap();
    for omitted in [
        b"PAR 2.0\0Main\0\0\0\0",
        b"PAR 2.0\0FileDesc",
        b"PAR 2.0\0IFSC\0\0\0\0",
    ] {
        let mut reader = Reader::default();
        for p in packets(INDEX) {
            if &p[48..64] != omitted {
                reader.push(p);
            }
        }
        assert!(reader.repair_set(set).is_err());
    }
    let original = main_packet();
    for body in [
        original[64..].iter().copied().chain([0; 4]).collect(),
        [0u64.to_le_bytes().as_slice(), &original[72..]].concat(),
        [5u64.to_le_bytes().as_slice(), &original[72..]].concat(),
        [&original[64..72], &3u32.to_le_bytes(), &original[76..]].concat(),
        [&original[64..92], &original[76..92]].concat(),
        [
            &original[64..72],
            &1u32.to_le_bytes(),
            &original[76..92],
            &original[76..92],
        ]
        .concat(),
    ] {
        let mut reader = Reader::default();
        reader.push(&packet(set, b"PAR 2.0\0Main\0\0\0\0", &body));
        for p in packets(INDEX) {
            if &p[48..64] != b"PAR 2.0\0Main\0\0\0\0" {
                reader.push(p);
            }
        }
        assert!(reader.repair_set(set).is_err());
    }
}

#[test]
fn identical_and_equivalent_recovery_rows_are_deduplicated() {
    let set = read(INDEX).set_id.unwrap();
    let zero = packets(VOLUME)
        .into_iter()
        .find(|p| &p[48..64] == b"PAR 2.0\0RecvSlic" && p[64..68] == [0; 4])
        .unwrap();
    let mut equivalent = zero.to_vec();
    equivalent[64..68].copy_from_slice(&65_535u32.to_le_bytes());
    rehash(&mut equivalent);
    let mut reader = reader();
    reader.push(VOLUME);
    reader.push(&equivalent);
    assert_eq!(reader.repair_set(set).unwrap().recovery().len(), 3);
    equivalent[68] ^= 1;
    rehash(&mut equivalent);
    reader.push(&equivalent);
    assert!(reader.repair_set(set).is_err());
}

#[test]
fn mixed_sets_are_selected_by_identity_and_never_combined() {
    let mut reader = Reader::default();
    let odd = include_bytes!("fixtures/odd.par2");
    reader.push(odd);
    reader.push(include_bytes!("fixtures/odd.vol5+3.par2"));
    reader.push(INDEX);
    reader.push(VOLUME);
    let small = reader.repair_set(read(odd).set_id.unwrap()).unwrap();
    let large = reader.repair_set(read(INDEX).set_id.unwrap()).unwrap();
    assert_eq!(small.slice_size(), 128);
    assert_eq!(large.slice_size(), 4096);
    assert_eq!(small.recovery().len(), 3);
    assert_eq!(large.recovery().len(), 3);
    assert!(reader.repair_set([0; 16]).is_err());
}

#[test]
fn all_slice_ranges_cover_exact_source_bytes_with_zero_length_articles() {
    let reader = reader();
    let set = reader.repair_set(read(INDEX).set_id.unwrap()).unwrap();
    for source in set.sources() {
        let mut lengths: Vec<u32> = (0..source.file.length)
            .step_by(7000)
            .flat_map(|offset| {
                [
                    0,
                    u32::try_from((source.file.length - offset).min(7000)).unwrap(),
                ]
            })
            .collect();
        lengths.push(0);
        for index in source.slices.clone() {
            let (_, range) = set.source(index).unwrap();
            let parts = set.articles(index, &lengths).unwrap();
            let mut next = range.start;
            for (i, data) in parts {
                let begin: u64 = lengths[..i].iter().map(|&n| u64::from(n)).sum();
                assert_eq!(begin + data.start as u64, next);
                assert!(data.end as u64 <= u64::from(lengths[i]));
                next = begin + data.end as u64;
            }
            assert_eq!(next, range.end);
        }
    }
}

#[test]
fn short_odd_final_slices_map_only_real_source_bytes() {
    let index = include_bytes!("fixtures/odd.par2");
    let mut reader = Reader::default();
    reader.push(index);
    let set = reader.repair_set(read(index).set_id.unwrap()).unwrap();
    for source in set.sources() {
        let last = source.slices.end - 1;
        let (_, range) = set.source(last).unwrap();
        assert_eq!(range.end, source.file.length);
        assert_eq!(range.end - range.start, source.file.length % 128);
        let length = u32::try_from(source.file.length).unwrap();
        assert_eq!(
            set.articles(last, &[length]).unwrap(),
            [(
                0,
                usize::try_from(range.start).unwrap()..usize::try_from(range.end).unwrap()
            )]
        );
    }
}

#[test]
fn accepts_the_input_limit_and_rejects_larger_descriptions_before_building_inputs() {
    let set = [11; 16];
    let file_id = [22; 16];
    let main = [4u64.to_le_bytes().as_slice(), &1u32.to_le_bytes(), &file_id].concat();
    let checksums = [Md5::digest([0; 4]).as_slice(), &[0; 4]].concat();
    let ifsc = [file_id.as_slice(), checksums.repeat(32_768).as_slice()].concat();
    for length in [131_072u64, 131_073, u64::MAX] {
        let desc = [
            file_id.as_slice(),
            &[0; 16],
            &[0; 16],
            &length.to_le_bytes(),
            b"a.bin",
        ]
        .concat();
        let mut reader = Reader::default();
        reader.push(&packet(set, b"PAR 2.0\0Main\0\0\0\0", &main));
        reader.push(&packet(set, b"PAR 2.0\0FileDesc", &desc));
        reader.push(&packet(set, b"PAR 2.0\0IFSC\0\0\0\0", &ifsc));
        let plan = reader.repair_set(set);
        if length == 131_072 {
            let plan = plan.unwrap();
            assert_eq!(plan.inputs().unwrap().len(), 32_768);
            assert_eq!(plan.source(32_767), Some((0, 131_068..131_072)));
        } else {
            assert!(plan.is_err());
        }
    }
}

#[test]
fn conflicting_main_packets_are_not_resolved_by_input_order() {
    let set = read(INDEX).set_id.unwrap();
    let mut different = main_packet().to_vec();
    different[64..72].copy_from_slice(&8192u64.to_le_bytes());
    rehash(&mut different);
    for reverse in [false, true] {
        let mut reader = Reader::default();
        if reverse {
            reader.push(&different);
        }
        reader.push(INDEX);
        if !reverse {
            reader.push(&different);
        }
        assert!(reader.repair_set(set).is_err());
    }
}

#[test]
fn unicode_names_and_duplicate_display_names_do_not_change_source_identity() {
    let mut reader = reader();
    let set = read(INDEX).set_id.unwrap();
    let files = read(INDEX).files;
    for file in &files {
        let name: Vec<_> = "source.bin"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let body = [file.id.as_slice(), &name].concat();
        reader.push(&packet(set, b"PAR 2.0\0UniFileN", &body));
    }
    let plan = reader.repair_set(set).unwrap();
    assert_eq!(plan.sources().len(), 2);
    for (source, original) in plan.sources().iter().zip(&files) {
        assert_eq!(source.file.name, "source.bin");
        assert_eq!(source.file.id, original.id);
    }
}

#[test]
fn incomplete_and_corrupt_recovery_packets_are_never_counted() {
    let set = read(INDEX).set_id.unwrap();
    let row = packets(VOLUME)
        .into_iter()
        .find(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .unwrap();
    let mut reader = Reader::default();
    reader.push(INDEX);
    reader.push(&row[..68]);
    assert!(reader.reached_recovery());
    assert!(reader.repair_set(set).unwrap().recovery().is_empty());
    reader.push(&row[68..]);
    assert_eq!(reader.repair_set(set).unwrap().recovery().len(), 1);
    reader.push(&packet(set, b"PAR 2.0\0RecvSlic", &[0; 8]));
    assert_eq!(reader.repair_set(set).unwrap().recovery().len(), 1);
    let mut wrong = row.to_vec();
    wrong[68] ^= 1;
    reader.push(&wrong);
    assert_eq!(reader.repair_set(set).unwrap().recovery().len(), 1);
}

#[test]
fn tolerant_indexing_keeps_available_descriptors_when_repair_metadata_is_incomplete() {
    let set = read(INDEX).set_id.unwrap();
    let first_id = &main_packet()[76..92];
    let mut reader = Reader::default();
    for p in packets(INDEX) {
        if &p[48..64] != b"PAR 2.0\0FileDesc" || &p[64..80] != first_id {
            reader.push(p);
        }
    }
    let index = reader.index();
    assert_eq!(index.files.len(), 1);
    assert_ne!(index.files[0].id.as_slice(), first_id);
    assert!(reader.repair_set(set).is_err());
}

#[test]
fn repeated_volumes_keep_each_packet_once() {
    let set = read(INDEX).set_id.unwrap();
    let mut reader = Reader::default();
    reader.push(INDEX);
    reader.end_volume();
    reader.push(VOLUME);
    reader.end_volume();
    let once = reader.retained_bytes();
    for _ in 0..100 {
        let start = reader.buffered();
        for piece in VOLUME.chunks(700) {
            reader.push(piece);
        }
        reader.end_volume();
        // Every packet of the copy is a repeat, yet the copy still names its set.
        assert_eq!(reader.volume_set(start), Some(set));
    }
    // Only a record of each volume's first packet grows, not the 1.4 MB pushed.
    assert!(reader.retained_bytes() < once + 8 * 1024);
    assert_eq!(reader.buffered(), INDEX.len() + 101 * VOLUME.len());
    assert_eq!(reader.repair_set(set).unwrap().recovery().len(), 3);
}

#[test]
fn a_recovery_limit_drops_later_rows_but_keeps_metadata() {
    let set = read(INDEX).set_id.unwrap();
    let rows = packets(VOLUME)
        .into_iter()
        .filter(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .collect::<Vec<_>>();
    let one_row = rows[0].len() + size_of::<Vec<u8>>();
    for (limit, kept) in [(0, 0), (one_row - 1, 0), (one_row, 1), (usize::MAX, 3)] {
        let mut reader = Reader::with_recovery_limit(limit);
        // Recovery data first, so it would be read before the metadata it could crowd out.
        reader.push(VOLUME);
        reader.push(INDEX);
        let plan = reader.repair_set(set).unwrap();
        assert_eq!(plan.inputs().unwrap().len(), 27);
        assert_eq!(plan.recovery().len(), kept, "limit {limit}");
        assert_eq!(reader.sets(), [set]);
    }
}

#[test]
fn conflicting_recovery_rows_are_rejected_even_past_the_recovery_limit() {
    let set = read(INDEX).set_id.unwrap();
    let rows = packets(VOLUME)
        .into_iter()
        .filter(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .collect::<Vec<_>>();
    // Equivalent normalized exponent (exp + 65_535) with altered payload bytes.
    let mut conflicting = rows[0].to_vec();
    let exp = u32::from_le_bytes(conflicting[64..68].try_into().unwrap());
    conflicting[64..68].copy_from_slice(&(exp + 65_535).to_le_bytes());
    conflicting[68] ^= 0xff;
    rehash(&mut conflicting);

    // Cap at one row so the conflicting packet arrives after the recovery cap is full,
    // and also at zero so neither packet's payload is retained.
    for limit in [0, rows[0].len() + size_of::<Vec<u8>>()] {
        let mut reader = Reader::with_recovery_limit(limit);
        reader.push(INDEX);
        reader.push(VOLUME);
        reader.push(&conflicting);
        assert!(matches!(
            reader.repair_set(set),
            Err(infinidysk_par2::Error::Invalid(
                "conflicting recovery slices"
            ))
        ));
    }
}

#[test]
fn required_metadata_evicts_optional_recovery_rows_and_keeps_conflict_detection() {
    let set = read(INDEX).set_id.unwrap();
    let odd = include_bytes!("fixtures/odd.par2");
    let other = read(odd).set_id.unwrap();
    let rows = packets(VOLUME)
        .into_iter()
        .filter(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .collect::<Vec<_>>();
    let mut reader = Reader::with_recovery_limit(usize::MAX);
    reader.push(VOLUME);
    reader.end_volume();
    assert_eq!(reader.repair_set(set).unwrap().recovery().len(), 3);
    let with_recovery = reader.retained_bytes();

    // Tight limit: holds the existing metadata + incoming `odd` metadata only after
    // evicting optional recovery payloads (too small if all three 4 KB rows stay).
    let tight = with_recovery - rows[0].len();
    assert!(
        reader.push_retained(odd, tight).is_ok(),
        "optional recovery rows must be evicted to admit late metadata"
    );
    reader.end_volume();
    assert!(reader.retained_bytes() <= tight);
    assert!(reader.repair_set(other).is_ok());
    assert!(reader.repair_set(set).unwrap().recovery().len() < 3);

    // Evicted rows still participate in conflict detection.
    let mut conflicting = rows[2].to_vec();
    conflicting[68] ^= 0xff;
    rehash(&mut conflicting);
    reader.push(&conflicting);
    assert!(matches!(
        reader.repair_set(set),
        Err(infinidysk_par2::Error::Invalid(
            "conflicting recovery slices"
        ))
    ));
}

#[test]
fn unsupported_packet_types_do_not_accumulate_in_retained_memory() {
    let mut reader = Reader::default();
    let set = [9u8; 16];
    for i in 0..200u32 {
        let mut body = vec![0u8; 4096];
        body[..4].copy_from_slice(&i.to_le_bytes());
        let creator = packet(set, b"PAR 2.0\0Creator\0", &body);
        reader.push(&creator);
    }
    reader.end_volume();
    assert_eq!(reader.sets(), [set]);
    // 800 KB of unique creator packets were verified; none of their payloads stay retained.
    assert!(
        reader.retained_bytes() < 2048,
        "retained {} bytes",
        reader.retained_bytes()
    );
}

#[test]
fn a_retained_limit_below_held_storage_refuses_input() {
    let mut empty = Reader::default();
    assert!(empty.push_retained(&[], 0).is_ok());
    let mut reader = Reader::default();
    assert!(reader.push_retained(&[0], 1).is_ok());
    // Held storage already exceeds the lowered limit, even though no growth is needed.
    assert!(matches!(
        reader.push_retained(&[], 0),
        Err(infinidysk_par2::Error::Memory { required, limit: 0 }) if required >= 1
    ));
    // The refusal is not recorded, so a larger limit still admits input.
    assert!(reader.complete());
    assert!(reader.push_retained(&[], 1).is_ok());
}

#[test]
fn a_retained_limit_refuses_packets_that_do_not_fit() {
    let mut reader = Reader::default();
    assert!(reader.push_retained(INDEX, INDEX.len() * 4).is_ok());
    assert!(reader.retained_bytes() <= INDEX.len() * 4);
    let mut small = Reader::default();
    // Input that does not fit is refused whole with required/limit details; reader stays usable.
    assert!(matches!(
        small.push_retained(INDEX, INDEX.len() / 2),
        Err(infinidysk_par2::Error::Memory { required, limit })
            if required == INDEX.len() && limit == INDEX.len() / 2
    ));
    assert!(small.complete());
    // Input fits, but the packets it holds do not.
    assert!(matches!(
        small.push_retained(INDEX, INDEX.len() + 64),
        Err(infinidysk_par2::Error::Memory { required, limit }) if required > limit
    ));
    assert!(!small.complete());
    assert!(matches!(
        small.memory_error(),
        Some(infinidysk_par2::Error::Memory { required, limit }) if required > limit
    ));
    // An incomplete reader refuses further input instead of planning from part of it.
    assert!(matches!(
        small.push_retained(&[], usize::MAX),
        Err(infinidysk_par2::Error::Memory { required, limit }) if required > limit
    ));
}

#[test]
fn recovery_reader_keeps_only_independent_target_rows_and_catches_seeded_conflicts() {
    let set = read(INDEX).set_id.unwrap();
    let odd = include_bytes!("fixtures/odd.par2");
    let odd_vol = include_bytes!("fixtures/odd.vol5+3.par2");
    let rows = packets(VOLUME)
        .into_iter()
        .filter(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .collect::<Vec<_>>();
    let slice_size = rows[0].len() - 68;

    // Seed discovery with `INDEX` plus one recovery row (exponent 0) under a zero-payload cap.
    let mut seed = Reader::with_recovery_limit(0);
    seed.push(INDEX);
    seed.push(rows[0]);
    seed.end_volume();

    // Missing slice 0 needs only 1 independent row. Unrelated sets, metadata, and extra rows
    // once full must not retain payload bytes.
    let missing = [0];
    let mut rank = infinidysk_par2::Rank::new(&missing).unwrap();
    let mut collector =
        infinidysk_par2::RecoveryReader::new(set, slice_size, &seed, 1_000_000).unwrap();
    collector
        .push_retained(odd, 1_000_000, &mut rank, &|| false)
        .unwrap();
    collector
        .push_retained(odd_vol, 1_000_000, &mut rank, &|| false)
        .unwrap();
    collector
        .push_retained(INDEX, 1_000_000, &mut rank, &|| false)
        .unwrap();
    assert_eq!(collector.rows_bytes(), 0);
    // Feed all three rows of `VOLUME`: row 0 was dropped during discovery, so it is
    // re-collected to satisfy rank, and rows 1..=2 are skipped once rank is full.
    collector
        .push_retained(VOLUME, 1_000_000, &mut rank, &|| false)
        .unwrap();
    collector.end_volume(&mut rank, &|| false).unwrap();
    assert!(rank.full());
    assert_eq!(collector.rows_bytes(), slice_size);
    let owned = collector.finish().unwrap();
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].data(), &rows[0][68..]);

    // A conflicting packet matching an exponent that discovery saw and dropped is rejected.
    let mut conflict = rows[0].to_vec();
    conflict[68] ^= 0xff;
    rehash(&mut conflict);
    let mut rank2 = infinidysk_par2::Rank::new(&missing).unwrap();
    let mut collector2 =
        infinidysk_par2::RecoveryReader::new(set, slice_size, &seed, 1_000_000).unwrap();
    assert!(matches!(
        collector2.push_retained(&conflict, 1_000_000, &mut rank2, &|| false),
        Err(infinidysk_par2::Error::Invalid(
            "conflicting recovery slices"
        ))
    ));
}

#[test]
fn recovery_reader_discards_dependent_rows_and_honors_cancellation() {
    let set = [11u8; 16];
    let slice_size = 256;
    let make_row = |exp: u32, fill: u8| {
        let mut body = Vec::with_capacity(4 + slice_size);
        body.extend_from_slice(&exp.to_le_bytes());
        body.resize(4 + slice_size, fill);
        packet(set, b"PAR 2.0\0RecvSlic", &body)
    };
    // Constants 0 and 5 are 2^1 and 2^11; exponents 0, 13_107, 26_214 are linearly dependent.
    let missing = [0, 5];
    let seed = Reader::default();
    let mut rank = infinidysk_par2::Rank::new(&missing).unwrap();
    let mut collector =
        infinidysk_par2::RecoveryReader::new(set, slice_size, &seed, 1_000_000).unwrap();
    for (exp, fill) in [(0, 1), (13_107, 2), (26_214, 3)] {
        collector
            .push_retained(&make_row(exp, fill), 1_000_000, &mut rank, &|| false)
            .unwrap();
    }
    assert!(!rank.full());
    assert_eq!(
        collector.rows_bytes(),
        slice_size,
        "dependent rows must not retain payload bytes"
    );
    // Exponent 1 completes rank.
    collector
        .push_retained(&make_row(1, 4), 1_000_000, &mut rank, &|| false)
        .unwrap();
    collector.end_volume(&mut rank, &|| false).unwrap();
    assert!(rank.full());
    let rows = collector.finish().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!([rows[0].exponent(), rows[1].exponent()], [0, 1]);

    // Cancellation stops scanning immediately.
    let mut rank2 = infinidysk_par2::Rank::new(&missing).unwrap();
    let mut cancelled =
        infinidysk_par2::RecoveryReader::new(set, slice_size, &seed, 1_000_000).unwrap();
    assert!(matches!(
        cancelled.push_retained(&make_row(0, 1), 1_000_000, &mut rank2, &|| true),
        Err(infinidysk_par2::Error::Cancelled)
    ));
}

#[test]
fn recovery_reader_streams_oversized_unrelated_and_dependent_packets_within_tight_budget() {
    let target_set = [0x42u8; 16];
    let other_set = [0x99u8; 16];
    let slice_size = 16 * 1024 * 1024;
    let make_row = |set: [u8; 16], exp: u32, payload_len: usize, fill: u8| {
        let mut body = vec![fill; 4 + payload_len];
        body[..4].copy_from_slice(&exp.to_le_bytes());
        packet(set, b"PAR 2.0\0RecvSlic", &body)
    };
    // Oversized 24 MiB unrelated recovery packet, followed by a 16 MiB target slice,
    // followed by a 16 MiB linearly dependent target slice (constants 0 & 5 -> exp 0 & 13_107).
    let unrelated = make_row(other_set, 0, 24 * 1024 * 1024, 0xaa);
    let wanted = make_row(target_set, 0, slice_size, 0x55);
    let dependent = make_row(target_set, 13_107, slice_size, 0x33);

    // Budget is 17 MiB: far smaller than the 24 MiB unrelated packet or a double-buffered
    // 32 MiB copy of the 16 MiB target slice.
    let limit = 17 * 1024 * 1024;
    let missing = [0, 5];
    let seed = Reader::default();
    let mut rank = infinidysk_par2::Rank::new(&missing).unwrap();
    let mut collector =
        infinidysk_par2::RecoveryReader::new(target_set, slice_size, &seed, limit).unwrap();

    // Feed in 700 KiB NNTP-sized pieces across packet boundaries.
    for stream in [&unrelated, &wanted, &dependent] {
        for chunk in stream.chunks(700_000) {
            collector
                .push_retained(chunk, limit, &mut rank, &|| false)
                .unwrap();
            assert!(
                collector.retained_bytes() <= limit,
                "retained {} exceeded {limit}",
                collector.retained_bytes()
            );
        }
    }
    assert_eq!(collector.rows_bytes(), slice_size);
    // A conflicting packet for the dependent (discarded) exponent is still caught.
    let mut conflict = dependent;
    conflict[68] ^= 0xff;
    rehash(&mut conflict);
    let mut conflicted = false;
    for chunk in conflict.chunks(700_000) {
        if let Err(err) = collector.push_retained(chunk, limit, &mut rank, &|| false) {
            assert!(
                matches!(
                    err,
                    infinidysk_par2::Error::Invalid("conflicting recovery slices")
                ),
                "{err:?}"
            );
            conflicted = true;
            break;
        }
    }
    assert!(
        conflicted,
        "streamed dependent row conflict must be rejected"
    );
}

#[test]
fn recovery_reader_end_volume_honors_cancellation_and_seed_limit_checks_before_allocating() {
    let set = read(INDEX).set_id.unwrap();
    let rows = packets(VOLUME)
        .into_iter()
        .filter(|p| &p[48..64] == b"PAR 2.0\0RecvSlic")
        .collect::<Vec<_>>();
    let slice_size = rows[0].len() - 68;

    // Seed discovery with 3 recovery digests so seeding needs > 0 bytes.
    let mut seed = Reader::with_recovery_limit(0);
    seed.push(VOLUME);
    seed.end_volume();
    assert!(matches!(
        infinidysk_par2::RecoveryReader::new(set, slice_size, &seed, 16),
        Err(infinidysk_par2::Error::Memory { required, limit }) if required > limit
    ));

    // Truncated packet buffered in `window` (non-recovery header claiming 5000 B), followed by
    // cancellation before `end_volume`: must return `Error::Cancelled` and drop the window.
    let missing = [0];
    let mut rank = infinidysk_par2::Rank::new(&missing).unwrap();
    let mut collector =
        infinidysk_par2::RecoveryReader::new(set, slice_size, &Reader::default(), 1_000_000)
            .unwrap();
    let mut truncated_main = packet(set, b"PAR 2.0\0Main\0\0\0\0", &[0u8; 5000]);
    truncated_main.truncate(200);
    collector
        .push_retained(&truncated_main, 1_000_000, &mut rank, &|| false)
        .unwrap();
    assert!(collector.retained_bytes() >= 200);
    assert!(matches!(
        collector.end_volume(&mut rank, &|| true),
        Err(infinidysk_par2::Error::Cancelled)
    ));
    assert_eq!(collector.retained_bytes(), 0);
    assert!(matches!(
        collector.finish(),
        Err(infinidysk_par2::Error::Cancelled)
    ));
}

#[test]
fn recovery_reader_rescans_corrupt_streamed_target_packet_to_recover_embedded_slice() {
    let set = [0x77u8; 16];
    let slice_size = 128 * 1024;
    let make_row = |exp: u32, fill: u8| {
        let mut body = vec![fill; 4 + slice_size];
        body[..4].copy_from_slice(&exp.to_le_bytes());
        packet(set, b"PAR 2.0\0RecvSlic", &body)
    };
    let good = make_row(0, 0x2a);
    // Corrupt outer target packet of the same size that hides `good` starting 500 bytes in.
    let mut corrupt = make_row(1, 0x11);
    let mut combined = corrupt[..500].to_vec();
    combined.extend_from_slice(&good);
    // Ensure outer packet MD5 mismatches.
    assert_ne!(&combined[16..32], &good[16..32]);
    let _ = &mut corrupt;

    let missing = [0];
    let mut rank = infinidysk_par2::Rank::new(&missing).unwrap();
    // Tight limit: holds ONE 128 KiB slice + small scan window, NOT two 128 KiB buffers.
    let limit = slice_size + 96 * 1024;
    let mut collector =
        infinidysk_par2::RecoveryReader::new(set, slice_size, &Reader::default(), limit).unwrap();
    for chunk in combined.chunks(16 * 1024) {
        collector
            .push_retained(chunk, limit, &mut rank, &|| false)
            .unwrap();
        assert!(collector.retained_bytes() <= limit);
    }
    collector.end_volume(&mut rank, &|| false).unwrap();
    assert!(rank.full());
    let rows = collector.finish().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].exponent(), 0);
    assert_eq!(rows[0].data(), &good[68..]);
}

#[test]
fn recovery_reader_recovers_target_rows_hidden_inside_corrupt_skip_and_discard_streams() {
    let target_set = [0x33u8; 16];
    let other_set = [0x88u8; 16];
    let slice_size = 128 * 1024;
    let make_row = |set: [u8; 16], exp: u32, payload_len: usize, fill: u8| {
        let mut body = vec![fill; 4 + payload_len];
        body[..4].copy_from_slice(&exp.to_le_bytes());
        packet(set, b"PAR 2.0\0RecvSlic", &body)
    };

    // Case 1: Truncated unrelated packet claiming 200,000 bytes (`Skip` > 64 KiB), followed
    // by a valid 4 KiB target row, then EOF (`end_volume`).
    let small_slice = 4 * 1024;
    let small_row = make_row(target_set, 0, small_slice, 0x71);
    let mut bad_skip_hdr = make_row(other_set, 0, 200_000, 0xaa);
    bad_skip_hdr.truncate(200);
    let mut case1 = bad_skip_hdr.clone();
    case1.extend_from_slice(&small_row);
    {
        let missing = [0];
        let mut rank = infinidysk_par2::Rank::new(&missing).unwrap();
        let mut collector = infinidysk_par2::RecoveryReader::new(
            target_set,
            small_slice,
            &Reader::default(),
            256 * 1024,
        )
        .unwrap();
        for chunk in case1.chunks(1_000) {
            collector
                .push_retained(chunk, 256 * 1024, &mut rank, &|| false)
                .unwrap();
        }
        // Not committed while outer `Skip` is still waiting; `end_volume` commits it.
        assert!(!rank.full());
        collector.end_volume(&mut rank, &|| false).unwrap();
        assert!(rank.full());
        let rows = collector.finish().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data(), &small_row[68..]);
    }

    // Case 2: Corrupt `Skip` packet claiming 100,000 bytes that reaches its claimed end and
    // fails MD5, hiding row 0 completely inside 0..100_000 AND row 1 straddling byte 100_000.
    let row0 = make_row(target_set, 0, small_slice, 0x12);
    let row1 = make_row(target_set, 1, small_slice, 0x34);
    let mut bad_100k = make_row(other_set, 0, 100_000 - 68, 0xbb);
    bad_100k.truncate(200);
    let mut case2 = bad_100k;
    case2.extend_from_slice(&row0);
    // Pad so `row1` begins 1,000 bytes before the 100,000-byte claimed end and finishes past it.
    case2.resize(99_000, 0xee);
    case2.extend_from_slice(&row1);
    {
        let missing = [0, 1];
        let mut rank = infinidysk_par2::Rank::new(&missing).unwrap();
        let mut collector = infinidysk_par2::RecoveryReader::new(
            target_set,
            small_slice,
            &Reader::default(),
            256 * 1024,
        )
        .unwrap();
        for chunk in case2.chunks(3_000) {
            collector
                .push_retained(chunk, 256 * 1024, &mut rank, &|| false)
                .unwrap();
        }
        collector.end_volume(&mut rank, &|| false).unwrap();
        assert!(rank.full());
        let rows = collector.finish().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].data(), &row0[68..]);
        assert_eq!(rows[1].data(), &row1[68..]);
    }

    // Case 3: Truncated dependent large target row (`Discard` > 64 KiB) hiding a valid
    // independent large target row before `end_volume`.
    let row_exp0 = make_row(target_set, 0, slice_size, 0x41);
    let mut trunc_dep = make_row(target_set, 13_107, slice_size, 0x42);
    trunc_dep.truncate(500);
    let row_exp1 = make_row(target_set, 1, slice_size, 0x43);
    let mut case3 = row_exp0;
    case3.extend_from_slice(&trunc_dep);
    case3.extend_from_slice(&row_exp1);
    {
        // Constants 0 and 5 make exp 13_107 dependent on exp 0; exp 1 completes rank.
        let missing = [0, 5];
        let mut rank = infinidysk_par2::Rank::new(&missing).unwrap();
        let limit = 2 * slice_size + 128 * 1024;
        let mut collector =
            infinidysk_par2::RecoveryReader::new(target_set, slice_size, &Reader::default(), limit)
                .unwrap();
        for chunk in case3.chunks(16 * 1024) {
            collector
                .push_retained(chunk, limit, &mut rank, &|| false)
                .unwrap();
            assert!(collector.retained_bytes() <= limit);
        }
        collector.end_volume(&mut rank, &|| false).unwrap();
        assert!(rank.full());
        let rows = collector.finish().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].exponent(), 0);
        assert_eq!(rows[1].exponent(), 1);
        assert_eq!(rows[1].data(), &row_exp1[68..]);
    }

    // Case 4: Truncated dependent target row AND valid independent target row BOTH nested
    // inside a truncated unrelated `Skip` packet; `end_volume` still recovers the independent row.
    let mut big_skip = make_row(other_set, 0, 500_000, 0xdd);
    big_skip.truncate(200);
    let mut case4 = make_row(target_set, 0, slice_size, 0x41);
    case4.extend_from_slice(&big_skip);
    case4.extend_from_slice(&trunc_dep);
    case4.extend_from_slice(&row_exp1);
    {
        let missing = [0, 5];
        let mut rank = infinidysk_par2::Rank::new(&missing).unwrap();
        let limit = 2 * slice_size + 128 * 1024;
        let mut collector =
            infinidysk_par2::RecoveryReader::new(target_set, slice_size, &Reader::default(), limit)
                .unwrap();
        for chunk in case4.chunks(16 * 1024) {
            collector
                .push_retained(chunk, limit, &mut rank, &|| false)
                .unwrap();
            assert!(collector.retained_bytes() <= limit);
        }
        collector.end_volume(&mut rank, &|| false).unwrap();
        assert!(rank.full());
        let rows = collector.finish().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].exponent(), 0);
        assert_eq!(rows[1].exponent(), 1);
        assert_eq!(rows[1].data(), &row_exp1[68..]);
    }
}

#[test]
fn shadow_discards_keep_their_admitted_capacity_and_never_hide_conflicts() {
    use infinidysk_par2::{Error, Rank, RecoveryReader};
    const SIZE: usize = 131_072;
    let set = [3; 16];
    let first = packet(set, b"PAR 2.0\0RecvSlic", &vec![0; SIZE + 4]);
    let outer = packet([4; 16], b"PAR 2.0\0RecvSlic", &vec![0; 2 * SIZE + 4]);
    let mut changed = first.clone();
    changed[68] ^= 1;
    rehash(&mut changed);
    for spare in [200, 512, 4096] {
        let limit = SIZE + spare;
        let mut rank = Rank::new(&[0, 1]).unwrap();
        let mut reader = RecoveryReader::new(set, SIZE, &Reader::default(), limit).unwrap();
        for chunk in [&first[..68], &first[68..]] {
            reader
                .push_retained(chunk, limit, &mut rank, &|| false)
                .unwrap();
        }
        reader.end_volume(&mut rank, &|| false).unwrap();
        for chunk in [&outer[..68], &changed[..69], &changed[69..]] {
            reader
                .push_retained(chunk, limit, &mut rank, &|| false)
                .unwrap();
            assert!(reader.retained_bytes() <= limit);
        }
        let err = reader.end_volume(&mut rank, &|| false).unwrap_err();
        if spare == 200 {
            assert!(matches!(err, Error::Memory { .. }));
        } else {
            assert_eq!(err, Error::Invalid("conflicting recovery slices"));
        }
    }
}
