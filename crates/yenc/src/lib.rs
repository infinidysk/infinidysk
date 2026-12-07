//! yEnc decoding with SIMD kernels, yEnc encoding and CRC32.
//!
//! The decoder is a Rust port of the algorithm of rapidyenc (public domain / CC0), which
//! removes `=`, CR and LF inside the vector. It gives the same output, consumed counts and
//! carried state as rapidyenc on every input the tests in `parity.rs` cover.
#![allow(unsafe_code)] // SIMD intrinsics and writes into spare `Vec` capacity.

mod block;
#[cfg(target_arch = "aarch64")]
mod crc_chain;
#[cfg(target_arch = "x86_64")]
mod crc_fold;
#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(test)]
mod parity;
mod scalar;
#[cfg(target_arch = "x86_64")]
mod x86;

/// Decoder line state carried across chunks of one article body.
///
/// Start each article with [`DecoderState::default`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DecoderState(i32);

/// Decodes yEnc data from `src` into `dst` and returns the number of bytes written.
///
/// With `raw`, NNTP dot-stuffing is undone too. `state` carries escape and
/// line-start context so a body can be decoded in arbitrary chunks.
///
/// # Panics
///
/// If `dst` is shorter than `src` (decoded output never exceeds the input).
pub fn decode(raw: bool, src: &[u8], dst: &mut [u8], state: &mut DecoderState) -> usize {
    assert!(dst.len() >= src.len(), "yEnc decode buffer too small");
    scalar::decode(raw, src, dst, state)
}

/// Where [`decode_incremental`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeEnd {
    /// Input exhausted (or `dst` spare capacity filled) without an end sequence.
    None,
    /// `\r\n=y` found; input was consumed through the `y`.
    Control,
    /// `\r\n.\r\n` found; input was consumed through the final `\n`.
    Article,
}

/// Decodes dot-stuffed yEnc from `src` into the spare capacity of `dst`, stopping at
/// a `=y` control line or the NNTP terminator.
///
/// Consumes at most `dst.capacity() - dst.len()` bytes, so reserve before calling.
/// Returns the number of `src` bytes consumed.
pub fn decode_incremental(
    src: &[u8],
    dst: &mut Vec<u8>,
    state: &mut DecoderState,
) -> (usize, DecodeEnd) {
    block::decode_incremental(block::best(), src, dst, state)
}

/// Encodes `src` as yEnc body lines of `line_size` characters separated by CRLF.
///
/// Output has no `=ybegin`/`=yend` headers and no trailing CRLF.
pub fn encode(src: &[u8], line_size: u16) -> Vec<u8> {
    scalar::encode(src, line_size)
}

/// Continues a standard CRC-32 (IEEE, as used by yEnc and PAR2) over `data`.
///
/// Pass `0` as `crc` for the first chunk.
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    use std::sync::atomic::{AtomicPtr, Ordering};

    type CrcFn = fn(u32, &[u8]) -> u32;

    fn crc32fast_crc(crc: u32, data: &[u8]) -> u32 {
        let mut hasher = crc32fast::Hasher::new_with_initial(crc);
        hasher.update(data);
        hasher.finalize()
    }

    fn resolve(crc: u32, data: &[u8]) -> u32 {
        let selected: CrcFn = {
            #[cfg(target_arch = "aarch64")]
            {
                crc_chain::select().unwrap_or(crc32fast_crc)
            }
            #[cfg(target_arch = "x86_64")]
            {
                crc_fold::select().unwrap_or(crc32fast_crc)
            }
            #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
            {
                crc32fast_crc
            }
        };
        CRC_FN.store(selected as *mut (), Ordering::Relaxed);
        selected(crc, data)
    }

    static CRC_FN: AtomicPtr<()> = AtomicPtr::new(resolve as *mut ());
    let ptr = CRC_FN.load(Ordering::Relaxed);
    // SAFETY: `CRC_FN` is only ever initialized or written with a valid `CrcFn` pointer.
    let func: CrcFn = unsafe { core::mem::transmute(ptr) };
    func(crc, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_check_value() {
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xCBF4_3926);
    }

    #[test]
    fn decode_carries_state_across_chunk_splits() {
        let data: Vec<u8> = (0..=255u8).cycle().take(2048).collect();
        let encoded = encode(&data, 128);
        for split in 0..=encoded.len() {
            let (a, b) = encoded.split_at(split);
            let mut out = vec![0; encoded.len()];
            let mut state = DecoderState::default();
            let n = decode(false, a, &mut out, &mut state);
            let n = n + decode(false, b, &mut out[n..], &mut state);
            assert_eq!(&out[..n], data, "split at {split}");
        }
    }

    #[test]
    fn incremental_decode_stops_at_control_and_terminator() {
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let wire = [encode(&data, 128).as_slice(), b"\r\n=yend\r\n"].concat();
        let mut out = Vec::with_capacity(wire.len());
        let mut state = DecoderState::default();
        let mut pos = 0;
        let end = loop {
            let chunk = &wire[pos..(pos + 7).min(wire.len())];
            let (used, end) = decode_incremental(chunk, &mut out, &mut state);
            pos += used;
            if end != DecodeEnd::None {
                break end;
            }
        };
        assert_eq!((end, &wire[pos..]), (DecodeEnd::Control, &b"end\r\n"[..]));
        assert_eq!(out, data);

        let mut state = DecoderState::default();
        let (used, end) = decode_incremental(b".\r\nrest", &mut out, &mut state);
        assert_eq!((used, end), (3, DecodeEnd::Article));
    }

    #[test]
    fn raw_decode_undoes_dot_stuffing() {
        let mut out = [0; 3];
        let n = decode(true, b"..*", &mut out, &mut DecoderState::default());
        assert_eq!(&out[..n], [b'.'.wrapping_sub(42), 0]);
    }
}
