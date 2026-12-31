//! The little bencode a service needs to accept a `.torrent` file, and to write one.

use std::fmt::Write;

use sha1::{Digest, Sha1};

/// Deeper nesting is refused, so a hostile file cannot exhaust the stack.
const MAX_DEPTH: usize = 32;

#[derive(Debug)]
pub(super) enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Self>),
    Dict(Vec<Entry<'a>>),
}

#[derive(Debug)]
pub(super) struct Entry<'a> {
    key: &'a [u8],
    value: Value<'a>,
    /// The value exactly as it was encoded. An info hash covers these bytes.
    raw: &'a [u8],
}

impl<'a> Value<'a> {
    /// Reads one whole value. Anything after it is an error.
    pub(super) fn parse(input: &'a [u8]) -> Option<Self> {
        let (value, rest) = parse(input, 0)?;
        rest.is_empty().then_some(value)
    }

    fn entry(&self, key: &str) -> Option<&Entry<'a>> {
        match self {
            Self::Dict(entries) => entries.iter().find(|e| e.key == key.as_bytes()),
            _ => None,
        }
    }

    pub(super) fn get(&self, key: &str) -> Option<&Self> {
        self.entry(key).map(|entry| &entry.value)
    }

    pub(super) fn raw(&self, key: &str) -> Option<&'a [u8]> {
        self.entry(key).map(|entry| entry.raw)
    }

    pub(super) fn text(&self) -> Option<String> {
        match self {
            Self::Bytes(bytes) => String::from_utf8(bytes.to_vec()).ok(),
            _ => None,
        }
    }

    pub(super) fn size(&self) -> Option<u64> {
        match self {
            Self::Int(n) => u64::try_from(*n).ok(),
            _ => None,
        }
    }

    pub(super) fn list(&self) -> Option<&[Self]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }
}

fn parse(input: &[u8], depth: usize) -> Option<(Value<'_>, &[u8])> {
    if depth > MAX_DEPTH {
        return None;
    }
    match input.first()? {
        b'i' => {
            let end = input.iter().position(|&b| b == b'e')?;
            let number = std::str::from_utf8(&input[1..end]).ok()?.parse().ok()?;
            Some((Value::Int(number), &input[end + 1..]))
        }
        b'l' => {
            let (mut items, mut rest) = (Vec::new(), &input[1..]);
            while rest.first()? != &b'e' {
                let (item, after) = parse(rest, depth + 1)?;
                items.push(item);
                rest = after;
            }
            Some((Value::List(items), &rest[1..]))
        }
        b'd' => {
            let (mut entries, mut rest) = (Vec::new(), &input[1..]);
            while rest.first()? != &b'e' {
                let (key, after_key) = string(rest)?;
                let (value, after) = parse(after_key, depth + 1)?;
                let raw = &after_key[..after_key.len() - after.len()];
                entries.push(Entry { key, value, raw });
                rest = after;
            }
            Some((Value::Dict(entries), &rest[1..]))
        }
        _ => string(input).map(|(bytes, rest)| (Value::Bytes(bytes), rest)),
    }
}

fn string(input: &[u8]) -> Option<(&[u8], &[u8])> {
    let colon = input.iter().position(|&b| b == b':')?;
    let len: usize = std::str::from_utf8(&input[..colon]).ok()?.parse().ok()?;
    let body = &input[colon + 1..];
    (len <= body.len()).then(|| body.split_at(len))
}

pub(super) fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(bytes.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(bytes);
}

pub(super) fn write_int(out: &mut Vec<u8>, number: u64) {
    out.extend_from_slice(format!("i{number}e").as_bytes());
}

/// The lowercase hex SHA-1 of `bytes`.
pub(super) fn sha1_hex(bytes: &[u8]) -> String {
    hex(&Sha1::digest(bytes))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, byte| {
        // Writing to a string cannot fail.
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}
