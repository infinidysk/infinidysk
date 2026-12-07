//! CRC-32 for arm64 CPUs without `PMULL` (`aes` feature).
//!
//! `crc32fast` runs three chains of `crc32x` instructions side by side and merges them when
//! the CPU lacks `PMULL`. rapidyenc runs one chain. In-order and older cores cannot overlap
//! three chains: on a Raspberry Pi 3 B+ (Cortex-A53, no `PMULL`) `crc32fast` ran at 57 to
//! 70% of rapidyenc on 64 KiB and 128 KiB chunks while one chain ran at 96 to 97%, and on a
//! Raspberry Pi 4 (Cortex-A72, no `PMULL`) `crc32fast` ran at 70 to 71% on 64 KiB chunks
//! while one chain ran at 99%.
//!
//! Every arm64 CPU with `crc` and without `aes` (`PMULL`) defaults to one chain here, which
//! matches rapidyenc's own arm64 dispatch and avoids reading `/proc/cpuinfo`. CPUs with
//! `PMULL` stay on `crc32fast`'s folding path.

use core::arch::aarch64::{__crc32b, __crc32d, __crc32h, __crc32w};
use std::arch::is_aarch64_feature_detected as has;

/// Returns the one-chain CRC-32 entry point when this CPU should default to it: `crc`
/// present and `aes` (`PMULL`) absent.
pub(crate) fn select() -> Option<fn(u32, &[u8]) -> u32> {
    (has!("crc") && !has!("aes")).then_some(entry)
}

/// Entry point stored in the crate-wide CRC dispatch pointer.
fn entry(crc: u32, data: &[u8]) -> u32 {
    // SAFETY: `select` only returns `entry` when the CPU has the `crc` feature.
    unsafe { chain(crc, data) }
}

/// Continues a CRC-32 over `data` with one chain of `crc32` instructions.
#[target_feature(enable = "crc")]
fn chain(crc: u32, mut data: &[u8]) -> u32 {
    let mut crc = !crc;
    // Align to an 8-byte boundary using 1-, 2- and 4-byte steps before the word loop.
    if data.len() >= 8 {
        if data.as_ptr().addr() & 1 != 0 {
            let (head, rest) = data.split_at(1);
            crc = __crc32b(crc, head[0]);
            data = rest;
        }
        if data.as_ptr().addr() & 2 != 0 {
            let (head, rest) = data.split_at(2);
            crc = __crc32h(crc, u16::from_le_bytes([head[0], head[1]]));
            data = rest;
        }
        if data.as_ptr().addr() & 4 != 0 {
            let (head, rest) = data.split_at(4);
            crc = __crc32w(
                crc,
                u32::from_le_bytes([head[0], head[1], head[2], head[3]]),
            );
            data = rest;
        }
    }
    let (words, mut tail) = data.as_chunks::<8>();
    let (blocks, rest) = words.as_chunks::<8>();
    for block in blocks {
        for word in block {
            crc = __crc32d(crc, u64::from_le_bytes(*word));
        }
    }
    for word in rest {
        crc = __crc32d(crc, u64::from_le_bytes(*word));
    }
    if tail.len() >= 4 {
        let (chunk, rest) = tail.split_at(4);
        crc = __crc32w(
            crc,
            u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
        );
        tail = rest;
    }
    if tail.len() >= 2 {
        let (chunk, rest) = tail.split_at(2);
        crc = __crc32h(crc, u16::from_le_bytes([chunk[0], chunk[1]]));
        tail = rest;
    }
    if let Some(&byte) = tail.first() {
        crc = __crc32b(crc, byte);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_matches_crc32fast() {
        if !has!("crc") {
            return;
        }
        let data: Vec<u8> = (0..1200u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        // Every alignment of the start, and every length around the eight-word blocks.
        for start in 0..16 {
            for len in 0..=data.len() - start {
                let part = &data[start..start + len];
                let mut expected = crc32fast::Hasher::new_with_initial(0x1966);
                expected.update(part);
                // SAFETY: the CPU has the `crc` feature.
                let found = unsafe { chain(0x1966, part) };
                assert_eq!(found, expected.finalize(), "start {start}, length {len}");
            }
        }
    }
}
