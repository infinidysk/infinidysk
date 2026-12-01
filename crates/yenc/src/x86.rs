//! The SSE2, SSSE3, AVX, AVX2 and AVX-512 VBMI2 kernels (`x86_64`). `block.rs` holds the parts
//! every kernel shares.
#![allow(clippy::cast_possible_truncation)] // 64-bit only: `u64` to `usize` keeps every bit.

use core::arch::x86_64::{
    __cpuid, __m128i, __m256i, _mm_add_epi8, _mm_alignr_epi8, _mm_and_si128, _mm_cmpeq_epi8,
    _mm_cvtsi64_si128, _mm_loadu_si128, _mm_min_epu8, _mm_movemask_epi8, _mm_or_si128,
    _mm_set_epi8, _mm_set_epi64x, _mm_set1_epi8, _mm_set1_epi64x, _mm_setzero_si128,
    _mm_shuffle_epi8, _mm_storeu_si128, _mm_sub_epi8, _mm256_alignr_epi8, _mm256_and_si256,
    _mm256_broadcastsi128_si256, _mm256_castsi128_si256, _mm256_castsi256_si128, _mm256_cmpeq_epi8,
    _mm256_cmpeq_epi8_mask, _mm256_extracti128_si256, _mm256_inserti128_si256, _mm256_loadu_si256,
    _mm256_mask_cmpeq_epi8_mask, _mm256_mask_sub_epi8, _mm256_maskz_compress_epi8, _mm256_min_epu8,
    _mm256_movemask_epi8, _mm256_or_si256, _mm256_permute2x128_si256, _mm256_set1_epi8,
    _mm256_shuffle_epi8, _mm256_storeu_si256, _mm256_sub_epi8, _mm256_testz_si256,
};

use crate::block::{BLOCK, Kernel, Lut, NEED, byte_popcounts, line_starts, stuffed_dots};

pub(crate) static SSSE3: Kernel = Kernel {
    blocks: blocks_ssse3,
    tail,
    table: true,
};

/// The SSSE3 kernel with `popcnt`, as in the product pull request: counts with `popcnt` and
/// loads its shuffles before it stores (`compact_block_loads_first`).
pub(crate) static SSSE3_POPCNT: Kernel = Kernel {
    blocks: blocks_ssse3_popcnt,
    tail,
    table: true,
};

/// Benchmark branch only: [`SSSE3_POPCNT`] with the older `compact_block_popcnt`, which
/// loads the shuffle of a group after it stored the group before.
pub(crate) static SSSE3_POPCNT_LANE: Kernel = Kernel {
    blocks: blocks_ssse3_popcnt_lane,
    tail,
    table: true,
};

/// Benchmark branch only: [`AVX2`] without [`cluster_switch`] in its dense loop, as it was
/// before the jumps went into the product kernel.
pub(crate) static AVX2_NOJMP: Kernel = Kernel {
    blocks: blocks_avx2_nojmp,
    tail,
    table: true,
};

/// Benchmark branch only: [`AVX2`] with a dense loop that looks at the next block before it
/// stores the current one (`plain_run_dense_ahead`).
pub(crate) static AVX2_AHEAD: Kernel = Kernel {
    blocks: blocks_avx2_ahead,
    tail,
    table: true,
};

/// Benchmark branch only: [`AVX2_AHEAD`], but the block is loaded again when it is stored.
pub(crate) static AVX2_RELOAD: Kernel = Kernel {
    blocks: blocks_avx2_reload,
    tail,
    table: true,
};

/// Benchmark branch only: [`VBMI2_AHEAD`] with each loop in a function of its own.
pub(crate) static VBMI2_AHEAD_SPLIT: Kernel = Kernel {
    blocks: blocks_vbmi2_ahead_split,
    tail,
    table: true,
};

/// Benchmark branch only: [`AVX2`], [`AVX2_AHEAD`] and [`AVX2_RELOAD`] with the sparse loop
/// in a function of its own (`_SPARSE`), or both loops (`_SPLIT`). In one function the
/// compiler shares the registers between the loops: on a Skylake Xeon the row without
/// escapes ran 3 to 8% faster with the sparse loop apart.
///
/// [`AVX2`], [`AVX2_AHEAD`] and [`AVX2_RELOAD`] with each loop in a
/// function of its own.
pub(crate) static AVX2_SPLIT: Kernel = Kernel {
    blocks: blocks_avx2_split::<0, true>,
    tail,
    table: true,
};
pub(crate) static AVX2_SPARSE: Kernel = Kernel {
    blocks: blocks_avx2_split::<0, false>,
    tail,
    table: true,
};
pub(crate) static AVX2_AHEAD_SPLIT: Kernel = Kernel {
    blocks: blocks_avx2_split::<1, true>,
    tail,
    table: true,
};
pub(crate) static AVX2_AHEAD_SPARSE: Kernel = Kernel {
    blocks: blocks_avx2_split::<1, false>,
    tail,
    table: true,
};
pub(crate) static AVX2_RELOAD_SPLIT: Kernel = Kernel {
    blocks: blocks_avx2_split::<2, true>,
    tail,
    table: true,
};
pub(crate) static AVX2_RELOAD_SPARSE: Kernel = Kernel {
    blocks: blocks_avx2_split::<2, false>,
    tail,
    table: true,
};

/// Benchmark branch only: [`SSSE3_POPCNT`] with a dense loop one block ahead.
pub(crate) static SSSE3_POPCNT_AHEAD: Kernel = Kernel {
    blocks: blocks_ssse3_popcnt_ahead,
    tail,
    table: true,
};

/// Benchmark branch only: [`AVX`] with a dense loop one block ahead.
pub(crate) static AVX_AHEAD: Kernel = Kernel {
    blocks: blocks_avx_ahead,
    tail,
    table: true,
};

/// Benchmark branch only: [`VBMI2`] with a dense loop one block ahead.
pub(crate) static VBMI2_AHEAD: Kernel = Kernel {
    blocks: blocks_vbmi2_ahead,
    tail,
    table: true,
};

/// The AVX kernel as in the product pull request: counts with `popcnt`
/// (`compact_block_popcnt`).
pub(crate) static AVX: Kernel = Kernel {
    blocks: blocks_avx,
    tail,
    table: true,
};

/// Benchmark branch only: [`AVX2_NOJMP`] with its stack frame aligned to 64 bytes.
pub(crate) static AVX2_ALIGNED: Kernel = Kernel {
    blocks: blocks_avx2_aligned,
    tail,
    table: true,
};

/// Benchmark branch only: [`AVX`] as it was before, with the count chain of
/// `compact_block`. On an Ivy Bridge Xeon the SSSE3 kernel with `popcnt` ran the article
/// rows 17% faster than this kernel.
pub(crate) static AVX_CHAIN: Kernel = Kernel {
    blocks: blocks_avx_chain,
    tail,
    table: true,
};

/// Benchmark branch only: [`AVX`] with `compact_block_loads_first`.
pub(crate) static AVX_PRE: Kernel = Kernel {
    blocks: blocks_avx_pre,
    tail,
    table: true,
};

pub(crate) static SSE2: Kernel = Kernel {
    blocks: blocks_sse2,
    tail: tail_sse2,
    table: false,
};

pub(crate) static AVX2: Kernel = Kernel {
    blocks: blocks_avx2,
    tail,
    table: true,
};

