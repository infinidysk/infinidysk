//! The SSE2, SSSE3, AVX, AVX2 and AVX-512 VBMI2 kernels (`x86_64`). `block.rs` holds the parts
//! every kernel shares.
#![allow(clippy::cast_possible_truncation)] // 64-bit only: `u64` to `usize` keeps every bit.

use core::arch::x86_64::{
    __cpuid, __m128i, __m256i, _mm_add_epi8, _mm_alignr_epi8, _mm_and_si128, _mm_cmpeq_epi8,
    _mm_cvtsi64_si128, _mm_load_si128, _mm_loadu_si128, _mm_maskz_compress_epi8, _mm_min_epu8,
    _mm_movemask_epi8, _mm_or_si128, _mm_set_epi8, _mm_set_epi64x, _mm_set1_epi8, _mm_set1_epi64x,
    _mm_setzero_si128, _mm_shuffle_epi8, _mm_storeu_si128, _mm_sub_epi8, _mm_testz_si128,
    _mm256_add_epi8, _mm256_alignr_epi8, _mm256_and_si256, _mm256_broadcastsi128_si256,
    _mm256_castsi128_si256, _mm256_castsi256_si128, _mm256_cmpeq_epi8, _mm256_cmpeq_epi8_mask,
    _mm256_extracti128_si256, _mm256_inserti128_si256, _mm256_loadu_si256,
    _mm256_mask_cmpeq_epi8_mask, _mm256_mask_sub_epi8, _mm256_maskz_compress_epi8, _mm256_min_epu8,
    _mm256_movemask_epi8, _mm256_or_si256, _mm256_permute2x128_si256, _mm256_set1_epi8,
    _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_storeu_si256, _mm256_sub_epi8,
    _mm256_testz_si256,
};

use crate::block::{BLOCK, Kernel, Lut, NEED, byte_popcounts, line_starts, stuffed_dots};

pub(crate) static SSSE3: Kernel = Kernel {
    blocks: blocks_ssse3,
    tail: tail_ssse3,
    table: true,
};

/// The SSSE3 kernel for CPUs that also have `popcnt`: Nehalem, Westmere, Goldmont and
/// Goldmont Plus. Tremont takes [`SSSE3_POPCNT_AHEAD`]. It counts the kept bytes of each
/// 16-byte group with `popcnt` and loads its shuffles before it stores
/// (`compact_block_loads_first`).
pub(crate) static SSSE3_POPCNT: Kernel = Kernel {
    blocks: blocks_ssse3_popcnt,
    tail: tail_ssse3_popcnt,
    table: true,
};

/// [`SSSE3_POPCNT`] with a dense loop that looks one block ahead, for the CPUs of
/// [`look_ahead_cpu`].
///
/// On a Celeron J6412 (Tremont), `SSSE3_POPCNT` has two speed levels, and a new process
/// gets one of them: about 2,400 MB/s on article data in 9 of 12 processes and about
/// 3,030 MB/s in the others, where rapidyenc is at 2,370. This kernel has one level, about
/// 2,700 MB/s. Against rapidyenc the article rows went from 103 to 127% to 114 to 122%,
/// and "4 KiB articles, each one different" from 95% to 101%. With the Linux store bypass
/// mitigation on, the 128 KiB article row went from 103% to 113%.
///
/// It is not the kernel of every CPU with `popcnt`. A Celeron J4125 (Goldmont Plus) has
/// one level with `SSSE3_POPCNT`, and this kernel was about 4% slower there without the
/// mitigation and about 3% faster with it. The same loop in the AVX encoding was 5 to 7%
/// slower on a Xeon E3-1270 v2.
pub(crate) static SSSE3_POPCNT_AHEAD: Kernel = Kernel {
    blocks: blocks_ssse3_popcnt_ahead,
    tail: tail_ssse3_popcnt_ahead,
    table: true,
};

pub(crate) static AVX: Kernel = Kernel {
    blocks: blocks_avx,
    tail: tail_avx,
    table: true,
};

pub(crate) static SSE2: Kernel = Kernel {
    blocks: blocks_sse2,
    tail: tail_sse2,
    table: false,
};

pub(crate) static AVX2: Kernel = Kernel {
    blocks: blocks_avx2,
    tail: tail_avx2,
    table: true,
};

pub(crate) static VBMI2: Kernel = Kernel {
    blocks: blocks_vbmi2,
    tail: tail_vbmi2,
    table: false,
};

/// Whether this CPU has SSSE3 with a byte shuffle so slow that the SSE2 kernel is the
/// better choice. The list is rapidyenc's (`platform.cc`): Intel Bonnell and Silvermont,
/// and AMD Bobcat. None of them has AVX.
pub(crate) fn slow_shuffle() -> bool {
    slow_shuffle_model(__cpuid(1).eax)
}

/// Whether this CPU is one on which [`SSSE3_POPCNT_AHEAD`] was measured to be the better
/// SSSE3 kernel: Intel Tremont.
pub(crate) fn look_ahead_cpu() -> bool {
    let vendor = __cpuid(0);
    tremont([vendor.ebx, vendor.edx, vendor.ecx], __cpuid(1).eax)
}

/// [`look_ahead_cpu`] for the vendor string and for `eax` of CPUID leaf 1.
fn tremont(vendor: [u32; 3], eax: u32) -> bool {
    // "GenuineIntel", four characters to a register.
    let intel = vendor == [0x756e_6547, 0x4965_6e69, 0x6c65_746e];
    let family = (eax >> 8) & 0xf;
    let model = ((eax >> 4) & 0xf) | ((eax >> 12) & 0xf0);
    // 150 is Elkhart Lake, which was measured (Celeron J6412). 134 is Snow Ridge and 156
    // is Jasper Lake: the same core.
    intel && family == 6 && matches!(model, 134 | 150 | 156)
}

/// [`slow_shuffle`] for the family and model in `eax` of CPUID leaf 1.
fn slow_shuffle_model(eax: u32) -> bool {
    let family = ((eax >> 8) & 0xf) + ((eax >> 16) & 0xff0);
    let model = ((eax >> 4) & 0xf) + ((eax >> 12) & 0xf0);
    match family {
        // Intel Bonnell and Silvermont.
        6 => matches!(
            model,
            0x1c | 0x26 | 0x27 | 0x35 | 0x36 | 0x37 | 0x4a | 0x4c | 0x4d | 0x5a | 0x5d
        ),
        // AMD Bobcat.
        0x5f => model <= 2,
        _ => false,
    }
}

/// See [`Kernel::blocks`]. The kernel for CPUs without SSSE3, which have no byte shuffle
/// to remove bytes inside a vector. It copies 16 bytes at a time up to the next `=`, CR or
/// LF and settles that byte, and any that follow it directly, with the bytes after it. A
/// control line, a `.` that may start the terminator and an escaped CR are left to scalar
/// code.
#[target_feature(enable = "sse2")]
unsafe fn blocks_sse2(src: *const u8, len: usize, dst: *mut u8, _: Lut) -> (usize, usize, bool) {
    /// A group of 16 bytes and the three bytes that may settle its last byte.
    const AHEAD: usize = 19;
    let v42 = _mm_set1_epi8(42);
    let special = (*b"=\r\n").map(|byte| _mm_set1_epi8(byte.cast_signed()));
    let (mut pos, mut out) = (0, dst);
    'groups: while pos + AHEAD <= len {
        // SAFETY: the loop conditions keep 19 bytes readable from `pos`. The output is
        // never longer than the input, so the 16-byte store ends inside the first
        // `pos + 16` bytes of `dst`.
        unsafe {
            let x = _mm_loadu_si128(src.add(pos).cast());
            let found = special.map(|byte| _mm_cmpeq_epi8(x, byte));
            let found = _mm_or_si128(_mm_or_si128(found[0], found[1]), found[2]);
            let mask = _mm_movemask_epi8(found).cast_unsigned();
            // The bytes after the first special one are stored too, and written over.
            _mm_storeu_si128(out.cast(), _mm_sub_epi8(x, v42));
            if mask == 0 {
                (pos, out) = (pos + 16, out.add(16));
                continue;
            }
            let plain = mask.trailing_zeros() as usize;
            (pos, out) = (pos + plain, out.add(plain));
            // Special bytes often come in a row: every byte of the group may be escaped.
            while pos + AHEAD <= len {
                let at = src.add(pos);
                match [*at, *at.add(1), *at.add(2), *at.add(3)] {
                    // An escaped CR leaves the decoder waiting for LF.
                    [b'=', b'\r', ..] => break 'groups,
                    [b'=', escaped, ..] => {
                        *out = escaped.wrapping_sub(106);
                        (pos, out) = (pos + 2, out.add(1));
                    }
                    // A `.` that may start the terminator, and a control line: scalar
                    // code decides those, from the CR on.
                    [b'\r', b'\n', b'.', b'\r' | b'='] | [b'\r', b'\n', b'=', b'y'] => {
                        break 'groups;
                    }
                    // A stuffed dot.
                    [b'\r', b'\n', b'.', _] => pos += 3,
                    [b'\r', b'\n', ..] => pos += 2,
                    // A CR or LF on its own is dropped.
                    [b'\r' | b'\n', ..] => pos += 1,
                    _ => break,
                }
            }
        }
    }
    // SAFETY: `out` started at `dst` and only moved forward inside the same buffer.
    (pos, unsafe { out.offset_from_unsigned(dst) }, false)
}

/// See [`Kernel::tail`]. The last bytes of a call go to scalar code.
unsafe fn tail_sse2(_: *const u8, _: usize, _: *mut u8, _: Lut) -> Option<(usize, bool)> {
    None
}

/// rapidyenc's lookup for `=`, CR and LF: entry `min(x, 15)` equals `x` only for those.
#[inline]
#[target_feature(enable = "ssse3")]
fn special_table() -> __m128i {
    let (eq, cr, lf) = (b'='.cast_signed(), b'\r'.cast_signed(), b'\n'.cast_signed());
    _mm_set_epi8(
        eq, -1, cr, -1, -1, lf, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
    )
}

/// The bit mask of four byte masks, lowest lane first.
#[inline]
#[target_feature(enable = "ssse3")]
fn bitmask(lanes: [__m128i; 4]) -> u64 {
    let [a, b, c, d] = lanes.map(|lane| u64::from(_mm_movemask_epi8(lane).cast_unsigned()));
    a | b << 16 | c << 32 | d << 48
}

/// Turns a 64-bit mask into four byte masks, one byte per bit.
#[inline]
#[target_feature(enable = "ssse3")]
fn expand_mask(mask: u64) -> [__m128i; 4] {
    const ONES: i64 = 0x0101_0101_0101_0101;
    let bits = _mm_set1_epi64x(0x8040_2010_0804_0201u64.cast_signed());
    let packed = _mm_cvtsi64_si128(mask.cast_signed());
    [0, 2, 4, 6].map(|lane| {
        let spread = _mm_shuffle_epi8(packed, _mm_set_epi64x(ONES * (lane + 1), ONES * lane));
        _mm_cmpeq_epi8(_mm_and_si128(spread, bits), bits)
    })
}

