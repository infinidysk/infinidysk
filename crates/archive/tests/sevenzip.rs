//! `stored.7z.00*` and `headers-encrypted.7z` were made with `7zz a -mx0`
//! (`-v40000`, and `-mhe=on -p…`) from the `SharpCompress` MIT test files; the
//! other 7z fixtures are `SharpCompress` test archives.

use infinidysk_archive::Error;
use infinidysk_archive::crypt::{Cipher, Kdf};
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

/// Builds a 7z archive whose encoded header pairs AES (`cycles = 0`) with a second coder.
fn encrypted_encoded_header_archive(
    coder_id: &[u8],
    props: &[u8],
    packed: &[u8],
    unpack_size: u64,
    crc: Option<u32>,
) -> Vec<u8> {
    let mut header = Vec::new();
    header.push(0x17); // ENCODED_HEADER
    header.push(0x06); // PACK_INFO
    push_7z_num(&mut header, 0);
    push_7z_num(&mut header, 1);
    header.push(0x09); // SIZE
    push_7z_num(&mut header, packed.len() as u64);
    header.push(0x00); // END PACK_INFO
    header.push(0x07); // UNPACK_INFO
    header.push(0x0b); // FOLDER
    push_7z_num(&mut header, 1); // 1 folder
    header.push(0x00); // external = 0
    push_7z_num(&mut header, 2); // 2 coders: inner coder (0), AES (1)
    let flags = u8::try_from(coder_id.len()).expect("coder id fits")
        | if props.is_empty() { 0 } else { 0x20 };
    header.push(flags);
    header.extend_from_slice(coder_id);
    if !props.is_empty() {
        push_7z_num(&mut header, props.len() as u64);
        header.extend_from_slice(props);
    }
    // AES coder (id 06 f1 07 01, 1-byte props = 0x00 -> cycles = 0, no salt/IV).
    header.push(4 | 0x20);
    header.extend_from_slice(&[0x06, 0xf1, 0x07, 0x01]);
    push_7z_num(&mut header, 1);
    header.push(0x00);
    // Bind pair: coder 0 consumes coder 1's output.
    push_7z_num(&mut header, 0);
    push_7z_num(&mut header, 1);
    header.push(0x0c); // UNPACK_SIZE
    push_7z_num(&mut header, unpack_size); // coder 0 (inner)
    push_7z_num(&mut header, packed.len() as u64); // coder 1 (AES)
    if let Some(crc) = crc {
        header.push(0x0a); // CRC
        header.push(0x01); // all_defined = 1
        header.extend_from_slice(&crc.to_le_bytes());
    }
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

fn read_encrypted(archive: &[u8], limit: usize, password: &str) -> Result<Vec<Entry>, Error> {
    let mut reader = Reader::with_limit(limit);
    loop {
        match reader.next(0, archive)? {
            Step::Need { offset, len } => panic!("whole archive given: {offset}+{len}"),
            Step::Key(kdf) => {
                let derived = kdf.derive(password)?;
                reader.add_key(kdf, derived);
            }
            Step::Done(entries) => return Ok(entries),
        }
    }
}

#[test]
fn encrypted_header_limits_are_not_misreported_as_wrong_password() {
    // Packed bytes (16) fit within 4096, but declared decoded size (8192) exceeds the limit.
    let too_big = encrypted_encoded_header_archive(
        &[0x03, 0x01, 0x01],
        &[93, 0, 0, 16, 0],
        &[0; 16],
        8192,
        None,
    );
    assert!(matches!(
        read_encrypted(&too_big, 4096, "test"),
        Err(Error::Corrupt {
            reason: "header size",
            ..
        })
    ));

    // Packed bytes (16) and decoded size (16) fit, but LZMA props require ~6 MiB > 4 KiB limit.
    let too_much_mem = encrypted_encoded_header_archive(
        &[0x03, 0x01, 0x01],
        &[224, 0, 0, 0, 0],
        &[0; 16],
        16,
        None,
    );
    assert!(matches!(
        read_encrypted(&too_much_mem, 4096, "test"),
        Err(Error::Corrupt {
            reason: "header memory limit",
            ..
        })
    ));

    // Real encrypted fixture cannot tell a bad key from damage.
    assert_eq!(
        read_encrypted(&fixture("aes-7he.7z"), 256 << 20, "nope"),
        Err(Error::EncryptedHeader)
    );
    // Find a limit where the outer encoded header parses, a bad key still fails with
    // EncryptedHeader, and the right key's CRC-verified inner header exceeds the index budget.
    let aes_7he = fixture("aes-7he.7z");
    assert_eq!(
        read_encrypted(&aes_7he, 384, "nope"),
        Err(Error::EncryptedHeader)
    );
    assert_eq!(
        read_encrypted(&aes_7he, 384, "test"),
        Err(Error::Corrupt {
            offset: 9040,
            reason: "header too large to index",
        })
    );
}

#[test]
fn a_header_without_a_checksum_is_ambiguous_until_it_parses() {
    const PASSWORD: &str = "placeholder-header";
    let packed = [0; 16];
    let mut garbage = packed;
    let kdf = Kdf::SevenZip {
        salt: Vec::new(),
        cycles: 0,
    };
    Cipher::new(&kdf.derive(PASSWORD).unwrap().key).decrypt(&mut [0; 16], &mut garbage);
    // One stored header block that decrypts to `garbage`, with and without its CRC.
    let parse = |crc| {
        let archive = encrypted_encoded_header_archive(&[0x00], &[], &packed, 16, crc);
        read_encrypted(&archive, 4096, PASSWORD)
    };
    assert_eq!(parse(None), Err(Error::EncryptedHeader));
    // A matching CRC proves the key, so the parse error stands.
    assert_eq!(
        parse(Some(crc32(0, &garbage))),
        Err(Error::Corrupt {
            offset: 32,
            reason: "not a header",
        })
    );
}
