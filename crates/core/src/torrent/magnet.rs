//! Magnet links, and which trackers and names are safe to forward.

use std::borrow::Cow;
use std::fmt;
use std::net::Ipv6Addr;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use super::manifest::turns_text;
use super::{Error, InfoHash, MAX_MAGNET_BYTES, MAX_PATH_BYTES};

/// Most trackers we forward. A service that needs more of them finds none.
const MAX_TRACKERS: usize = 50;
/// Everything outside RFC 3986's unreserved characters.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// What we keep of a magnet link with one v1 info hash.
#[derive(Clone, PartialEq, Eq)]
pub struct Magnet {
    pub hash: InfoHash,
    /// The display name, which nothing vouches for.
    pub name: Option<String>,
    pub trackers: Vec<String>,
    /// Trackers were named, but none of them is safe to forward. The torrent may need
    /// them, so a service that downloads it without them may never finish.
    pub lost_trackers: bool,
}

/// Leaves out the name and trackers, which must not reach a log.
impl fmt::Debug for Magnet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Magnet")
            .field("hash", &self.hash)
            .finish_non_exhaustive()
    }
}

impl Magnet {
    pub fn parse(link: &str) -> Result<Self, Error> {
        let link = link.trim();
        if link.len() > MAX_MAGNET_BYTES {
            return Err(Error::MagnetTooLong);
        }
        let query = strip_prefix(link, "magnet:?").ok_or(Error::NotMagnet)?;

        let mut hash = None;
        let mut v2 = false;
        let mut name = None;
        let mut trackers = Vec::new();
        for (key, value) in query.split('&').filter_map(|part| part.split_once('=')) {
            let key = decode(key).to_ascii_lowercase();
            // `xt.1` and `xt.2` stand for a repeated `xt`.
            let key = match key.split_once('.') {
                Some((key, n)) if n.bytes().all(|b| b.is_ascii_digit()) => key,
                _ => &key,
            };
            match key {
                "xt" => {
                    let urn = decode(value);
                    let v1 = strip_prefix(&urn, "urn:btih:").and_then(|h| h.trim().parse().ok());
                    if let Some(v1) = v1
                        && hash.replace(v1).is_some_and(|other| other != v1)
                    {
                        return Err(Error::SeveralHashes);
                    }
                    v2 |= strip_prefix(&urn, "urn:btmh:").is_some();
                }
                "dn" => name = name.or_else(|| plain_name(&decode(&value.replace('+', " ")))),
                "tr" => trackers.push(decode(value)),
                _ => {}
            }
        }
        let hash = hash.ok_or(if v2 { Error::V2Only } else { Error::NoHash })?;
        let (trackers, lost_trackers) = public_trackers(trackers.iter().map(|url| url.as_bytes()));
        Ok(Self {
            hash,
            name,
            trackers,
            lost_trackers,
        })
    }

    /// Only what may be forwarded. A parsed magnet holds nothing else, but one that was put
    /// together by hand can.
    pub(super) fn public(&self) -> Self {
        let (trackers, lost) = public_trackers(self.trackers.iter().map(String::as_bytes));
        Self {
            hash: self.hash,
            name: self.name.as_deref().and_then(plain_name),
            lost_trackers: lost || (self.lost_trackers && trackers.is_empty()),
            trackers,
        }
    }

    /// The link we store and forward.
    pub fn to_uri(&self) -> String {
        let public = self.public();
        let mut uri = format!("magnet:?xt=urn:btih:{}", self.hash);
        let mut add = |key: &str, value: &str| {
            uri.push_str(key);
            uri.extend(utf8_percent_encode(value, ESCAPED));
        };
        if let Some(name) = &public.name {
            add("&dn=", name);
        }
        for tracker in &public.trackers {
            add("&tr=", tracker);
        }
        uri
    }
}

fn strip_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let (start, rest) = text.split_at_checked(prefix.len())?;
    start.eq_ignore_ascii_case(prefix).then_some(rest)
}

fn decode(text: &str) -> Cow<'_, str> {
    percent_decode_str(text).decode_utf8_lossy()
}

/// A display name, unless it holds a link, link parameters or escapes that could hide
/// them. Losing such a name costs nothing, as the torrent has its own.
pub(super) fn plain_name(name: &str) -> Option<String> {
    let name = name.trim();
    let escaped = matches!(percent_decode_str(name).into(), Cow::<[u8]>::Owned(_));
    let parameters = name
        .split(['&', '?'])
        .skip(1)
        .any(|part| part.contains('='));
    let plain = !name.is_empty()
        && name.len() <= MAX_PATH_BYTES
        && !name.contains("://")
        && !name.contains(|c: char| c.is_control() || turns_text(c))
        && !escaped
        && !parameters;
    plain.then(|| name.to_owned())
}