/// Writes the bytes of `decoded` whose bit in `mask` is clear and returns the new end of the
/// output.
///
/// SAFETY: `dst` is writable for 16 bytes past the output position of each 16-byte group.
#[inline]
#[target_feature(enable = "ssse3")]
unsafe fn compact_block(
    mut dst: *mut u8,
    lut: Lut,
    mut mask: u64,
    decoded: [__m128i; 4],
) -> *mut u8 {
    // Bytes kept in each group of 16, in every second byte.
    let mut kept = 0x0808_0808_0808_0808u64 - byte_popcounts(mask);
    kept += kept >> 8;
    for group in decoded {
        // SAFETY: the index is below 32768, and the caller guarantees the store. A byte
        // the shuffle keeps past the new end is overwritten by the next group.
        unsafe {
            let shuffle = _mm_load_si128(lut.add((mask & 0x7fff) as usize).cast());
            _mm_storeu_si128(dst.cast(), _mm_shuffle_epi8(group, shuffle));
            dst = dst.add((kept & 0xff) as usize);
        }
        kept >>= 16;
        mask >>= 16;
    }
    dst
}

/// [`compact_block`] with `popcnt` and every table load and output position before the
/// first store, so that no load of the block follows a store of the block.
///
/// Used by the `SSSE3_POPCNT`, `SSSE3_POPCNT_AHEAD` and `AVX` kernels. On a Celeron J4125
/// (Goldmont Plus) `SSSE3_POPCNT` ran the 128 KiB article row at 99 to 108% of rapidyenc
/// with this order, and at 95 to 98% with interleaved stores. On a Celeron J6412
/// (Tremont), a Skylake Xeon, an Alder Lake P-core and Zen 3, 4 and 5 the two orders
/// measure the same.
///
/// SAFETY: as [`compact_block`], and the CPU supports `popcnt`.
#[inline]
#[target_feature(enable = "ssse3,popcnt")]
unsafe fn compact_block_loads_first(
    dst: *mut u8,
    lut: Lut,
    mask: u64,
    decoded: [__m128i; 4],
) -> *mut u8 {
    let bits = [0, 1, 2, 3].map(|lane| ((mask >> (16 * lane)) & 0xffff) as usize);
    // SAFETY: as in `compact_block`.
    unsafe {
        let shuffles = bits.map(|bits| _mm_load_si128(lut.add(bits & 0x7fff).cast()));
        let packed = [0, 1, 2, 3].map(|lane| _mm_shuffle_epi8(decoded[lane], shuffles[lane]));
        let second = dst.add(16 - bits[0].count_ones() as usize);
        let third = second.add(16 - bits[1].count_ones() as usize);
        let fourth = third.add(16 - bits[2].count_ones() as usize);
        _mm_storeu_si128(dst.cast(), packed[0]);
        _mm_storeu_si128(second.cast(), packed[1]);
        _mm_storeu_si128(third.cast(), packed[2]);
        _mm_storeu_si128(fourth.cast(), packed[3]);
        fourth.add(16 - bits[3].count_ones() as usize)
    }
}

/// 32-byte form of [`compact_block`] for the 32-byte SSSE3 dense and sparse loops.
///
/// SAFETY: `dst` is writable for 32 bytes.
#[inline]
#[target_feature(enable = "ssse3")]
unsafe fn compact32_swar(
    dst: *mut u8,
    lut: Lut,
    lo: u32,
    hi: u32,
    out_a: __m128i,
    out_b: __m128i,
) -> *mut u8 {
    let mask = lo | (hi << 16);
    let pairs = mask - ((mask >> 1) & 0x5555_5555);
    let nibbles = (pairs & 0x3333_3333) + ((pairs >> 2) & 0x3333_3333);
    let deleted = (nibbles + (nibbles >> 4)) & 0x0f0f_0f0f;
    let mut kept = 0x0808_0808u32 - deleted;
    kept += kept >> 8;
    let k0 = (kept & 0xff) as usize;
    let k1 = ((kept >> 16) & 0xff) as usize;
    // SAFETY: indices are below 32768 and the caller guarantees 32 writable bytes.
    unsafe {
        let s0 = _mm_load_si128(lut.add((lo & 0x7fff) as usize).cast());
        let s1 = _mm_load_si128(lut.add((hi & 0x7fff) as usize).cast());
        _mm_storeu_si128(dst.cast(), _mm_shuffle_epi8(out_a, s0));
        let second = dst.add(k0);
        _mm_storeu_si128(second.cast(), _mm_shuffle_epi8(out_b, s1));
        second.add(k1)
    }
}

/// 32-byte form of [`compact_block_loads_first`]: both table loads and shuffles precede
/// the first store.
///
/// SAFETY: `dst` is writable for 32 bytes, and the CPU supports `popcnt`.
#[inline]
#[target_feature(enable = "ssse3,popcnt")]
unsafe fn compact32_loads_first(
    dst: *mut u8,
    lut: Lut,
    lo: u32,
    hi: u32,
    out_a: __m128i,
    out_b: __m128i,
) -> *mut u8 {
    // SAFETY: indices are below 32768 and the caller guarantees 32 writable bytes.
    unsafe {
        let s0 = _mm_load_si128(lut.add((lo & 0x7fff) as usize).cast());
        let s1 = _mm_load_si128(lut.add((hi & 0x7fff) as usize).cast());
        let p0 = _mm_shuffle_epi8(out_a, s0);
        let p1 = _mm_shuffle_epi8(out_b, s1);
        let second = dst.add(16 - lo.count_ones() as usize);
        _mm_storeu_si128(dst.cast(), p0);
        _mm_storeu_si128(second.cast(), p1);
        second.add(16 - hi.count_ones() as usize)
    }
}

/// Decodes one block from its bit masks: `remove` marks the bytes to delete, `equals` the
/// `=` bytes, and `shifted` is `equals` moved up by one bit with the escape carry in bit 0.
/// Slower than the loops in `blocks_*`, but right for every block, including one where an
/// escaped byte is itself `=`, CR or LF. Returns the new end of the output and whether the
/// last byte is an unescaped `=`. The bytes in `beyond` are not part of the block: they are
/// removed whatever they are.
///
/// SAFETY: `src` is readable for 64 bytes, and `dst` is writable for 16 bytes past the
/// output position of each 16-byte group.
#[cold]
#[inline(never)]
#[target_feature(enable = "ssse3")]
unsafe fn block_from_masks(
    src: *const u8,
    dst: *mut u8,
    lut: Lut,
    remove: u64,
    equals: u64,
    shifted: u64,
    beyond: u64,
) -> (*mut u8, bool) {
    const EVEN: u64 = 0x5555_5555_5555_5555;
    // In a run of `=`, every second one is escaped by the one before it. Adding the run
    // starts on even bits carries through each run, which marks the `=` that escape.
    let starts = equals & !shifted;
    let escapes = (equals.wrapping_add(starts & EVEN) ^ EVEN) & equals;
    let escaped = (escapes << 1) | (shifted & 1);
    let mask = (remove & !escaped) | beyond;
    let quoted = expand_mask(escaped);
    let (v42, v64) = (_mm_set1_epi8(42), _mm_set1_epi8(64));
    // SAFETY: the caller guarantees the 64-byte read and passes on the store guarantee.
    unsafe {
        let decoded = [0, 1, 2, 3].map(|lane| {
            let input = _mm_loadu_si128(src.add(16 * lane).cast());
            _mm_sub_epi8(input, _mm_add_epi8(v42, _mm_and_si128(quoted[lane], v64)))
        });
        (compact_block(dst, lut, mask, decoded), escapes >> 63 != 0)
    }
}

