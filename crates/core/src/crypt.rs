//! AES-CBC decryption of encrypted archive members (RAR4, RAR5, 7z). No padding:
//! callers trim to the plaintext length the archive records.

use std::collections::HashMap;
use std::fmt;

use aes::cipher::{Array, BlockCipherDecrypt, KeyInit};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::Slice;

pub const BLOCK: usize = 16;

/// A derived archive key. `Debug` never prints the key bytes.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Key {
    /// RAR4.
    Aes128([u8; 16]),
    /// RAR5 and 7z.
    Aes256([u8; 32]),
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Aes128(_) => "Aes128(..)",
            Self::Aes256(_) => "Aes256(..)",
        })
    }
}

/// An expanded [`Key`], ready to decrypt.
#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // one per open reader; boxing would add a hop per block
pub enum Cipher {
    Aes128(aes::Aes128),
    Aes256(aes::Aes256),
}

impl Cipher {
    #[must_use]
    pub fn new(key: &Key) -> Self {
        match key {
            Key::Aes128(k) => Self::Aes128(aes::Aes128::new(&Array(*k))),
            Key::Aes256(k) => Self::Aes256(aes::Aes256::new(&Array(*k))),
        }
    }

    /// Decrypts whole blocks of `buf` in place, CBC chained from `iv`, and leaves `iv`
    /// at the last ciphertext block so the next call continues the chain. A trailing
    /// partial block is left untouched.
    pub fn decrypt(&self, iv: &mut [u8; BLOCK], buf: &mut [u8]) {
        const BATCH: usize = 32;
        for chunk in buf.chunks_mut(BATCH * BLOCK) {
            let (blocks, _) = Array::<u8, aes::cipher::consts::U16>::slice_as_chunks_mut(chunk);
            if blocks.is_empty() {
                return;
            }
            let mut cipher = [[0u8; BLOCK]; BATCH];
            for (c, b) in cipher.iter_mut().zip(blocks.iter()) {
                c.copy_from_slice(b);
            }
            match self {
                Self::Aes128(a) => a.decrypt_blocks(blocks),
                Self::Aes256(a) => a.decrypt_blocks(blocks),
            }
            for (i, b) in blocks.iter_mut().enumerate() {
                let prev = if i == 0 { &*iv } else { &cipher[i - 1] };
                for (x, p) in b.iter_mut().zip(prev) {
                    *x ^= p;
                }
            }
            *iv = cipher[blocks.len() - 1];
        }
    }
}

/// Encryption of a [`crate::MultipartFile`]: its parts' bytes laid end to end are one
/// CBC chain, even across RAR volumes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crypt {
    pub key: Key,
    pub iv: [u8; BLOCK],
    /// Plaintext bytes; the ciphertext is this rounded up to whole blocks, or more.
    pub size: u64,
}

/// One CBC chain of an encrypted file: plaintext `skip..size` of the chain is logical
/// file bytes `start..start + (size - skip)`, backed by ciphertext starting at posted
/// offset `at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
    /// Offset of the chain's first ciphertext block in the file's posted spans.
    pub at: u64,
    /// Logical plaintext offset of the chain's first byte after `skip`.
    pub start: u64,
    /// Plaintext bytes before the file's data in the chain's first block (`< BLOCK`).
    pub skip: u64,
    /// Plaintext bytes in the chain, `skip` included (`> skip`).
    pub size: u64,
    pub iv: [u8; BLOCK],
    /// Index into [`Chains::ciphers`].
    pub cipher: usize,
}

/// Why an encrypted file's CBC chains could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ChainError {
    #[error("slice holds no plaintext")]
    EmptySlice,
    #[error("ciphertext is shorter than the file")]
    ShortCiphertext,
    #[error("file size overflows")]
    Overflow,
}

impl ChainError {
    /// Static reason string for corrupt metadata errors.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::EmptySlice => "slice holds no plaintext",
            Self::ShortCiphertext => "ciphertext is shorter than the file",
            Self::Overflow => "file size overflows",
        }
    }
}

