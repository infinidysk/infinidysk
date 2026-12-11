#![no_main]

use infinidysk_queue::nzb;
use libfuzzer_sys::fuzz_target;

/// Decompression ceiling during fuzzing (2 MB; production cap is 256 MB).
const FUZZ_NZB_LIMIT: u64 = 2_000_000;
/// Maximum segment byte count accepted by `nzb::parse` (`1 << 23`).
const MAX_SEGMENT: u32 = 1 << 23;

fuzz_target!(|data: &[u8]| {
    let Ok(xml) = nzb::decompress_limited(data, FUZZ_NZB_LIMIT) else {
        return;
    };
    assert!(
        xml.len() as u64 <= FUZZ_NZB_LIMIT,
        "decompressed NZB exceeded limit: {}",
        xml.len()
    );

    let Ok(parsed) = nzb::parse(&xml) else {
        return;
    };
    assert!(!parsed.files.is_empty(), "parsed NZB had no files");

    for file in &parsed.files {
        assert!(!file.segments.is_empty(), "parsed file had no segments");
        let _ = file.name();
        let _ = file.bytes();
        for seg in &file.segments {
            assert!(
                (1..MAX_SEGMENT).contains(&seg.bytes),
                "segment bytes out of bounds: {}",
                seg.bytes
            );
            assert!(!seg.id.is_empty(), "empty segment message-id");
        }
        for pair in file.segments.windows(2) {
            assert!(
                pair[0].number < pair[1].number,
                "segments not strictly ordered: {} >= {}",
                pair[0].number,
                pair[1].number
            );
        }
    }

    let hash = parsed.content_hash();
    assert_eq!(hash.len(), 64);
    assert!(
        hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "invalid hex content hash: {hash}"
    );
});
