//! Bencode, read in place. Nothing is copied, so a small input cannot grow in memory, and
//! nesting is counted instead of recursed into.

use super::Error;

/// Most lists and dictionaries around one value.
const MAX_NESTING: usize = 32;

/// The exact encoding of one value. Only [`Raw::parse`] makes one from input, after it
/// checked everything inside, so reading the parts cannot fail.
#[derive(Clone, Copy)]
pub(super) struct Raw<'a>(&'a [u8]);

impl<'a> Raw<'a> {
    /// The value `input` starts with. Ignores what follows it, as torrent clients do.
    pub(super) fn parse(input: &'a [u8]) -> Result<Self, Error> {
        let len = measure(input)?;
        Ok(Self(&input[..len]))
    }

    pub(super) const fn encoded(self) -> &'a [u8] {
        self.0
    }

    pub(super) fn int(self) -> Option<i64> {
        int(self.0).map(|(value, _)| value)
    }

    pub(super) fn bytes(self) -> Option<&'a [u8]> {
        string(self.0).map(|(value, _)| value)
    }

    pub(super) fn list(self) -> Option<impl Iterator<Item = Self>> {
        let mut items = Items(self.0.strip_prefix(b"l")?);
        Some(std::iter::from_fn(move || items.next()))
    }

    /// The values under `keys`. Other keys are skipped, and keys may come in any order. A
    /// wanted key that appears twice is refused, as another reader could take the other one.
    pub(super) fn fields<const N: usize>(
        self,
        keys: [&str; N],
    ) -> Result<[Option<Self>; N], Error> {
        let mut items = Items(
            self.0
                .strip_prefix(b"d")
                .ok_or(Error::Malformed("expected a dictionary"))?,
        );
        let mut found = [None; N];
        while let (Some(key), Some(value)) = (items.next(), items.next()) {
            let key = key.bytes();
            let wanted = keys.iter().position(|k| key == Some(k.as_bytes()));
            if let Some(i) = wanted
                && found[i].replace(value).is_some()
            {
                return Err(Error::Malformed("a field appears twice"));
            }
        }
        Ok(found)
    }
}

/// The values left in a checked container, up to its closing `e`.
struct Items<'a>(&'a [u8]);

impl<'a> Items<'a> {
    fn next(&mut self) -> Option<Raw<'a>> {
        let len = measure(self.0).ok()?;
        let (value, rest) = self.0.split_at(len);
        self.0 = rest;
        Some(Raw(value))
    }
}

/// What an open container takes next.
#[derive(Clone, Copy)]
enum Next {
    Item,
    Key,
    Value,
}

/// The length of the complete value `input` starts with.
fn measure(input: &[u8]) -> Result<usize, Error> {
    const BROKEN: Error = Error::Malformed("its data is damaged or incomplete");
    let mut open = [Next::Item; MAX_NESTING];
    let mut depth = 0;
    let mut at = 0;
    loop {
        let rest = &input[at..];
        let next = open[..depth].last().copied();
        at += match (rest.first(), next) {
            (Some(b'e'), Some(Next::Item | Next::Key)) => {
                depth -= 1;
                1
            }
            (Some(b'0'..=b'9'), _) => string(rest).ok_or(BROKEN)?.1,
            (_, Some(Next::Key)) => return Err(BROKEN),
            (Some(b'i'), _) => int(rest).ok_or(BROKEN)?.1,
            (Some(kind @ (b'l' | b'd')), _) => {
                *open
                    .get_mut(depth)
                    .ok_or(Error::Malformed("its data is nested too deeply"))? =
                    if *kind == b'd' { Next::Key } else { Next::Item };
                depth += 1;
                at += 1;
                continue;
            }
            _ => return Err(BROKEN),
        };
        // One value ends here. It fills its place in the container around it.
        match open[..depth].last_mut() {
            None => return Ok(at),
            Some(next) => {
                *next = match *next {
                    Next::Item => Next::Item,
                    Next::Key => Next::Value,
                    Next::Value => Next::Key,
                }
            }
        }
    }
}

