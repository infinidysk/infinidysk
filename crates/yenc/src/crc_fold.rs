//! CRC-32 for the `x86_64` CPUs on which `crc32fast` is slower than rapidyenc was.
//!
//! `crc32fast` and rapidyenc both fold four 16-byte accumulators with carry-less
//! multiplies, so the difference is in the compiled loop. On a Xeon E3-1270 v2 (Ivy
//! Bridge), where one multiply takes 18 micro-operations, `crc32fast` was at 93 to 97% of
//! rapidyenc on 64 KiB and 128 KiB chunks, and that put the article row that decodes and
//! then computes the CRC below rapidyenc. The loop of this file is at 100% there, and that
//! row at 102%. On a Celeron J4125 (Goldmont Plus), where the multiply runs from microcode
//! too, `crc32fast` was at 83% on those chunks and that row at 95%. The loop of this file
//! is at 102% there, and that row at 103%. On a Xeon E5-2699 v4 (Broadwell), where the
//! multiply is one micro-operation, `crc32fast` was still at 86 to 88% on those chunks and
//! that row at 99%; the loop of this file is at 102 to 103% there, and that row at 100%.
//!
//! The loop is not faster everywhere. On a Skylake Xeon it is at 101% of rapidyenc and
//! `crc32fast` at 106 to 109%, and a Core i7-6700HQ (Skylake) has `crc32fast` at 111 to
//! 112%. So only the CPUs of [`measured_faster`] take it.
//!
//! This file folds the aligned middle of the data and leaves the rest to `crc32fast`: the
//! four accumulators are 64 bytes that have the same CRC as all the data folded so far, so
//! `crc32fast` continues from them.

use core::arch::x86_64::{
    __cpuid, __m128i, _mm_cvtsi32_si128, _mm_load_si128, _mm_set_epi64x, _mm_storeu_si128,
    _mm_xor_si128,
};
use std::arch::is_x86_feature_detected as has;
use std::sync::LazyLock;

/// The fold constants for a distance of 512 bits, as `crc32fast` has them.
const K1: i64 = 0x1_5444_2bd4;
const K2: i64 = 0x1_c6e4_1596;
/// Shortest input that is folded here. It leaves at least 448 aligned bytes.
const MIN: usize = 512;

/// CRC-32 with the loop of this file, when the input is long enough and this CPU is one
/// that is faster with it.
#[inline]
pub(crate) fn fold(crc: u32, data: &[u8]) -> Option<u32> {
    static USE: LazyLock<bool> = LazyLock::new(|| {
        let (vendor, version) = (__cpuid(0), __cpuid(1).eax);
        has!("pclmulqdq")
            && has!("sse2")
            && measured_faster([vendor.ebx, vendor.edx, vendor.ecx], version)
    });
    // SAFETY: `USE` is true only when the CPU has `pclmulqdq` and `sse2`.
    (data.len() >= MIN && *USE).then(|| unsafe { fold_long(crc, data) })
}

/// Whether the CPU with this vendor string and this version (leaf 1 of `cpuid`) is one on
/// which the loop of this file was measured to be faster than `crc32fast`: Ivy Bridge,
/// Broadwell and Goldmont Plus.
fn measured_faster(vendor: [u32; 3], version: u32) -> bool {
    // "GenuineIntel", four characters to a register.
    let intel = vendor == [0x756e_6547, 0x4965_6e69, 0x6c65_746e];
    let family = (version >> 8) & 0xf;
    let model = ((version >> 4) & 0xf) | ((version >> 12) & 0xf0);
    // 58 is the Ivy Bridge client core, 62 the same core in the server CPUs. 79 is the
    // Broadwell server core that was measured; 61, 71 and 86 are the same core in the
    // client CPUs and in the Xeon D. 122 is Goldmont Plus.
    intel && family == 6 && matches!(model, 58 | 62 | 61 | 71 | 79 | 86 | 122)
}

/// SAFETY: the CPU has `pclmulqdq` and `sse2`, and `data` has at least [`MIN`] bytes.
#[target_feature(enable = "pclmulqdq", enable = "sse2")]
unsafe fn fold_long(crc: u32, data: &[u8]) -> u32 {
    let (head, rest) = data.split_at(data.as_ptr().align_offset(16));
    let (middle, tail) = rest.split_at(rest.len() / 64 * 64);
    let mut hasher = crc32fast::Hasher::new_with_initial(crc);
    hasher.update(head);
    // SAFETY: `middle` starts at a 16-byte boundary and is a multiple of 64 bytes. `head`
    // is shorter than 16 bytes, so `middle` has at least 448 of the `MIN` bytes.
    let folded = unsafe { fold_middle(!hasher.finalize(), middle) };
    // The CRC before `middle` is in `folded`, so the rest starts from a register of zero.
    let mut hasher = crc32fast::Hasher::new_with_initial(!0);
    hasher.update(&folded);
    hasher.update(tail);
    hasher.finalize()
}