pub(crate) static VBMI2: Kernel = Kernel {
    blocks: blocks_vbmi2,
    tail,
    table: true,
};

/// Whether this CPU has SSSE3 with a byte shuffle so slow that the SSE2 kernel is the
/// better choice. The list is rapidyenc's (`platform.cc`): Intel Bonnell and Silvermont,
/// and AMD Bobcat. None of them has AVX.
pub(crate) fn slow_shuffle() -> bool {
    slow_shuffle_model(__cpuid(1).eax)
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

/// A jump to the next instruction, for the decoders of Intel's small cores.
///
/// Tremont and Gracemont decode with two clusters of three instructions each, and the
/// second cluster starts only at the target of a taken jump. A long loop body without a
/// jump can decode three instructions per cycle instead of six. Gracemont learns to split
/// such a body by itself, but not in every process: on an Intel N150 the AVX2 dense loop
/// without jumps ran at 5100 MB/s in 13 of 24 processes and at 6200 MB/s in the others.
/// With two jumps it ran at 6200 MB/s in 24 of 24. Intel's optimization manual recommends
/// a jump every 16 to 32 instructions.
#[expect(clippy::inline_always, reason = "the jump must be in the loop itself")]
#[inline(always)]
fn cluster_switch() {
    // SAFETY: the jump changes no register, no flag and no memory.
    unsafe { core::arch::asm!("jmp 2f", "2:", options(nostack, preserves_flags)) }
}

/// `value`, with its origin hidden from the compiler.
///
/// A bit mask that goes from one turn of a loop to the next must pass through this.
/// Otherwise the compiler carries the compare result as a vector of single bits and rebuilds
/// the mask bit by bit: the AVX2 dense loop that looks one block ahead ran at 1250 MB/s
/// instead of 7000 on a Skylake Xeon.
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
            let shuffle = _mm_loadu_si128(lut.add((mask & 0x7fff) as usize).cast());
            _mm_storeu_si128(dst.cast(), _mm_shuffle_epi8(group, shuffle));
            dst = dst.add((kept & 0xff) as usize);
        }
        kept >>= 16;
        mask >>= 16;
    }
    dst
}

/// [`compact_block`] with `popcnt`: four independent counts instead of the long chain of
/// [`byte_popcounts`], which costs about 20 instructions per block on small cores.
///
/// SAFETY: as [`compact_block`], and the CPU supports `popcnt`.
#[inline]
#[target_feature(enable = "ssse3,popcnt")]
unsafe fn compact_block_popcnt<const JUMP: bool>(
    mut dst: *mut u8,
    lut: Lut,
    mask: u64,
    decoded: [__m128i; 4],
) -> *mut u8 {
    for (lane, group) in decoded.into_iter().enumerate() {
        if JUMP && lane == 2 {
            cluster_switch();
        }
        let bits = (mask >> (16 * lane)) & 0xffff;
        // SAFETY: as in `compact_block`.
        unsafe {
            let shuffle = _mm_loadu_si128(lut.add((bits & 0x7fff) as usize).cast());
            _mm_storeu_si128(dst.cast(), _mm_shuffle_epi8(group, shuffle));
            dst = dst.add(16 - bits.count_ones() as usize);
        }
    }
    dst
}