/// `i<number>e` at the start of `input`, with its encoded length.
fn int(input: &[u8]) -> Option<(i64, usize)> {
    let (digits, len) = number(input.strip_prefix(b"i")?, b'e')?;
    let unsigned = digits.strip_prefix('-').unwrap_or(digits);
    let canonical = digits == "0" || unsigned.starts_with(|c| matches!(c, '1'..='9'));
    let value = digits.parse().ok().filter(|_| canonical)?;
    Some((value, len + 1))
}

/// `<length>:<bytes>` at the start of `input`, with its encoded length.
fn string(input: &[u8]) -> Option<(&[u8], usize)> {
    let (digits, start) = number(input, b':')?;
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    let end = start.checked_add(digits.parse().ok()?)?;
    Some((input.get(start..end)?, end))
}

/// The text before `end`, and the length of both. No number we accept is longer than the
/// 20 characters of `i64::MIN`.
fn number(input: &[u8], end: u8) -> Option<(&str, usize)> {
    let len = input.iter().take(21).position(|&b| b == end)?;
    let digits = std::str::from_utf8(&input[..len]).ok()?;
    Some((digits, len + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_ends_exactly_where_its_encoding_does() {
        for value in [
            "i0e",
            "i-42e",
            "0:",
            "4:spam",
            "le",
            "de",
            "d1:ai1e1:bl1:cdeee",
        ] {
            let input = format!("{value}trailing");
            let raw = Raw::parse(input.as_bytes()).unwrap();
            assert_eq!(raw.encoded(), value.as_bytes());
        }
        assert_eq!(
            Raw::parse(b"i-9223372036854775808e").unwrap().int(),
            Some(i64::MIN)
        );
    }

    #[test]
    fn refuses_broken_grammar_and_numbers() {
        for input in [
            "",
            "e",
            "x",
            "i",
            "ie",
            "i-e",
            "i-0e",
            "i01e",
            "i+1e",
            "i1",
            "i1.5e",
            "1",
            "1:",
            "01:a",
            "-1:a",
            "+1:a",
            "5:spam",
            "l",
            "li1e",
            "d",
            "d1:a",
            "d1:ae",
            "di1ei2ee",
            "d1:ai1e1:be",
            "dlei1ee",
            // One more than `i64::MAX`, more than `u64::MAX`, and a length that overflows
            // once it is added to its own position.
            "i9223372036854775808e",
            "i99999999999999999999999e",
            "18446744073709551615:a",
            "99999999999999999999999:a",
        ] {
            assert!(Raw::parse(input.as_bytes()).is_err(), "{input}");
        }
    }

    #[test]
    fn nesting_is_bounded_without_recursion() {
        let nested = |n: usize| [vec![b'l'; n], vec![b'e'; n]].concat();
        assert!(Raw::parse(&nested(MAX_NESTING)).is_ok());
        let deep = Error::Malformed("its data is nested too deeply");
        assert_eq!(Raw::parse(&nested(MAX_NESTING + 1)).err(), Some(deep));
        assert_eq!(Raw::parse(&vec![b'l'; 10_000_000]).err(), Some(deep));
        assert_eq!(Raw::parse(&b"d1:a".repeat(1_000_000)).err(), Some(deep));
    }

    #[test]
    fn fields_come_in_any_order_but_only_once() {
        let dict = |text: &'static str| Raw::parse(text.as_bytes()).unwrap();
        let [a, b, c] = dict("d1:bi2e1:xle1:ai1ee").fields(["a", "b", "c"]).unwrap();
        assert_eq!(a.and_then(Raw::int), Some(1));
        assert_eq!(b.and_then(Raw::int), Some(2));
        assert!(c.is_none());
        assert!(dict("d1:ai1e1:ai2ee").fields(["a"]).is_err());
        assert!(dict("d1:xi1e1:xi2ee").fields(["a"]).is_ok());
        assert!(dict("le").fields(["a"]).is_err());
    }
}
