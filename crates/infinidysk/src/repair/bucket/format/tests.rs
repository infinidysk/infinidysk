use infinidysk_core::repair::Source;

use super::*;

fn data(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i + 1025) % 251).to_le_bytes()[0])
        .collect()
}

fn ids() -> ([u8; 16], [u8; 16]) {
    (
        std::array::from_fn(|i| u8::try_from(i).expect("16 entries")),
        std::array::from_fn(|i| 0xf0 - u8::try_from(i).expect("16 entries")),
    )
}

fn patch(article: &[u8], local: &str, message_id: &str, part: u32) -> Patch {
    let (set, file) = ids();
    Patch {
        id: local.parse().expect("fixed valid UUID"),
        source: Source {
            set,
            file,
            range: ByteRange {
                start: 768_000,
                end: 768_000 + article.len() as u64,
            },
            file_length: 10_000_000,
            message_id: Some(message_id.to_owned()),
            part: Some(part),
            total: Some(14),
        },
        sha256: Sha256::digest(article).into(),
    }
}

fn object(envelope: &Envelope, payload: &[u8]) -> Vec<u8> {
    [envelope.header_bytes(), payload].concat()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    push_hex(&mut out, bytes);
    out
}

/// Recompute the digest so structural checks, not the digest, must reject the bytes.
fn reject(object: &[u8]) -> Error {
    let digest = Sha256::digest(object).into();
    decode(object, &digest).expect_err("tampered structure")
}

type Change = fn(&mut Source);

const LOCAL_A: &str = "00000000-0000-0000-0000-000000000001";
const LOCAL_B: &str = "ffffffff-ffff-ffff-ffff-fffffffffffe";

#[test]
fn version_1_bytes_and_keys_are_frozen() {
    let (set, _) = ids();
    let article = data(100);
    let patch = Envelope::patch(&patch(&article, LOCAL_A, "a@b", 3), &article).expect("valid");
    let index = Envelope::index(set, 768_000, &data(64)).expect("valid");
    let recovery = Envelope::recovery(set, 768_000, 7, &data(80)).expect("valid");

    assert_eq!(hex(patch.header_bytes()), PATCH_HEADER);
    assert_eq!(hex(patch.digest()), PATCH_DIGEST);
    assert_eq!(patch.key(), PATCH_KEY);
    assert_eq!(patch.object_len(), 206);

    assert_eq!(hex(index.header_bytes()), INDEX_HEADER);
    assert_eq!(index.key(), INDEX_KEY);
    assert_eq!(index.object_len(), 74 + 64);

    assert_eq!(hex(recovery.header_bytes()), RECOVERY_HEADER);
    assert_eq!(recovery.key(), RECOVERY_KEY);
    assert_eq!(recovery.object_len(), 78 + 80);
}

// Checked against an independent SHA-256 of the documented layout. Never edit these
// for version 1; a format change needs a new version and new fixtures.
const PATCH_HEADER: &str = concat!(
    "4944424b",
    "0100",
    "01",
    "00",
    "6a00",
    "6400000000000000",
    "58c85bbd531a5a76a70259d83dc964f11488c5123826b85e189f1880a5a50edb",
    "000102030405060708090a0b0c0d0e0f",
    "f0efeeedecebeae9e8e7e6e5e4e3e2e1",
    "8096980000000000",
    "00b80b0000000000",
    "64b80b0000000000",
);
const PATCH_DIGEST: &str = "a839c7f0b40d732adf1688d0e2425e4b7b2193ae136a11105caa351349c86228";
const PATCH_KEY: &str = concat!(
    "v1/patch/f62f4219e1cd6e928e918e69541df3d7e55ca3c7c4102e85d0e79b5a911bd465",
    "/c55ff6789feb677b72d55012515e646fd9453299a420a29cfd95e656b2f58621",
    "/768000-768100.a839c7f0b40d732adf1688d0e2425e4b7b2193ae136a11105caa351349c86228",
);
const INDEX_HEADER: &str = concat!(
    "4944424b",
    "0100",
    "02",
    "00",
    "4a00",
    "4000000000000000",
    "5279d58cb5fc19abbb0bce1cea54ee38b0ab6dbaac3115ce2197790ca1d40f9f",
    "000102030405060708090a0b0c0d0e0f",
    "00b80b0000000000",
);
const INDEX_KEY: &str = concat!(
    "v1/index/f62f4219e1cd6e928e918e69541df3d7e55ca3c7c4102e85d0e79b5a911bd465",
    "/f0becbccc9686ae419a97c57e1ba60ceab6e424f27fc14285db340653a4a10a3",
);
const RECOVERY_HEADER: &str = concat!(
    "4944424b",
    "0100",
    "03",
    "00",
    "4e00",
    "5000000000000000",
    "51e207aaf124b25142fd6d5aee349257debe5630665a0a1849b7db85dcf30757",
    "000102030405060708090a0b0c0d0e0f",
    "00b80b0000000000",
    "07000000",
);
const RECOVERY_KEY: &str = concat!(
    "v1/recovery/f62f4219e1cd6e928e918e69541df3d7e55ca3c7c4102e85d0e79b5a911bd465",
    "/7.b50390ed39f1a32eb0837da83c38fbade5b9288a06e17347a70a0a336af8fbca",
);