/// Validated CBC chains and deduplicated ciphers for an encrypted file, shared by
/// playback and health structure checks so both map and decrypt identical bytes.
pub struct Chains {
    pub ciphers: Vec<Cipher>,
    /// In file order, starting at file offset 0, covering `0..size` without gaps.
    pub chains: Vec<Chain>,
    /// Total plaintext length across all chains.
    pub size: u64,
}

impl Chains {
    /// Builds a single-chain layout for an encrypted [`crate::MultipartFile`] with
    /// `posted` ciphertext bytes.
    pub fn single(crypt: &Crypt, posted: u64) -> Result<Self, ChainError> {
        let needed = crypt
            .size
            .checked_next_multiple_of(BLOCK as u64)
            .ok_or(ChainError::Overflow)?;
        if needed > posted {
            return Err(ChainError::ShortCiphertext);
        }
        if crypt.size == 0 {
            return Ok(Self {
                ciphers: Vec::new(),
                chains: Vec::new(),
                size: 0,
            });
        }
        Ok(Self {
            ciphers: vec![Cipher::new(&crypt.key)],
            chains: vec![Chain {
                at: 0,
                start: 0,
                skip: 0,
                size: crypt.size,
                iv: crypt.iv,
                cipher: 0,
            }],
            size: crypt.size,
        })
    }

    /// Builds a multi-chain layout for a [`crate::SlicedFile`], validating every slice's
    /// skip, plaintext length, padded ciphertext coverage, and overflow bounds.
    pub fn from_slices(slices: &[Slice]) -> Result<Self, ChainError> {
        let block = BLOCK as u64;
        // Indexed by key so many distinct keys stay linear; repeated keys share one cipher.
        let (mut keys, mut ciphers) = (HashMap::new(), Vec::new());
        let (mut chains, mut at, mut size) = (Vec::new(), 0u64, 0u64);
        for slice in slices {
            let skip = u64::from(slice.skip);
            if skip >= block || slice.crypt.size <= skip {
                return Err(ChainError::EmptySlice);
            }
            let needed = slice
                .crypt
                .size
                .checked_next_multiple_of(block)
                .ok_or(ChainError::Overflow)?;
            let posted = slice
                .parts
                .iter()
                .try_fold(0u64, |acc, p| acc.checked_add(p.data.len()))
                .ok_or(ChainError::Overflow)?;
            if posted < needed {
                return Err(ChainError::ShortCiphertext);
            }
            let next_at = at.checked_add(posted).ok_or(ChainError::Overflow)?;
            let next_size = size
                .checked_add(slice.crypt.size - skip)
                .ok_or(ChainError::Overflow)?;
            let cipher = *keys.entry(&slice.crypt.key).or_insert_with(|| {
                ciphers.push(Cipher::new(&slice.crypt.key));
                ciphers.len() - 1
            });
            chains.push(Chain {
                at,
                start: size,
                skip,
                size: slice.crypt.size,
                iv: slice.crypt.iv,
                cipher,
            });
            at = next_at;
            size = next_size;
        }
        Ok(Self {
            ciphers,
            chains,
            size,
        })
    }

    /// Index of the chain holding logical plaintext offset `pos`, which must be below
    /// [`Self::size`].
    #[must_use]
    pub fn chain_of(&self, pos: u64) -> usize {
        self.chains.partition_point(|c| c.start <= pos) - 1
    }
}

#[cfg(test)]
mod tests {
    use aes::cipher::BlockCipherEncrypt;

    use super::*;