/// Benchmark branch only: [`compact_block_popcnt`] with every table load and every output
/// position of the block before its first store. No load of the block then follows a store
/// of the block, so the CPU does not have to guess whether such a load reads what a store
/// just wrote.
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
        let shuffles = bits.map(|bits| _mm_loadu_si128(lut.add(bits & 0x7fff).cast()));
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
macro_rules! ssse3_kernel {
    ($features:literal, $blocks:ident, $general:ident, $dense:ident, $compact:expr, $jump:literal, $ahead:literal) => {
        /// The loop of the SSSE3 kernel that is right for every block, with a test for blocks that
        /// hold no special byte. `esc` says that the byte before `src` is an unescaped `=`, and
        /// `carry_starts` holds the line-start candidates on bytes 0 and 1. Returns as
        /// [`Kernel::blocks`] does.
        ///
        /// SAFETY: as [`Kernel::blocks`]; when `carry_starts` is not 0, the two bytes before `src`
        /// are readable.
        #[target_feature(enable = $features)]
        unsafe fn $general(
            src: *const u8,
            len: usize,
            dst: *mut u8,
            lut: Lut,
            mut esc: bool,
            mut carry_starts: u64,
        ) -> (usize, usize, bool) {
            let table = special_table();
            let fifteen = _mm_set1_epi8(15);
            let (v42, v64, veq) = (
                _mm_set1_epi8(42),
                _mm_set1_epi8(64),
                _mm_set1_epi8(b'='.cast_signed()),
            );
            let mut carry_eq = _mm_set1_epi8(-i8::from(esc));
            let mut pos = 0;
            let mut out = dst;
            'blocks: while pos + NEED <= len {
                // SAFETY: the loop condition keeps the block and the byte after it inside `src`.
                // The output is never longer than the input, so every store ends inside the first
                // `pos + 64` bytes of `dst`. A line-start candidate has its two earlier bytes in
                // this block, or in the block before it when it is carried over.
                unsafe {
                    let block = src.add(pos);
                    let a = _mm_loadu_si128(block.cast());
                    let b = _mm_loadu_si128(block.add(16).cast());
                    let c = _mm_loadu_si128(block.add(32).cast());
                    let d = _mm_loadu_si128(block.add(48).cast());
                    // `=`, CR and LF.
                    let sp_a = _mm_cmpeq_epi8(a, _mm_shuffle_epi8(table, _mm_min_epu8(a, fifteen)));
                    let sp_b = _mm_cmpeq_epi8(b, _mm_shuffle_epi8(table, _mm_min_epu8(b, fifteen)));
                    let sp_c = _mm_cmpeq_epi8(c, _mm_shuffle_epi8(table, _mm_min_epu8(c, fifteen)));
                    let sp_d = _mm_cmpeq_epi8(d, _mm_shuffle_epi8(table, _mm_min_epu8(d, fifteen)));
                    // The vector test stays last in the condition: computed before the two
                    // scalar tests, the loop was about 7% slower on aarch64.
                    if !esc
                        && carry_starts == 0
                        && _mm_movemask_epi8(_mm_or_si128(
                            _mm_or_si128(sp_a, sp_b),
                            _mm_or_si128(sp_c, sp_d),
                        )) == 0
                    {
                        _mm_storeu_si128(out.cast(), _mm_sub_epi8(a, v42));
                        _mm_storeu_si128(out.add(16).cast(), _mm_sub_epi8(b, v42));
                        _mm_storeu_si128(out.add(32).cast(), _mm_sub_epi8(c, v42));
                        _mm_storeu_si128(out.add(48).cast(), _mm_sub_epi8(d, v42));
                        out = out.add(BLOCK);
                        pos += BLOCK;
                        continue;
                    }
                    let eq_a = _mm_cmpeq_epi8(a, veq);
                    let eq_b = _mm_cmpeq_epi8(b, veq);
                    let eq_c = _mm_cmpeq_epi8(c, veq);
                    let eq_d = _mm_cmpeq_epi8(d, veq);
                    let mask = bitmask([sp_a, sp_b, sp_c, sp_d]);
                    let mask_eq = bitmask([eq_a, eq_b, eq_c, eq_d]);
                    // The byte two after a CR or LF may start a line.
                    let breaks = mask & !mask_eq;
                    let mut starts = (breaks << 2) | carry_starts;
                    let mut dots = 0u64;
                    while starts != 0 {
                        let at = starts.trailing_zeros() as usize;
                        let first = *block.add(at);
                        if first == b'.' || (first == b'=' && *block.add(at + 1) == b'y') {
                            match stuffed_dots(block, starts, false) {
                                Some(found) => dots = found,
                                None => break 'blocks,
                            }
                            break;
                        }
                        starts &= starts - 1;
                    }
                    carry_starts = breaks >> 62;
                    let shifted = (mask_eq << 1) | u64::from(esc);
                    if mask & shifted != 0 {
                        (out, esc) =
                            block_from_masks(block, out, lut, mask | dots, mask_eq, shifted, 0);
                        carry_eq = _mm_set1_epi8(-i8::from(esc));
                        pos += BLOCK;
                        continue;
                    }
                    // Take 42 off every byte, and 64 more off the byte after an `=`.
                    let after_a = _mm_alignr_epi8::<15>(eq_a, carry_eq);
                    let after_b = _mm_alignr_epi8::<15>(eq_b, eq_a);
                    let after_c = _mm_alignr_epi8::<15>(eq_c, eq_b);
                    let after_d = _mm_alignr_epi8::<15>(eq_d, eq_c);
                    let out_a = _mm_sub_epi8(a, _mm_add_epi8(v42, _mm_and_si128(after_a, v64)));
                    let out_b = _mm_sub_epi8(b, _mm_add_epi8(v42, _mm_and_si128(after_b, v64)));
                    let out_c = _mm_sub_epi8(c, _mm_add_epi8(v42, _mm_and_si128(after_c, v64)));
                    let out_d = _mm_sub_epi8(d, _mm_add_epi8(v42, _mm_and_si128(after_d, v64)));
                    carry_eq = eq_d;
                    esc = mask_eq >> 63 != 0;
                    out = $compact(out, lut, mask | dots, [out_a, out_b, out_c, out_d]);
                    pos += BLOCK;
                }
            }
            // SAFETY: `out` started at `dst` and only moved forward inside the same buffer.
            (pos, unsafe { out.offset_from_unsigned(dst) }, esc)
        }

        /// See [`Kernel::blocks`]. The SSSE3 kernel, or the same code in AVX encoding.
        ///
        /// Article data runs in the dense loop, a loop without a test for blocks that hold no
        /// special byte. The general loop takes the first block of a call and a block that the
        /// dense loop leaves. Data with few special bytes runs in `blocks_sse2`.
        #[target_feature(enable = $features)]
        unsafe fn $blocks(
            src: *const u8,
            len: usize,
            dst: *mut u8,
            lut: Lut,
        ) -> (usize, usize, bool) {
            let is_break = |byte: u8| matches!(byte, b'\r' | b'\n');
            let (mut pos, mut out, mut esc) = (0, dst, false);
            // As in `drive`.
            let mut sparse = false;
            let (mut seen, mut written, mut window) = (0, 0, FIRST_WINDOW);
            let Some(last) = len.checked_sub(NEED) else {
                return (0, 0, false);
            };
            while pos <= last {
                let stop = last.min(pos + (window - seen / BLOCK - 1) * BLOCK);
                let (from, from_out) = (pos, out);
                // SAFETY: `pos + 65 <= len`, `pos` is 0 or at least 64, and the output is never
                // longer than the input, so `out` stays inside `dst`.
                unsafe {
                    if !sparse && pos != 0 && esc == (*src.add(pos - 1) == b'=') {
                        let dot_start = (is_break(*src.add(pos - 2)) && *src.add(pos) == b'.')
                            || (is_break(*src.add(pos - 1)) && *src.add(pos + 1) == b'.');
                        if !dot_start {
                            let rare;
                            (pos, out, rare) = $dense(src, pos, stop, out, lut);
                            if pos != from {
                                // A plain block has no escaped byte at its end.
                                esc = *src.add(pos - 1) == b'=';
                            }
                            if !rare {
                                seen += pos - from;
                                written += out.offset_from_unsigned(from_out);
                                if seen >= window * BLOCK {
                                    sparse = (seen - written) * SPARSE_BELOW < seen;
                                    (seen, written, window) = (0, 0, WINDOW);
                                }
                                continue;
                            }
                        }
                    }
                    // Line-start candidates that the block before left for bytes 0 and 1.
                    let carried = if pos == 0 {
                        0
                    } else {
                        u64::from(is_break(*src.add(pos - 2)))
                            | u64::from(is_break(*src.add(pos - 1))) << 1
                    };
                    // Sparse data up to `stop` goes to the loop of the SSE2 kernel, which copies
                    // up to the next special byte: no byte shuffle is faster than that. It starts
                    // without line state and stops wherever it likes.
                    let mut consumed = 0;
                    if sparse && !esc && carried == 0 {
                        let stored;
                        (consumed, stored, _) =
                            blocks_sse2(src.add(pos), stop - pos + BLOCK, out, lut);
                        (pos, out) = (pos + consumed, out.add(stored));
                    }
                    if consumed == 0 {
                        // One block.
                        let (stored, escape);
                        (consumed, stored, escape) =
                            $general(src.add(pos), BLOCK + 1, out, lut, esc, carried);
                        (pos, out, esc) = (pos + consumed, out.add(stored), escape);
                        if consumed != BLOCK {
                            break;
                        }
                    }
                    seen += pos - from;
                    written += out.offset_from_unsigned(from_out);
                    if seen >= window * BLOCK {
                        sparse = (seen - written) * SPARSE_BELOW < seen;
                        (seen, written, window) = (0, 0, WINDOW);
                    }
                }
            }
            // SAFETY: `out` started at `dst` and only moved forward inside the same buffer.
            (pos, unsafe { out.offset_from_unsigned(dst) }, esc)
        }

        /// The dense loop of the SSSE3 kernel: [`plain_run_dense`] in 16-byte quarters. Decodes
        /// plain blocks from `pos` up to the one at `stop` and returns the new position, the new
        /// end of the output, and whether it stopped at a block that is not plain.
        ///
        /// SAFETY: `src` is readable from `pos - 1` to `stop + 65`, the byte before `pos` is a `=`
        /// exactly when it escapes the byte at `pos`, no line that starts at `pos` or `pos + 1`
        /// starts with `.`, `out` is writable for the input still to come, and `lut` is the
        /// compaction table.
        #[inline]
        #[target_feature(enable = $features)]
        unsafe fn $dense(
            src: *const u8,
            mut pos: usize,
            stop: usize,
            mut out: *mut u8,
            lut: Lut,
        ) -> (usize, *mut u8, bool) {
            // As in `plain_run_dense`.
            let consts = core::hint::black_box(&DENSE_CONSTS);
            let [breaks_table, veq, vdot, vy, v42, v64] = consts.0.each_ref().map(|row| {
                // SAFETY: each row is 32 readable bytes.
                unsafe { _mm_loadu_si128(row.as_ptr().cast()) }
            });
            // What marks a quarter as not plain (a `.` after a CR or LF, `=y`, an escaped `=`, CR
            // or LF), the bytes to remove, and the decoded bytes.
            //
            // SAFETY: `at` is readable from one byte before it to 17 bytes after it.
            let quarter = |at: *const u8| unsafe {
                let x = _mm_loadu_si128(at.cast());
                let breaks = _mm_cmpeq_epi8(x, _mm_shuffle_epi8(breaks_table, x));
                let eq = _mm_cmpeq_epi8(x, veq);
                let special = _mm_or_si128(breaks, eq);
                // The byte after an `=` is escaped.
                let after = _mm_cmpeq_epi8(_mm_loadu_si128(at.sub(1).cast()), veq);
                let next = _mm_loadu_si128(at.add(1).cast());
                let (dot, y) = (_mm_cmpeq_epi8(next, vdot), _mm_cmpeq_epi8(next, vy));
                let rare = _mm_or_si128(
                    _mm_or_si128(_mm_and_si128(breaks, dot), _mm_and_si128(eq, y)),
                    _mm_and_si128(special, after),
                );
                // Take 42 off every byte, and 64 more off the byte after an `=`.
                let decoded = _mm_sub_epi8(_mm_sub_epi8(x, v42), _mm_and_si128(after, v64));
                let remove = u64::from(_mm_movemask_epi8(special).cast_unsigned());
                (rare, remove, decoded)
            };
            if $ahead {
                // Benchmark branch only: one block ahead, as `plain_run_dense_ahead`, but
                // only the bit mask of a block goes to the next turn. The block is loaded
                // again when it is stored: sixteen registers do not hold the decoded bytes
                // of two blocks and the six constants.
                //
                // Whether the block at `at` is not plain, and its bytes to remove.
                //
                // SAFETY: `at` is readable from one byte before it to 65 bytes after it.
                let look = |at: *const u8| unsafe {
                    let mut any = _mm_setzero_si128();
                    let mut remove = 0;
                    for lane in 0..4 {
                        let at = at.add(16 * lane);
                        let x = _mm_loadu_si128(at.cast());
                        let breaks = _mm_cmpeq_epi8(x, _mm_shuffle_epi8(breaks_table, x));
                        let eq = _mm_cmpeq_epi8(x, veq);
                        let special = _mm_or_si128(breaks, eq);
                        let after = _mm_cmpeq_epi8(_mm_loadu_si128(at.sub(1).cast()), veq);
                        let next = _mm_loadu_si128(at.add(1).cast());
                        let (dot, y) = (_mm_cmpeq_epi8(next, vdot), _mm_cmpeq_epi8(next, vy));
                        let rare = _mm_or_si128(
                            _mm_or_si128(_mm_and_si128(breaks, dot), _mm_and_si128(eq, y)),
                            _mm_and_si128(special, after),
                        );
                        any = _mm_or_si128(any, rare);
                        remove |=
                            u64::from(_mm_movemask_epi8(special).cast_unsigned()) << (16 * lane);
                    }
                    (_mm_movemask_epi8(any) != 0, opaque(remove))
                };
                // The decoded bytes of the block at `at`.
                //
                // SAFETY: `at` is readable from one byte before it to 64 bytes after it.
                let decode = |at: *const u8| unsafe {
                    [0, 1, 2, 3].map(|lane| {
                        let at = at.add(16 * lane);
                        let x = _mm_loadu_si128(at.cast());
                        let after = _mm_cmpeq_epi8(_mm_loadu_si128(at.sub(1).cast()), veq);
                        _mm_sub_epi8(_mm_sub_epi8(x, v42), _mm_and_si128(after, v64))
                    })
                };
                if pos > stop {
                    return (pos, out, false);
                }
                // SAFETY: the caller guarantees the loads of every block up to the one at
                // `stop`, and the stores as in the loop below.
                unsafe {
                    // The bytes to remove of the block at `pos`, which is plain.
                    let (rare, mut remove) = look(src.add(pos));
                    if rare {
                        return (pos, out, true);
                    }
                    loop {
                        let next = pos + BLOCK;
                        if next > stop {
                            let decoded = decode(src.add(pos));
                            return (next, $compact(out, lut, remove, decoded), false);
                        }
                        let (rare, ahead) = look(src.add(next));
                        out = $compact(out, lut, remove, decode(src.add(pos)));
                        pos = next;
                        if rare {
                            return (pos, out, true);
                        }
                        remove = ahead;
                    }
                }
            }
            while pos <= stop {
                // SAFETY: the caller guarantees the loads from `pos - 1` to `pos + 64`. The output
                // is never longer than the input, so every store ends inside the first `pos + 64`
                // bytes of the output.
                unsafe {
                    let block = src.add(pos);
                    let (rare_a, remove_a, out_a) = quarter(block);
                    if $jump {
                        cluster_switch();
                    }
                    let (rare_b, remove_b, out_b) = quarter(block.add(16));
                    if $jump {
                        cluster_switch();
                    }
                    let (rare_c, remove_c, out_c) = quarter(block.add(32));
                    if $jump {
                        cluster_switch();
                    }
                    let (rare_d, remove_d, out_d) = quarter(block.add(48));
                    let rare =
                        _mm_or_si128(_mm_or_si128(rare_a, rare_b), _mm_or_si128(rare_c, rare_d));
                    if _mm_movemask_epi8(rare) != 0 {
                        return (pos, out, true);
                    }
                    let remove = remove_a | remove_b << 16 | remove_c << 32 | remove_d << 48;
                    if $jump {
                        cluster_switch();
                    }
                    out = $compact(out, lut, remove, [out_a, out_b, out_c, out_d]);
                    pos += BLOCK;
                }
            }
            (pos, out, false)
        }
    };
}

