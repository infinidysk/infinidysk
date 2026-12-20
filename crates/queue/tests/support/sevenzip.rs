use simd_yenc::crc32;

/// A 7z archive storing `files` uncompressed, in order, in one folder.
pub(super) fn sevenzip(files: &[(&str, &[u8])]) -> Vec<u8> {
    fn num(out: &mut Vec<u8>, v: usize) {
        let extra = (0..7)
            .find(|&i| v < 1 << (7 * (i + 1)))
            .expect("fixture sizes fit the short encoding");
        out.push((0xFF00u16 >> extra).to_le_bytes()[0] | v.to_le_bytes()[extra]);
        out.extend_from_slice(&v.to_le_bytes()[..extra]);
    }
    let packed: Vec<u8> = files.iter().flat_map(|(_, d)| d.iter().copied()).collect();
    // Main streams: one pack stream, one Copy folder, one substream per file.
    let mut h = vec![0x01, 0x04, 0x06, 0x00, 0x01, 0x09];
    num(&mut h, packed.len());
    h.extend([0x00, 0x07, 0x0B, 0x01, 0x00, 0x01, 0x01, 0x00, 0x0C]);
    num(&mut h, packed.len());
    h.extend([0x00, 0x08, 0x0D]);
    num(&mut h, files.len());
    h.push(0x09);
    for (_, data) in &files[..files.len() - 1] {
        num(&mut h, data.len());
    }
    h.extend([0x00, 0x00, 0x05]);
    num(&mut h, files.len());
    let names: Vec<u8> = files
        .iter()
        .flat_map(|(n, _)| n.encode_utf16().chain([0]).flat_map(u16::to_le_bytes))
        .collect();
    h.push(0x11);
    num(&mut h, names.len() + 1);
    h.push(0x00);
    h.extend(names);
    h.extend([0x00, 0x00]);

    let mut start = (packed.len() as u64).to_le_bytes().to_vec();
    start.extend((h.len() as u64).to_le_bytes());
    start.extend(crc32(0, &h).to_le_bytes());
    let mut out = b"7z\xBC\xAF\x27\x1C\x00\x04".to_vec();
    out.extend(crc32(0, &start).to_le_bytes());
    out.extend(start);
    out.extend(packed);
    out.extend(h);
    out
}