/// The trackers of `urls` we forward, each once, and whether every one was lost.
pub(super) fn public_trackers<'a>(urls: impl Iterator<Item = &'a [u8]>) -> (Vec<String>, bool) {
    let mut kept = Vec::new();
    let mut lost = false;
    for url in urls.filter(|url| !url.trim_ascii().is_empty()) {
        match std::str::from_utf8(url).ok().and_then(public_tracker) {
            None => lost = true,
            Some(tracker) if kept.contains(&tracker) => {}
            Some(tracker) => kept.push(tracker),
        }
        if kept.len() == MAX_TRACKERS {
            break;
        }
    }
    lost &= kept.is_empty();
    (kept, lost)
}

/// The web addresses of `seeds` that serve the files. Public archives often have no other
/// source. None when one of `trackers` could hold a key, as these could hold it too.
pub(super) fn web_seeds<'a>(
    trackers: &[&[u8]],
    seeds: impl Iterator<Item = &'a [u8]>,
) -> Vec<String> {
    let text = |url: &'a [u8]| std::str::from_utf8(url).ok();
    let public = |url: &&[u8]| std::str::from_utf8(url).is_ok_and(|u| public_tracker(u).is_some());
    if trackers.is_empty() || !trackers.iter().all(public) {
        return Vec::new();
    }
    let seeds = seeds.filter_map(|url| web_seed(text(url)?));
    seeds.take(MAX_TRACKERS).collect()
}

/// A web address without user info, query or fragment.
fn web_seed(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let (authority, path) = rest.split_at(rest.find('/')?);
    let (scheme, authority) = (scheme.to_ascii_lowercase(), authority.to_ascii_lowercase());
    let plain = matches!(scheme.as_str(), "http" | "https")
        && path.len() <= MAX_PATH_BYTES
        && path
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'?' | b'#'));
    let authority = public_authority(&authority).filter(|_| plain)?;
    Some(format!("{scheme}://{authority}{path}"))
}

/// The tracker as we forward it, or `None` if any part of it could be a passkey. What is
/// left is a known scheme, a host, a port and `/announce`, so no user info, query,
/// fragment, escape or other path can pass. A UDP tracker often has no path, as the
/// protocol does not use it.
fn public_tracker(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (scheme, authority) = (scheme.to_ascii_lowercase(), authority.to_ascii_lowercase());
    let plain = matches!(
        (scheme.as_str(), path),
        ("udp" | "http" | "https", "/announce") | ("udp", "" | "/")
    );
    let authority = public_authority(&authority).filter(|_| plain)?;
    Some(format!("{scheme}://{authority}{path}"))
}

/// `authority` if it is a plain host with an optional port. The port is written in plain
/// decimal, as leading zeros could make the link too long to read again.
fn public_authority(authority: &str) -> Option<String> {
    // The last colon starts the port, unless it is inside the brackets of an IPv6 address.
    let colon = authority
        .rfind(':')
        .filter(|&at| !authority[at..].contains(']'));
    let (host, port) = authority.split_at(colon.unwrap_or(authority.len()));
    let plain = match host.strip_prefix('[') {
        Some(v6) => v6.strip_suffix(']')?.parse::<Ipv6Addr>().is_ok(),
        None => host.len() <= 253 && host.split('.').all(is_public_label),
    };
    if !plain {
        return None;
    }
    let Some(port) = port.strip_prefix(':') else {
        return Some(host.to_owned());
    };
    let digits = port.bytes().all(|b| b.is_ascii_digit());
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|&port| digits && port > 0)?;
    Some(format!("{host}:{port}"))
}

