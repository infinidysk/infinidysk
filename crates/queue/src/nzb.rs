//! NZB parsing that accepts whatever SABnzbd accepts.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Read;
use std::num::NonZeroU32;
use std::sync::LazyLock;

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use regex::Regex;

/// Largest NZB we accept, raw or decompressed: 256 MB.
pub const MAX_NZB: u64 = 256_000_000;
/// Request body limit for uploads carrying one NZB, with room for multipart framing.
pub const MAX_UPLOAD: usize = 257_000_000;
/// Segments of this size or larger are dropped, like SABnzbd does.
const MAX_SEGMENT: u32 = 1 << 23;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("NZB is not valid XML: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("NZB contains no file with a valid segment")]
    Empty,
    #[error("NZB is larger than 256 MB")]
    TooLarge,
    #[error("NZB could not be decompressed: {0}")]
    Decompress(#[from] std::io::Error),
}

#[derive(Debug, Default)]
pub struct Nzb {
    /// `<head><meta type="…">` pairs in document order; a type can repeat.
    pub meta: Vec<(String, String)>,
    pub files: Vec<File>,
}

#[derive(Debug, Clone)]
pub struct File {
    pub subject: String,
    /// Posting time in Unix seconds, when the NZB carries a valid one.
    pub date: Option<i64>,
    /// Segments in part-number order; gaps are allowed.
    pub segments: Vec<Segment>,
    /// The listing skips part numbers. Its bytes may still cover the file.
    pub gap: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// Message-id without angle brackets.
    pub id: String,
    pub bytes: u32,
    /// Original NZB part number; repair checks it against decoded yEnc evidence.
    pub number: i64,
    /// Another valid entry names a different message ID for this number.
    pub disputed: bool,
}

impl Nzb {
    /// Values of every `<meta>` with this type.
    pub fn meta<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a str> {
        self.meta
            .iter()
            .filter(move |(k, _)| k == kind)
            .map(|(_, v)| v.as_str())
    }

    /// Hex SHA-256 over the message-ids, deduplicated and sorted, each length-prefixed so
    /// no two id sets hash the same input. Names and grouping do not count.
    pub fn content_hash(&self) -> String {
        use sha2::Digest as _;
        let ids: std::collections::BTreeSet<&str> = self
            .files
            .iter()
            .flat_map(|f| &f.segments)
            .map(|s| s.id.as_str())
            .collect();
        let mut hash = sha2::Sha256::new();
        for id in ids {
            hash.update((id.len() as u64).to_le_bytes());
            hash.update(id);
        }
        hash.finalize()
            .iter()
            .fold(String::with_capacity(64), |mut s, b| {
                use std::fmt::Write as _;
                let _ = write!(s, "{b:02x}");
                s
            })
    }
}

impl Segment {
    /// Only numbers from a consistently positive, representable listing are usable.
    pub(crate) fn part(&self, numbered: bool) -> Option<NonZeroU32> {
        if !numbered || self.disputed || self.id.is_empty() {
            return None;
        }
        NonZeroU32::new(u32::try_from(self.number).ok()?)
    }
}

impl File {
    /// A repeated message ID can yield different copies at different offsets.
    /// No occurrence proves which of its NZB numbers belongs to the selected bytes.
    pub(crate) fn numbers(&self) -> Vec<Option<NonZeroU32>> {
        let mut numbers = vec![None; self.segments.len()];
        if self.numbered() {
            let mut seen = std::collections::HashMap::with_capacity(self.segments.len());
            for (i, entry) in self.segments.iter().enumerate() {
                if let Some(previous) = seen.insert(entry.id.as_str(), i) {
                    numbers[previous] = None;
                } else {
                    numbers[i] = entry.part(true);
                }
            }
        }
        numbers
    }

    pub(crate) fn numbered(&self) -> bool {
        self.segments
            .iter()
            .all(|s| (1..=i64::from(u32::MAX)).contains(&s.number))
    }

    pub fn bytes(&self) -> u64 {
        self.segments.iter().map(|s| u64::from(s.bytes)).sum()
    }

    /// The filename named in the subject, or the whole subject.
    pub fn name(&self) -> &str {
        subject_name(&self.subject)
    }
}

/// Undoes gzip or bzip2 compression (detected by magic, like SABnzbd), capped at
/// [`MAX_NZB`].
pub fn decompress(raw: &[u8]) -> Result<Cow<'_, [u8]>, Error> {
    decompress_limited(raw, MAX_NZB)
}