    #[test]
    fn cbc_decrypts_across_calls_and_batches() {
        let key = [7u8; 32];
        let iv0 = [9u8; BLOCK];
        let plain: Vec<u8> = (0..BLOCK * 70)
            .map(|i| u8::try_from(i * 31 % 251).unwrap())
            .collect();
        let enc = aes::Aes256::new(&Array(key));
        let mut data = plain.clone();
        let mut prev = iv0;
        for block in data.chunks_mut(BLOCK) {
            for (x, p) in block.iter_mut().zip(prev) {
                *x ^= p;
            }
            let b: &mut Array<u8, aes::cipher::consts::U16> =
                block.try_into().expect("whole block");
            enc.encrypt_block(b);
            prev.copy_from_slice(block);
        }
        let cipher = Cipher::new(&Key::Aes256(key));
        let mut iv = iv0;
        let (head, tail) = data.split_at_mut(BLOCK * 3);
        cipher.decrypt(&mut iv, head);
        cipher.decrypt(&mut iv, tail);
        assert_eq!(data, plain);
        assert_eq!(format!("{:?}", Key::Aes256(key)), "Aes256(..)");
    }

    #[test]
    fn chains_validate_and_deduplicate_ciphers() {
        use crate::{ByteRange, FilePart, Segments};
        let part = |len: u64| FilePart {
            segments: Segments::default(),
            offset: 0,
            data: ByteRange { start: 0, end: len },
            split_after: false,
            proof: None,
        };
        let key_a = Key::Aes256([1; 32]);
        let key_b = Key::Aes128([2; 16]);

        let zero = Chains::single(
            &Crypt {
                key: key_a.clone(),
                iv: [0; BLOCK],
                size: 0,
            },
            0,
        )
        .unwrap();
        assert_eq!(zero.size, 0);
        assert_eq!(zero.chains, []);

        assert_eq!(
            Chains::single(
                &Crypt {
                    key: key_a.clone(),
                    iv: [0; BLOCK],
                    size: 17,
                },
                16,
            )
            .err(),
            Some(ChainError::ShortCiphertext)
        );
        assert_eq!(
            Chains::single(
                &Crypt {
                    key: key_a.clone(),
                    iv: [0; BLOCK],
                    size: u64::MAX,
                },
                u64::MAX,
            )
            .err(),
            Some(ChainError::Overflow)
        );

        let slices = vec![
            Slice {
                parts: vec![part(48)],
                crypt: Crypt {
                    key: key_a.clone(),
                    iv: [1; BLOCK],
                    size: 30,
                },
                skip: 5,
            },
            Slice {
                parts: vec![part(16)],
                crypt: Crypt {
                    key: key_b,
                    iv: [2; BLOCK],
                    size: 15,
                },
                skip: 11,
            },
            Slice {
                parts: vec![part(32)],
                crypt: Crypt {
                    key: key_a,
                    iv: [3; BLOCK],
                    size: 20,
                },
                skip: 3,
            },
        ];
        let chains = Chains::from_slices(&slices).unwrap();
        assert_eq!(chains.ciphers.len(), 2);
        assert_eq!(chains.size, 25 + 4 + 17);
        assert_eq!(chains.chains[0].cipher, 0);
        assert_eq!(chains.chains[1].cipher, 1);
        assert_eq!(chains.chains[2].cipher, 0);
        assert_eq!(chains.chains[1].at, 48);
        assert_eq!(chains.chains[2].at, 64);
        assert_eq!(chains.chain_of(0), 0);
        assert_eq!(chains.chain_of(24), 0);
        assert_eq!(chains.chain_of(25), 1);
        assert_eq!(chains.chain_of(29), 2);

        let mut bad = slices.clone();
        bad[0].skip = 16;
        assert_eq!(
            Chains::from_slices(&bad).err(),
            Some(ChainError::EmptySlice)
        );

        let mut empty = slices.clone();
        empty[1].crypt.size = u64::from(empty[1].skip);
        assert_eq!(
            Chains::from_slices(&empty).err(),
            Some(ChainError::EmptySlice)
        );

        let mut short = slices;
        short[1].crypt.size = 17;
        assert_eq!(
            Chains::from_slices(&short).err(),
            Some(ChainError::ShortCiphertext)
        );
    }
}