/// Folds `middle` into 64 bytes that have the same effect on a CRC register of zero as
/// `middle` has on the register `start`.
///
/// The loop is in assembly because its speed depends on its form: it has the instruction
/// order and the registers of the loop that GCC made for rapidyenc. The same loop from
/// intrinsics, as the compiler arranged it, was at 97% of rapidyenc on Ivy Bridge and at
/// 86% on Broadwell.
///
/// SAFETY: the CPU has `pclmulqdq` and `sse2`. `middle` starts at a 16-byte boundary, and
/// its length is a multiple of 64 and at least 64.
#[target_feature(enable = "pclmulqdq", enable = "sse2")]
unsafe fn fold_middle(start: u32, middle: &[u8]) -> [u8; 64] {
    let keys = _mm_set_epi64x(K2, K1);
    #[allow(clippy::cast_ptr_alignment)] // The caller guarantees the 16-byte boundary.
    let block = middle.as_ptr().cast::<__m128i>();
    let mut folded = [0; 64];
    // SAFETY: the caller guarantees the alignment and at least 64 bytes for the four
    // loads. The loop reads 64 bytes at a time from byte 64 up to `end`, the end of
    // `middle`, and writes registers only. The stores stay inside `folded`.
    unsafe {
        let start = _mm_cvtsi32_si128(start.cast_signed());
        let mut x0 = _mm_xor_si128(_mm_load_si128(block), start);
        let mut x1 = _mm_load_si128(block.add(1));
        let mut x2 = _mm_load_si128(block.add(2));
        let mut x3 = _mm_load_si128(block.add(3));
        if middle.len() > 64 {
            core::arch::asm!(
                "2:",
                "movdqa xmm4, xmm0",
                "pclmulqdq xmm0, xmm5, 0x11",
                "add {block}, 64",
                "pclmulqdq xmm4, xmm5, 0x00",
                "xorps xmm0, xmm4",
                "movdqa xmm4, xmm1",
                "pclmulqdq xmm1, xmm5, 0x11",
                "pclmulqdq xmm4, xmm5, 0x00",
                "pxor xmm0, [{block} - 64]",
                "xorps xmm1, xmm4",
                "movdqa xmm4, xmm2",
                "pclmulqdq xmm2, xmm5, 0x11",
                "pclmulqdq xmm4, xmm5, 0x00",
                "pxor xmm1, [{block} - 48]",
                "xorps xmm2, xmm4",
                "movdqa xmm4, xmm3",
                "pclmulqdq xmm3, xmm5, 0x11",
                "pclmulqdq xmm4, xmm5, 0x00",
                "pxor xmm2, [{block} - 32]",
                "xorps xmm3, xmm4",
                "pxor xmm3, [{block} - 16]",
                "cmp {block}, {end}",
                "jne 2b",
                block = inout(reg) middle.as_ptr().add(64) => _,
                end = in(reg) middle.as_ptr().add(middle.len()),
                inout("xmm0") x0,
                inout("xmm1") x1,
                inout("xmm2") x2,
                inout("xmm3") x3,
                out("xmm4") _,
                in("xmm5") keys,
                options(nostack, readonly),
            );
        }
        for (lane, x) in [x0, x1, x2, x3].into_iter().enumerate() {
            _mm_storeu_si128(folded.as_mut_ptr().add(lane * 16).cast(), x);
        }
    }
    folded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_measured_cpus() {
        let intel = [0x756e_6547, 0x4965_6e69, 0x6c65_746e];
        let amd = [0x6874_7541, 0x6974_6e65, 0x444d_4163];
        // Leaf 1 of a Xeon E3-1270 v2 and of an Ivy Bridge server CPU.
        assert!(measured_faster(intel, 0x0003_06a9));
        assert!(measured_faster(intel, 0x0003_06e4));
        // Leaf 1 of a Xeon E5-2699 v4, and of a Broadwell client CPU, a Broadwell-H and a
        // Xeon D.
        for version in [0x0004_06f1, 0x0003_06d4, 0x0004_0671, 0x0005_0663] {
            assert!(measured_faster(intel, version), "{version:#x}");
        }
        // Leaf 1 of a Celeron J4125 (Goldmont Plus).
        assert!(measured_faster(intel, 0x0007_06a8));
        // Sandy Bridge, Haswell, Skylake client and server, Goldmont, Tremont.
        for version in [
            0x0002_06a7,
            0x0003_06c3,
            0x0005_06e3,
            0x0005_0654,
            0x0005_06c9,
            0x0009_0661,
        ] {
            assert!(!measured_faster(intel, version), "{version:#x}");
        }
        // The same family and model numbers from another vendor are another CPU.
        assert!(!measured_faster(amd, 0x0003_06a9));
    }

    #[test]
    fn fold_matches_crc32fast() {
        if !(has!("pclmulqdq") && has!("sse2")) {
            return;
        }
        let data: Vec<u8> = (0..6000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        // Every alignment of the start, and lengths around the 64-byte blocks.
        for start in 0..18 {
            let lengths = (MIN..=data.len() - start).step_by(7);
            for len in lengths.chain(MIN..MIN + 200) {
                let part = &data[start..start + len];
                for crc in [0, 0x1966, !0] {
                    let mut expected = crc32fast::Hasher::new_with_initial(crc);
                    expected.update(part);
                    // SAFETY: the CPU has both features, and `part` has `MIN` bytes.
                    let found = unsafe { fold_long(crc, part) };
                    assert_eq!(found, expected.finalize(), "start {start}, length {len}");
                }
            }
        }
    }
}