/// Like [`decompress`], capped at `limit` bytes (at most [`MAX_NZB`]).
pub fn decompress_limited(raw: &[u8], limit: u64) -> Result<Cow<'_, [u8]>, Error> {
    let limit = limit.min(MAX_NZB);
    match raw {
        [0x1f, 0x8b, ..] => inflate(flate2::read::MultiGzDecoder::new(raw), limit),
        [b'B', b'Z', b'h', b'1'..=b'9', ..] => {
            inflate(bzip2::read::MultiBzDecoder::new(raw), limit)
        }
        _ if raw.len() as u64 > limit => Err(Error::TooLarge),
        _ => Ok(Cow::Borrowed(raw)),
    }
}

fn inflate(decoder: impl Read, limit: u64) -> Result<Cow<'static, [u8]>, Error> {
    let mut out = Vec::new();
    decoder
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)?;
    if out.len() as u64 > limit {
        return Err(Error::TooLarge);
    }
    Ok(Cow::Owned(out))
}

/// The document as text, in the encoding its byte order mark or XML declaration names, as
/// SABnzbd's XML parser reads it. This never fails: what cannot be read that way is read as
/// UTF-8 when valid, else as Latin-1.
fn text(xml: &[u8]) -> Cow<'_, str> {
    // A UTF-16 byte order mark, or a zero byte in the first two, outranks the declaration.
    // As in Expat, a document opens with an ASCII character (`<` or whitespace), so a
    // leading zero byte means UTF-16BE and a zero second byte means UTF-16LE. A UTF-8 byte
    // order mark does not: Python still reads the document as its declaration says.
    let (encoding, body) = match Encoding::for_bom(xml) {
        Some((encoding, bom)) if encoding == UTF_8 => (None, &xml[bom..]),
        Some((encoding, bom)) => (Some(encoding), &xml[bom..]),
        None => match xml {
            [0, _, ..] => (Some(UTF_16BE), xml),
            [_, 0, ..] => (Some(UTF_16LE), xml),
            _ => (None, xml),
        },
    };
    match encoding {
        Some(encoding) => decode(encoding, body),
        None => declared(body),
    }
    .unwrap_or_else(|| std::str::from_utf8(body).map_or_else(|_| latin1(body), Cow::Borrowed))
}

/// The document read as its XML declaration says. Only a declaration that opens the
/// document counts.
fn declared(xml: &[u8]) -> Option<Cow<'_, str>> {
    let head = xml.trim_ascii_start();
    if !head.starts_with(b"<?xml") {
        return None;
    }
    let end = head.windows(2).position(|w| w == b"?>")?;
    let head = std::str::from_utf8(&head[..end + 2]).ok()?;
    let Ok(Event::Decl(declaration)) = Reader::from_str(head).read_event() else {
        return None;
    };
    let label = declaration.encoding()?.ok()?;
    let (encoding, c1) = label_encoding(&label)?;
    if c1 {
        decode_c1(encoding, xml)
    } else {
        decode(encoding, xml)
    }
}

/// The encoding a declared `label` names in SABnzbd's parser, and whether bytes
/// `0x80..=0x9F` are C1 controls in it. `None` when the label promises nothing about
/// bytes above `0x7F`.
///
/// Python's expat reads a declared label through Python's codec registry, which ignores
/// case and punctuation (`latin-1`, `Latin_1` and `latin1` are one name) and reads each
/// name as itself. `encoding_rs` follows WHATWG instead, which knows fewer spellings and
/// reads ISO 8859-1, -9 and -11 as the Windows code page that adds printable characters
/// in `0x80..=0x9F`. So labels Python knows resolve through Python's alias table; the
/// rest (which SABnzbd rejects) keep the WHATWG reading.
fn label_encoding(label: &str) -> Option<(&'static Encoding, bool)> {
    let key: String = label
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if PYTHON_ASCII.contains(&key.as_str()) {
        return None;
    }
    let (encoding, c1) = PYTHON_CODECS
        .iter()
        .find(|(keys, ..)| keys.contains(&key.as_str()))
        .map_or_else(
            || (Encoding::for_label(label.as_bytes()), false),
            |&(_, whatwg, c1)| (Encoding::for_label(whatwg.as_bytes()), c1),
        );
    // A declaration readable as ASCII that names UTF-16 is wrong.
    Some((encoding.filter(|e| e.is_ascii_compatible())?, c1))
}

