#![no_main]

use infinidysk_archive::crypt::{BLOCK, Derived, Kdf, Key};
use infinidysk_archive::{Error, rar, sevenzip};
use libfuzzer_sys::fuzz_target;

/// Per-input byte ceiling for 7z headers, decode buffers, and index structures.
const SEVENZIP_LIMIT: usize = 2 << 20;

fn dummy_key(kdf: &Kdf) -> Derived {
    match kdf {
        Kdf::Rar4 { .. } => Derived {
            key: Key::Aes128([0x42; 16]),
            iv: Some([0x24; BLOCK]),
        },
        Kdf::Rar5 { .. } | Kdf::SevenZip { .. } => Derived {
            key: Key::Aes256([0x42; 32]),
            iv: None,
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RarOutcome {
    Done(rar::Volume, Vec<rar::Entry>),
    Truncated,
    Err(Error),
}

fn scan_rar(data: &[u8], windowed: bool) -> RarOutcome {
    let mut scanner = rar::Scanner::new();
    let mut entries = Vec::new();
    // Every block advances at least 7 bytes and costs at most four calls (two
    // `Need` refills, a `Key`, and an `Entry`), so one call per byte stays linear
    // while leaving room for windowed refills.
    let max_steps = data.len() + 16;
    let total = data.len() as u64;
    let (mut at, mut buf): (u64, &[u8]) = if windowed { (0, &data[..0]) } else { (0, data) };

    for _ in 0..max_steps {
        match scanner.next(at, buf) {
            Ok(rar::Step::Need { offset, len }) => {
                if offset >= total {
                    return RarOutcome::Done(scanner.volume().clone(), entries);
                }
                let avail = total - offset;
                let want = len.min(avail);
                let have_end = at.saturating_add(buf.len() as u64);
                if at <= offset && have_end >= offset.saturating_add(want) {
                    return RarOutcome::Truncated;
                }
                let start = usize::try_from(offset).expect("offset within data");
                let end = if windowed {
                    usize::try_from(offset.saturating_add(want)).expect("end within data")
                } else {
                    data.len()
                };
                at = offset;
                buf = &data[start..end];
            }
            Ok(rar::Step::Entry(entry)) => {
                assert!(
                    entry.data.start <= entry.data.end,
                    "inverted RAR entry range: {:?}",
                    entry.data
                );
                entries.push(entry);
            }
            Ok(rar::Step::Key(kdf)) => {
                let derived = dummy_key(&kdf);
                scanner.add_key(kdf, derived);
            }
            Ok(rar::Step::End { .. }) => {
                return RarOutcome::Done(scanner.volume().clone(), entries);
            }
            Err(err) => return RarOutcome::Err(err),
        }
    }
    panic!(
        "RAR scanner exceeded {max_steps} steps on {}-byte input",
        data.len()
    );
}

#[derive(Debug, PartialEq, Eq)]
enum SevenZipOutcome {
    Done(Vec<sevenzip::Entry>),
    Truncated,
    Err(Error),
}

fn read_sevenzip(data: &[u8], windowed: bool) -> SevenZipOutcome {
    let mut reader = sevenzip::Reader::with_limit(SEVENZIP_LIMIT);
    let total = data.len() as u64;
    let (mut at, mut buf): (u64, &[u8]) = if windowed { (0, &data[..0]) } else { (0, data) };

    for _ in 0..16 {
        match reader.next(at, buf) {
            Ok(sevenzip::Step::Need { offset, len }) => {
                let Some(end) = offset.checked_add(len) else {
                    return SevenZipOutcome::Truncated;
                };
                if end > total {
                    return SevenZipOutcome::Truncated;
                }
                let have_end = at.saturating_add(buf.len() as u64);
                if at <= offset && have_end >= end {
                    return SevenZipOutcome::Truncated;
                }
                let start = usize::try_from(offset).expect("offset within data");
                let stop = if windowed {
                    usize::try_from(end).expect("end within data")
                } else {
                    data.len()
                };
                at = offset;
                buf = &data[start..stop];
            }
            Ok(sevenzip::Step::Key(kdf)) => {
                let derived = dummy_key(&kdf);
                reader.add_key(kdf, derived);
            }
            Ok(sevenzip::Step::Done(entries)) => {
                for entry in &entries {
                    if let Some(range) = &entry.data {
                        assert!(
                            range.start <= range.end,
                            "inverted 7z entry range: {range:?}"
                        );
                    }
                }
                return SevenZipOutcome::Done(entries);
            }
            Err(err) => return SevenZipOutcome::Err(err),
        }
    }
    panic!("7z reader exceeded 16 steps on {}-byte input", data.len());
}

fuzz_target!(|data: &[u8]| {
    let _ = infinidysk_archive::detect(data);

    let rar_full = scan_rar(data, false);
    let rar_win = scan_rar(data, true);
    assert_eq!(rar_full, rar_win, "RAR full vs windowed scan diverged");

    let sz_full = read_sevenzip(data, false);
    let sz_win = read_sevenzip(data, true);
    assert_eq!(sz_full, sz_win, "7z full vs windowed read diverged");
});
