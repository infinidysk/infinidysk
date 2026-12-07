//! CRC-32 for `x86_64` CPUs with `PCLMULQDQ` and without `VPCLMULQDQ`.
//!
//! `crc32fast` and rapidyenc both fold four 16-byte accumulators with carry-less
//! multiplies, so the difference is in the compiled loop. On Ivy Bridge (Xeon E3-1270 v2),
//! Goldmont Plus (Celeron J4125) and Broadwell (Xeon E5-2699 v4), `crc32fast` ran at 83 to
//! 97% of rapidyenc on 64 KiB and 128 KiB chunks while rapidyenc's fold loop ran at 100 to
//! 103%. On Skylake, Coffee Lake, Cascade Lake and Tremont, `crc32fast` measured 102 to
//! 114% of rapidyenc.
//!
//! Therefore, CPUs with `PCLMULQDQ` and without `VPCLMULQDQ` default to this fold loop
//! (parity by construction on unmeasured models), while CPUs with `VPCLMULQDQ` (and the
//! measured `crc32fast` winners in [`crc32fast_measured_faster`]) stay on `crc32fast`.

use core::arch::x86_64::{
    __cpuid, __m128i, _mm_clmulepi64_si128, _mm_cvtsi32_si128, _mm_cvtsi128_si32, _mm_load_si128,
    _mm_loadu_si128, _mm_set_epi64x, _mm_srli_si128, _mm_xor_si128,
};
use std::arch::is_x86_feature_detected as has;

/// The fold constants for a distance of 512 bits (4 x 16 bytes), as `crc32fast` has them.
const K1: i64 = 0x1_5444_2bd4;
const K2: i64 = 0x1_c6e4_1596;
/// The fold constants for a distance of 128 bits (16 bytes).
const K3: i64 = 0x1_7519_97d0;
const K4: i64 = 0x0_ccaa_009e;
/// Barrett reduction constants: `floor(x^95 / G(x))` and `G(x)`, bit-reflected.
const BARRETT_MU: i64 = 0xb4e5_b025_f701_1641_u64.cast_signed();
const BARRETT_G: i64 = 0x1_db71_0641;
/// Shortest input that is folded here. Guarantees at least 128 aligned bytes in `middle`.
const MIN: usize = 192;

/// Returns the fold-loop CRC-32 entry point when this CPU should default to it:
/// `PCLMULQDQ` + `SSE2`, no `VPCLMULQDQ` wide path, and not a model measured faster on
/// `crc32fast`.
pub(crate) fn select() -> Option<fn(u32, &[u8]) -> u32> {
    let has_wide = has!("vpclmulqdq") && (has!("avx2") || has!("avx512f"));
    if !has!("pclmulqdq") || !has!("sse2") || has_wide {
        return None;
    }
    let (vendor, version) = (__cpuid(0), __cpuid(1).eax);
    let keep_crc32fast = crc32fast_measured_faster([vendor.ebx, vendor.edx, vendor.ecx], version);
    (!keep_crc32fast).then_some(entry)
}

/// Entry point stored in the crate-wide CRC dispatch pointer.
fn entry(crc: u32, data: &[u8]) -> u32 {
    if data.len() < MIN {
        return crc32fast_crc(crc, data);
    }
    // SAFETY: `select` only returns `entry` when the CPU has `pclmulqdq` and `sse2`, and
    // `data.len() >= MIN`.
    unsafe { fold_long(crc, data) }
}

#[inline]
fn crc32fast_crc(crc: u32, data: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new_with_initial(crc);
    hasher.update(data);
    hasher.finalize()
}

/// Whether the CPU with this vendor string and this version (leaf 1 of `cpuid`) was
/// measured to be faster on `crc32fast` than on rapidyenc's 128-bit fold loop:
/// Skylake/Kaby/Coffee/Comet/Cascade Lake and Tremont.
fn crc32fast_measured_faster(vendor: [u32; 3], version: u32) -> bool {
    // "GenuineIntel", four characters to a register.
    let intel = vendor == [0x756e_6547, 0x4965_6e69, 0x6c65_746e];
    let base_family = (version >> 8) & 0xf;
    let family = if base_family == 0xf {
        base_family + ((version >> 20) & 0xff)
    } else {
        base_family
    };
    let model = if matches!(base_family, 6 | 0xf) {
        ((version >> 4) & 0xf) | ((version >> 12) & 0xf0)
    } else {
        (version >> 4) & 0xf
    };
    // Skylake client/server and derivatives (Kaby, Coffee, Comet, Cascade Lake):
    // 78, 85 (Xeon Skylake / Cascade Lake), 94 (i7-6700HQ), 142, 158 (i5-8500T), 165, 166.
    // Tremont: 134 (Snow Ridge), 150 (Celeron J6412), 156 (Jasper Lake).
    intel
        && family == 6
        && matches!(
            model,
            78 | 85 | 94 | 134 | 142 | 150 | 156 | 158 | 165 | 166
        )
}

