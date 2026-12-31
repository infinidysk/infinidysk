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

    /// A number in its one canonical spelling, so that every reader sees the same one.
    pub(super) fn int(self) -> Option<i64> {
        let digits = self.0.strip_prefix(b"i")?.strip_suffix(b"e")?;
        let digits = std::str::from_utf8(digits).ok()?;
        let unsigned = digits.strip_prefix('-').unwrap_or(digits);
        let canonical = digits == "0" || unsigned.starts_with(|c| matches!(c, '1'..='9'));
        digits.parse().ok().filter(|_| canonical)
    }

    pub(super) fn bytes(self) -> Option<&'a [u8]> {
        string(self.0).map(|(value, _)| value)
    }

    pub(super) fn list(self) -> Option<impl Iterator<Item = Self>> {
        let mut items = Items(self.0.strip_prefix(b"l")?);
        Some(std::iter::from_fn(move || items.next()))
    }

    /// Every key of a dictionary with its value, in the order given.
    pub(super) fn entries(self) -> Option<impl Iterator<Item = (&'a [u8], Self)>> {
        let mut items = Items(self.0.strip_prefix(b"d")?);
        Some(std::iter::from_fn(move || {
            Some((items.next()?.bytes()?, items.next()?))
        }))
    }

    /// The values under `keys`. Other keys are skipped, and keys may come in any order. A
    /// wanted key that appears twice is refused, as another reader could take the other one.
    pub(super) fn fields<const N: usize>(
        self,
        keys: [&str; N],
    ) -> Result<[Option<Self>; N], Error> {
        let entries = self
            .entries()
            .ok_or(Error::Malformed("expected a dictionary"))?;
        let mut found = [None; N];
        for (key, value) in entries {
            let wanted = keys.iter().position(|k| key == k.as_bytes());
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
            (Some(b'i'), _) => int_len(rest).ok_or(BROKEN)?,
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

/// The length of `i<number>e` at the start of `input`. A number of any size or spelling
/// passes, as torrent clients take one in a field they do not read.
fn int_len(input: &[u8]) -> Option<usize> {
    let number = input.strip_prefix(b"i")?;
    let digits = number.strip_prefix(b"-").unwrap_or(number);
    let len = digits.iter().take_while(|b| b.is_ascii_digit()).count();
    let whole = len > 0 && digits.get(len) == Some(&b'e');
    whole.then_some(input.len() - digits.len() + len + 1)
}

/// `<length>:<bytes>` at the start of `input`, with its encoded length.
fn string(input: &[u8]) -> Option<(&[u8], usize)> {
    // No length that fits the input has more digits than `u64::MAX`.
    let colon = input.iter().take(21).position(|&b| b == b':')?;
    let digits = std::str::from_utf8(&input[..colon]).ok()?;
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    let start = colon + 1;
    let end = start.checked_add(digits.parse().ok()?)?;
    Some((input.get(start..end)?, end))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{file, pack, padding};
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
    }

    #[test]
    fn odd_numbers_pass_but_are_never_read() {
        let int = |text: &str| Raw::parse(text.as_bytes()).unwrap().int();
        assert_eq!(int("i-9223372036854775808e"), Some(i64::MIN));
        for odd in ["i-0e", "i01e", "i-01e", "i9223372036854775808e"] {
            assert_eq!(int(odd), None, "{odd}");
        }
        let huge = format!("i{}e", "9".repeat(1_000));
        assert_eq!(int(&huge), None);
        assert_eq!(int("1:a"), None);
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
            "i+1e",
            "i--1e",
            "i1-e",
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
            // A length that overflows once it is added to its own position, and one that
            // is more than `u64::MAX`.
            "18446744073709551615:a",
            "99999999999999999999999:a",
        ] {
            assert!(Raw::parse(input.as_bytes()).is_err(), "{input}");
        }
    }

    #[test]
    fn no_part_of_a_value_is_a_value() {
        let input = pack(7, [file("x/a", 1), padding(3), file("y/a", 3)]);
        assert!(Raw::parse(&input).is_ok());
        for len in 0..input.len() {
            assert!(Raw::parse(&input[..len]).is_err(), "{len}");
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
