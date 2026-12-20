#![no_main]

use infinidysk_par2::{Error, Rank, Reader, Recovery, RecoveryReader, Slice};
use libfuzzer_sys::fuzz_target;

const SET: [u8; 16] = [1; 16];
const MISSING: [usize; 3] = [0, 1, 3];

fn collect(wire: &[u8], size: usize, chunk: usize, limit: usize) -> Result<Vec<Vec<u8>>, Error> {
    let mut rank = Rank::new(&MISSING)?;
    let mut reader = RecoveryReader::new(SET, size, &Reader::default(), limit)?;
    for part in wire.chunks(chunk) {
        let result = reader.push_retained(part, limit, &mut rank, &|| false);
        assert!(reader.retained_bytes() <= limit);
        result?;
    }
    let result = reader.end_volume(&mut rank, &|| false);
    assert!(reader.retained_bytes() <= limit);
    result?;
    let rows = reader.finish()?;
    assert_eq!(rank.full(), rows.len() == MISSING.len());
    rows.iter().map(|row| row.to_packet()).collect()
}

fuzz_target!(|data: &[u8]| {
    let [lo, hi, split, budget, rows @ ..] = data else {
        return;
    };
    // Cross the collector's 64 KiB streaming threshold without needing large seeds.
    let size = usize::from(u16::from_le_bytes([*lo, *hi]))
        .max(1)
        .next_multiple_of(4);
    let mut wire = Vec::new();
    let mut expected = Vec::new();
    let mut rank = Rank::new(&MISSING).unwrap();
    for &tag in rows.iter().take(6) {
        let start = wire.len();
        let exponent = u32::from(tag & 31);
        let set = if tag & 32 == 0 { SET } else { [2; 16] };
        wire.extend_from_slice(b"PAR2\0PKT");
        wire.extend_from_slice(&(68 + size as u64).to_le_bytes());
        wire.extend_from_slice(&[0; 16]);
        wire.extend_from_slice(&set);
        wire.extend_from_slice(b"PAR 2.0\0RecvSlic");
        wire.extend_from_slice(&exponent.to_le_bytes());
        wire.resize(start + 68 + size, tag & 31);
        let packet = &mut wire[start..];
        let body = &packet[32..];
        let hash = Slice::checksum(body.len() as u64, body).unwrap().md5;
        packet[16..32].copy_from_slice(&hash);
        if tag & 64 != 0 {
            packet[16] ^= 1;
        }
        if tag & 128 != 0 {
            wire.truncate(start + 67);
            break;
        }
        if set == SET && tag & 64 == 0 && rank.add(&Recovery::read(packet, SET, size).unwrap()) {
            expected.push(packet.to_vec());
        }
    }

    let chunk = 1 + usize::from(*split).pow(2);
    let limit = usize::from(*budget) * 1024;
    // Only an explicit budget refusal may differ from the independent packet checks.
    match collect(&wire, size, chunk, limit) {
        Err(Error::Memory { .. }) => {
            assert_eq!(collect(&wire, size, chunk, 1 << 20).unwrap(), expected)
        }
        result => assert_eq!(result.unwrap(), expected),
    }
});