ssse3_kernel!(
    "ssse3",
    blocks_ssse3,
    blocks_ssse3_general,
    dense_ssse3,
    compact_block,
    false,
    false
);
ssse3_kernel!(
    "ssse3,popcnt",
    blocks_ssse3_popcnt,
    blocks_ssse3_popcnt_general,
    dense_ssse3_popcnt,
    compact_block_loads_first,
    false,
    false
);
ssse3_kernel!(
    "ssse3,popcnt",
    blocks_ssse3_popcnt_lane,
    blocks_ssse3_popcnt_lane_general,
    dense_ssse3_popcnt_lane,
    compact_block_popcnt::<false>,
    false,
    false
);
ssse3_kernel!(
    "avx,ssse3,popcnt",
    blocks_avx,
    blocks_avx_general,
    dense_avx,
    compact_block_popcnt::<false>,
    false,
    false
);
ssse3_kernel!(
    "avx,ssse3,popcnt",
    blocks_avx_chain,
    blocks_avx_chain_general,
    dense_avx_chain,
    compact_block,
    false,
    false
);
ssse3_kernel!(
    "avx,ssse3,popcnt",
    blocks_avx_pre,
    blocks_avx_pre_general,
    dense_avx_pre,
    compact_block_loads_first,
    false,
    false
);
ssse3_kernel!(
    "ssse3,popcnt",
    blocks_ssse3_popcnt_ahead,
    blocks_ssse3_popcnt_ahead_general,
    dense_ssse3_popcnt_ahead,
    compact_block_loads_first,
    false,
    true
);
ssse3_kernel!(
    "avx,ssse3,popcnt",
    blocks_avx_ahead,
    blocks_avx_ahead_general,
    dense_avx_ahead,
    compact_block_popcnt::<false>,
    false,
    true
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
        drive(src, len, dst, lut, |stop, cur, sparse| {
            if sparse {
                plain_run_sparse(src, stop, lut.cast(), cur)
            } else {
                plain_run_dense::<true>(src, stop, lut.cast(), cur)
            }
        })
    }
}

