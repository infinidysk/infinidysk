//! CRC-32 for the arm64 CPUs on which `crc32fast` is slower than rapidyenc was.
//!
//! `crc32fast` runs three chains of `crc32x` instructions side by side and merges them, or
//! folds with `PMULL` when the CPU has it. rapidyenc ran one chain. A Cortex-A53 cannot run
//! the three chains at once: on a Raspberry Pi 3 B+, which has no `PMULL`, `crc32fast` was at
//! 57 to 70% of rapidyenc on 64 KiB and 128 KiB chunks, and one chain was at 96 to 97%. On
//! a Raspberry Pi 4 (Cortex-A72, no `PMULL`), `crc32fast` was at 70 and 71% on 64 KiB chunks
//! in two runs and at 77% on 32-byte chunks; one chain was at 99% and 115%, and not slower
//! on any row. On every other CPU that was measured, `crc32fast` is as fast as one chain or
//! faster.

use core::arch::aarch64::{__crc32b, __crc32d};
use std::arch::is_aarch64_feature_detected as has;
use std::sync::LazyLock;

/// CRC-32 with one chain, when this CPU is one that is faster with it.
#[inline]
pub(crate) fn one_chain(crc: u32, data: &[u8]) -> Option<u32> {
    static USE: LazyLock<bool> = LazyLock::new(|| {
        // Only what was measured: a Cortex-A53 or Cortex-A72 with `PMULL` takes the folding
        // path of `crc32fast`, and that path is not measured on these cores.
        cfg!(target_os = "linux")
            && has!("crc")
            && !has!("aes")
            && std::fs::read_to_string("/proc/cpuinfo").is_ok_and(|text| only_measured_cores(&text))
    });
    // SAFETY: `USE` is true only when the CPU has the `crc` feature.
    USE.then(|| unsafe { chain(crc, data) })
}

/// Whether every CPU that Linux lists in `/proc/cpuinfo` is an Arm Cortex-A53 or Cortex-A72.
fn only_measured_cores(cpuinfo: &str) -> bool {
    let field = |name: &'static str| {
        cpuinfo.lines().filter_map(move |line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name).then(|| value.trim())
        })
    };
    field("CPU part").next().is_some()
        && field("CPU part").all(|part| matches!(part, "0xd03" | "0xd08"))
        && field("CPU implementer").all(|implementer| implementer == "0x41")
}

/// Continues a CRC-32 over `data` with one chain of `crc32x` instructions.
#[target_feature(enable = "crc")]
fn chain(crc: u32, data: &[u8]) -> u32 {
    let head = data.as_ptr().align_offset(8).min(data.len());
    let (head, rest) = data.split_at(head);
    let (words, tail) = rest.as_chunks::<8>();
    let mut crc = !crc;
    for &byte in head {
        crc = __crc32b(crc, byte);
    }
    let (blocks, rest) = words.as_chunks::<8>();
    for block in blocks {
        for word in block {
            crc = __crc32d(crc, u64::from_le_bytes(*word));
        }
    }
    for word in rest {
        crc = __crc32d(crc, u64::from_le_bytes(*word));
    }
    for &byte in tail {
        crc = __crc32b(crc, byte);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/proc/cpuinfo` of one CPU, as arm64 Linux prints it.
    fn cpu(implementer: &str, part: &str) -> String {
        format!(
            "processor\t: 0\nBogoMIPS\t: 38.40\nFeatures\t: fp asimd evtstrm crc32 cpuid\n\
             CPU implementer\t: {implementer}\nCPU architecture: 8\nCPU variant\t: 0x0\n\
             CPU part\t: {part}\nCPU revision\t: 4\n\n"
        )
    }

    #[test]
    fn selects_only_machines_of_measured_cores() {
        let a53 = cpu("0x41", "0xd03");
        let a72 = cpu("0x41", "0xd08");
        let a76 = cpu("0x41", "0xd0b");
        assert!(only_measured_cores(&a53.repeat(4)));
        assert!(only_measured_cores(&a72.repeat(4)));
        assert!(only_measured_cores(
            &[a53.repeat(4), a72.repeat(2)].concat()
        ));
        assert!(!only_measured_cores(&a76.repeat(4)));
        assert!(!only_measured_cores(
            &[a53.repeat(4), a76.repeat(2)].concat()
        ));
        // The same part number from another implementer is another core.
        assert!(!only_measured_cores(&cpu("0x51", "0xd03")));
        assert!(!only_measured_cores(""));
        assert!(!only_measured_cores("model name\t: another architecture\n"));
    }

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