/// Defines the SSSE3 kernel under the given names for the given CPU features. The AVX
/// copy is the same code in three-operand encoding, which saves register copies: about 6%
/// on article data (Zen 3).
///
/// Each hot loop (`$dense`, `$sparse`, `$general`) is its own `#[inline(never)]` function
/// so register allocation stays isolated, and `$dense` / `$sparse` step by 32 bytes (two
/// 16-byte halves) so constants and outputs stay in XMM registers without spilling.
macro_rules! ssse3_kernel {
    ($features:literal, $blocks:ident, $general:ident, $dense:ident, $sparse:ident, $tail:ident, $compact:ident, $compact32:ident, $ahead:literal, $is_rare:expr) => {
        /// Decodes the first `take` bytes (1 to 64) of the block at `cur.pos`, whatever they
        /// hold. When scalar code must decide a line in them, decodes the bytes before that line.
        ///
        /// SAFETY: `src` is readable from `cur.pos` for 65 bytes, with two readable bytes before
        /// it when `cur.carry_starts` is set. `cur.out` is writable for 64 bytes, and `lut` is
        /// the compaction table.
        #[inline(never)]
        #[target_feature(enable = $features)]
        unsafe fn $general(src: *const u8, lut: Lut, cur: &mut Cursor, take: usize) -> Step {
            const EVEN: u64 = 0x5555_5555_5555_5555;
            let table = special_table();
            let fifteen = _mm_set1_epi8(15);
            let veq = _mm_set1_epi8(b'='.cast_signed());
            // SAFETY: the caller guarantees the block, the byte after it and the stores. A line
            // start inside the first `take` bytes has its next byte inside those 65 bytes.
            unsafe {
                let block = src.add(cur.pos);
                let input = [0, 16, 32, 48].map(|at| _mm_loadu_si128(block.add(at).cast()));
                let special = input
                    .map(|x| _mm_cmpeq_epi8(x, _mm_shuffle_epi8(table, _mm_min_epu8(x, fifteen))));
                let eq = input.map(|x| _mm_cmpeq_epi8(x, veq));
                let (whole, whole_eq) = (bitmask(special), bitmask(eq));
                let whole_starts =
                    (u128::from(whole & !whole_eq) << 2) | u128::from(cur.carry_starts);
                let (mut take, mut stop) = (take, false);
                let dots = loop {
                    let inside = !0u64 >> (BLOCK - take);
                    match line_starts(block, whole_starts as u64 & inside, false) {
                        Ok(dots) => break dots,
                        Err(0) => return Step::Stop,
                        Err(at) => (take, stop) = (at, true),
                    }
                };
                let inside = !0u64 >> (BLOCK - take);
                let (mask, mask_eq) = (whole & inside, whole_eq & inside);
                let remove = mask | dots | !inside;
                let shifted = (mask_eq << 1) | cur.esc;
                let escapes = if mask & shifted == 0 {
                    let (v42, v64) = (_mm_set1_epi8(42), _mm_set1_epi8(64));
                    let carry_eq = _mm_set1_epi8(-i8::from(cur.esc != 0));
                    let after = [
                        _mm_alignr_epi8::<15>(eq[0], carry_eq),
                        _mm_alignr_epi8::<15>(eq[1], eq[0]),
                        _mm_alignr_epi8::<15>(eq[2], eq[1]),
                        _mm_alignr_epi8::<15>(eq[3], eq[2]),
                    ];
                    let decoded = [0, 1, 2, 3].map(|i| {
                        _mm_sub_epi8(_mm_sub_epi8(input[i], v42), _mm_and_si128(after[i], v64))
                    });
                    cur.out = $compact(cur.out, lut, remove, decoded);
                    mask_eq
                } else {
                    (cur.out, _) =
                        block_from_masks(block, cur.out, lut, remove, mask_eq, shifted, !inside);
                    (mask_eq.wrapping_add(mask_eq & !shifted & EVEN) ^ EVEN) & mask_eq
                };
                cur.esc = (escapes >> (take - 1)) & 1;
                cur.carry_starts = (whole_starts >> take) as u64 & 3;
                cur.pos += take;
                if stop {
                    Step::Stop
                } else {
                    Step::Decoded((cur.esc != 0) == (*block.add(take - 1) == b'='))
                }
            }
        }

        /// The sparse loop of the SSSE3/AVX kernel: 32 bytes per turn.
        ///
        /// SAFETY: `src` is readable from `cur.pos - 1` to `stop + 65`, the byte before
        /// `cur.pos` is a `=` exactly when `cur.esc` is set, `cur.out` is writable for the
        /// input still to come, and `lut` is the compaction table.
        #[inline(never)]
        #[target_feature(enable = $features)]
        unsafe fn $sparse(src: *const u8, stop: usize, lut: Lut, cur: &mut Cursor) -> bool {
            const STEP: usize = 32;
            let (v42, v64) = (_mm_set1_epi8(42), _mm_set1_epi8(64));
            let veq = _mm_set1_epi8(b'='.cast_signed());
            let vdot = _mm_set1_epi8(b'.'.cast_signed());
            let table = special_table();
            let fifteen = _mm_set1_epi8(15);
            let half_mask = |lane: __m128i| _mm_movemask_epi8(lane).cast_unsigned();
            let mut out = cur.out;
            let mut esc = cur.esc as u32;
            let mut carry_break = (cur.carry_starts >> 1) as u32;
            let mut carry_pair = (cur.carry_starts as u32) & carry_break;
            // SAFETY: caller guarantees readability from `pos - 1` through `stop + 65` and
            // writability of `out` for remaining input.
            unsafe {
                let mut block = src.add(cur.pos);
                let end = src.add(stop);
                let rare = 'blocks: loop {
                    if block > end {
                        break false;
                    }
                    let a = _mm_loadu_si128(block.cast());
                    let b = _mm_loadu_si128(block.add(16).cast());
                    let sp_a = _mm_cmpeq_epi8(a, _mm_shuffle_epi8(table, _mm_min_epu8(a, fifteen)));
                    let sp_b = _mm_cmpeq_epi8(b, _mm_shuffle_epi8(table, _mm_min_epu8(b, fifteen)));
                    let mask = half_mask(sp_a) | (half_mask(sp_b) << 16);
                    if mask | carry_pair | esc == 0 {
                        _mm_storeu_si128(out.cast(), _mm_sub_epi8(a, v42));
                        _mm_storeu_si128(out.add(16).cast(), _mm_sub_epi8(b, v42));
                        carry_break = 0;
                        out = out.add(STEP);
                        block = block.add(STEP);
                        continue;
                    }
                    let mask_eq = half_mask(_mm_cmpeq_epi8(a, veq))
                        | (half_mask(_mm_cmpeq_epi8(b, veq)) << 16);
                    let breaks = mask & !mask_eq;
                    let dot = half_mask(_mm_cmpeq_epi8(a, vdot))
                        | (half_mask(_mm_cmpeq_epi8(b, vdot)) << 16);
                    let pairs = breaks & ((breaks << 1) | carry_break);
                    let starts = (pairs << 1) | carry_pair;
                    let mut remove = mask;
                    if starts & (dot | mask_eq) != 0 {
                        let equals = starts & mask_eq;
                        if equals != 0 {
                            let at = equals.trailing_zeros() as usize;
                            if equals & (equals - 1) != 0 || *block.add(at + 1) == b'y' {
                                break true;
                            }
                        }
                        let mut dots = starts & dot;
                        while dots != 0 {
                            let at = dots.trailing_zeros() as usize;
                            let here = block.add(at);
                            if *here.sub(2) == b'\r' && *here.sub(1) == b'\n' {
                                if matches!(*here.add(1), b'\r' | b'=') {
                                    break 'blocks true;
                                }
                                remove |= 1u32 << at;
                            }
                            dots &= dots - 1;
                        }
                    }
                    if mask & ((mask_eq << 1) | esc) != 0 {
                        break true;
                    }
                    let (mut out_a, mut out_b) = (_mm_sub_epi8(a, v42), _mm_sub_epi8(b, v42));
                    if mask_eq | esc != 0 {
                        let after_a = _mm_cmpeq_epi8(_mm_loadu_si128(block.sub(1).cast()), veq);
                        let after_b = _mm_cmpeq_epi8(_mm_loadu_si128(block.add(15).cast()), veq);
                        out_a = _mm_sub_epi8(out_a, _mm_and_si128(after_a, v64));
                        out_b = _mm_sub_epi8(out_b, _mm_and_si128(after_b, v64));
                    }
                    carry_break = breaks >> 31;
                    carry_pair = pairs >> 31;
                    esc = mask_eq >> 31;
                    out = $compact32(out, lut, remove & 0xffff, remove >> 16, out_a, out_b);
                    block = block.add(STEP);
                };
                cur.pos = block.offset_from_unsigned(src);
                cur.out = out;
                cur.esc = u64::from(esc);
                cur.carry_starts = u64::from((carry_break << 1) | carry_pair);
                rare
            }
        }

        /// See [`Kernel::blocks`]. The SSSE3 kernel, or the same code in AVX encoding.
        #[target_feature(enable = $features)]
        unsafe fn $blocks(
            src: *const u8,
            len: usize,
            dst: *mut u8,
            lut: Lut,
        ) -> (usize, usize, bool) {
            let mut cur = Cursor {
                pos: 0,
                out: dst,
                esc: 0,
                carry_starts: 0,
            };
            let mut ready = false;
            let mut sparse = false;
            let (mut seen, mut written, mut window) = (0, 0, FIRST_WINDOW);
            if let Some(last) = len.checked_sub(NEED) {
                while cur.pos <= last {
                    if ready {
                        let (from, from_out) = (cur.pos, cur.out);
                        let stop = last.min(from + (window - seen / BLOCK - 1) * BLOCK);
                        // SAFETY: `cur.pos > 0`, `stop <= last`, and `ready` ensures the byte
                        // before `cur.pos` matches `cur.esc`.
                        let rare = unsafe {
                            if sparse {
                                $sparse(src, stop, lut, &mut cur)
                            } else {
                                $dense(src, stop, lut, &mut cur)
                            }
                        };
                        // SAFETY: `cur.out` only moved forward inside the output buffer.
                        written += unsafe { cur.out.offset_from_unsigned(from_out) };
                        seen += cur.pos - from;
                        if seen >= window * BLOCK {
                            sparse = (seen - written) * SPARSE_BELOW < seen;
                            (seen, written, window) = (0, 0, WINDOW);
                        }
                        if !rare {
                            continue;
                        }
                    }
                    // Align block 1 onto a 16-byte boundary while keeping `cur.pos >= 49`.
                    let take = if cur.pos == 0 {
                        BLOCK - (src.addr() % 16)
                    } else {
                        BLOCK
                    };
                    // SAFETY: `cur.pos + 65 <= len`, and the caller guarantees the rest.
                    match unsafe { $general(src, lut, &mut cur, take) } {
                        Step::Decoded(exact) => ready = exact,
                        Step::Stop => break,
                    }
                }
            }
            (
                cur.pos,
                // SAFETY: `cur.out` started at `dst` and only moved forward inside the same buffer.
                unsafe { cur.out.offset_from_unsigned(dst) },
                cur.esc != 0,
            )
        }

        /// The dense loop of the SSSE3/AVX kernel: [`plain_run_dense`] in 32-byte blocks (two
        /// 16-byte halves) so constants and outputs stay in XMM registers without spilling.
        ///
        /// SAFETY: `src` is readable from `cur.pos - 1` to `stop + 65`, the byte before
        /// `cur.pos` is a `=` exactly when `cur.esc` is set, `cur.out` is writable for the
        /// input still to come, and `lut` is the compaction table.
        #[inline(never)]
        #[target_feature(enable = $features)]
        unsafe fn $dense(src: *const u8, stop: usize, lut: Lut, cur: &mut Cursor) -> bool {
            const STEP: usize = 32;
            let consts = core::hint::black_box(&DENSE_CONSTS);
            let [breaks_table, veq, vdot, vy, v42, v64] = consts.0.each_ref().map(|row| {
                // SAFETY: each row is 32 readable bytes.
                unsafe { _mm_loadu_si128(row.as_ptr().cast()) }
            });
            // SAFETY: `at` is readable from one byte before it to 17 bytes after it.
            let half = |at: *const u8| unsafe {
                let x = _mm_loadu_si128(at.cast());
                let breaks = _mm_cmpeq_epi8(x, _mm_shuffle_epi8(breaks_table, x));
                let eq = _mm_cmpeq_epi8(x, veq);
                // `breaks` and `eq` are disjoint 0x00/0xff masks; `add_epi8` avoids `psllw $7`.
                let special = _mm_add_epi8(breaks, eq);
                let after = _mm_cmpeq_epi8(_mm_loadu_si128(at.sub(1).cast()), veq);
                let next = _mm_loadu_si128(at.add(1).cast());
                let (dot, y) = (_mm_cmpeq_epi8(next, vdot), _mm_cmpeq_epi8(next, vy));
                let rare = _mm_or_si128(
                    _mm_or_si128(_mm_and_si128(breaks, dot), _mm_and_si128(eq, y)),
                    _mm_and_si128(special, after),
                );
                let decoded = _mm_sub_epi8(_mm_sub_epi8(x, v42), _mm_and_si128(after, v64));
                let remove = _mm_movemask_epi8(special).cast_unsigned();
                (rare, remove, decoded)
            };
            // SAFETY: caller guarantees readability from `pos - 1` through `stop + 65` and
            // writability of `out` for remaining input.
            unsafe {
                let first = src.add(cur.pos);
                if dense_must_wait(cur, first) {
                    return true;
                }
                let end = src.add(stop);
                if first > end {
                    return false;
                }
                let mut block = first;
                let mut out = cur.out;
                let rare = if $ahead {
                    // SAFETY: `at` is readable from one byte before it to 33 bytes after it.
                    let look_ahead = |at: *const u8| {
                        let (rare_a, remove_a, out_a) = half(at);
                        cluster_switch_after(u64::from(remove_a));
                        let (rare_b, remove_b, out_b) = half(at.add(16));
                        (
                            _mm_add_epi8(rare_a, rare_b),
                            opaque(u64::from(remove_a | (remove_b << 16))) as u32,
                            out_a,
                            out_b,
                        )
                    };
                    let (mut rare, mut remove, mut out_a, mut out_b) = look_ahead(block);
                    loop {
                        if ($is_rare)(rare) {
                            break true;
                        }
                        let next = block.add(STEP);
                        if next > end {
                            out = $compact32(out, lut, remove & 0xffff, remove >> 16, out_a, out_b);
                            block = next;
                            break false;
                        }
                        let ahead = look_ahead(next);
                        cluster_switch();
                        out = $compact32(out, lut, remove & 0xffff, remove >> 16, out_a, out_b);
                        block = next;
                        (rare, remove, out_a, out_b) = ahead;
                    }
                } else {
                    loop {
                        if block > end {
                            break false;
                        }
                        let (rare_a, remove_a, out_a) = half(block);
                        anchor(u64::from(remove_a));
                        let (rare_b, remove_b, out_b) = half(block.add(16));
                        let rare = _mm_add_epi8(rare_a, rare_b);
                        if ($is_rare)(rare) {
                            break true;
                        }
                        out = $compact32(out, lut, remove_a, remove_b, out_a, out_b);
                        block = block.add(STEP);
                    }
                };
                if block != first {
                    dense_leave(cur, src, block, out);
                }
                rare
            }
        }

        /// See [`Kernel::tail`].
        #[inline(never)]
        #[target_feature(enable = $features)]
        unsafe fn $tail(
            window: *const u8,
            skip: usize,
            dst: *mut u8,
            lut: Lut,
        ) -> Option<(usize, bool)> {
            let table = special_table();
            let fifteen = _mm_set1_epi8(15);
            let (v42, v64, veq) = (
                _mm_set1_epi8(42),
                _mm_set1_epi8(64),
                _mm_set1_epi8(b'='.cast_signed()),
            );
            // SAFETY: the caller guarantees the 64-byte read.
            let input = [0, 16, 32, 48].map(|at| unsafe { _mm_loadu_si128(window.add(at).cast()) });
            let special =
                input.map(|x| _mm_cmpeq_epi8(x, _mm_shuffle_epi8(table, _mm_min_epu8(x, fifteen))));
            let eq = input.map(|x| _mm_cmpeq_epi8(x, veq));
            // The first `skip` bytes were consumed before this call reached the tail.
            let live = !0u64 << skip;
            let mask = bitmask(special) & live;
            let full_eq = bitmask(eq);
            let mask_eq = full_eq & live;
            let breaks = mask & !mask_eq;
            let starts = (breaks & (breaks << 1)) << 1;
            let dots = if starts == 0 {
                0
            } else {
                // SAFETY: a candidate is two bytes after a CR or LF of the tail, so it is inside
                // the window with two window bytes before it. The window ends where the call ends.
                unsafe { stuffed_dots(window, starts, true) }?
            };
            // Deleting the skipped bytes too leaves only the tail's output. Each group's store
            // then ends inside the tail's length, or inside 16 bytes for a shorter tail.
            let remove = mask | dots | !live;
            // SAFETY: the caller guarantees the read, the table and `max(64 - skip, 16)` writable
            // bytes, which the stores below stay inside. The end pointer comes from `dst`.
            unsafe {
                let decoded = if mask_eq == 0 {
                    input.map(|x| _mm_sub_epi8(x, v42))
                } else {
                    let shifted = mask_eq << 1;
                    if mask & shifted != 0 || ((full_eq << 1) & live) != shifted {
                        let (end, esc) =
                            block_from_masks(window, dst, lut, remove, mask_eq, shifted, 0);
                        return Some((end.offset_from_unsigned(dst), esc));
                    }
                    let zero = _mm_setzero_si128();
                    let after = [
                        _mm_alignr_epi8::<15>(eq[0], zero),
                        _mm_alignr_epi8::<15>(eq[1], eq[0]),
                        _mm_alignr_epi8::<15>(eq[2], eq[1]),
                        _mm_alignr_epi8::<15>(eq[3], eq[2]),
                    ];
                    [0, 1, 2, 3].map(|i| {
                        _mm_sub_epi8(_mm_sub_epi8(input[i], v42), _mm_and_si128(after[i], v64))
                    })
                };
                let end = $compact(dst, lut, remove, decoded);
                Some((end.offset_from_unsigned(dst), mask_eq >> 63 != 0))
            }
        }
    };
}

