//! `stored.7z.00*` and `headers-encrypted.7z` were made with `7zz a -mx0`
//! (`-v40000`, and `-mhe=on -p…`) from the `SharpCompress` MIT test files; the
//! other 7z fixtures are `SharpCompress` test archives.

use infinidysk_archive::Error;
use infinidysk_archive::sevenzip::{Entry, Reader, Step};
use simd_yenc::crc32;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("fixture exists")
}

/// Hands the reader exactly the windows it asks for.
fn read(archive: &[u8]) -> Result<Vec<Entry>, Error> {
    read_with_limit(archive, usize::MAX)
}

fn read_with_limit(archive: &[u8], limit: usize) -> Result<Vec<Entry>, Error> {
    let mut reader = if limit == usize::MAX {
        Reader::new()
    } else {
        Reader::with_limit(limit)
    };
    let (mut at, mut buf) = (0, &archive[..0]);
    loop {
        match reader.next(at, buf)? {
            Step::Need { offset, len } => {
                let start = usize::try_from(offset).expect("fits");
                let end = start + usize::try_from(len).expect("fits");
                assert!(end <= archive.len(), "asked past the end: {offset}+{len}");
                at = offset;
                buf = &archive[start..end];
            }
            Step::Key(_) => return Err(Error::WrongPassword),
            Step::Done(entries) => return Ok(entries),
        }
    }
}

#[test]
fn stored_split_set_maps_members_across_volumes() {
    let archive: Vec<u8> = (1..=3)
        .flat_map(|i| fixture(&format!("stored.7z.00{i}")))
        .collect();
    let entries = read(&archive).unwrap();
    let mut names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["exe/test.exe", "jpg/test.jpg", "тест.txt"]);
    let mut spans_volumes = false;
    for e in &entries {
        let data = e.data.clone().expect("stored");
        assert!(!e.encrypted);
        assert_eq!(data.end - data.start, e.size, "{e:?}");
        let bytes =
            &archive[usize::try_from(data.start).unwrap()..usize::try_from(data.end).unwrap()];
        assert_eq!(Some(crc32(0, bytes)), e.crc32, "{e:?}");
        spans_volumes |= data.start / 40_000 != (data.end - 1) / 40_000;
    }
    assert!(spans_volumes);
}

#[test]
fn compressed_members_have_no_range_and_encrypted_ones_a_key() {
    let lzma = read(&fixture("7Zip.LZMA.7z")).unwrap();
    assert!(!lzma.is_empty() && lzma.iter().all(|e| e.data.is_none() && !e.encrypted));
    let [aes] = read(&fixture("7Zip.Copy.Aes.7z"))
        .unwrap()
        .try_into()
        .expect("one entry");
    assert_eq!(
        (aes.name.as_str(), aes.size, aes.encrypted),
        ("payload.txt", 31, true)
    );
    assert!(aes.data.is_some() && aes.crypt.is_some());
    // `read` answers a key request with this error.
    assert_eq!(
        read(&fixture("headers-encrypted.7z")),
        Err(Error::WrongPassword)
    );
}

#[test]
fn empty_files_are_kept_and_directories_dropped() {
    let entries = read(&fixture("7Zip.EmptyStream.7z")).unwrap();
    let mut names: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.size)).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            ("000", 0),
            ("001", 0),
            ("NewFolder/A", 0),
            ("NewFolder/B", 0)
        ]
    );
}

#[test]
fn rejects_other_formats() {
    assert_eq!(read(&fixture("Rar5.none.rar")), Err(Error::Signature));
}

#[test]
fn rejects_nested_encoded_header() {
    // An encoded header whose one COPY-coded stream is this same header.
    let header = [
        0x17, 0x06, 0x00, 0x01, 0x09, 0x12, 0x00, 0x07, 0x0b, 0x01, 0x00, 0x01, 0x01, 0x00, 0x0c,
        0x12, 0x00, 0x00,
    ];
    let mut tail = Vec::new();
    tail.extend_from_slice(&0u64.to_le_bytes());
    tail.extend_from_slice(&(header.len() as u64).to_le_bytes());
    tail.extend_from_slice(&crc32(0, &header).to_le_bytes());
    let mut archive = b"7z\xbc\xaf\x27\x1c\x00\x04".to_vec();
    archive.extend_from_slice(&crc32(0, &tail).to_le_bytes());
    archive.extend_from_slice(&tail);
    archive.extend_from_slice(&header);
    assert!(matches!(
        read(&archive),
        Err(Error::Corrupt {
            reason: "nested encoded header",
            ..
        })
    ));
}

fn push_7z_num(out: &mut Vec<u8>, n: u64) {
    if n < 0x80 {
        out.push(u8::try_from(n).expect("fits in u8"));
    } else {
        let bytes = n.to_le_bytes();
        let len = (64 - n.leading_zeros()).div_ceil(8) as usize;
        if len >= 8 {
            out.push(0xff);
            out.extend_from_slice(&bytes);
        } else {
            let mask = 0xffu8 << (8 - len);
            let extra = len - 1;
            let high = bytes[extra];
            if high < (1u8 << (7 - extra)) {
                out.push((0xffu8 << (8 - extra)) | high);
                out.extend_from_slice(&bytes[..extra]);
            } else {
                out.push(mask);
                out.extend_from_slice(&bytes[..len]);
            }
        }
    }
}