/// Benchmark branch only: [`blocks_avx2`] without [`cluster_switch`] in its dense loop.
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn blocks_avx2_nojmp(
    src: *const u8,
    len: usize,
    dst: *mut u8,
    lut: Lut,
) -> (usize, usize, bool) {
    // SAFETY: as in `blocks_avx2`.
    unsafe {
        drive(src, len, dst, lut, |stop, cur, sparse| {
            if sparse {
                plain_run_sparse(src, stop, lut.cast(), cur)
            } else {
                plain_run_dense::<false>(src, stop, lut.cast(), cur)
            }
        })
    }
}

/// Benchmark branch only: [`blocks_avx2`] with `plain_run_dense_ahead` as its dense loop.
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn blocks_avx2_ahead(
    src: *const u8,
    len: usize,
    dst: *mut u8,
    lut: Lut,
) -> (usize, usize, bool) {
    // SAFETY: as in `blocks_avx2`.
    unsafe {
        drive(src, len, dst, lut, |stop, cur, sparse| {
            if sparse {
                plain_run_sparse(src, stop, lut.cast(), cur)
            } else {
                plain_run_dense_ahead(src, stop, lut.cast(), cur)
            }
        })
    }
}

/// Benchmark branch only: [`blocks_avx2`] with `plain_run_dense_reload` as its dense loop.
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn blocks_avx2_reload(
    src: *const u8,
    len: usize,
    dst: *mut u8,
    lut: Lut,
) -> (usize, usize, bool) {
    // SAFETY: as in `blocks_avx2`.
    unsafe {
        drive(src, len, dst, lut, |stop, cur, sparse| {
            if sparse {
                plain_run_sparse(src, stop, lut.cast(), cur)
            } else {
                plain_run_dense_reload(src, stop, lut.cast(), cur)
            }
        })
    }
}

/// Benchmark branch only: the loops of the AVX2 kernels as functions of their own. Inside
/// one function the compiler shares the registers between the two loops, so a change in one
/// loop changes the code of the other. `DENSE` picks the dense loop: 0 for
/// [`plain_run_dense`], 1 for [`plain_run_dense_ahead`], 2 for [`plain_run_dense_reload`].
#[inline(never)]
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn dense_alone<const DENSE: u8>(
    src: *const u8,
    stop: usize,
    lut: *const u8,
    cur: &mut Cursor,
) -> bool {
    // SAFETY: the caller passes on what the loops need.
    unsafe {
        match DENSE {
            0 => plain_run_dense::<true>(src, stop, lut, cur),
            1 => plain_run_dense_ahead(src, stop, lut, cur),
            _ => plain_run_dense_reload(src, stop, lut, cur),
        }
    }
}

/// Benchmark branch only: [`plain_run_sparse`] as a function of its own.
#[inline(never)]
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn sparse_alone(src: *const u8, stop: usize, lut: *const u8, cur: &mut Cursor) -> bool {
    // SAFETY: the caller passes on what the loop needs.
    unsafe { plain_run_sparse(src, stop, lut, cur) }
}

/// Benchmark branch only: an AVX2 kernel whose sparse loop is a function of its own, and
/// with `ALONE` its dense loop too.
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn blocks_avx2_split<const DENSE: u8, const ALONE: bool>(
    src: *const u8,
    len: usize,
    dst: *mut u8,
    lut: Lut,
) -> (usize, usize, bool) {
    // SAFETY: as in `blocks_avx2`.
    unsafe {
        drive(src, len, dst, lut, |stop, cur, sparse| {
            if sparse {
                sparse_alone(src, stop, lut.cast(), cur)
            } else if ALONE {
                dense_alone::<DENSE>(src, stop, lut.cast(), cur)
            } else {
                match DENSE {
                    0 => plain_run_dense::<true>(src, stop, lut.cast(), cur),
                    1 => plain_run_dense_ahead(src, stop, lut.cast(), cur),
                    _ => plain_run_dense_reload(src, stop, lut.cast(), cur),
                }
            }
        })
    }
}

/// Benchmark branch only: [`blocks_avx2_nojmp`] with a stack frame aligned to 64 bytes.
///
/// The AVX2 kernels keep 32-byte constants in stack slots and reload them in the dense loop.
/// Without this, the slots are only 16-byte aligned, and Linux starts the stack at a random
/// multiple of 16 bytes: in some processes a slot crosses a cache line. With an aligned
/// frame the compiler aligns each slot to 32 bytes, so none crosses a line.
///
/// SAFETY: as [`blocks_avx2`].
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn blocks_avx2_aligned(
    src: *const u8,
    len: usize,
    dst: *mut u8,
    lut: Lut,
) -> (usize, usize, bool) {
    #[repr(align(64))]
    struct Line([u8; 64]);
    // A local with this alignment makes the compiler align the frame of this function.
    let line = Line([0; 64]);
    core::hint::black_box(&line);
    // SAFETY: as in `blocks_avx2`.
    unsafe {
        drive(src, len, dst, lut, |stop, cur, sparse| {
            if sparse {
                plain_run_sparse(src, stop, lut.cast(), cur)
            } else {
                plain_run_dense::<false>(src, stop, lut.cast(), cur)
            }
        })
    }
}

#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn blocks_vbmi2(src: *const u8, len: usize, dst: *mut u8, lut: Lut) -> (usize, usize, bool) {
    // SAFETY: as in `blocks_avx2`.
    unsafe {
        drive(src, len, dst, lut, |stop, cur, sparse| {
            if sparse {
                plain_run_sparse_vbmi2(src, stop, cur)
            } else {
                plain_run_dense_vbmi2(src, stop, cur)
            }
        })
    }
}

/// Benchmark branch only: [`blocks_vbmi2`] with `plain_run_dense_vbmi2_ahead`.
#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn blocks_vbmi2_ahead(
    src: *const u8,
    len: usize,
    dst: *mut u8,
    lut: Lut,
) -> (usize, usize, bool) {
    // SAFETY: as in `blocks_avx2`.
    unsafe {
        drive(src, len, dst, lut, |stop, cur, sparse| {
            if sparse {
                plain_run_sparse_vbmi2(src, stop, cur)
            } else {
                plain_run_dense_vbmi2_ahead(src, stop, cur)
            }
        })
    }
}

/// Benchmark branch only: [`blocks_vbmi2_ahead`] with each loop in a function of its own, as
/// [`blocks_avx2_split`].
#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn blocks_vbmi2_ahead_split(
    src: *const u8,
    len: usize,
    dst: *mut u8,
    lut: Lut,
) -> (usize, usize, bool) {
    #[inline(never)]
    #[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
    unsafe fn sparse(src: *const u8, stop: usize, cur: &mut Cursor) -> bool {
        // SAFETY: the caller passes on what the loop needs.
        unsafe { plain_run_sparse_vbmi2(src, stop, cur) }
    }
    #[inline(never)]
    #[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
    unsafe fn dense(src: *const u8, stop: usize, cur: &mut Cursor) -> bool {
        // SAFETY: the caller passes on what the loop needs.
        unsafe { plain_run_dense_vbmi2_ahead(src, stop, cur) }
    }
    // SAFETY: as in `blocks_avx2`.
    unsafe {
        drive(src, len, dst, lut, |stop, cur, is_sparse| {
            if is_sparse {
                sparse(src, stop, cur)
            } else {
                dense(src, stop, cur)
            }
        })
    }
}