ssse3_kernel!(
    "ssse3",
    blocks_ssse3,
    blocks_ssse3_general,
    dense_ssse3,
    sparse_ssse3,
    tail_ssse3,
    compact_block,
    compact32_swar,
    false,
    |rare| _mm_movemask_epi8(rare) != 0
);
ssse3_kernel!(
    "ssse3,popcnt",
    blocks_ssse3_popcnt,
    blocks_ssse3_popcnt_general,
    dense_ssse3_popcnt,
    sparse_ssse3_popcnt,
    tail_ssse3_popcnt,
    compact_block_loads_first,
    compact32_loads_first,
    false,
    |rare| _mm_movemask_epi8(rare) != 0
);
ssse3_kernel!(
    "ssse3,popcnt",
    blocks_ssse3_popcnt_ahead,
    blocks_ssse3_popcnt_ahead_general,
    dense_ssse3_popcnt_ahead,
    sparse_ssse3_popcnt_ahead,
    tail_ssse3_popcnt_ahead,
    compact_block_loads_first,
    compact32_loads_first,
    true,
    |rare| _mm_movemask_epi8(rare) != 0
);
ssse3_kernel!(
    "avx,ssse3,popcnt",
    blocks_avx,
    blocks_avx_general,
    dense_avx,
    sparse_avx,
    tail_avx,
    compact_block_loads_first,
    compact32_loads_first,
    false,
    |rare| _mm_testz_si128(rare, rare) == 0
);

/// Where `blocks_avx2` is in its input and output, and what the last block left behind.
struct Cursor {
    pos: usize,
    out: *mut u8,
    /// 1 when the last byte consumed is an unescaped `=`.
    esc: u64,
    /// Line-start candidates that fall on bytes 0 and 1 of the next block.
    carry_starts: u64,
}

/// Blocks per decision between the two loops of `blocks_avx2`. Leaving a loop costs about
/// as much as three blocks.
const WINDOW: usize = 256;
/// Blocks before the first decision of a call.
const FIRST_WINDOW: usize = 64;
/// `blocks_avx2` tests for blocks without `=`, CR or LF while fewer than one input byte in
/// this many is removed.
const SPARSE_BELOW: usize = 37;

/// See [`Kernel::blocks`]. The AVX2 kernel; see [`drive`].
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn blocks_avx2(src: *const u8, len: usize, dst: *mut u8, lut: Lut) -> (usize, usize, bool) {
    // SAFETY: the caller guarantees the buffers, the table and the CPU. `drive` runs the
    // plain loops only after a block that leaves the byte before `cur.pos` exact.
    unsafe {
        drive(
            src,
            len,
            dst,
            |stop, cur, sparse| {
                if sparse {
                    plain_run_sparse(src, stop, lut.cast(), cur)
                } else {
                    plain_run_dense(src, stop, lut.cast(), cur)
                }
            },
            |cur, take| general_block(src, lut, cur, take),
        )
    }
}

/// See [`Kernel::blocks`]. The AVX-512 VBMI2 kernel; see [`drive`].
#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn blocks_vbmi2(src: *const u8, len: usize, dst: *mut u8, _: Lut) -> (usize, usize, bool) {
    // SAFETY: as in `blocks_avx2`; VBMI2 uses `vpcompressb` and needs no compaction table.
    unsafe {
        drive(
            src,
            len,
            dst,
            |stop, cur, sparse| {
                if sparse {
                    plain_run_sparse_vbmi2(src, stop, cur)
                } else {
                    plain_run_dense_vbmi2(src, stop, cur)
                }
            },
            |cur, take| general_block_vbmi2(src, cur, take),
        )
    }
}

/// The block loop of the AVX2 and VBMI2 kernels.
///
/// The common block runs in `run`, a loop without calls, so that its state stays in
/// registers. `run` is called once for many blocks, so it may be a function of its own. A
/// block that needs more (the first bytes of a call, a control line, a `.` that may start
/// the terminator, an escaped `=`, CR or LF) goes through `general`.
/// `run(stop, cursor, sparse)` decodes plain blocks up to the one at `stop` and returns
/// whether it stopped at one that is not plain; with `sparse` it runs the loop that tests
/// for blocks without `=`, CR or LF. `run` reads the byte before `cur.pos` (or carries it
/// from the previous block) to find escaped bytes, so it runs only while that byte is a `=`
/// exactly when `cur.esc` is set.
///
/// SAFETY: as for [`Kernel::blocks`], and the CPU supports AVX2, `popcnt` and BMI1. `run`
/// may assume `cur.pos > 0` and `stop + 65 <= len`.
#[expect(
    clippy::inline_always,
    reason = "each kernel needs its own copy, compiled with its CPU features"
)]
#[inline(always)]
unsafe fn drive(
    src: *const u8,
    len: usize,
    dst: *mut u8,
    mut run: impl FnMut(usize, &mut Cursor, bool) -> bool,
    mut general: impl FnMut(&mut Cursor, usize) -> Step,
) -> (usize, usize, bool) {
    let mut cur = Cursor {
        pos: 0,
        out: dst,
        esc: 0,
        carry_starts: 0,
    };
    // Whether `run` may take the next block: the first block of a call always goes
    // through `general`.
    let mut ready = false;
    // Whether blocks without `=`, CR or LF are common enough to test for. In article data
    // they are not, and a test the CPU cannot predict costs more than it saves.
    let mut sparse = false;
    // Input and output bytes of the plain blocks since the last decision.
    let (mut seen, mut written, mut window) = (0, 0, FIRST_WINDOW);
    if let Some(last) = len.checked_sub(NEED) {
        while cur.pos <= last {
            if ready {
                let (from, from_out) = (cur.pos, cur.out);
                let stop = last.min(from + (window - seen / BLOCK - 1) * BLOCK);
                let rare = run(stop, &mut cur, sparse);
                // SAFETY: `out` only moved forward inside the output buffer.
                written += unsafe { cur.out.offset_from_unsigned(from_out) };
                seen += cur.pos - from;
                if seen >= window * BLOCK {
                    // Line breaks alone remove about 1.5% of the input, a stuffed dot on
                    // every line 2.3%, article data more than 3%.
                    sparse = (seen - written) * SPARSE_BELOW < seen;
                    (seen, written, window) = (0, 0, WINDOW);
                }
                if !rare {
                    continue;
                }
            }
            // The first block of a call ends where the loads of `run` fit best: its
            // second 32-byte load then stays inside one cache line. A load that crosses
            // lines there made the loop 15% slower on Skylake.
            let take = if cur.pos == 0 {
                BLOCK - (src.addr() + 32) % BLOCK
            } else {
                BLOCK
            };
            match general(&mut cur, take) {
                Step::Decoded(exact) => ready = exact,
                Step::Stop => break,
            }
        }
    }
    // SAFETY: `out` started at `dst` and only moved forward inside the same buffer.
    (
        cur.pos,
        unsafe { cur.out.offset_from_unsigned(dst) },
        cur.esc != 0,
    )
}