#[test]
fn installs_with_different_local_identity_produce_the_same_object() {
    let article = data(100);
    let a = patch(&article, LOCAL_A, "first@poster", 3);
    let mut b = patch(&article, LOCAL_B, "second@poster", 4);
    b.source.total = Some(20);
    let (a, b) = (
        Envelope::patch(&a, &article).expect("valid"),
        Envelope::patch(&b, &article).expect("valid"),
    );
    assert_eq!(a.header_bytes(), b.header_bytes());
    assert_eq!(a.digest(), b.digest());
    assert_eq!(a.key(), b.key());
    let key = a.key();
    let bytes = object(&a, &article);
    for local in ["first@poster", "00000000", "ffffffff"] {
        assert!(!key.contains(local), "{local} in {key}");
        assert!(
            !bytes.windows(local.len()).any(|w| w == local.as_bytes()),
            "{local} in object"
        );
    }
    // The decoded object verifies against the other install's descriptor.
    let other = patch(&article, LOCAL_B, "second@poster", 4);
    assert_eq!(verify_patch(&bytes, &other, a.digest()), Ok(&article[..]));
}

#[test]
fn set_and_file_hashes_are_domain_separated() {
    let id = [7; 16];
    let (mut set, mut file) = (String::new(), String::new());
    push_id(&mut set, SET_DOMAIN, &id);
    push_id(&mut file, FILE_DOMAIN, &id);
    let mut preimage = SET_DOMAIN.to_vec();
    preimage.push(0);
    preimage.extend_from_slice(&id);
    assert_eq!(set, hex(&Sha256::digest(&preimage)));
    assert_ne!(set, file);
}

#[test]
fn every_kind_round_trips_and_rejects_another_identity() {
    let (set, _) = ids();
    let article = data(1000);
    let descriptor = patch(&article, LOCAL_A, "a@b", 3);
    let patch = Envelope::patch(&descriptor, &article).expect("valid");
    let bytes = object(&patch, &article);
    assert_eq!(
        verify_patch(&bytes, &descriptor, patch.digest()),
        Ok(&article[..])
    );

    let packets = data(300);
    let index = Envelope::index(set, 4096, &packets).expect("valid");
    let index_bytes = object(&index, &packets);
    assert_eq!(
        verify_index(&index_bytes, &set, 4096, index.digest()),
        Ok(&packets[..])
    );
    assert_eq!(
        verify_index(&index_bytes, &set, 8192, index.digest()),
        Err(Error::Mismatch("slice size"))
    );
    assert_eq!(
        verify_index(&index_bytes, &[0; 16], 4096, index.digest()),
        Err(Error::Mismatch("set"))
    );

    let packet = data(200);
    let recovery = Envelope::recovery(set, 4096, 9, &packet).expect("valid");
    let recovery_bytes = object(&recovery, &packet);
    assert_eq!(
        verify_recovery(&recovery_bytes, &set, 4096, 9, recovery.digest()),
        Ok(&packet[..])
    );
    assert_eq!(
        verify_recovery(&recovery_bytes, &set, 4096, 10, recovery.digest()),
        Err(Error::Mismatch("exponent"))
    );
    assert_eq!(
        verify_index(&recovery_bytes, &set, 4096, recovery.digest()),
        Err(Error::Mismatch("kind"))
    );
}

#[test]
fn any_changed_byte_fails_verification() {
    let article = data(64);
    let descriptor = patch(&article, LOCAL_A, "a@b", 3);
    let envelope = Envelope::patch(&descriptor, &article).expect("valid");
    let bytes = object(&envelope, &article);
    for i in 0..bytes.len() {
        let mut tampered = bytes.clone();
        tampered[i] ^= 0x01;
        let result = verify_patch(&tampered, &descriptor, envelope.digest());
        assert!(result.is_err(), "byte {i} accepted");
        if i >= envelope.header_bytes().len() {
            assert_eq!(result, Err(Error::Digest), "payload byte {i}");
        }
    }
}