/// Builds a minimal 7z archive whose encoded header uses one coder over `packed`.
fn encoded_header_archive(
    coder_id: &[u8],
    props: &[u8],
    packed: &[u8],
    unpack_size: u64,
) -> Vec<u8> {
    let mut header = Vec::new();
    header.push(0x17); // ENCODED_HEADER
    header.push(0x06); // PACK_INFO
    push_7z_num(&mut header, 0); // pack_pos = 0
    push_7z_num(&mut header, 1); // 1 packed stream
    header.push(0x09); // SIZE
    push_7z_num(&mut header, packed.len() as u64);
    header.push(0x00); // END PACK_INFO
    header.push(0x07); // UNPACK_INFO
    header.push(0x0b); // FOLDER
    push_7z_num(&mut header, 1); // 1 folder
    header.push(0x00); // external = 0
    push_7z_num(&mut header, 1); // 1 coder
    let flags = u8::try_from(coder_id.len()).expect("coder id fits")
        | if props.is_empty() { 0 } else { 0x20 };
    header.push(flags);
    header.extend_from_slice(coder_id);
    if !props.is_empty() {
        push_7z_num(&mut header, props.len() as u64);
        header.extend_from_slice(props);
    }
    header.push(0x0c); // UNPACK_SIZE
    push_7z_num(&mut header, unpack_size);
    header.push(0x00); // END UNPACK_INFO
    header.push(0x00); // END ENCODED_HEADER

    let mut tail = Vec::new();
    tail.extend_from_slice(&(packed.len() as u64).to_le_bytes());
    tail.extend_from_slice(&(header.len() as u64).to_le_bytes());
    tail.extend_from_slice(&crc32(0, &header).to_le_bytes());

    let mut archive = b"7z\xbc\xaf\x27\x1c\x00\x04".to_vec();
    archive.extend_from_slice(&crc32(0, &tail).to_le_bytes());
    archive.extend_from_slice(&tail);
    archive.extend_from_slice(packed);
    archive.extend_from_slice(&header);
    archive
}

#[test]
fn lzma2_header_decodes_and_stops_at_declared_size() {
    // Valid 2-byte empty header (0x01, 0x00) in one uncompressed LZMA2 chunk with a 4 GiB dict prop.
    let valid = encoded_header_archive(&[0x21], &[40], &[0x01, 0x00, 0x01, 0x01, 0x00, 0x00], 2);
    assert_eq!(read_with_limit(&valid, 4096), Ok(Vec::new()));

    // Prop byte > 40 is rejected before allocation.
    let bad_prop = encoded_header_archive(&[0x21], &[41], &[0x00], 2);
    assert!(matches!(
        read_with_limit(&bad_prop, 4096),
        Err(Error::Corrupt {
            reason: "LZMA2 properties",
            ..
        })
    ));

    // Stream produces 32 bytes followed by an invalid LZMA2 control byte (0x03) while declaring
    // unpack_size = 16. Stopping during decode at size + 1 reports a mismatch without reaching 0x03.
    let mut bomb = vec![0x01, 0x00, 0x1f];
    bomb.extend_from_slice(&[0u8; 32]);
    bomb.push(0x03);
    let archive = encoded_header_archive(&[0x21], &[0], &bomb, 16);
    assert!(matches!(
        read_with_limit(&archive, 4096),
        Err(Error::Corrupt {
            reason: "decoded header mismatch",
            ..
        })
    ));
}

#[test]
fn with_limit_bounds_headers_and_lzma_memory() {
    assert!(matches!(
        read_with_limit(&fixture("7Zip.LZMA.7z"), 32),
        Err(Error::Corrupt {
            reason: "header size",
            ..
        })
    ));
    assert!(matches!(
        read_with_limit(&fixture("7Zip.EmptyStream.7z"), 32),
        Err(Error::Corrupt {
            reason: "header size",
            ..
        })
    ));

    // LZMA props byte 224 (lc=8, lp=4, pb=4) needs ~6 MiB for its probability model, above a 4 KiB limit.
    let heavy_lzma = encoded_header_archive(&[0x03, 0x01, 0x01], &[224, 0, 0, 0, 0], &[0; 8], 16);
    assert!(matches!(
        read_with_limit(&heavy_lzma, 4096),
        Err(Error::Corrupt {
            reason: "header memory limit",
            ..
        })
    ));

    // Declaring a 200 MB header over 8 bytes of corrupt LZMA data fails without allocating 200 MB.
    let huge_claim = encoded_header_archive(
        &[0x03, 0x01, 0x01],
        &[93, 0, 0, 16, 0],
        &[0xff; 8],
        200_000_000,
    );
    assert!(matches!(
        read(&huge_claim),
        Err(Error::Corrupt {
            reason: "header does not decode",
            ..
        })
    ));
}