/// The sparse loop of the AVX2 kernel, for data with few `=`, CR and LF: a block
/// without them is tested for and copied. Decodes blocks from `cur.pos` up to the one at
/// `stop` while they are plain: no line starts with `=y` or with a `.` that scalar code
/// must decide, and no escaped byte is `=`, CR or LF. Returns whether it stopped at a
/// block that is not plain.
///
/// SAFETY: `src` is readable from `cur.pos - 1` to `stop + 65`, the byte before `cur.pos`
/// is a `=` exactly when `cur.esc` is set, `cur.out` is writable for the input still to
/// come, and `lut` is the compaction table.
#[inline(never)] // A function of its own: see `plain_run_dense`.
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn plain_run_sparse(src: *const u8, stop: usize, lut: *const u8, cur: &mut Cursor) -> bool {
    let (v42, v64) = (_mm256_set1_epi8(42), _mm256_set1_epi8(64));
    let veq = _mm256_set1_epi8(b'='.cast_signed());
    let vdot = _mm256_set1_epi8(b'.'.cast_signed());
    let wide = |lane: __m256i| u64::from(_mm256_movemask_epi8(lane).cast_unsigned());
    let table = _mm256_broadcastsi128_si256(special_table());
    let fifteen = _mm256_set1_epi8(15);
    let mut out = cur.out;
    let mut esc = cur.esc;
    // Bit 1 of `carry_starts` says byte `pos - 1` was CR/LF; both bits set says bytes
    // `pos - 2` and `pos - 1` were both CR/LF, so byte `pos` may start a line.
    let mut carry_break = cur.carry_starts >> 1;
    let mut carry_pair = cur.carry_starts & carry_break;
    // SAFETY: the caller guarantees the loads from `pos - 1` to `pos + 64` of each block.
    // The output is never longer than the input, so every store ends inside the first
    // `pos + 64` bytes of the output.
    unsafe {
        let mut block = src.add(cur.pos);
        let end = src.add(stop);
        let rare = 'blocks: loop {
            if block > end {
                break false;
            }
            let a = _mm256_loadu_si256(block.cast());
            let b = _mm256_loadu_si256(block.add(32).cast());
            // `=`, CR and LF in one lookup, so that the test comes early.
            let sp_a =
                _mm256_cmpeq_epi8(a, _mm256_shuffle_epi8(table, _mm256_min_epu8(a, fifteen)));
            let sp_b =
                _mm256_cmpeq_epi8(b, _mm256_shuffle_epi8(table, _mm256_min_epu8(b, fifteen)));
            let mask = wide(sp_a) | wide(sp_b) << 32;
            if mask | carry_pair | esc == 0 {
                _mm256_storeu_si256(out.cast(), _mm256_sub_epi8(a, v42));
                _mm256_storeu_si256(out.add(32).cast(), _mm256_sub_epi8(b, v42));
                carry_break = 0;
                out = out.add(BLOCK);
                block = block.add(BLOCK);
                continue;
            }
            let mask_eq = wide(_mm256_cmpeq_epi8(a, veq)) | wide(_mm256_cmpeq_epi8(b, veq)) << 32;
            let breaks = mask & !mask_eq;
            let dot = wide(_mm256_cmpeq_epi8(a, vdot)) | wide(_mm256_cmpeq_epi8(b, vdot)) << 32;
            let pairs = breaks & ((breaks << 1) | carry_break);
            let starts = (pairs << 1) | carry_pair;
            let mut remove = mask;
            if starts & (dot | mask_eq) != 0 {
                let equals = starts & mask_eq;
                if equals != 0 {
                    let at = equals.trailing_zeros() as usize;
                    if equals & (equals - 1) != 0 || *block.add(at + 1) == b'y' {
                        break true;
                    }
                }
                let mut dots = starts & dot;
                while dots != 0 {
                    let at = dots.trailing_zeros() as usize;
                    let here = block.add(at);
                    if *here.sub(2) == b'\r' && *here.sub(1) == b'\n' {
                        if matches!(*here.add(1), b'\r' | b'=') {
                            break 'blocks true;
                        }
                        remove |= 1u64 << at;
                    }
                    dots &= dots - 1;
                }
            }
            if mask & ((mask_eq << 1) | esc) != 0 {
                break true;
            }
            // Take 42 off every byte, and 64 more off the byte after an `=`. Sparse data
            // has few `=`, so a test for none is cheaper.
            let (mut out_a, mut out_b) = (_mm256_sub_epi8(a, v42), _mm256_sub_epi8(b, v42));
            if mask_eq | esc != 0 {
                let after_a = _mm256_cmpeq_epi8(_mm256_loadu_si256(block.sub(1).cast()), veq);
                let after_b = _mm256_cmpeq_epi8(_mm256_loadu_si256(block.add(31).cast()), veq);
                out_a = _mm256_sub_epi8(out_a, _mm256_and_si256(after_a, v64));
                out_b = _mm256_sub_epi8(out_b, _mm256_and_si256(after_b, v64));
            }
            carry_break = breaks >> 63;
            carry_pair = pairs >> 63;
            esc = mask_eq >> 63;
            out = compact_avx2(out, lut, remove, out_a, out_b);
            block = block.add(BLOCK);
        };
        cur.pos = block.offset_from_unsigned(src);
        cur.out = out;
        cur.esc = esc;
        cur.carry_starts = (carry_break << 1) | carry_pair;
        rare
    }
}

/// The constants of `plain_run_dense`: the CR and LF lookup (entry `x & 15` equals `x`
/// only for CR and LF; a byte above 127 looks up 0), `=`, `.`, `y`, 42 and 64.
#[repr(C, align(32))]
struct DenseConsts([[u8; 32]; 6]);
static DENSE_CONSTS: DenseConsts = DenseConsts([
    [
        128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 10, 128, 128, 13, 128, 128, 128, 128,
        128, 128, 128, 128, 128, 128, 128, 128, 10, 128, 128, 13, 128, 128,
    ],
    [b'='; 32],
    [b'.'; 32],
    [b'y'; 32],
    [42; 32],
    [64; 32],
]);

/// A jump to the next instruction, for the decoders of Intel's small cores.
///
/// Tremont and Gracemont decode with two clusters of three instructions each, and the
/// second cluster starts only at the target of a taken jump. A long loop body without a
/// jump can decode three instructions per cycle instead of six. Gracemont learns to split
/// such a body by itself, but not in every process: on an Intel N150 the dense loop
/// without jumps ran at 5100 MB/s in 13 of 24 processes and at 6200 MB/s in the others,
/// against 5500 MB/s for rapidyenc. With the two jumps it ran at 6200 MB/s in 24 of 24.
/// Intel's optimization manual recommends such jumps. They cost nothing that could be
/// measured on Zen 1, Zen 4, Zen 5 and a Skylake Xeon.
#[expect(clippy::inline_always, reason = "the jump must be in the loop itself")]
#[inline(always)]
fn cluster_switch() {
    // SAFETY: the jump changes no register, no flag and no memory.
    unsafe { core::arch::asm!("jmp 2f", "2:", options(nostack, preserves_flags)) }
}

#[expect(clippy::inline_always, reason = "the jump must be in the loop itself")]
#[inline(always)]
fn cluster_switch_after(value: u64) {
    // SAFETY: the jump reads `value` without modifying registers, flags, or memory.
    unsafe {
        core::arch::asm!(
            "jmp 2f",
            "2: /* {0} */",
            in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

#[expect(
    clippy::inline_always,
    reason = "zero-instruction barrier must sit directly between the two halves"
)]
#[inline(always)]
fn anchor(value: u64) {
    // SAFETY: the template holds no instruction and changes no register, flag, or memory.
    unsafe { core::arch::asm!("/* {0} */", in(reg) value, options(nostack, preserves_flags)) }
}

/// `value`, with its origin hidden from the compiler.
///
/// A bit mask that goes from one turn of a loop to the next must pass through this.
/// Otherwise the compiler carries the compare result as a vector of single bits and
/// rebuilds the mask bit by bit: `plain_run_dense` then ran at 1250 MB/s instead of 7000 on
/// a Skylake Xeon.
#[expect(
    clippy::inline_always,
    reason = "it exists only to shape the caller's code"
)]
#[inline(always)]
fn opaque(mut value: u64) -> u64 {
    // SAFETY: the template holds no instruction.
    unsafe {
        core::arch::asm!("/* {0} */", inout(reg) value, options(pure, nomem, nostack, preserves_flags));
    }
    value
}

/// The dense loop of the AVX2 kernel, for article data, where almost every block has a
/// `=`, CR or LF. It has no test for blocks without them and keeps no line state between
/// blocks. It looks at the byte after each CR and LF for a `.`, and after each `=` for a
/// `y`, and leaves every such block, and every block with an escaped `=`, CR or LF, to
/// `general_block`. Two bit masks leave the vector registers per block: Zen 3
/// is short of that transfer, and with a mask each for `=`, CR and LF, and `.`, the loop
/// was 15% slower there. Returns whether it stopped at a block that is not plain.
///
/// The loop runs one block ahead: each turn loads and tests the next block, and only then
/// stores the current one. The address of a store depends on how many bytes the blocks
/// before it kept. If the loads of a block followed the stores of the block before, the
/// CPU would have to guess that they do not read what those stores write. Linux can forbid
/// that guess (Speculative Store Bypass Disable; kernels before 5.16 do so for every
/// process with a seccomp filter, which a Docker container has by default): every load
/// then waits for the address of every earlier store, and the blocks no longer overlap.
/// On a Skylake Xeon that took the loop without the look-ahead from 6800 to 5200 MB/s,
/// the speed of rapidyenc there. With the look-ahead it ran at 7900 MB/s without the
/// mitigation and at 7100 with it. With the mitigation, the look-ahead was 51% faster on
/// an N100 (Gracemont), about 55% on Golden Cove and Raptor Cove, 74% on Skymont and 82%
/// on Lion Cove. Without it: 10% faster on the N100, 6 to 7% on Zen 3 and Zen 4, 2 to 5%
/// on the other Intel cores, level on Emerald Rapids, and 6% slower on a Zen 5, which
/// runs the VBMI2 kernel unless a virtual machine hides AVX-512.
///
/// The loop is a function of its own, and so is `plain_run_sparse`. Inside one function
/// the compiler shares the registers between the two loops, and a change in one loop
/// changed the code of the other: the row without escapes ran 3 to 8% faster on the
/// Skylake Xeon and 7% faster on Zen 3 with the loops apart.
///
/// SAFETY: `src` is readable from `cur.pos - 1` to `stop + 65`, the byte before `cur.pos`
/// is a `=` exactly when `cur.esc` is set, `cur.out` is writable for the input still to
/// come, and `lut` is the compaction table.
#[inline(never)]
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn plain_run_dense(src: *const u8, stop: usize, lut: *const u8, cur: &mut Cursor) -> bool {
    // The constants come from memory the compiler cannot see through. Otherwise it
    // rebuilds them inside the loop with byte broadcasts, which cost a shuffle each on
    // Intel CPUs.
    let consts = core::hint::black_box(&DENSE_CONSTS);
    // SAFETY: each row is 32 readable bytes.
    let [breaks_table, veq, vdot, vy, v42, v64] = consts
        .0
        .each_ref()
        .map(|row| unsafe { _mm256_loadu_si256(row.as_ptr().cast()) });
    // What marks a half as not plain (a `.` after a CR or LF, which a line that starts
    // with `.` has, `=y`, an escaped `=`, CR or LF), the bytes to remove, and the decoded
    // bytes.
    //
    // SAFETY: `at` is readable from one byte before it to 33 bytes after it.
    let half = |at: *const u8| unsafe {
        let x = _mm256_loadu_si256(at.cast());
        let breaks = _mm256_cmpeq_epi8(x, _mm256_shuffle_epi8(breaks_table, x));
        let eq = _mm256_cmpeq_epi8(x, veq);
        // `breaks` and `eq` are disjoint 0x00/0xff masks, so `add_epi8` equals `or_si256`
        // without lowering through `<32 x i1>` and emitting a redundant `vpsllw $7`.
        let special = _mm256_add_epi8(breaks, eq);
        // The byte after an `=` is escaped.
        let after = _mm256_cmpeq_epi8(_mm256_loadu_si256(at.sub(1).cast()), veq);
        let next = _mm256_loadu_si256(at.add(1).cast());
        let (dot, y) = (_mm256_cmpeq_epi8(next, vdot), _mm256_cmpeq_epi8(next, vy));
        let rare = _mm256_or_si256(
            _mm256_or_si256(_mm256_and_si256(breaks, dot), _mm256_and_si256(eq, y)),
            _mm256_and_si256(special, after),
        );
        // Take 42 off every byte, and 64 more off the byte after an `=`.
        let out = _mm256_sub_epi8(_mm256_sub_epi8(x, v42), _mm256_and_si256(after, v64));
        let remove = u64::from(_mm256_movemask_epi8(special).cast_unsigned());
        (rare, remove, out)
    };
    // What marks the block at `at` as not plain, its bytes to remove, and its decoded
    // halves. One 32-byte half at a time, so that few values are live at once.
    //
    // SAFETY: `at` is readable from one byte before it to 65 bytes after it.
    let look = |at: *const u8| unsafe {
        let (rare_a, remove_a, out_a) = half(at);
        cluster_switch_after(remove_a);
        let (rare_b, remove_b, out_b) = half(at.add(32));
        // `rare_a` and `rare_b` are 0x00/0xff masks, so `add_epi8` is zero iff both are zero,
        // and keeps `_mm256_testz_si256` as `vptest` instead of `vpsllw $7` + `vpmovmskb`.
        (
            _mm256_add_epi8(rare_a, rare_b),
            opaque(remove_a | remove_b << 32),
            out_a,
            out_b,
        )
    };
    // SAFETY: the caller guarantees the loads from `pos - 1` to `pos + 64` of each block up
    // to the one at `stop`. The output is never longer than the input, so every store ends
    // inside the first `pos + 64` bytes of the output.
    unsafe {
        let first = src.add(cur.pos);
        if dense_must_wait(cur, first) {
            return true;
        }
        let end = src.add(stop);
        if first > end {
            return false;
        }
        let mut block = first;
        let mut out = cur.out;
        // The block at `block`: looked at, not stored yet.
        let (mut rare, mut remove, mut out_a, mut out_b) = look(block);
        let rare = loop {
            if _mm256_testz_si256(rare, rare) == 0 {
                break true;
            }
            let next = block.add(BLOCK);
            if next > end {
                out = compact_avx2(out, lut, remove, out_a, out_b);
                block = next;
                break false;
            }
            let ahead = look(next);
            cluster_switch();
            out = compact_avx2(out, lut, remove, out_a, out_b);
            block = next;
            (rare, remove, out_a, out_b) = ahead;
        };
        if block != first {
            dense_leave(cur, src, block, out);
        }
        rare
    }
}

