//! Torrent identity, shared by the jobs, the debrid client and the stored records.

use std::fmt;
use std::str::FromStr;

/// The v1 info hash of a torrent: SHA-1 of its encoded `info` dictionary. It fixes the
/// bytes of every file in the torrent.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InfoHash(pub [u8; 20]);

/// Text that is not an info hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a v1 info hash")]
pub struct InvalidInfoHash;

/// Lowercase hex, the form stored and compared everywhere.
impl fmt::Display for InfoHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for InfoHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InfoHash({self})")
    }
}

/// Takes 40 hex digits or the 32 base32 characters older magnet links use, in any case.
impl FromStr for InfoHash {
    type Err = InvalidInfoHash;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut hash = [0; 20];
        let (bits, digit): (u32, fn(u8) -> Option<u8>) = match s.len() {
            40 => (4, hex_digit),
            32 => (5, base32_digit),
            _ => return Err(InvalidInfoHash),
        };
        let (mut held, mut acc, mut at) = (0, 0_u32, 0);
        for c in s.bytes() {
            acc = (acc << bits) | u32::from(digit(c).ok_or(InvalidInfoHash)?);
            held += bits;
            if held >= 8 {
                held -= 8;
                hash[at] = (acc >> held).to_le_bytes()[0];
                at += 1;
            }
        }
        Ok(Self(hash))
    }
}

const fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

const fn base32_digit(c: u8) -> Option<u8> {
    match c {
        b'a'..=b'z' => Some(c - b'a'),
        b'A'..=b'Z' => Some(c - b'A'),
        b'2'..=b'7' => Some(c - b'2' + 26),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_and_base32_name_the_same_torrent() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        let hash: InfoHash = hex.parse().unwrap();
        assert_eq!(hash.to_string(), hex);
        assert_eq!(hex.to_uppercase().parse(), Ok(hash));
        // RFC 4648 base32 of the same 20 bytes.
        assert_eq!("AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH".parse(), Ok(hash));
        assert_eq!("aerukz4jvpg66ajdivtytk6n54asgrlh".parse(), Ok(hash));
    }

    #[test]
    fn refuses_other_lengths_and_digits() {
        for text in [
            "",
            "0123",
            // 64 hex digits: a v2 hash.
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "g123456789abcdef0123456789abcdef01234567",
            "1ERUKZ4JVPG66AJDIVTYTK6N54ASGRLH",
            "é123456789abcdef0123456789abcdef0123456",
        ] {
            assert_eq!(text.parse::<InfoHash>(), Err(InvalidInfoHash), "{text}");
        }
    }
}