/// Python's names for ASCII (`encodings.aliases`, case and punctuation removed). Python
/// rejects bytes above `0x7F` in them.
#[rustfmt::skip] // Generated from Python; kept compact.
const PYTHON_ASCII: &[&str] = &[
    "646", "ansix341968", "ansix341986", "ascii", "cp367", "csascii", "ibm367", "iso646irv1991",
    "iso646us", "isoir6", "us", "usascii",
];

/// Python's names (`encodings.aliases` and codec names, case and punctuation removed) for
/// the single-byte codecs `encoding_rs` implements, each with the WHATWG label that
/// decodes the same bytes the same way, and whether `0x80..=0x9F` are C1 controls on top
/// of that label. Generated with Python 3.14 and checked byte for byte against
/// `xml.etree.ElementTree`.
#[rustfmt::skip] // Generated: one line per Python codec.
const PYTHON_CODECS: &[(&[&str], &str, bool)] = &[
    (&["866", "cp866", "csibm866", "ibm866"], "ibm866", false),
    (&["csisolatin6", "iso885910", "iso8859101992", "isoir157", "l6", "latin6"], "iso-8859-10", false),
    (&["iso885913", "l7", "latin7"], "iso-8859-13", false),
    (&["iso885914", "iso8859141998", "isoceltic", "isoir199", "l8", "latin8"], "iso-8859-14", false),
    (&["iso885915", "l9", "latin9"], "iso-8859-15", false),
    (&["iso885916", "iso8859162001", "isoir226", "l10", "latin10"], "iso-8859-16", false),
    (&["csisolatin2", "iso88592", "iso885921987", "isoir101", "l2", "latin2"], "iso-8859-2", false),
    (&["csisolatin3", "iso88593", "iso885931988", "isoir109", "l3", "latin3"], "iso-8859-3", false),
    (&["csisolatin4", "iso88594", "iso885941988", "isoir110", "l4", "latin4"], "iso-8859-4", false),
    (&["csisolatincyrillic", "cyrillic", "iso88595", "iso885951988", "isoir144"], "iso-8859-5", false),
    (&["arabic", "asmo708", "csisolatinarabic", "ecma114", "iso88596", "iso885961987", "isoir127"], "iso-8859-6", false),
    (&["csisolatingreek", "ecma118", "elot928", "greek", "greek8", "iso88597", "iso885971987", "isoir126"], "iso-8859-7", false),
    (&["csisolatinhebrew", "hebrew", "iso88598", "iso885981988", "iso88598e", "iso88598i", "isoir138"], "iso-8859-8", false),
    (&["cskoi8r", "koi8r"], "koi8-r", false),
    (&["koi8u"], "koi8-u", false),
    (&["macintosh", "macroman"], "macintosh", false),
    (&["1250", "cp1250", "windows1250"], "windows-1250", false),
    (&["1251", "cp1251", "windows1251"], "windows-1251", false),
    (&["1252", "cp1252", "windows1252"], "windows-1252", false),
    (&["8859", "cp819", "csisolatin1", "ibm819", "iso8859", "iso88591", "iso885911987", "isoir100", "l1", "latin", "latin1"], "windows-1252", true),
    (&["1253", "cp1253", "windows1253"], "windows-1253", false),
    (&["1254", "cp1254", "windows1254"], "windows-1254", false),
    (&["csisolatin5", "iso88599", "iso885991989", "isoir148", "l5", "latin5"], "windows-1254", true),
    (&["1255", "cp1255", "windows1255"], "windows-1255", false),
    (&["1256", "cp1256", "windows1256"], "windows-1256", false),
    (&["1257", "cp1257", "windows1257"], "windows-1257", false),
    (&["1258", "cp1258", "windows1258"], "windows-1258", false),
    (&["874", "cp874", "ms874", "windows874"], "windows-874", false),
    (&["iso885911", "iso8859112001", "isoir166", "thai", "tis620", "tis6200", "tis62025290", "tis62025291"], "windows-874", true),
    (&["maccyrillic"], "x-mac-cyrillic", false),
];

/// [`decode`] with `0x80..=0x9F` as C1 controls: the ISO 8859 part a Windows code page
/// extends. `encoding` is single-byte, so the runs between those bytes decode alone.
fn decode_c1<'a>(encoding: &'static Encoding, bytes: &'a [u8]) -> Option<Cow<'a, str>> {
    let is_c1 = |b: &u8| (0x80..=0x9F).contains(b);
    if !bytes.iter().any(is_c1) {
        return decode(encoding, bytes);
    }
    let mut out = String::with_capacity(bytes.len());
    for run in bytes.split_inclusive(is_c1) {
        match run.split_last() {
            Some((&c1, text)) if is_c1(&c1) => {
                out.push_str(&decode(encoding, text)?);
                out.push(char::from(c1));
            }
            _ => out.push_str(&decode(encoding, run)?),
        }
    }
    Some(Cow::Owned(out))
}