/// Whether a dense loop must leave the block at `first` to `general_block`: a line start
/// that the block before left for bytes 0 and 1 holds a `.`. Later blocks have theirs
/// found by the block before them.
///
/// SAFETY: `first` is readable for two bytes.
#[inline]
unsafe fn dense_must_wait(cur: &Cursor, first: *const u8) -> bool {
    // SAFETY: the caller guarantees the two bytes.
    unsafe {
        (cur.carry_starts & 1 != 0 && *first == b'.')
            || (cur.carry_starts & 2 != 0 && *first.add(1) == b'.')
    }
}

/// Sets the cursor after a dense loop that decoded up to `block`: what the last block
/// leaves behind comes from its last two bytes, because a plain block has no escaped byte
/// there.
///
/// SAFETY: `block` points into `src` with at least two readable bytes before it, and
/// `out` points into the output buffer.
#[inline]
unsafe fn dense_leave(cur: &mut Cursor, src: *const u8, block: *const u8, out: *mut u8) {
    let is_break = |byte: u8| u64::from(matches!(byte, b'\r' | b'\n'));
    // SAFETY: the caller guarantees the two bytes and that `block` comes from `src`.
    unsafe {
        cur.carry_starts = is_break(*block.sub(2)) | is_break(*block.sub(1)) << 1;
        cur.esc = u64::from(*block.sub(1) == b'=');
        cur.pos = block.offset_from_unsigned(src);
    }
    cur.out = out;
}

/// The dense loop of the VBMI2 kernel: [`plain_run_dense`] with mask registers. Because
/// compares produce bit masks directly, shifting `breaks` and `eq` across the 32-byte
/// halves and carrying their top bit across blocks cuts memory loads from six per 64 bytes
/// (four unaligned) to two aligned 32-byte loads and cuts `vpcmpeqb` from ten to eight.
/// Each 32-byte half is compacted with one `vpcompressb` into a register before storing:
/// the memory form is microcoded on Zen 4. Returns whether it stopped at a block that is
/// not plain.
///
/// The loop runs one block ahead: each turn loads and tests the next block, and only then
/// stores the current one. The address of a store depends on how many bytes the blocks
/// before it kept, so the loads of a block no longer follow directly on stores whose
/// address is still being computed. On article data that was 14% faster on Emerald
/// Rapids, 8% on Zen 4 and 3% on Zen 5.
///
/// Because this loop does not peek past byte 63 of a block, a `\r\n=` at the end of a
/// plain block followed by `y` at byte 0 of the next block triggers `rare` on the next
/// block and is caught by [`general_block_vbmi2`].
///
/// SAFETY: `src` is readable from `cur.pos` to `stop + 65`, the byte before `cur.pos` is a
/// `=` exactly when `cur.esc` is set, `cur.out` is writable for the input still to come,
/// and the CPU supports the enabled features.
#[inline(never)]
#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn plain_run_dense_vbmi2(src: *const u8, stop: usize, cur: &mut Cursor) -> bool {
    // As in `plain_run_dense`.
    let consts = core::hint::black_box(&DENSE_CONSTS);
    // SAFETY: each row is 32 readable bytes.
    let [breaks_table, veq, vdot, vy, v42, v64] = consts
        .0
        .each_ref()
        .map(|row| unsafe { _mm256_loadu_si256(row.as_ptr().cast()) });
    // Decodes a 64-byte block using two 32-byte loads and shifted 64-bit masks carried
    // from the previous block. Using `u64` masks (rather than four `u32` funnel shifts)
    // avoids LLVM's SLP vectorizer packing masks through XMM `vpinsrd`/`vpshldd`.
    //
    // SAFETY: `at` is readable for 64 bytes.
    let look = |at: *const u8, carry_eq: u64, carry_break: u64| unsafe {
        let a = _mm256_loadu_si256(at.cast());
        let b = _mm256_loadu_si256(at.add(32).cast());
        let breaks_a = _mm256_cmpeq_epi8_mask(a, _mm256_shuffle_epi8(breaks_table, a));
        let breaks_b = _mm256_cmpeq_epi8_mask(b, _mm256_shuffle_epi8(breaks_table, b));
        let eq_a = _mm256_cmpeq_epi8_mask(a, veq);
        let eq_b = _mm256_cmpeq_epi8_mask(b, veq);
        let breaks = u64::from(breaks_a) | (u64::from(breaks_b) << 32);
        let eq = u64::from(eq_a) | (u64::from(eq_b) << 32);
        let special = breaks | eq;
        let after_eq = (eq << 1) | carry_eq;
        let after_break = (breaks << 1) | carry_break;
        let rare_mask = _mm256_mask_cmpeq_epi8_mask(after_break as u32, a, vdot)
            | _mm256_mask_cmpeq_epi8_mask((after_break >> 32) as u32, b, vdot)
            | _mm256_mask_cmpeq_epi8_mask(after_eq as u32, a, vy)
            | _mm256_mask_cmpeq_epi8_mask((after_eq >> 32) as u32, b, vy);
        let rare = u64::from(rare_mask) | (special & after_eq);
        let out_a = _mm256_sub_epi8(a, v42);
        let out_a = _mm256_mask_sub_epi8(out_a, after_eq as u32, out_a, v64);
        let out_b = _mm256_sub_epi8(b, v42);
        let out_b = _mm256_mask_sub_epi8(out_b, (after_eq >> 32) as u32, out_b, v64);
        let keep = !special;
        (
            rare,
            keep as u32,
            (keep >> 32) as u32,
            out_a,
            out_b,
            eq >> 63,
            breaks >> 63,
        )
    };
    // Stores a block and returns the new end of the output. The second store starts where
    // the first one's kept bytes end, so it writes over what the first stored past them.
    //
    // SAFETY: `out` is writable for 64 bytes.
    let store = |out: *mut u8, keep_a: u32, keep_b: u32, out_a: __m256i, out_b: __m256i| unsafe {
        _mm256_storeu_si256(out.cast(), _mm256_maskz_compress_epi8(keep_a, out_a));
        let out = out.add(keep_a.count_ones() as usize);
        _mm256_storeu_si256(out.cast(), _mm256_maskz_compress_epi8(keep_b, out_b));
        out.add(keep_b.count_ones() as usize)
    };
    // SAFETY: the caller guarantees the loads from `pos` to `stop + 65`. The output is
    // never longer than the input, so every store ends inside the first `pos + 64` bytes.
    unsafe {
        let first = src.add(cur.pos);
        if dense_must_wait(cur, first) {
            return true;
        }
        let end = src.add(stop);
        if first > end {
            return false;
        }
        let mut block = first;
        let mut out = cur.out;
        // The block at `block`: looked at, not stored yet.
        let (mut rare, mut keep_a, mut keep_b, mut out_a, mut out_b, mut next_eq, mut next_break) =
            look(block, cur.esc, cur.carry_starts >> 1);
        let rare = loop {
            if rare != 0 {
                break true;
            }
            let next = block.add(BLOCK);
            if next > end {
                out = store(out, keep_a, keep_b, out_a, out_b);
                block = next;
                break false;
            }
            let ahead = look(next, next_eq, next_break);
            out = store(out, keep_a, keep_b, out_a, out_b);
            block = next;
            (rare, keep_a, keep_b, out_a, out_b, next_eq, next_break) = ahead;
        };
        if block != first {
            dense_leave(cur, src, block, out);
        }
        rare
    }
}

/// The stuffed dots of a plain block in which a line starts with `.`: `dot`, `cr` and
/// `mask_eq` mark those bytes, `breaks` CR and LF. Returns the dots to remove, or `None`
/// when scalar code must decide: a `.` that may start the terminator, or one at a line
/// start carried from the block before.
#[inline]
fn stuffed_line_starts(
    carry_starts: u64,
    breaks: u64,
    mask_eq: u64,
    dot: u64,
    cr: u64,
) -> Option<u64> {
    // Directly after CRLF. The byte after the block is in no mask: the last byte counts as
    // followed by anything.
    let last = 1 << 63;
    let stuffed = (cr << 2) & ((breaks & !cr) << 1) & dot;
    if carry_starts & dot != 0 || stuffed & (((cr | mask_eq) >> 1) | last) != 0 {
        return None;
    }
    Some(stuffed)
}