/// The block loop of the AVX2 and VBMI2 kernels.
///
/// The common block runs in `run`, a loop without calls, so that its state stays in
/// registers. A block that needs more (the first bytes of a call, a control line, a `.`
/// that may start the terminator, an escaped `=`, CR or LF) goes through `general_block`.
/// `run(stop, cursor, sparse)` decodes plain blocks up to the one at `stop` and returns
/// whether it stopped at one that is not plain; with `sparse` it runs the loop that tests
/// for blocks without `=`, CR or LF. `run` reads the byte before `cur.pos` to find escaped
/// bytes, so it runs only while that byte is a `=` exactly when `cur.esc` is set.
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
    lut: Lut,
    mut run: impl FnMut(usize, &mut Cursor, bool) -> bool,
) -> (usize, usize, bool) {
    let mut cur = Cursor {
        pos: 0,
        out: dst,
        esc: 0,
        carry_starts: 0,
    };
    // Whether `run` may take the next block: the first block of a call always goes
    // through `general_block`.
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
            // SAFETY: `cur.pos + 65 <= len`, and the caller guarantees the rest.
            match unsafe { general_block(src, lut, &mut cur, take) } {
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
#[inline]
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
    let mut carry_starts = cur.carry_starts;
    // SAFETY: the caller guarantees the loads from `pos - 1` to `pos + 64` of each block.
    // The output is never longer than the input, so every store ends inside the first
    // `pos + 64` bytes of the output.
    unsafe {
        let mut block = src.add(cur.pos);
        let end = src.add(stop);
        let rare = loop {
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
            if mask | carry_starts | esc == 0 {
                _mm256_storeu_si256(out.cast(), _mm256_sub_epi8(a, v42));
                _mm256_storeu_si256(out.add(32).cast(), _mm256_sub_epi8(b, v42));
                out = out.add(BLOCK);
                block = block.add(BLOCK);
                continue;
            }
            let mask_eq = wide(_mm256_cmpeq_epi8(a, veq)) | wide(_mm256_cmpeq_epi8(b, veq)) << 32;
            let breaks = mask & !mask_eq;
            // The byte two after a CR or LF may start a line.
            let dot = wide(_mm256_cmpeq_epi8(a, vdot)) | wide(_mm256_cmpeq_epi8(b, vdot)) << 32;
            let starts = (breaks << 2) | carry_starts;
            let mut remove = mask;
            if starts & (dot | mask_eq) != 0 {
                let vcr = _mm256_set1_epi8(b'\r'.cast_signed());
                // A line may start with `=` or `.`. Most `=` there are an escaped byte;
                // `=y` is a control line, and more than one such line start is rare.
                let equals = starts & mask_eq;
                if equals != 0 {
                    let at = equals.trailing_zeros() as usize;
                    if equals & (equals - 1) != 0 || *block.add(at + 1) == b'y' {
                        break true;
                    }
                }
                if starts & dot != 0 {
                    let cr =
                        wide(_mm256_cmpeq_epi8(a, vcr)) | wide(_mm256_cmpeq_epi8(b, vcr)) << 32;
                    match stuffed_line_starts_cold(carry_starts, breaks, mask_eq, dot, cr) {
                        Some(stuffed) => remove |= stuffed,
                        None => break true,
                    }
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
            carry_starts = breaks >> 62;
            esc = mask_eq >> 63;
            out = compact_avx2(out, lut, remove, out_a, out_b);
            block = block.add(BLOCK);
        };
        cur.pos = block.offset_from_unsigned(src);
        cur.out = out;
        cur.esc = esc;
        cur.carry_starts = carry_starts;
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

/// The dense loop of the AVX2 kernel, for article data, where almost every block has a
/// `=`, CR or LF. It has no test for blocks without them and keeps no line state between
/// blocks. It looks at the byte after each CR and LF for a `.`, and after each `=` for a
/// `y`, and leaves every such block, and every block with an escaped `=`, CR or LF, to
/// `general_block`. Two bit masks leave the vector registers per block: Zen 3
/// is short of that transfer, and with a mask each for `=`, CR and LF, and `.`, the loop
/// was 15% slower there. Returns whether it stopped at a block that is not plain.
///
/// SAFETY: `src` is readable from `cur.pos - 1` to `stop + 65`, the byte before `cur.pos`
/// is a `=` exactly when `cur.esc` is set, `cur.out` is writable for the input still to
/// come, and `lut` is the compaction table.
#[inline]
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn plain_run_dense<const JUMP: bool>(
    src: *const u8,
    stop: usize,
    lut: *const u8,
    cur: &mut Cursor,
) -> bool {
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
        let special = _mm256_or_si256(breaks, eq);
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
    // SAFETY: the caller guarantees the loads from `pos - 1` to `pos + 64` of each block.
    // The output is never longer than the input, so every store ends inside the first
    // `pos + 64` bytes of the output.
    unsafe {
        let first = src.add(cur.pos);
        if dense_must_wait(cur, first) {
            return true;
        }
        let end = src.add(stop);
        let mut block = first;
        let mut out = cur.out;
        let rare = loop {
            if block > end {
                break false;
            }
            // One 32-byte half at a time, so that few values are live at once.
            let (rare_a, remove_a, out_a) = half(block);
            if JUMP {
                cluster_switch();
            }
            let (rare_b, remove_b, out_b) = half(block.add(32));
            let rare = _mm256_or_si256(rare_a, rare_b);
            if _mm256_testz_si256(rare, rare) == 0 {
                break true;
            }
            let remove = remove_a | remove_b << 32;
            if JUMP {
                cluster_switch();
            }
            out = compact_avx2(out, lut, remove, out_a, out_b);
            block = block.add(BLOCK);
        };
        if block != first {
            dense_leave(cur, src, block, out);
        }
        rare
    }
}

/// Benchmark branch only: [`plain_run_dense`] one block ahead. Each turn of the loop loads
/// and tests the next block, and only then stores the current one.
///
/// The address of a store depends on how many bytes the blocks before it kept. In
/// `plain_run_dense` the loads of a block follow the stores of the block before, whose
/// addresses the CPU does not know yet. A CPU normally guesses that such a load does not
/// read what those stores write, and loads at once. With the Linux mitigation Speculative
/// Store Bypass Disable it may not guess: every load waits until the address of every
/// earlier store is known, so the blocks no longer overlap. Here the loads of a block come
/// before the stores of the block before it, and wait only for stores that are one block
/// older.
///
/// SAFETY: as [`plain_run_dense`].
#[inline]
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn plain_run_dense_ahead(
    src: *const u8,
    stop: usize,
    lut: *const u8,
    cur: &mut Cursor,
) -> bool {
    // As in `plain_run_dense`.
    let consts = core::hint::black_box(&DENSE_CONSTS);
    // SAFETY: each row is 32 readable bytes.
    let [breaks_table, veq, vdot, vy, v42, v64] = consts
        .0
        .each_ref()
        .map(|row| unsafe { _mm256_loadu_si256(row.as_ptr().cast()) });
    // SAFETY: `at` is readable from one byte before it to 33 bytes after it.
    let half = |at: *const u8| unsafe {
        let x = _mm256_loadu_si256(at.cast());
        let breaks = _mm256_cmpeq_epi8(x, _mm256_shuffle_epi8(breaks_table, x));
        let eq = _mm256_cmpeq_epi8(x, veq);
        let special = _mm256_or_si256(breaks, eq);
        let after = _mm256_cmpeq_epi8(_mm256_loadu_si256(at.sub(1).cast()), veq);
        let next = _mm256_loadu_si256(at.add(1).cast());
        let (dot, y) = (_mm256_cmpeq_epi8(next, vdot), _mm256_cmpeq_epi8(next, vy));
        let rare = _mm256_or_si256(
            _mm256_or_si256(_mm256_and_si256(breaks, dot), _mm256_and_si256(eq, y)),
            _mm256_and_si256(special, after),
        );
        let out = _mm256_sub_epi8(_mm256_sub_epi8(x, v42), _mm256_and_si256(after, v64));
        let remove = u64::from(_mm256_movemask_epi8(special).cast_unsigned());
        (rare, remove, out)
    };
    // What marks the block at `at` as not plain, its bytes to remove, and its decoded
    // halves.
    //
    // SAFETY: `at` is readable from one byte before it to 65 bytes after it.
    let look = |at: *const u8| unsafe {
        let (rare_a, remove_a, out_a) = half(at);
        cluster_switch();
        let (rare_b, remove_b, out_b) = half(at.add(32));
        (
            _mm256_or_si256(rare_a, rare_b),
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

/// Benchmark branch only: [`plain_run_dense_ahead`], but only the bit mask of a block goes
/// to the next turn of the loop. The block is loaded again when it is stored.
///
/// SAFETY: as [`plain_run_dense`].
#[inline]
#[target_feature(enable = "avx2,popcnt,bmi1")]
unsafe fn plain_run_dense_reload(
    src: *const u8,
    stop: usize,
    lut: *const u8,
    cur: &mut Cursor,
) -> bool {
    // As in `plain_run_dense`.
    let consts = core::hint::black_box(&DENSE_CONSTS);
    // SAFETY: each row is 32 readable bytes.
    let [breaks_table, veq, vdot, vy, v42, v64] = consts
        .0
        .each_ref()
        .map(|row| unsafe { _mm256_loadu_si256(row.as_ptr().cast()) });
    // What marks a half as not plain, and its bytes to remove.
    //
    // SAFETY: `at` is readable from one byte before it to 33 bytes after it.
    let half = |at: *const u8| unsafe {
        let x = _mm256_loadu_si256(at.cast());
        let breaks = _mm256_cmpeq_epi8(x, _mm256_shuffle_epi8(breaks_table, x));
        let eq = _mm256_cmpeq_epi8(x, veq);
        let special = _mm256_or_si256(breaks, eq);
        let after = _mm256_cmpeq_epi8(_mm256_loadu_si256(at.sub(1).cast()), veq);
        let next = _mm256_loadu_si256(at.add(1).cast());
        let (dot, y) = (_mm256_cmpeq_epi8(next, vdot), _mm256_cmpeq_epi8(next, vy));
        let rare = _mm256_or_si256(
            _mm256_or_si256(_mm256_and_si256(breaks, dot), _mm256_and_si256(eq, y)),
            _mm256_and_si256(special, after),
        );
        (
            rare,
            u64::from(_mm256_movemask_epi8(special).cast_unsigned()),
        )
    };
    // Whether the block at `at` is not plain, and its bytes to remove.
    //
    // SAFETY: `at` is readable from one byte before it to 65 bytes after it.
    let look = |at: *const u8| unsafe {
        let (rare_a, remove_a) = half(at);
        cluster_switch();
        let (rare_b, remove_b) = half(at.add(32));
        let rare = _mm256_or_si256(rare_a, rare_b);
        (
            _mm256_testz_si256(rare, rare) == 0,
            opaque(remove_a | remove_b << 32),
        )
    };
    // The decoded bytes of the half at `at`.
    //
    // SAFETY: `at` is readable from one byte before it to 32 bytes after it.
    let decode = |at: *const u8| unsafe {
        let x = _mm256_loadu_si256(at.cast());
        let after = _mm256_cmpeq_epi8(_mm256_loadu_si256(at.sub(1).cast()), veq);
        _mm256_sub_epi8(_mm256_sub_epi8(x, v42), _mm256_and_si256(after, v64))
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
        // The bytes to remove of the block at `block`.
        let (mut rare, mut remove) = look(block);
        while !rare {
            let next = block.add(BLOCK);
            let ahead = if next > end { None } else { Some(look(next)) };
            cluster_switch();
            out = compact_avx2(out, lut, remove, decode(block), decode(block.add(32)));
            block = next;
            match ahead {
                Some(ahead) => (rare, remove) = ahead,
                None => break,
            }
        }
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

/// The dense loop of the VBMI2 kernel: [`plain_run_dense`] with mask registers. The
/// compares make bit masks directly, the tests for a block that is not plain are masked
/// compares, the byte after an `=` takes a masked subtract, and each 32-byte half is
/// compacted with one `vpcompressb` instead of two table shuffles. Like rapidyenc, it
/// stores the compressed register: the form that compresses into memory is microcoded on
/// Zen 4. Returns whether it stopped at a block that is not plain.
///
/// SAFETY: `src` is readable from `cur.pos - 1` to `stop + 65`, the byte before `cur.pos`
/// is a `=` exactly when `cur.esc` is set, `cur.out` is writable for the input still to
/// come, and the CPU supports the enabled features.
#[inline]
#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn plain_run_dense_vbmi2(src: *const u8, stop: usize, cur: &mut Cursor) -> bool {
    // As in `plain_run_dense`.
    let consts = core::hint::black_box(&DENSE_CONSTS);
    // SAFETY: each row is 32 readable bytes.
    let [breaks_table, veq, vdot, vy, v42, v64] = consts
        .0
        .each_ref()
        .map(|row| unsafe { _mm256_loadu_si256(row.as_ptr().cast()) });
    // What marks a half as not plain (a `.` after a CR or LF, `=y`, an escaped `=`, CR or
    // LF), the bytes to keep, and the decoded bytes.
    //
    // SAFETY: `at` is readable from one byte before it to 33 bytes after it.
    let half = |at: *const u8| unsafe {
        let x = _mm256_loadu_si256(at.cast());
        let breaks = _mm256_cmpeq_epi8_mask(x, _mm256_shuffle_epi8(breaks_table, x));
        let eq = _mm256_cmpeq_epi8_mask(x, veq);
        let special = breaks | eq;
        // The byte after an `=` is escaped.
        let after = _mm256_cmpeq_epi8_mask(_mm256_loadu_si256(at.sub(1).cast()), veq);
        let next = _mm256_loadu_si256(at.add(1).cast());
        let rare = _mm256_mask_cmpeq_epi8_mask(breaks, next, vdot)
            | _mm256_mask_cmpeq_epi8_mask(eq, next, vy)
            | (special & after);
        // Take 42 off every byte, and 64 more off the byte after an `=`.
        let out = _mm256_sub_epi8(x, v42);
        let out = _mm256_mask_sub_epi8(out, after, out, v64);
        (rare, !special, out)
    };
    // SAFETY: the caller guarantees the loads from `pos - 1` to `pos + 64` of each block.
    // The output is never longer than the input, so every store ends inside the first
    // `pos + 64` bytes of the output.
    unsafe {
        let first = src.add(cur.pos);
        if dense_must_wait(cur, first) {
            return true;
        }
        let end = src.add(stop);
        let mut block = first;
        let mut out = cur.out;
        let rare = loop {
            if block > end {
                break false;
            }
            let (rare_a, keep_a, out_a) = half(block);
            let (rare_b, keep_b, out_b) = half(block.add(32));
            if rare_a | rare_b != 0 {
                break true;
            }
            // The second store starts where the first one's kept bytes end, so it writes
            // over what the first stored past them.
            _mm256_storeu_si256(out.cast(), _mm256_maskz_compress_epi8(keep_a, out_a));
            out = out.add(keep_a.count_ones() as usize);
            _mm256_storeu_si256(out.cast(), _mm256_maskz_compress_epi8(keep_b, out_b));
            out = out.add(keep_b.count_ones() as usize);
            block = block.add(BLOCK);
        };
        if block != first {
            dense_leave(cur, src, block, out);
        }
        rare
    }
}

/// Benchmark branch only: [`plain_run_dense_vbmi2`] one block ahead, as
/// [`plain_run_dense_ahead`].
///
/// SAFETY: as [`plain_run_dense_vbmi2`].
#[inline]
#[target_feature(enable = "avx2,popcnt,bmi1,avx512f,avx512bw,avx512vl,avx512vbmi2")]
unsafe fn plain_run_dense_vbmi2_ahead(src: *const u8, stop: usize, cur: &mut Cursor) -> bool {
    // As in `plain_run_dense`.
    let consts = core::hint::black_box(&DENSE_CONSTS);
    // SAFETY: each row is 32 readable bytes.
    let [breaks_table, veq, vdot, vy, v42, v64] = consts
        .0
        .each_ref()
        .map(|row| unsafe { _mm256_loadu_si256(row.as_ptr().cast()) });
    // SAFETY: `at` is readable from one byte before it to 33 bytes after it.
    let half = |at: *const u8| unsafe {
        let x = _mm256_loadu_si256(at.cast());
        let breaks = _mm256_cmpeq_epi8_mask(x, _mm256_shuffle_epi8(breaks_table, x));
        let eq = _mm256_cmpeq_epi8_mask(x, veq);
        let special = breaks | eq;
        let after = _mm256_cmpeq_epi8_mask(_mm256_loadu_si256(at.sub(1).cast()), veq);
        let next = _mm256_loadu_si256(at.add(1).cast());
        let rare = _mm256_mask_cmpeq_epi8_mask(breaks, next, vdot)
            | _mm256_mask_cmpeq_epi8_mask(eq, next, vy)
            | (special & after);
        let out = _mm256_sub_epi8(x, v42);
        let out = _mm256_mask_sub_epi8(out, after, out, v64);
        (rare, !special, out)
    };
    // Whether the block at `at` is not plain, the bytes to keep of its halves, and its
    // decoded halves.
    //
    // SAFETY: `at` is readable from one byte before it to 65 bytes after it.
    let look = |at: *const u8| unsafe {
        let (rare_a, keep_a, out_a) = half(at);
        let (rare_b, keep_b, out_b) = half(at.add(32));
        (rare_a | rare_b, keep_a, keep_b, out_a, out_b)
    };
    // The second store starts where the first one's kept bytes end, so it writes over what
    // the first stored past them.
    //
    // SAFETY: `out` is writable for 64 bytes.
    let store = |out: *mut u8, keep_a: u32, keep_b: u32, out_a: __m256i, out_b: __m256i| unsafe {
        _mm256_storeu_si256(out.cast(), _mm256_maskz_compress_epi8(keep_a, out_a));
        let out = out.add(keep_a.count_ones() as usize);
        _mm256_storeu_si256(out.cast(), _mm256_maskz_compress_epi8(keep_b, out_b));
        out.add(keep_b.count_ones() as usize)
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
        let (mut rare, mut keep_a, mut keep_b, mut out_a, mut out_b) = look(block);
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
            let ahead = look(next);
            out = store(out, keep_a, keep_b, out_a, out_b);
            block = next;
            (rare, keep_a, keep_b, out_a, out_b) = ahead;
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

/// [`stuffed_line_starts`] out of line, for the sparse loop of the AVX2 kernel: inside
/// that loop this code made the common path 5% slower on Zen 3.
#[cold]
#[inline(never)]
fn stuffed_line_starts_cold(
    carry_starts: u64,
    breaks: u64,
    mask_eq: u64,
    dot: u64,
    cr: u64,
) -> Option<u64> {
    stuffed_line_starts(carry_starts, breaks, mask_eq, dot, cr)
}

/// The sparse loop of the VBMI2 kernel: [`plain_run_sparse`] with mask registers, a masked
/// subtract for the byte after an `=`, and `vpcompressb`. Returns whether it stopped at a
/// block that is not plain.
///
/// SAFETY: `src` is readable from `cur.pos` to `stop + 65`, `cur.out` is writable for the
/// input still to come, and the CPU supports the enabled features.
#[inline]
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
        let entry = |group: u64| _mm_loadu_si128(lut.add((group & 0xffff) as usize * 8).cast());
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

/// See [`Kernel::tail`]. Both kernels use it: it runs once per call.
#[inline(never)]
#[target_feature(enable = "ssse3")]
unsafe fn tail(window: *const u8, skip: usize, dst: *mut u8, lut: Lut) -> Option<(usize, bool)> {
    let table = special_table();
    let fifteen = _mm_set1_epi8(15);
    let veq = _mm_set1_epi8(b'='.cast_signed());
    // SAFETY: the caller guarantees the 64-byte read.
    let input = [0, 16, 32, 48].map(|at| unsafe { _mm_loadu_si128(window.add(at).cast()) });
    let special =
        input.map(|x| _mm_cmpeq_epi8(x, _mm_shuffle_epi8(table, _mm_min_epu8(x, fifteen))));
    let eq = input.map(|x| _mm_cmpeq_epi8(x, veq));
    // The first `skip` bytes were consumed before this call reached the tail.
    let live = !0u64 << skip;
    let mask = bitmask(special) & live;
    let mask_eq = bitmask(eq) & live;
    // SAFETY: a candidate is two bytes after a CR or LF of the tail, so it is inside the
    // window with two window bytes before it. The window ends where the call ends.
    let dots = unsafe { stuffed_dots(window, (mask & !mask_eq) << 2, true) }?;
    // Deleting the skipped bytes too leaves only the tail's output. Each group's store
    // then ends inside the tail's length, or inside 16 bytes for a shorter tail.
    let remove = mask | dots | !live;
    // SAFETY: the caller guarantees the read, the table and `max(64 - skip, 16)` writable
    // bytes, which the stores above stay inside. The end pointer comes from `dst`.
    unsafe {
        let (end, esc) = block_from_masks(window, dst, lut, remove, mask_eq, mask_eq << 1, 0);
        Some((end.offset_from_unsigned(dst), esc))
    }
}

#[cfg(test)]
mod tests {
    use super::slow_shuffle_model;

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