#[test]
fn a_consistent_forgery_fails_the_local_descriptor() {
    let article = data(100);
    let descriptor = patch(&article, LOCAL_A, "a@b", 3);

    // A self-consistent object for other bytes, with the forger's own digest.
    let other = data(101)[1..].to_vec();
    let mut forged = patch(&other, LOCAL_A, "a@b", 3);
    let envelope = Envelope::patch(&forged, &other).expect("valid");
    assert_eq!(
        verify_patch(&object(&envelope, &other), &descriptor, envelope.digest()),
        Err(Error::Mismatch("payload hash"))
    );

    let cases: [(Change, &str); 4] = [
        (|s| s.set[0] ^= 1, "set"),
        (|s| s.file[0] ^= 1, "file"),
        (|s| s.file_length += 1, "file length"),
        (
            |s| {
                s.range.start += 1;
                s.range.end += 1;
            },
            "range",
        ),
    ];
    for (change, field) in cases {
        forged = descriptor.clone();
        change(&mut forged.source);
        let envelope = Envelope::patch(&forged, &article).expect("valid");
        let bytes = object(&envelope, &article);
        assert_eq!(
            verify_patch(&bytes, &descriptor, envelope.digest()),
            Err(Error::Mismatch(field))
        );
        // A forged object at the trusted key still fails the trusted digest.
        let trusted = Envelope::patch(&descriptor, &article).expect("valid");
        assert_eq!(
            verify_patch(&bytes, &descriptor, trusted.digest()),
            Err(Error::Digest)
        );
    }
}

#[test]
fn malformed_structure_is_rejected_before_use() {
    let (set, _) = ids();
    let payload = data(40);
    let envelope = Envelope::index(set, 4096, &payload).expect("valid");
    let bytes = object(&envelope, &payload);
    let edit = |at: usize, with: &[u8]| {
        let mut b = bytes.clone();
        b[at..at + with.len()].copy_from_slice(with);
        b
    };

    assert_eq!(reject(&edit(0, b"IDRP")), Error::Magic);
    assert_eq!(reject(&edit(4, &2u16.to_le_bytes())), Error::Version(2));
    assert_eq!(reject(&edit(6, &[9])), Error::Malformed("kind"));
    assert_eq!(reject(&edit(7, &[1])), Error::Malformed("flags"));
    assert_eq!(
        reject(&edit(8, &75u16.to_le_bytes())),
        Error::Malformed("header length")
    );
    assert_eq!(
        reject(&edit(10, &u64::MAX.to_le_bytes())),
        Error::Malformed("payload length")
    );
    assert_eq!(
        reject(&edit(10, &41u64.to_le_bytes())),
        Error::Malformed("object length")
    );
    assert_eq!(
        reject(&edit(66, &4097u64.to_le_bytes())),
        Error::Malformed("slice size")
    );
    assert_eq!(
        reject(&edit(18, &[0; 32])),
        Error::Malformed("payload digest")
    );
    assert_eq!(
        reject(&[bytes.as_slice(), &[0]].concat()),
        Error::Malformed("object length")
    );
    assert_eq!(
        reject(&bytes[..bytes.len() - 1]),
        Error::Malformed("object length")
    );
    assert_eq!(reject(&bytes[..20]), Error::Malformed("truncated header"));

    // A patch whose range disagrees with its payload length.
    let article = data(10);
    let p = Envelope::patch(&patch(&article, LOCAL_A, "a@b", 3), &article).expect("valid");
    let mut bad = object(&p, &article);
    bad[98..106].copy_from_slice(&768_011u64.to_le_bytes());
    assert_eq!(reject(&bad), Error::Malformed("patch range"));
}

#[test]
fn encode_rejects_bytes_that_disagree_with_the_descriptor() {
    let (set, _) = ids();
    let article = data(100);
    let descriptor = patch(&article, LOCAL_A, "a@b", 3);
    assert_eq!(
        Envelope::patch(&descriptor, &article[1..]).err(),
        Some(Error::Invalid("article length"))
    );
    let mut changed = article.clone();
    changed[0] ^= 1;
    assert_eq!(
        Envelope::patch(&descriptor, &changed).err(),
        Some(Error::Invalid("article digest"))
    );
    let mut invalid = descriptor;
    invalid.source.range.end = invalid.source.file_length + 1;
    assert_eq!(
        Envelope::patch(&invalid, &article).err(),
        Some(Error::Invalid("patch descriptor"))
    );
    assert_eq!(
        Envelope::index(set, 4098, &article).err(),
        Some(Error::Invalid("slice size"))
    );
    assert_eq!(
        Envelope::recovery(set, 4096, 0, &[]).err(),
        Some(Error::Invalid("payload length"))
    );
}

#[test]
fn a_descriptor_alone_names_and_bounds_its_object() {
    let article = data(100);
    let descriptor = patch(&article, LOCAL_A, "a@b", 3);
    let envelope = Envelope::patch(&descriptor, &article).expect("valid");
    let expected = Header::patch(&descriptor).expect("valid");
    assert_eq!(&expected, envelope.header());
    assert_eq!(expected.object_len(), envelope.object_len());
    assert_eq!(expected.key(envelope.digest()), envelope.key());
    let (header, len) = Header::decode(envelope.header_bytes()).expect("valid");
    assert_eq!((header, len), (expected, PATCH_LEN));
}