/// The sparse loop of the VBMI2 kernel: [`plain_run_sparse`] with mask registers, a masked
/// subtract for the byte after an `=`, and `vpcompressb`. Returns whether it stopped at a
/// block that is not plain.
///
/// SAFETY: `src` is readable from `cur.pos` to `stop + 65`, `cur.out` is writable for the
/// input still to come, and the CPU supports the enabled features.
#[inline(never)] // A function of its own: see `plain_run_dense_vbmi2`.
#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn plain_run_sparse_vbmi2(src: *const u8, stop: usize, cur: &mut Cursor) -> bool {
    let table = _mm256_broadcastsi128_si256(special_table());
    let fifteen = _mm256_set1_epi8(15);
    let (v42, v64) = (_mm256_set1_epi8(42), _mm256_set1_epi8(64));
    let veq = _mm256_set1_epi8(b'='.cast_signed());
    let vdot = _mm256_set1_epi8(b'.'.cast_signed());
    let vcr = _mm256_set1_epi8(b'\r'.cast_signed());
    let both = |a: __m256i, b: __m256i, c: __m256i, d: __m256i| {
        u64::from(_mm256_cmpeq_epi8_mask(a, c)) | u64::from(_mm256_cmpeq_epi8_mask(b, d)) << 32
    };
    let mut out = cur.out;
    let mut esc = cur.esc;
    let mut carry_starts = cur.carry_starts;
    // SAFETY: the caller guarantees the loads from `pos` to `pos + 64` of each block. The
    // output is never longer than the input, so every store ends inside the first
    // `pos + 64` bytes of the output.
    unsafe {
        let mut block = src.add(cur.pos);
        // A carried `=` at the end of the previous block could be `\r\n=` before `y`.
        if esc != 0 && *block == b'y' {
            return true;
        }
        let end = src.add(stop);
        let rare = loop {
            if block > end {
                break false;
            }
            let a = _mm256_loadu_si256(block.cast());
            let b = _mm256_loadu_si256(block.add(32).cast());
            // `=`, CR and LF in one lookup, so that the test comes early.
            let special = |x| _mm256_shuffle_epi8(table, _mm256_min_epu8(x, fifteen));
            let mask = both(a, b, special(a), special(b));
            if mask | carry_starts | esc == 0 {
                _mm256_storeu_si256(out.cast(), _mm256_sub_epi8(a, v42));
                _mm256_storeu_si256(out.add(32).cast(), _mm256_sub_epi8(b, v42));
                out = out.add(BLOCK);
                block = block.add(BLOCK);
                continue;
            }
            let mask_eq = both(a, b, veq, veq);
            let breaks = mask & !mask_eq;
            // The byte two after a CR or LF may start a line.
            let dot = both(a, b, vdot, vdot);
            let starts = (breaks << 2) | carry_starts;
            let mut remove = mask;
            if starts & (dot | mask_eq) != 0 {
                // A line may start with `=` or `.`. Most `=` there are an escaped byte;
                // `=y` is a control line, and more than one such line start is rare.
                let equals = starts & mask_eq;
                if equals != 0 {
                    let at = equals.trailing_zeros() as usize;
                    if equals & (equals - 1) != 0 || *block.add(at + 1) == b'y' {
                        break true;
                    }
                }
                // With a dot on every line this runs for every other block, so it stays
                // in the loop: with an out-of-line call that data ran at 70% of rapidyenc
                // on Zen 4.
                if starts & dot != 0 {
                    let cr = both(a, b, vcr, vcr);
                    match stuffed_line_starts(carry_starts, breaks, mask_eq, dot, cr) {
                        Some(stuffed) => remove |= stuffed,
                        None => break true,
                    }
                }
            }
            let after = (mask_eq << 1) | esc;
            if mask & after != 0 {
                break true;
            }
            // Take 42 off every byte, and 64 more off the byte after an `=`.
            let (out_a, out_b) = (_mm256_sub_epi8(a, v42), _mm256_sub_epi8(b, v42));
            let out_a = _mm256_mask_sub_epi8(out_a, after as u32, out_a, v64);
            let out_b = _mm256_mask_sub_epi8(out_b, (after >> 32) as u32, out_b, v64);
            carry_starts = breaks >> 62;
            esc = mask_eq >> 63;
            // The second store starts where the first one's kept bytes end, so it writes
            // over what the first stored past them.
            let keep = !remove;
            _mm256_storeu_si256(out.cast(), _mm256_maskz_compress_epi8(keep as u32, out_a));
            let half = (keep as u32).count_ones() as usize;
            let out_b = _mm256_maskz_compress_epi8((keep >> 32) as u32, out_b);
            _mm256_storeu_si256(out.add(half).cast(), out_b);
            out = out.add(keep.count_ones() as usize);
            block = block.add(BLOCK);
        };
        cur.pos = block.offset_from_unsigned(src);
        cur.out = out;
        cur.esc = esc;
        cur.carry_starts = carry_starts;
        rare
    }
}

/// Writes the bytes of `out_a` and `out_b` whose bit in `remove` is clear and returns the
/// new end of the output.
///
/// SAFETY: `out` is writable for 64 bytes, and `lut` is the compaction table.
#[inline]
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn compact_avx2(
    out: *mut u8,
    lut: *const u8,
    remove: u64,
    out_a: __m256i,
    out_b: __m256i,
) -> *mut u8 {
    // Each 16-byte group goes to the output at the number of bytes kept before it.
    let keep = !remove;
    let kept_1 = (keep & 0xffff).count_ones() as usize;
    let kept_2 = (keep & 0xffff_ffff).count_ones() as usize;
    let kept_3 = (keep << 16).count_ones() as usize;
    let kept_4 = keep.count_ones() as usize;
    // A table entry is 16 bytes and its index has 15 bits: twice the index, times 8.
    let twice = (remove << 1) & 0xfffe_fffe_fffe_fffe;
    // SAFETY: every offset is below `32768 * 16`, and the caller guarantees the stores. A
    // byte the shuffle keeps past the end of a group is overwritten by the next group.
    unsafe {
        #[allow(clippy::cast_ptr_alignment)]
        // `lut` is 16-byte aligned and `group & 0xffff` is even, so `* 8` is a multiple of 16.
        let entry = |group: u64| _mm_load_si128(lut.add((group & 0xffff) as usize * 8).cast());
        let shuffle_a =
            _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(entry(twice)), entry(twice >> 16));
        let shuffle_b = _mm256_inserti128_si256::<1>(
            _mm256_castsi128_si256(entry(twice >> 32)),
            entry(twice >> 48),
        );
        let out_a = _mm256_shuffle_epi8(out_a, shuffle_a);
        let out_b = _mm256_shuffle_epi8(out_b, shuffle_b);
        _mm_storeu_si128(out.cast(), _mm256_castsi256_si128(out_a));
        _mm_storeu_si128(out.add(kept_1).cast(), _mm256_extracti128_si256::<1>(out_a));
        _mm_storeu_si128(out.add(kept_2).cast(), _mm256_castsi256_si128(out_b));
        _mm_storeu_si128(out.add(kept_3).cast(), _mm256_extracti128_si256::<1>(out_b));
        out.add(kept_4)
    }
}

/// What `general_block` did.
enum Step {
    /// Decoded its bytes. Holds whether the last of them is a `=` exactly when it leaves
    /// an escape behind.
    Decoded(bool),
    /// Scalar code must decide the line that starts at `cur.pos`.
    Stop,
}

/// Decodes the first `take` bytes (1 to 64) of the block at `cur.pos`, whatever they
/// hold. When scalar code must decide a line in them, decodes the bytes before that line.
///
/// SAFETY: `src` is readable from `cur.pos` for 65 bytes, with two readable bytes before
/// it when `cur.carry_starts` is set. `cur.out` is writable for 64 bytes, and `lut` is the
/// compaction table.
#[inline(never)]
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn general_block(src: *const u8, lut: Lut, cur: &mut Cursor, take: usize) -> Step {
    const EVEN: u64 = 0x5555_5555_5555_5555;
    let table = _mm256_broadcastsi128_si256(special_table());
    let fifteen = _mm256_set1_epi8(15);
    let veq = _mm256_set1_epi8(b'='.cast_signed());
    let wide = |lane: __m256i| u64::from(_mm256_movemask_epi8(lane).cast_unsigned());
    // SAFETY: the caller guarantees the block, the byte after it and the stores. A line
    // start inside the first `take` bytes has its next byte inside those 65 bytes.
    unsafe {
        let block = src.add(cur.pos);
        let a = _mm256_loadu_si256(block.cast());
        let b = _mm256_loadu_si256(block.add(32).cast());
        // `=`, CR and LF.
        let sp_a = _mm256_cmpeq_epi8(a, _mm256_shuffle_epi8(table, _mm256_min_epu8(a, fifteen)));
        let sp_b = _mm256_cmpeq_epi8(b, _mm256_shuffle_epi8(table, _mm256_min_epu8(b, fifteen)));
        let eq_a = _mm256_cmpeq_epi8(a, veq);
        let eq_b = _mm256_cmpeq_epi8(b, veq);
        let (whole, whole_eq) = (wide(sp_a) | wide(sp_b) << 32, wide(eq_a) | wide(eq_b) << 32);
        // The byte two after a CR or LF may start a line, here or in the next block.
        let whole_starts = (u128::from(whole & !whole_eq) << 2) | u128::from(cur.carry_starts);
        let (mut take, mut stop) = (take, false);
        let dots = loop {
            let inside = !0u64 >> (BLOCK - take);
            match line_starts(block, whole_starts as u64 & inside, false) {
                Ok(dots) => break dots,
                Err(0) => return Step::Stop,
                // Scalar code must decide the line that starts at byte `at`.
                Err(at) => (take, stop) = (at, true),
            }
        };
        let inside = !0u64 >> (BLOCK - take);
        let (mask, mask_eq) = (whole & inside, whole_eq & inside);
        let remove = mask | dots | !inside;
        let shifted = (mask_eq << 1) | cur.esc;
        let escapes = if mask & shifted == 0 {
            // Take 42 off every byte, and 64 more off the byte after an `=`.
            let carry_eq = _mm256_set1_epi8(-i8::from(cur.esc != 0));
            let below_a = _mm256_permute2x128_si256::<0x21>(carry_eq, eq_a);
            let below_b = _mm256_permute2x128_si256::<0x21>(eq_a, eq_b);
            let after_a = _mm256_alignr_epi8::<15>(eq_a, below_a);
            let after_b = _mm256_alignr_epi8::<15>(eq_b, below_b);
            let (v42, v64) = (_mm256_set1_epi8(42), _mm256_set1_epi8(64));
            let out_a = _mm256_sub_epi8(_mm256_sub_epi8(a, v42), _mm256_and_si256(after_a, v64));
            let out_b = _mm256_sub_epi8(_mm256_sub_epi8(b, v42), _mm256_and_si256(after_b, v64));
            cur.out = compact_avx2(cur.out, lut.cast(), remove, out_a, out_b);
            mask_eq
        } else {
            (cur.out, _) = block_from_masks(block, cur.out, lut, remove, mask_eq, shifted, !inside);
            // As in `block_from_masks`: the `=` that escape the byte after them.
            (mask_eq.wrapping_add(mask_eq & !shifted & EVEN) ^ EVEN) & mask_eq
        };
        cur.esc = (escapes >> (take - 1)) & 1;
        cur.carry_starts = (whole_starts >> take) as u64 & 3;
        cur.pos += take;
        if stop {
            Step::Stop
        } else {
            Step::Decoded((cur.esc != 0) == (*block.add(take - 1) == b'='))
        }
    }
}