/// Whether one part of a host name is a name. Some trackers hand out personal host names,
/// so a long part with digits counts as a key.
fn is_public_label(label: &str) -> bool {
    let key_like = label.len() >= 20 && label.contains(|c: char| c.is_ascii_digit());
    !key_like
        && (1..=63).contains(&label.len())
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::super::Source;
    use super::*;

    const HEX: &str = "0123456789abcdef0123456789abcdef01234567";
    const BASE32: &str = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
    const OTHER: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const SECRET: &str = "5ecre7";

    fn parse(query: &str) -> Result<Magnet, Error> {
        let query = query
            .replace("V1", &format!("urn:btih:{HEX}"))
            .replace("V2", &format!("urn:btmh:1220{}", "ab".repeat(32)))
            .replace("KEY", SECRET);
        Magnet::parse(&format!("magnet:?{query}"))
    }

    #[test]
    fn exactly_one_v1_hash_is_needed() {
        for query in [
            "xt=V1".to_owned(),
            "XT=V1".to_owned(),
            "dn=a&xt.1=V1".to_owned(),
            "xt.1=V2&xt.2=V1".to_owned(),
            "xt=V1&xt=V2".to_owned(),
            format!("xt=URN:BTIH:{}", HEX.to_uppercase()),
            format!("xt=urn:btih:{BASE32}"),
            // The same hash twice, in two spellings.
            format!("xt=V1&xt=urn:btih:{BASE32}"),
            // The other one is not usable.
            "xt=urn:btih:abc&xt=V1".to_owned(),
            "xt=urn:ed2k:0123&xt=V1".to_owned(),
            format!("x%74=urn%3Abtih%3A{HEX}"),
        ] {
            assert_eq!(parse(&query).unwrap().hash.to_string(), HEX, "{query}");
        }
        for (query, error) in [
            (format!("xt=V1&xt=urn:btih:{OTHER}"), Error::SeveralHashes),
            (
                format!("xt.1=V1&XT.2=urn%3abtih%3a{OTHER}"),
                Error::SeveralHashes,
            ),
            ("xt=V2".to_owned(), Error::V2Only),
            ("xt=urn:btih:abc".to_owned(), Error::NoHash),
            (format!("xt={HEX}"), Error::NoHash),
            (format!("xt.a=urn:btih:{HEX}"), Error::NoHash),
            ("dn=a".to_owned(), Error::NoHash),
            (String::new(), Error::NoHash),
        ] {
            assert_eq!(parse(&query), Err(error), "{query}");
        }
    }

    #[test]
    fn only_bounded_magnet_links_are_read() {
        let link = format!("  MAGNET:?xt=urn:btih:{HEX}\n");
        assert!(Magnet::parse(&link).is_ok());
        for link in ["", "magnet:", "https://a.example/a.torrent", HEX, "é"] {
            assert_eq!(Magnet::parse(link), Err(Error::NotMagnet), "{link}");
        }
        let long = format!("magnet:?xt=urn:btih:{HEX}&dn={}", "a".repeat(64_000));
        assert_eq!(Magnet::parse(&long), Err(Error::MagnetTooLong));
    }

    #[test]
    fn only_a_plain_announce_url_is_forwarded() {
        for (url, kept) in [
            (
                "udp://t.example:6969/announce",
                "udp://t.example:6969/announce",
            ),
            ("HTTP://T.Example/announce", "http://t.example/announce"),
            (
                "https://1.2.3.4:443/announce",
                "https://1.2.3.4:443/announce",
            ),
            (
                "udp://[2001:DB8::1]:80/announce",
                "udp://[2001:db8::1]:80/announce",
            ),
            (" udp://t.example/announce ", "udp://t.example/announce"),
            ("udp://t.example:6969", "udp://t.example:6969"),
            ("UDP://T.example:6969/", "udp://t.example:6969/"),
            ("udp://t.example:0080", "udp://t.example:80"),
        ] {
            assert_eq!(public_tracker(url).as_deref(), Some(kept), "{url}");
        }
        for url in [
            "",
            "t.example/announce",
            "ftp://t.example/announce",
            "wss://t.example/announce",
            "udp://",
            "udp://t.example/KEY",
            "udp://t.example//",
            "udp://t.example?KEY",
            "udp://KEY@t.example",
            "http://t.example",
            "http://t.example/",
            "http://t.example/KEY/announce",
            "http://t.example/announce/KEY",
            "http://t.example/announce.php",
            "http://t.example//announce",
            "http://t.example/Announce",
            "http://t.example/%61nnounce",
            "http://t.example/KEY%2fannounce",
            "http://t.example/KEY\\/announce",
            "http://t.example/announce?passkey=KEY",
            "http://t.example/announce?",
            "http://t.example/announce#KEY",
            "http://t.example/announce;KEY",
            "http://t.example?KEY/announce",
            "http://t.example#KEY/announce",
            "http://KEY@t.example/announce",
            "http://user:KEY@t.example/announce",
            "http://KEY%40t.example/announce",
            "http://t.example:KEY/announce",
            "http://t.example:0/announce",
            "http://t.example:70000/announce",
            "http://t.example:+80/announce",
            "http://t.example:/announce",
            "http://:80/announce",
            "http://t..example/announce",
            "http://t.example\n.KEY/announce",
            "http://KEY é.example/announce",
            "http://[::1%25KEY]/announce",
            "http://[::1]KEY/announce",
            "http://[::1/announce",
            "http://0123456789abcdef0123456789abcdef.t.example/announce",
        ] {
            assert_eq!(public_tracker(url), None, "{url}");
        }
    }

    #[test]
    fn no_secret_survives_in_any_disguise() {
        for query in [
            "tr=http://t.example/announce?passkey=KEY",
            "tr=http%3A%2F%2Ft.example%2Fannounce%3Fpasskey%3DKEY",
            "tr=http%3A%2F%2Ft.example%2Fannounce%253Fpasskey%253DKEY",
            "tr=HtTp%3a%2f%2fKEY%40t.example%2fannounce",
            "TR.7=http://t.example/KEY/announce",
            "%74r=http://t.example/KEY/announce",
            "tr=http://t.example/announce#KEY",
            "passkey=KEY",
            "x.pe=KEY.example:80",
            "xs=http://t.example/KEY",
            "as=http://t.example/KEY&ws=http://t.example/KEY",
            "kt=KEY&so=KEY&xl=KEY&KEY&KEY=1",
            "xt.KEY=V1",
            "xt=urn:tree:tiger:KEY",
            "amp;tr=http://t.example/KEY/announce",
            // Hidden in the one free text we keep.
            "dn=a%26tr%3Dhttp%3A%2F%2Ft.example%2Fannounce%3Fpasskey%3DKEY",
            "dn=a%2526passkey%253DKEY",
            "dn=a%26passkey%3DKEY",
            "DN=http://t.example/KEY",
            "dn=a%E2%80%AEb",
        ] {
            let magnet = parse(&format!("{query}&xt=V1")).unwrap();
            assert_eq!(
                magnet.to_uri(),
                format!("magnet:?xt=urn:btih:{HEX}"),
                "{query}"
            );
        }
    }

    #[test]
    fn it_shows_when_every_tracker_was_lost() {
        for (query, lost) in [
            ("", false),
            ("&tr=&tr.1=%20", false),
            ("&tr=http://t.example/KEY/announce", true),
            ("&tr=%FF", true),
            (
                "&tr=http://t.example/KEY/announce&tr=udp://t.example:1",
                false,
            ),
            (
                "&tr=udp://t.example:1&tr=http://t.example/KEY/announce",
                false,
            ),
        ] {
            let magnet = parse(&format!("xt=V1{query}")).unwrap();
            assert_eq!(magnet.lost_trackers, lost, "{query}");
            assert_eq!(magnet.trackers.len(), query.matches("udp").count());
        }
    }

    #[test]
    fn a_link_put_together_by_hand_is_filtered_too() {
        let magnet = Magnet {
            hash: HEX.parse().unwrap(),
            name: Some("a&tr=http://t.example/KEY".into()),
            trackers: vec!["http://t.example/announce?KEY".into(), "x&KEY=1".into()],
            lost_trackers: false,
        };
        let bare = format!("magnet:?xt=urn:btih:{HEX}");
        assert_eq!(magnet.to_uri(), bare);
        assert!(!format!("{magnet:?}").contains("KEY"));
        let lost = Magnet {
            lost_trackers: true,
            ..Magnet::parse(&bare).unwrap()
        };
        assert_eq!(Source::from(magnet).magnet(), &lost);
    }

    #[test]
    fn names_and_trackers_survive_a_round_trip() {
        let magnet = parse(
            "dn=%20Pack+%5BA%26B%5D%20100%25%20%2B%20caf%C3%A9%20&dn=other&xt=V1\
             &tr=udp%3A%2F%2Fa.example%3A1%2Fannounce&tr.1=http://b.example/announce\
             &tr=UDP://A.example:1/announce",
        )
        .unwrap();
        assert_eq!(magnet.name.as_deref(), Some("Pack [A&B] 100% + café"));
        assert_eq!(
            magnet.trackers,
            ["udp://a.example:1/announce", "http://b.example/announce"]
        );
        assert_eq!(
            magnet.to_uri(),
            format!(
                "magnet:?xt=urn:btih:{HEX}&dn=Pack%20%5BA%26B%5D%20100%25%20%2B%20caf%C3%A9\
                 &tr=udp%3A%2F%2Fa.example%3A1%2Fannounce&tr=http%3A%2F%2Fb.example%2Fannounce"
            )
        );
        assert_eq!(Magnet::parse(&magnet.to_uri()), Ok(magnet));
    }

    #[test]
    fn the_longest_link_we_write_can_be_read_again() {
        let label = "a".repeat(63);
        let magnet = Magnet {
            hash: HEX.parse().unwrap(),
            name: Some("é".repeat(MAX_PATH_BYTES / 2)),
            trackers: (0..=MAX_TRACKERS)
                .map(|i| format!("https://{label}.{label}.{label}.t{i}.example:65535/announce"))
                .collect(),
            lost_trackers: false,
        };
        let read = Magnet::parse(&magnet.to_uri()).unwrap();
        assert_eq!(read.name, magnet.name);
        assert_eq!(read.trackers, magnet.trackers[..MAX_TRACKERS]);
    }
}
