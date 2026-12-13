#![no_main]

use infinidysk_par2::{Reader, Slice, Verifier, read};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 {
        let _ = read(data);
        return;
    }

    let chunk_size = (usize::from(u16::from_le_bytes([data[0], data[1]])) % 4096).max(1);
    let split_byte = usize::from(data[2]);
    let limit_byte = usize::from(data[3]);
    let payload = &data[4..];

    let whole = read(payload);

    // Chunked push without volume boundaries must match full read identically.
    let mut reader = Reader::default();
    for chunk in payload.chunks(chunk_size) {
        reader.push(chunk);
    }
    let chunked = reader.index();
    assert_eq!(chunked.set_id, whole.set_id);
    assert_eq!(chunked.slice_size, whole.slice_size);
    assert_eq!(chunked.files, whole.files);
    assert_eq!(chunked.reached_recovery, whole.reached_recovery);
    assert_eq!(chunked.truncated, whole.truncated);
    assert_eq!(chunked.rescan_limited, whole.rescan_limited);
    assert_eq!(reader.reached_recovery(), whole.reached_recovery);
    assert_eq!(reader.rescan_limited(), whole.rescan_limited);

    let _ = reader.volume_set(0);
    for set in reader.sets() {
        let _ = reader.repair_set(set);
        let _ = reader.verification_set(set);
        if whole.slice_size > 0 && whole.slice_size <= 65_536 {
            let _ = reader.recovery_slices(set, whole.slice_size as usize);
        }
    }

    // Exercise push_bounded and end_volume across a fuzzer-chosen boundary.
    let vol_split = (payload.len() * split_byte) / 256;
    let byte_limit = ((payload.len() + 128) * limit_byte) / 256;
    let mut bounded = Reader::default();
    for chunk in payload[..vol_split].chunks(chunk_size) {
        let _ = bounded.push_bounded(chunk, byte_limit);
        assert!(bounded.buffered() <= byte_limit);
    }
    bounded.end_volume();
    let second_start = bounded.buffered();
    for chunk in payload[vol_split..].chunks(chunk_size) {
        let _ = bounded.push_bounded(chunk, byte_limit);
        assert!(bounded.buffered() <= byte_limit);
    }
    let _ = bounded.volume_set(second_start);
    let _ = bounded.index();

    // Verifier::push chunked vs single-shot Slice::checksum differential.
    let verify_len = payload.len().min(4096);
    let sample = &payload[..verify_len];
    let slice_size = ((chunk_size % 512).max(4) as u64).next_multiple_of(4);
    let slices: Vec<Slice> = sample
        .chunks(slice_size as usize)
        .map(|chunk| Slice::checksum(slice_size, chunk).expect("chunk fits slice_size"))
        .collect();
    let hash = Slice::checksum(sample.len() as u64, sample)
        .expect("sample length equals slice_size")
        .md5;
    if let Ok(mut verifier) = Verifier::new(sample.len() as u64, hash, slice_size, &slices) {
        let feed_chunk = (split_byte % 64).max(1);
        for chunk in sample.chunks(feed_chunk) {
            verifier.push(chunk, || false).expect("not cancelled");
        }
        let verified = verifier
            .finish(|| false)
            .expect("chunked verification matches single-shot");
        assert_eq!(verified.bytes, sample.len() as u64);
        assert_eq!(verified.slices, slices.len());
    }
});
