//! Benchmark branch only: CRC-32 candidates for x86_64 CPUs on which `crc32fast` is slower
//! than rapidyenc (Goldmont Plus: 83%).
//!
//! `crc32fast` and rapidyenc both fold four 16-byte accumulators with carry-less
//! multiplies, so the difference is in the compiled loop. rapidyenc first moves to a 16-byte
//! boundary and then reads with aligned loads, which the compiler merges into the `pxor`.
//! `crc32fast` loads unaligned, which costs an instruction and a register per block, and
//! one multiply then takes a register that needs a REX prefix.
//!
//! The candidates fold the aligned middle of the data themselves and leave the rest to
//! `crc32fast`: the four accumulators are 64 bytes that have the same CRC as all the data
//! folded so far, so `crc32fast` continues from them.

use core::arch::x86_64::{
    __m128i, _mm_clmulepi64_si128, _mm_cvtsi32_si128, _mm_load_si128, _mm_set_epi64x,
    _mm_storeu_si128, _mm_xor_si128,
};

/// The fold constants for a distance of 512 bits, as `crc32fast` has them.
const K1: i64 = 0x1_5444_2bd4;
const K2: i64 = 0x1_c6e4_1596;
/// Shortest aligned middle that is folded here.
const MIN: usize = 512;

type Fold = unsafe fn(u32, &[u8]) -> [u8; 64];

fn crc32fast(crc: u32, data: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new_with_initial(crc);
    hasher.update(data);
    hasher.finalize()
}

/// SAFETY of the call: the CPU has `pclmulqdq`, which the caller of the candidates checks.
#[inline]
fn with(fold: Fold, crc: u32, data: &[u8]) -> u32 {
    let head = data.as_ptr().align_offset(16).min(data.len());
    let middle = (data.len() - head) / 64 * 64;
    if middle < MIN {
        return crc32fast(crc, data);
    }
    let (head, rest) = data.split_at(head);
    let (middle, tail) = rest.split_at(middle);
    let crc = crc32fast(crc, head);
    // SAFETY: `middle` starts at a 16-byte boundary and is a multiple of 64 bytes, at
    // least 64, and the CPU has `pclmulqdq`.
    let folded = unsafe { fold(!crc, middle) };
    // The start value is in `folded`, so the rest starts from a register of zero.
    let mut hasher = crc32fast::Hasher::new_with_initial(!0);
    hasher.update(&folded);
    hasher.update(tail);
    hasher.finalize()
}

pub(crate) fn aligned(crc: u32, data: &[u8]) -> u32 {
    with(fold_aligned, crc, data)
}

pub(crate) fn assembly(crc: u32, data: &[u8]) -> u32 {
    with(fold_assembly, crc, data)
}

/// Folds `middle` into 64 bytes with the same CRC register effect. `start` is the CRC
/// register before `middle`.
///
/// SAFETY: `middle` starts at a 16-byte boundary and its length is a multiple of 64, at
/// least 64.
#[target_feature(enable = "pclmulqdq", enable = "sse2")]
unsafe fn fold_aligned(start: u32, middle: &[u8]) -> [u8; 64] {
    let keys = _mm_set_epi64x(K2, K1);
    let fold = |x: __m128i, data: __m128i| {
        let low = _mm_clmulepi64_si128::<0x00>(x, keys);
        let high = _mm_clmulepi64_si128::<0x11>(x, keys);
        _mm_xor_si128(_mm_xor_si128(low, high), data)
    };
    let mut block = middle.as_ptr().cast::<__m128i>();
    // SAFETY: the caller guarantees the alignment and at least 64 bytes; the loop stays
    // inside `middle`.
    unsafe {
        let end = block.add(middle.len() / 16);
        #[allow(clippy::cast_possible_wrap)] // The bits of the register, not a number.
        let start = _mm_cvtsi32_si128(start as i32);
        let mut x = [
            _mm_xor_si128(_mm_load_si128(block), start),
            _mm_load_si128(block.add(1)),
            _mm_load_si128(block.add(2)),
            _mm_load_si128(block.add(3)),
        ];
        block = block.add(4);
        while block != end {
            x[0] = fold(x[0], _mm_load_si128(block));
            x[1] = fold(x[1], _mm_load_si128(block.add(1)));
            x[2] = fold(x[2], _mm_load_si128(block.add(2)));
            x[3] = fold(x[3], _mm_load_si128(block.add(3)));
            block = block.add(4);
        }
        let mut folded = [0; 64];
        for (lane, x) in x.into_iter().enumerate() {
            _mm_storeu_si128(folded.as_mut_ptr().add(lane * 16).cast(), x);
        }
        folded
    }
}

/// [`fold_aligned`] with the loop in assembly: the instruction order and the registers of
/// the loop that GCC makes for rapidyenc (every multiply on `xmm0` to `xmm5`).
///
/// SAFETY: as [`fold_aligned`].
#[target_feature(enable = "pclmulqdq", enable = "sse2")]
unsafe fn fold_assembly(start: u32, middle: &[u8]) -> [u8; 64] {
    let keys = _mm_set_epi64x(K2, K1);
    let block = middle.as_ptr().cast::<__m128i>();
    let mut folded = [0; 64];
    // SAFETY: the caller guarantees the alignment and at least 64 bytes. The loop reads
    // 64 bytes at a time up to `end`, which is the end of `middle`, and writes registers
    // only.
    unsafe {
        #[allow(clippy::cast_possible_wrap)] // The bits of the register, not a number.
        let start = _mm_cvtsi32_si128(start as i32);
        let mut x0 = _mm_xor_si128(_mm_load_si128(block), start);
        let mut x1 = _mm_load_si128(block.add(1));
        let mut x2 = _mm_load_si128(block.add(2));
        let mut x3 = _mm_load_si128(block.add(3));
        let end = middle.as_ptr().add(middle.len());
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
                end = in(reg) end,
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
    fn candidates_match_crc32fast() {
        if !std::arch::is_x86_feature_detected!("pclmulqdq") {
            return;
        }
        let data: Vec<u8> = (0..6000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        for start in 0..18 {
            for len in (0..=data.len() - start).step_by(7).chain([640, 1024, 4096]) {
                let part = &data[start..start + len];
                for crc in [0, 0x1966, !0] {
                    let expected = crc32fast(crc, part);
                    assert_eq!(aligned(crc, part), expected, "aligned {start} {len}");
                    assert_eq!(assembly(crc, part), expected, "assembly {start} {len}");
                }
            }
        }
    }
}