/// Folds `a` forward by 128 bits and XORs into `b`.
#[inline]
#[target_feature(enable = "pclmulqdq", enable = "sse2")]
fn reduce128(a: __m128i, b: __m128i, keys: __m128i) -> __m128i {
    let t1 = _mm_clmulepi64_si128::<0x00>(a, keys);
    let t2 = _mm_clmulepi64_si128::<0x11>(a, keys);
    _mm_xor_si128(_mm_xor_si128(b, t1), t2)
}

/// SAFETY: the CPU has `pclmulqdq` and `sse2`, and `data` has at least [`MIN`] bytes.
#[target_feature(enable = "pclmulqdq", enable = "sse2")]
unsafe fn fold_long(crc: u32, data: &[u8]) -> u32 {
    let (head, rest) = data.split_at(data.as_ptr().align_offset(16));
    let (middle, tail) = rest.split_at(rest.len() / 64 * 64);
    let crc = if head.is_empty() {
        crc
    } else {
        crc32fast_crc(crc, head)
    };
    // SAFETY: `middle` starts at a 16-byte boundary and is a multiple of 64 bytes. `head`
    // is shorter than 16 bytes, so `middle` has at least 128 of the `MIN` bytes.
    let [x0, x1, x2, x3] = unsafe { fold_middle(!crc, middle) };
    let k3k4 = _mm_set_epi64x(K4, K3);
    let mut x = reduce128(x0, x1, k3k4);
    x = reduce128(x, x2, k3k4);
    x = reduce128(x, x3, k3k4);
    let (chunks, rem) = tail.as_chunks::<16>();
    for chunk in chunks {
        // SAFETY: `chunk` is 16 readable bytes.
        let word = unsafe { _mm_loadu_si128(chunk.as_ptr().cast()) };
        x = reduce128(x, word, k3k4);
    }
    // Fold the 128-bit accumulator to 96 bits, then Barrett-reduce to 32 bits.
    let x = _mm_xor_si128(
        _mm_clmulepi64_si128::<0x10>(x, k3k4),
        _mm_srli_si128::<8>(x),
    );
    let barrett = _mm_set_epi64x(BARRETT_G, BARRETT_MU);
    let t = _mm_clmulepi64_si128::<0x00>(x, barrett);
    let t = _mm_clmulepi64_si128::<0x10>(t, barrett);
    let crc = !_mm_cvtsi128_si32(_mm_srli_si128::<8>(_mm_xor_si128(x, t))).cast_unsigned();
    if rem.is_empty() {
        crc
    } else {
        crc32fast_crc(crc, rem)
    }
}

/// Folds `middle` into four 128-bit accumulators with the same CRC effect on a register of
/// zero as `middle` has on the register `start`.
///
/// The loop is in assembly because its speed depends on its form: it has the instruction
/// order and the registers of the loop that GCC made for rapidyenc. The same loop from
/// intrinsics, as the compiler arranged it, was at 97% of rapidyenc on Ivy Bridge and at
/// 86% on Broadwell.
///
/// SAFETY: the CPU has `pclmulqdq` and `sse2`. `middle` starts at a 16-byte boundary, and
/// its length is a multiple of 64 and at least 64.
#[inline]
#[target_feature(enable = "pclmulqdq", enable = "sse2")]
unsafe fn fold_middle(start: u32, middle: &[u8]) -> [__m128i; 4] {
    let keys = _mm_set_epi64x(K2, K1);
    #[allow(clippy::cast_ptr_alignment)] // The caller guarantees the 16-byte boundary.
    let block = middle.as_ptr().cast::<__m128i>();
    // SAFETY: the caller guarantees the alignment and at least 64 bytes for the four
    // loads. The loop reads 64 bytes at a time from byte 64 up to `end`, the end of
    // `middle`, and writes registers only.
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
        [x0, x1, x2, x3]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_crc32fast_only_on_measured_winners() {
        let intel = [0x756e_6547, 0x4965_6e69, 0x6c65_746e];
        let amd = [0x6874_7541, 0x6974_6e65, 0x444d_4163];
        // Skylake client/server, Cascade Lake, Coffee Lake (i5-8500T), Tremont (J6412).
        for version in [
            0x0004_06e3, // 6/78
            0x0005_0654, // 6/85
            0x0005_06e3, // 6/94
            0x0008_06e9, // 6/142
            0x0009_06ea, // 6/158
            0x0009_0661, // 6/150
            0x0009_06c0, // 6/156
        ] {
            assert!(crc32fast_measured_faster(intel, version), "{version:#x}");
        }
        // Sandy Bridge, Ivy Bridge, Haswell, Broadwell, Goldmont, Goldmont Plus: take fold loop.
        for version in [
            0x0002_06a7, // 6/42
            0x0003_06a9, // 6/58
            0x0003_06e4, // 6/62
            0x0003_06c3, // 6/60
            0x0004_06f1, // 6/79
            0x0005_06c9, // 6/92
            0x0007_06a8, // 6/122
        ] {
            assert!(!crc32fast_measured_faster(intel, version), "{version:#x}");
        }
        // AMD CPUs with matching model bits are not Intel.
        assert!(!crc32fast_measured_faster(amd, 0x0005_06e3));
        // Extended family (e.g. AMD Zen 1, family 0x17) is decoded, not truncated to 0xf.
        assert!(!crc32fast_measured_faster(intel, 0x0080_0f11));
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