/// `None` when `bytes` are not valid in `encoding`.
fn decode<'a>(encoding: &'static Encoding, bytes: &'a [u8]) -> Option<Cow<'a, str>> {
    encoding.decode_without_bom_handling_and_without_replacement(bytes)
}

fn latin1(bytes: &[u8]) -> Cow<'_, str> {
    Cow::Owned(bytes.iter().map(|&b| char::from(b)).collect())
}

/// Parses NZB XML.
///
/// Like SABnzbd: namespaces are ignored, segments with a missing or bad `number` or `bytes`
/// (or `bytes` outside `1..8 MiB`) are dropped, a repeated part number keeps the first
/// segment, files without segments are dropped, and only an NZB with no files left fails.
/// UTF-16 and a declared encoding are honoured, and undecodable input is read as Latin-1.
pub fn parse(xml: &[u8]) -> Result<Nzb, Error> {
    let xml = text(xml);
    let mut reader = Reader::from_str(&xml);
    let mut nzb = Nzb::default();
    let mut file: Option<(File, BTreeMap<i64, Segment>)> = None;
    // Raw (still escaped) text of the open `<segment>` or `<meta>`.
    let mut text: Option<String> = None;
    let mut segment: Option<(Option<i64>, Option<u32>)> = None;
    let mut meta: Option<String> = None;
    loop {
        match reader.read_event()? {
            Event::Start(e) => match e.local_name().as_ref() {
                "file" => file = Some((file_start(&e)?, BTreeMap::new())),
                "segment" => {
                    let number = attr(&e, "number")?.and_then(|v| v.trim().parse().ok());
                    let bytes = attr(&e, "bytes")?
                        .and_then(|v| v.trim().parse::<u32>().ok())
                        .filter(|b| (1..MAX_SEGMENT).contains(b));
                    segment = Some((number, bytes));
                    text = Some(String::new());
                }
                "meta" => {
                    meta = attr(&e, "type")?.map(Cow::into_owned);
                    text = Some(String::new());
                }
                _ => {}
            },
            Event::Text(t) => {
                if let Some(s) = &mut text {
                    s.push_str(&t.xml10_content());
                }
            }
            Event::CData(t) => {
                if let Some(s) = &mut text {
                    s.push_str(&quick_xml::escape::escape(t.xml10_content()));
                }
            }
            Event::GeneralRef(r) => {
                if let Some(s) = &mut text {
                    s.push('&');
                    s.push_str(&r.xml10_content());
                    s.push(';');
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                "segment" => {
                    let id = unescape(text.take().unwrap_or_default());
                    let id = id
                        .trim()
                        .trim_start_matches('<')
                        .trim_end_matches('>')
                        .trim();
                    if let (Some((Some(number), Some(bytes))), Some((_, segments))) =
                        (segment.take(), &mut file)
                        && !id.is_empty()
                    {
                        segments
                            .entry(number)
                            .and_modify(|first| first.disputed |= first.id != id)
                            .or_insert_with(|| Segment {
                                id: id.to_owned(),
                                bytes,
                                number,
                                disputed: false,
                            });
                    }
                }
                "meta" => {
                    if let (Some(kind), Some(value)) = (meta.take(), text.take())
                        && !value.is_empty()
                    {
                        nzb.meta.push((kind, unescape(value)));
                    }
                }
                "file" => {
                    if let Some((mut f, segments)) = file.take()
                        && let (Some(&first), Some(&last)) =
                            (segments.keys().next(), segments.keys().next_back())
                    {
                        f.gap = first > 1
                            || last.checked_sub(first).is_none_or(|span| {
                                span >= i64::try_from(segments.len()).unwrap_or(i64::MAX)
                            });
                        f.segments = segments.into_values().collect();
                        nzb.files.push(f);
                    }
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    if nzb.files.is_empty() {
        return Err(Error::Empty);
    }
    Ok(nzb)
}

fn file_start(e: &BytesStart) -> Result<File, Error> {
    let subject = attr(e, "subject")?
        .filter(|s| !s.is_empty())
        .map_or_else(|| "unknown".to_owned(), Cow::into_owned);
    let date = attr(e, "date")?.and_then(|d| d.trim().parse().ok());
    Ok(File {
        subject,
        date,
        segments: Vec::new(),
        gap: false,
    })
}

fn attr<'a>(e: &'a BytesStart, name: &str) -> Result<Option<Cow<'a, str>>, Error> {
    for a in e.attributes() {
        let a = a.map_err(quick_xml::Error::from)?;
        if a.key.local_name().as_ref() == name {
            return Ok(Some(
                a.normalized_value(quick_xml::XmlVersion::Implicit1_0)?,
            ));
        }
    }
    Ok(None)
}

/// Resolves entity references; unknown ones are kept verbatim.
fn unescape(raw: String) -> String {
    match quick_xml::escape::unescape(&raw) {
        Ok(Cow::Owned(s)) => s,
        Ok(Cow::Borrowed(_)) | Err(_) => raw,
    }
}

/// SABnzbd's subject-to-filename rules: the last non-empty quoted string, else the last
/// filename-like token, else the whole subject.
fn subject_name(subject: &str) -> &str {
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""([^"]*)""#).expect("valid regex literal"));
    static BASIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b([\w\-+()' .,]+(?:\[[\w\-/+()' .,]*][\w\-+()' .,]*)*\.[A-Za-z0-9]{2,4})\b")
            .expect("valid regex literal")
    });
    let last = |re: &Regex, trim: &[char]| {
        re.captures_iter(subject)
            .filter_map(|c| c.get(1).map(|m| m.as_str().trim_matches(trim)))
            .filter(|n| !n.is_empty())
            .last()
    };
    last(&QUOTED, &[' ', '"'])
        .or_else(|| last(&BASIC, &[' ']))
        .unwrap_or(subject)
        .trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_names() {
        assert_eq!(
            subject_name(r#"[1/9] - "a.part01.rar" yEnc (1/50)"#),
            "a.part01.rar"
        );
        assert_eq!(subject_name("a.b.mkv yEnc (1/50)"), "a.b.mkv");
        assert_eq!(subject_name("0123abcdef"), "0123abcdef");
    }

    #[test]
    fn every_python_codec_has_a_single_byte_whatwg_encoding() {
        for (keys, whatwg, _) in PYTHON_CODECS {
            let encoding = Encoding::for_label(whatwg.as_bytes());
            assert!(encoding.is_some_and(Encoding::is_single_byte), "{whatwg}");
            for key in *keys {
                assert!(!PYTHON_ASCII.contains(key), "{key}");
            }
        }
    }

    #[test]
    fn content_hash_ignores_order_and_repeats_but_not_boundaries() {
        let nzb = |files: &[&[&str]]| Nzb {
            meta: Vec::new(),
            files: files
                .iter()
                .map(|ids| File {
                    subject: "s".into(),
                    date: None,
                    gap: false,
                    segments: ids
                        .iter()
                        .enumerate()
                        .map(|(i, id)| Segment {
                            id: (*id).into(),
                            bytes: 1,
                            number: i64::try_from(i + 1).expect("small test NZB"),
                            disputed: false,
                        })
                        .collect(),
                })
                .collect(),
        };
        let hash = nzb(&[&["a@b", "c@d"]]).content_hash();
        assert_eq!(nzb(&[&["c@d"], &["a@b", "c@d"]]).content_hash(), hash);
        assert_ne!(nzb(&[&["a@bc@d"]]).content_hash(), hash);
        assert_ne!(nzb(&[&["A@b", "c@d"]]).content_hash(), hash);
    }

    #[test]
    fn decompress_limited_enforces_custom_cap_for_raw_gzip_and_bzip2() {
        use std::io::Write as _;

        let payload = vec![b'x'; 256];
        assert!(matches!(
            decompress_limited(&payload, 100),
            Err(Error::TooLarge)
        ));
        assert_eq!(decompress_limited(&payload, 256).unwrap().as_ref(), payload);

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&payload).unwrap();
        let gz = gz.finish().unwrap();
        assert!(matches!(decompress_limited(&gz, 100), Err(Error::TooLarge)));
        assert_eq!(decompress_limited(&gz, 256).unwrap().as_ref(), payload);

        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        bz.write_all(&payload).unwrap();
        let bz = bz.finish().unwrap();
        assert!(matches!(decompress_limited(&bz, 100), Err(Error::TooLarge)));
        assert_eq!(decompress_limited(&bz, 256).unwrap().as_ref(), payload);
    }
}