/// [`general_block`] using VBMI2 `vpcompressb` and masked subtract so [`VBMI2`] needs no
/// 512 KiB compaction table. Also catches `\r\n=` at the end of a previous dense block
/// followed by `y` at byte 0 of this block.
///
/// SAFETY: as [`general_block`], and the CPU supports the enabled AVX-512 VBMI2 features.
#[inline(never)]
#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn general_block_vbmi2(src: *const u8, cur: &mut Cursor, take: usize) -> Step {
    const EVEN: u64 = 0x5555_5555_5555_5555;
    let table = _mm256_broadcastsi128_si256(special_table());
    let fifteen = _mm256_set1_epi8(15);
    let veq = _mm256_set1_epi8(b'='.cast_signed());
    let (v42, v64) = (_mm256_set1_epi8(42), _mm256_set1_epi8(64));
    let both = |a: __m256i, b: __m256i, c: __m256i, d: __m256i| {
        u64::from(_mm256_cmpeq_epi8_mask(a, c)) | u64::from(_mm256_cmpeq_epi8_mask(b, d)) << 32
    };
    // SAFETY: caller guarantees `src` is readable from `cur.pos` for 65 bytes (and back
    // `cur.pos` bytes), `cur.out` is writable for 64 bytes.
    unsafe {
        let block = src.add(cur.pos);
        // `plain_run_dense_vbmi2` does not peek past byte 63, so a `\r\n=y` split right
        // before `y` arrives here with `cur.esc == 1` and `*block == b'y'`.
        if cur.esc != 0
            && cur.pos >= 3
            && *block == b'y'
            && *block.sub(3) == b'\r'
            && *block.sub(2) == b'\n'
            && *block.sub(1) == b'='
        {
            return Step::Stop;
        }
        let a = _mm256_loadu_si256(block.cast());
        let b = _mm256_loadu_si256(block.add(32).cast());
        let special = |x| _mm256_shuffle_epi8(table, _mm256_min_epu8(x, fifteen));
        let whole = both(a, b, special(a), special(b));
        let whole_eq = both(a, b, veq, veq);
        let whole_starts = (u128::from(whole & !whole_eq) << 2) | u128::from(cur.carry_starts);
        let (mut take, mut stop) = (take, false);
        let dots = loop {
            let inside = !0u64 >> (BLOCK - take);
            match line_starts(block, whole_starts as u64 & inside, false) {
                Ok(dots) => break dots,
                Err(0) => return Step::Stop,
                Err(at) => (take, stop) = (at, true),
            }
        };
        let inside = !0u64 >> (BLOCK - take);
        let (mask, mask_eq) = (whole & inside, whole_eq & inside);
        let shifted = (mask_eq << 1) | cur.esc;
        let (escapes, escaped, remove) = if mask & shifted == 0 {
            (mask_eq, shifted, mask | dots | !inside)
        } else {
            let starts = mask_eq & !shifted;
            let escapes = (mask_eq.wrapping_add(starts & EVEN) ^ EVEN) & mask_eq;
            let escaped = (escapes << 1) | (shifted & 1);
            (escapes, escaped, ((mask | dots) & !escaped) | !inside)
        };
        let out_a = _mm256_sub_epi8(a, v42);
        let out_a = _mm256_mask_sub_epi8(out_a, escaped as u32, out_a, v64);
        let out_b = _mm256_sub_epi8(b, v42);
        let out_b = _mm256_mask_sub_epi8(out_b, (escaped >> 32) as u32, out_b, v64);
        let keep = !remove;
        let keep_a = keep as u32;
        let keep_b = (keep >> 32) as u32;
        _mm256_storeu_si256(cur.out.cast(), _mm256_maskz_compress_epi8(keep_a, out_a));
        let mid = cur.out.add(keep_a.count_ones() as usize);
        _mm256_storeu_si256(mid.cast(), _mm256_maskz_compress_epi8(keep_b, out_b));
        cur.out = mid.add(keep_b.count_ones() as usize);
        cur.esc = (escapes >> (take - 1)) & 1;
        cur.carry_starts = (whole_starts >> take) as u64 & 3;
        cur.pos += take;
        if stop {
            Step::Stop
        } else {
            Step::Decoded((cur.esc != 0) == (*block.add(take - 1) == b'='))
        }
    }
}

/// See [`Kernel::tail`]. Uses VBMI2 128-bit `vpcompressb` (staying within the
/// `max(64 - skip, 16)` writable output bound) and masked subtract, needing no table.
#[inline(never)]
#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn tail_vbmi2(
    window: *const u8,
    skip: usize,
    dst: *mut u8,
    _: Lut,
) -> Option<(usize, bool)> {
    const EVEN: u64 = 0x5555_5555_5555_5555;
    let table = _mm256_broadcastsi128_si256(special_table());
    let fifteen = _mm256_set1_epi8(15);
    let veq = _mm256_set1_epi8(b'='.cast_signed());
    let (v42, v64) = (_mm256_set1_epi8(42), _mm256_set1_epi8(64));
    let both = |a: __m256i, b: __m256i, c: __m256i, d: __m256i| {
        u64::from(_mm256_cmpeq_epi8_mask(a, c)) | u64::from(_mm256_cmpeq_epi8_mask(b, d)) << 32
    };
    // SAFETY: the caller guarantees the 64-byte read.
    let (a, b) = unsafe {
        (
            _mm256_loadu_si256(window.cast()),
            _mm256_loadu_si256(window.add(32).cast()),
        )
    };
    let special = |x| _mm256_shuffle_epi8(table, _mm256_min_epu8(x, fifteen));
    let live = !0u64 << skip;
    let mask = both(a, b, special(a), special(b)) & live;
    let mask_eq = both(a, b, veq, veq) & live;
    let breaks = mask & !mask_eq;
    let starts = (breaks & (breaks << 1)) << 1;
    let dots = if starts == 0 {
        0
    } else {
        // SAFETY: a candidate is two bytes after a CR or LF of the tail, so it is inside
        // the window with two window bytes before it. The window ends where the call ends.
        unsafe { stuffed_dots(window, starts, true) }?
    };
    let shifted = mask_eq << 1;
    let (escapes, escaped, remove) = if mask & shifted == 0 {
        (mask_eq, shifted, mask | dots | !live)
    } else {
        let starts = mask_eq & !shifted;
        let escapes = (mask_eq.wrapping_add(starts & EVEN) ^ EVEN) & mask_eq;
        let escaped = escapes << 1;
        (escapes, escaped, ((mask | dots) & !escaped) | !live)
    };
    let out_a = _mm256_sub_epi8(a, v42);
    let out_a = _mm256_mask_sub_epi8(out_a, escaped as u32, out_a, v64);
    let out_b = _mm256_sub_epi8(b, v42);
    let out_b = _mm256_mask_sub_epi8(out_b, (escaped >> 32) as u32, out_b, v64);
    let keep = !remove;
    let lanes = [
        _mm256_castsi256_si128(out_a),
        _mm256_extracti128_si256::<1>(out_a),
        _mm256_castsi256_si128(out_b),
        _mm256_extracti128_si256::<1>(out_b),
    ];
    let mut out = dst;
    // SAFETY: each 16-byte group stores at most `16` bytes starting at `kept_before`, which
    // stays within `max(64 - skip, 16)` writable bytes guaranteed by the caller.
    unsafe {
        for (lane, vec) in lanes.into_iter().enumerate() {
            let k = ((keep >> (16 * lane)) & 0xffff) as u16;
            _mm_storeu_si128(out.cast(), _mm_maskz_compress_epi8(k, vec));
            out = out.add(k.count_ones() as usize);
        }
        Some((out.offset_from_unsigned(dst), escapes >> 63 != 0))
    }
}

/// See [`Kernel::tail`]. Uses AVX2 for the common plain tail and falls back to
/// [`block_from_masks`] only for rare escaped special bytes.
#[inline(never)]
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn tail_avx2(
    window: *const u8,
    skip: usize,
    dst: *mut u8,
    lut: Lut,
) -> Option<(usize, bool)> {
    let table = _mm256_broadcastsi128_si256(special_table());
    let fifteen = _mm256_set1_epi8(15);
    let (v42, v64, veq) = (
        _mm256_set1_epi8(42),
        _mm256_set1_epi8(64),
        _mm256_set1_epi8(b'='.cast_signed()),
    );
    let wide = |lane: __m256i| u64::from(_mm256_movemask_epi8(lane).cast_unsigned());
    // SAFETY: the caller guarantees the 64-byte read.
    let (a, b) = unsafe {
        (
            _mm256_loadu_si256(window.cast()),
            _mm256_loadu_si256(window.add(32).cast()),
        )
    };
    let sp_a = _mm256_cmpeq_epi8(a, _mm256_shuffle_epi8(table, _mm256_min_epu8(a, fifteen)));
    let sp_b = _mm256_cmpeq_epi8(b, _mm256_shuffle_epi8(table, _mm256_min_epu8(b, fifteen)));
    let eq_a = _mm256_cmpeq_epi8(a, veq);
    let eq_b = _mm256_cmpeq_epi8(b, veq);
    // The first `skip` bytes were consumed before this call reached the tail.
    let live = !0u64 << skip;
    let mask = (wide(sp_a) | wide(sp_b) << 32) & live;
    let full_eq = wide(eq_a) | wide(eq_b) << 32;
    let mask_eq = full_eq & live;
    let breaks = mask & !mask_eq;
    let starts = (breaks & (breaks << 1)) << 1;
    let dots = if starts == 0 {
        0
    } else {
        // SAFETY: a candidate is two bytes after a CR or LF of the tail, so it is inside the
        // window with two window bytes before it. The window ends where the call ends.
        unsafe { stuffed_dots(window, starts, true) }?
    };
    // Deleting the skipped bytes too leaves only the tail's output. Each group's store
    // then ends inside the tail's length, or inside 16 bytes for a shorter tail.
    let remove = mask | dots | !live;
    // SAFETY: the caller guarantees the read, the table and `max(64 - skip, 16)` writable
    // bytes, which the stores below stay inside. The end pointer comes from `dst`.
    unsafe {
        let (mut out_a, mut out_b) = (_mm256_sub_epi8(a, v42), _mm256_sub_epi8(b, v42));
        if mask_eq != 0 {
            let shifted = mask_eq << 1;
            if mask & shifted != 0 || ((full_eq << 1) & live) != shifted {
                let (end, esc) = block_from_masks(window, dst, lut, remove, mask_eq, shifted, 0);
                return Some((end.offset_from_unsigned(dst), esc));
            }
            let zero = _mm256_setzero_si256();
            let below_a = _mm256_permute2x128_si256::<0x21>(zero, eq_a);
            let below_b = _mm256_permute2x128_si256::<0x21>(eq_a, eq_b);
            let after_a = _mm256_alignr_epi8::<15>(eq_a, below_a);
            let after_b = _mm256_alignr_epi8::<15>(eq_b, below_b);
            out_a = _mm256_sub_epi8(out_a, _mm256_and_si256(after_a, v64));
            out_b = _mm256_sub_epi8(out_b, _mm256_and_si256(after_b, v64));
        }
        let end = compact_avx2(dst, lut.cast(), remove, out_a, out_b);
        Some((end.offset_from_unsigned(dst), mask_eq >> 63 != 0))
    }
}

#[cfg(test)]
mod tests {
    use super::{slow_shuffle_model, tremont};

    /// `eax` of CPUID leaf 1 for a display family and model.
    fn eax(family: u32, model: u32) -> u32 {
        let (base, extended) = if family > 0xf {
            (0xf, family - 0xf)
        } else {
            (family, 0)
        };
        extended << 20 | (model >> 4) << 16 | base << 8 | (model & 0xf) << 4
    }

    #[test]
    fn look_ahead_kernel_is_for_tremont_only() {
        let intel = [0x756e_6547, 0x4965_6e69, 0x6c65_746e];
        let amd = [0x6874_7541, 0x6974_6e65, 0x444d_4163];
        // Snow Ridge, Elkhart Lake (Celeron J6412), Jasper Lake.
        for model in [134, 150, 156] {
            assert!(tremont(intel, eax(6, model)), "model {model}");
        }
        // Nehalem, Westmere, Goldmont, Goldmont Plus (Celeron J4125), Gracemont (N100).
        for model in [26, 44, 92, 122, 190] {
            assert!(!tremont(intel, eax(6, model)), "model {model}");
        }
        // The same family and model numbers from another vendor are another CPU.
        assert!(!tremont(amd, eax(6, 150)));
    }

    #[test]
    fn slow_shuffle_cpus_match_rapidyenc() {
        // Silvermont, Bonnell and Bobcat.
        assert!(slow_shuffle_model(eax(6, 0x37)));
        assert!(slow_shuffle_model(eax(6, 0x1c)));
        assert!(slow_shuffle_model(eax(0x14, 2)));
        // Goldmont, Skylake, Jaguar and Zen 3.
        assert!(!slow_shuffle_model(eax(6, 0x5c)));
        assert!(!slow_shuffle_model(eax(6, 0x55)));
        assert!(!slow_shuffle_model(eax(0x16, 0)));
        assert!(!slow_shuffle_model(eax(0x19, 0x21)));
    }
}
