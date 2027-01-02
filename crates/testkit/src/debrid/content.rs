//! Generated torrents. A pack is a layout plus an info hash, and every byte of every file
//! follows from the info hash, the file's index and the offset. A 20 GB file costs no
//! memory, and whoever has the `.torrent` file can check any range.

use std::ops::Range;
use std::sync::{Arc, OnceLock};

use url::form_urlencoded;

use super::bencode::{Value, sha1_hex, write_bytes, write_int};
use crate::corpus::{STEP, mix};

/// A torrent with made-up content. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Pack(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    hash: String,
    name: String,
    folder: bool,
    private: bool,
    files: Vec<PackFile>,
    torrent: Vec<u8>,
}

/// One file of a [`Pack`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackFile {
    /// Position in the torrent, from 0. Padding files count.
    pub index: u32,
    /// Folders and name below the torrent's top folder. For a torrent of one file without
    /// a folder, the torrent's name.
    pub path: Vec<String>,
    pub size: u64,
    /// A BEP 47 padding file: zeros that only align the next file to a piece.
    pub padding: bool,
}

impl PackFile {
    /// The path with `/` between its parts.
    #[must_use]
    pub fn joined(&self) -> String {
        self.path.join("/")
    }
}

impl Pack {
    /// A pack named `name` with nothing in it yet.
    #[must_use]
    pub fn builder(name: &str) -> PackBuilder {
        PackBuilder {
            name: name.to_owned(),
            folder: true,
            seed: 1025,
            files: Vec::new(),
            trackers: Vec::new(),
            private: false,
            pad: false,
        }
    }

    /// One file without a folder, as a torrent of a single file is.
    #[must_use]
    pub fn single(name: &str, size: u64) -> Self {
        let mut builder = Self::builder(name).file(name, size);
        builder.folder = false;
        builder.build()
    }

    /// A pack that makes careless matching fail: `episodes` videos of `size` bytes each in
    /// one folder, two subtitles per episode whose names and sizes repeat in every episode's
    /// folder, a text file, and padding between them.
    #[must_use]
    pub fn season(name: &str, episodes: u32, size: u64) -> Self {
        let mut builder = Self::builder(name).padded();
        for episode in 1..=episodes {
            builder = builder.file(&format!("Season 01/episode-{episode:02}.mkv"), size);
        }
        for episode in 1..=episodes {
            for language in ["2_English", "3_English"] {
                let path = format!("Season 01/Subs/episode-{episode:02}/{language}.srt");
                builder = builder.file(&path, 40_000);
            }
        }
        builder.file("readme.txt", 1_200).build()
    }

    /// The pack a `.torrent` file describes, for a torrent made elsewhere. `None` when the
    /// file is no torrent, or has only the version 2 layout.
    #[must_use]
    pub fn from_torrent(torrent: &[u8]) -> Option<Self> {
        let root = Value::parse(torrent)?;
        let info = root.get("info")?;
        let name = info.get("name")?.text()?;
        info.get("pieces")?;
        let file = |index: usize, path: Vec<String>, entry: &Value<'_>| {
            Some(PackFile {
                index: u32::try_from(index).ok()?,
                path,
                size: entry.get("length")?.size()?,
                padding: entry
                    .get("attr")
                    .and_then(Value::text)
                    .is_some_and(|attr| attr.contains('p')),
            })
        };
        let folder = info.get("files");
        let files = match folder {
            None => vec![file(0, vec![name.clone()], info)?],
            Some(list) => list
                .list()?
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let path = entry.get("path")?.list()?;
                    file(
                        index,
                        path.iter().map(Value::text).collect::<Option<_>>()?,
                        entry,
                    )
                })
                .collect::<Option<_>>()?,
        };
        Some(Self(Arc::new(Inner {
            hash: sha1_hex(root.raw("info")?),
            folder: folder.is_some(),
            private: info.get("private").and_then(Value::size) == Some(1),
            name,
            files,
            torrent: torrent.to_vec(),
        })))
    }

    /// The version 1 info hash, in lowercase hex.
    #[must_use]
    pub fn hash(&self) -> &str {
        &self.0.hash
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// Whether the files lie in a top folder named like the pack.
    #[must_use]
    pub fn has_folder(&self) -> bool {
        self.0.folder
    }

    #[must_use]
    pub fn is_private(&self) -> bool {
        self.0.private
    }

    /// Every file in torrent order, padding included.
    #[must_use]
    pub fn files(&self) -> &[PackFile] {
        &self.0.files
    }

    /// The files a user sees, without padding.
    pub fn visible(&self) -> impl Iterator<Item = &PackFile> {
        self.0.files.iter().filter(|file| !file.padding)
    }

    /// The bytes of the files a user sees.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.visible().map(|file| file.size).sum()
    }

    /// The `.torrent` file.
    #[must_use]
    pub fn torrent(&self) -> &[u8] {
        &self.0.torrent
    }

    /// A magnet link with the info hash and the name.
    #[must_use]
    pub fn magnet(&self) -> String {
        let name: String = form_urlencoded::byte_serialize(self.name().as_bytes()).collect();
        format!("magnet:?xt=urn:btih:{}&dn={name}", self.hash())
    }

    /// The true bytes of `range` of the file at `index`.
    ///
    /// # Panics
    /// If the pack has no such file or the range ends after it.
    #[must_use]
    pub fn bytes(&self, index: u32, range: Range<u64>) -> Vec<u8> {
        let file = &self.files()[index as usize];
        assert!(range.end <= file.size, "the range ends after the file");
        let len = usize::try_from(range.end - range.start).expect("a range that fits in memory");
        let mut bytes = vec![0; len];
        Content::of(self, index).fill(range.start, &mut bytes);
        bytes
    }

    /// Whether `bytes` are what the file at `index` holds at `offset`.
    #[must_use]
    pub fn matches(&self, index: u32, offset: u64, bytes: &[u8]) -> bool {
        let end = offset + bytes.len() as u64;
        end <= self.files()[index as usize].size && self.bytes(index, offset..end) == bytes
    }
}

/// Collects the files of a [`Pack`].
#[derive(Clone, Debug)]
pub struct PackBuilder {
    name: String,
    folder: bool,
    seed: u64,
    files: Vec<(Vec<String>, u64)>,
    trackers: Vec<String>,
    private: bool,
    pad: bool,
}

impl PackBuilder {
    /// Changes the content and the info hash of a pack with the same layout.
    #[must_use]
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Adds a file. `path` uses `/` between folders and leaves out the top folder.
    #[must_use]
    pub fn file(mut self, path: &str, size: u64) -> Self {
        self.files
            .push((path.split('/').map(str::to_owned).collect(), size));
        self
    }

    /// Adds a tracker to the `.torrent` file. The info hash stays the same.
    #[must_use]
    pub fn tracker(mut self, url: &str) -> Self {
        self.trackers.push(url.to_owned());
        self
    }

    /// Marks the torrent private.
    #[must_use]
    pub fn private(mut self) -> Self {
        self.private = true;
        self
    }

    /// Puts a padding file after each file that does not end on a piece.
    #[must_use]
    pub fn padded(mut self) -> Self {
        self.pad = true;
        self
    }

    /// # Panics
    /// If the pack has no files.
    #[must_use]
    pub fn build(self) -> Pack {
        let last = self.files.len().checked_sub(1).expect("a pack with files");
        let total: u64 = self.files.iter().map(|(_, size)| size).sum();
        let piece = piece_length(total);
        let mut files = Vec::new();
        let mut add = |path: Vec<String>, size: u64, padding: bool| {
            files.push(PackFile {
                index: u32::try_from(files.len()).expect("fewer than 2^32 files"),
                path,
                size,
                padding,
            });
        };
        for (position, (path, size)) in self.files.iter().enumerate() {
            add(path.clone(), *size, false);
            let short = size.next_multiple_of(piece) - size;
            if self.pad && short > 0 && position < last {
                add(vec![".pad".to_owned(), short.to_string()], short, true);
            }
        }

        let info = self.info(&files, piece);
        let mut torrent = b"d".to_vec();
        if let Some(first) = self.trackers.first() {
            write_bytes(&mut torrent, b"announce");
            write_bytes(&mut torrent, first.as_bytes());
            write_bytes(&mut torrent, b"announce-list");
            torrent.push(b'l');
            for tracker in &self.trackers {
                torrent.push(b'l');
                write_bytes(&mut torrent, tracker.as_bytes());
                torrent.push(b'e');
            }
            torrent.push(b'e');
        }
        write_bytes(&mut torrent, b"info");
        torrent.extend_from_slice(&info);
        torrent.push(b'e');

        Pack(Arc::new(Inner {
            hash: sha1_hex(&info),
            name: self.name,
            folder: self.folder,
            private: self.private,
            files,
            torrent,
        }))
    }

    /// The `info` dictionary, with its keys in the order bencode wants.
    // ponytail: the piece hashes are made up from the seed, because hashing 20 GB for each
    // test is too slow. Compute them if something ever checks pieces.
    fn info(&self, files: &[PackFile], piece: u64) -> Vec<u8> {
        let mut info = b"d".to_vec();
        if self.folder {
            write_bytes(&mut info, b"files");
            info.push(b'l');
            for file in files {
                info.push(b'd');
                if file.padding {
                    write_bytes(&mut info, b"attr");
                    write_bytes(&mut info, b"p");
                }
                write_bytes(&mut info, b"length");
                write_int(&mut info, file.size);
                write_bytes(&mut info, b"path");
                info.push(b'l');
                for part in &file.path {
                    write_bytes(&mut info, part.as_bytes());
                }
                info.extend_from_slice(b"ee");
            }
            info.push(b'e');
        } else {
            write_bytes(&mut info, b"length");
            write_int(&mut info, files[0].size);
        }
        write_bytes(&mut info, b"name");
        write_bytes(&mut info, self.name.as_bytes());
        write_bytes(&mut info, b"piece length");
        write_int(&mut info, piece);
        write_bytes(&mut info, b"pieces");
        let total: u64 = files.iter().map(|file| file.size).sum();
        let count = usize::try_from(total.div_ceil(piece)).expect("a piece count that fits");
        let mut hashes = vec![0; count * 20];
        fill(mix(self.seed), 0, &mut hashes);
        write_bytes(&mut info, &hashes);
        if self.private {
            write_bytes(&mut info, b"private");
            write_int(&mut info, 1);
        }
        info.push(b'e');
        info
    }
}

/// A power of two from 256 KiB to 16 MiB that keeps the piece count near 1,000.
fn piece_length(total: u64) -> u64 {
    (total / 1_000).next_power_of_two().clamp(1 << 18, 1 << 24)
}

/// See [`start_files_with`].
static STARTS: OnceLock<Vec<(String, Vec<u8>)>> = OnceLock::new();

/// Makes files real enough for players and other apps to open: in every pack of this process,
/// a file whose name contains the text of an entry starts with the bytes of that entry. The
/// first entry that fits counts. Call it once, before the first pack is read. Returns `false`
/// and changes nothing after that.
pub fn start_files_with(starts: Vec<(String, Vec<u8>)>) -> bool {
    STARTS.set(starts).is_ok()
}

/// Where the bytes of one file come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Content {
    /// `None` for zeros, which is what padding holds.
    key: Option<u64>,
    /// What the file starts with in place of generated bytes.
    start: &'static [u8],
}

impl Content {
    pub(super) fn of(pack: &Pack, index: u32) -> Self {
        let file = &pack.files()[index as usize];
        let name = file.path.last().map_or("", String::as_str);
        let mut starts = STARTS.get().into_iter().flatten();
        let start = starts.find(|(text, _)| !file.padding && name.contains(text));
        Self {
            key: (!file.padding).then(|| key(pack.hash(), u64::from(index))),
            start: start.map_or(&[], |(_, bytes)| bytes),
        }
    }

    /// An archive of the whole pack. The bytes are noise: nobody can unpack it.
    pub(super) fn archive(pack: &Pack) -> Self {
        Self {
            key: Some(key(pack.hash(), u64::MAX)),
            start: &[],
        }
    }

    /// The content after `version` changes to the bytes. Version 0 is the original.
    pub(super) fn changed(self, version: u64) -> Self {
        match self.key {
            Some(key) if version > 0 => Self {
                key: Some(mix(key ^ version)),
                start: &[],
            },
            _ => self,
        }
    }

    pub(super) fn fill(self, offset: u64, out: &mut [u8]) {
        match self.key {
            Some(key) => fill(key, offset, out),
            None => out.fill(0),
        }
        let offset = usize::try_from(offset).unwrap_or(usize::MAX);
        if let Some(start) = self.start.get(offset..) {
            let len = start.len().min(out.len());
            out[..len].copy_from_slice(&start[..len]);
        }
    }

    /// 40 hex digits that are the same for the same content.
    pub(super) fn digest(self) -> String {
        sha1_hex(&self.key.unwrap_or_default().to_le_bytes())
    }
}

/// Mixes twice, so the sequences of two files never run into each other.
fn key(hash: &str, index: u64) -> u64 {
    let start = u64::from_str_radix(&hash[..16], 16).unwrap_or_default();
    mix(mix(start) ^ mix(index))
}

/// Writes the bytes the generator `key` has at `offset`.
fn fill(key: u64, offset: u64, out: &mut [u8]) {
    let word = |index: u64| mix(key.wrapping_add(index.wrapping_mul(STEP))).to_le_bytes();
    let mut index = offset / 8;
    let skip = (offset % 8) as usize;
    let (head, body) = out.split_at_mut(out.len().min((8 - skip) % 8));
    if !head.is_empty() {
        head.copy_from_slice(&word(index)[skip..skip + head.len()]);
        index += 1;
    }
    for chunk in body.chunks_mut(8) {
        chunk.copy_from_slice(&word(index)[..chunk.len()]);
        index += 1;
    }
}

/// The info hash (lowercase hex) and name in a magnet link.
pub(super) fn parse_magnet(link: &str) -> Option<(String, Option<String>)> {
    let query = link.strip_prefix("magnet:?")?;
    let (mut hash, mut name) = (None, None);
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        match &*key {
            "xt" => {
                let digits = value.strip_prefix("urn:btih:");
                hash = hash.or_else(|| digits.and_then(parse_hash));
            }
            "dn" => name = Some(value.into_owned()),
            _ => {}
        }
    }
    Some((hash?, name))
}

/// A version 1 info hash as 40 hex or 32 base32 digits, in lowercase hex.
pub(super) fn parse_hash(digits: &str) -> Option<String> {
    match digits.len() {
        40 if digits.bytes().all(|b| b.is_ascii_hexdigit()) => Some(digits.to_ascii_lowercase()),
        32 => {
            let mut bits = 0_u64;
            let (mut held, mut bytes) = (0, Vec::with_capacity(20));
            for digit in digits.bytes() {
                let value = match digit.to_ascii_uppercase() {
                    letter @ b'A'..=b'Z' => letter - b'A',
                    number @ b'2'..=b'7' => number - b'2' + 26,
                    _ => return None,
                };
                bits = (bits << 5) | u64::from(value);
                held += 5;
                if held >= 8 {
                    held -= 8;
                    bytes.push(((bits >> held) & 0xFF) as u8);
                }
            }
            Some(super::bencode::hex(&bytes))
        }
        _ => None,
    }
}

/// The media type a service guesses from a file name.
pub(super) fn media_type(name: &str) -> &'static str {
    match name.rsplit_once('.').map(|(_, extension)| extension) {
        Some("mkv") => "video/x-matroska",
        Some("mp4") => "video/mp4",
        Some("srt") => "application/x-subrip",
        Some("txt") => "text/plain",
        Some("zip") => "application/zip",
        Some("rar") => "application/vnd.rar",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_range_agrees_with_the_whole_file() {
        let pack = Pack::season("placeholder-pack", 2, 5_000);
        let whole = pack.bytes(0, 0..5_000);
        for start in 0..20_u64 {
            for len in [0, 1, 3, 7, 8, 9, 4_000] {
                let range = start..start + len;
                let part =
                    &whole[usize::try_from(start).unwrap()..][..usize::try_from(len).unwrap()];
                assert_eq!(pack.bytes(0, range), part, "{len} bytes at {start}");
            }
        }
    }

    #[test]
    fn files_and_packs_differ_and_repeat() {
        let pack = Pack::season("placeholder-pack", 2, 5_000);
        let same = Pack::season("placeholder-pack", 2, 5_000);
        let videos: Vec<_> = pack.visible().filter(|f| f.path.len() == 2).collect();
        assert_eq!(videos.len(), 2);
        assert_ne!(
            pack.bytes(videos[0].index, 0..5_000),
            pack.bytes(videos[1].index, 0..5_000)
        );
        assert_eq!(pack.hash(), same.hash());
        assert_eq!(pack.bytes(0, 0..5_000), same.bytes(0, 0..5_000));
        let other = Pack::builder("placeholder-pack").seed(7).file("a", 9);
        assert_ne!(other.clone().build().hash(), other.seed(8).build().hash());
    }

    #[test]
    fn a_file_can_start_with_given_bytes() {
        // The only test that sets them. No other one has a file with this name.
        let start: Vec<u8> = (0..100).collect();
        assert!(start_files_with(vec![("opens".into(), start.clone())]));
        assert!(!start_files_with(Vec::new()), "only once");
        let pack = Pack::builder("placeholder-pack")
            .file("opens.mkv", 300)
            .file("other.mkv", 300)
            .file("opens.short.mkv", 10)
            .build();
        let whole = pack.bytes(0, 0..300);
        assert_eq!(whole[..100], start);
        assert_eq!(pack.bytes(0, 90..110), whole[90..110]);
        assert_eq!(pack.bytes(0, 100..300), whole[100..]);
        assert_ne!(pack.bytes(1, 0..100), start);
        assert_eq!(pack.bytes(2, 0..10), start[..10]);
        let changed = Content::of(&pack, 0).changed(1);
        let mut bytes = [0; 100];
        changed.fill(0, &mut bytes);
        assert_ne!(bytes[..], start[..]);
    }

    #[test]
    fn a_torrent_file_describes_its_pack() {
        for pack in [
            Pack::season("placeholder-pack", 3, 700_001),
            Pack::single("placeholder-file.mkv", 20_000_000_000),
        ] {
            let read = Pack::from_torrent(pack.torrent()).unwrap();
            assert_eq!(read.hash(), pack.hash());
            assert_eq!(read.files(), pack.files());
            assert_eq!(read.has_folder(), pack.has_folder());
            assert_eq!(read.bytes(0, 10..90), pack.bytes(0, 10..90));
        }
    }

    #[test]
    fn padding_aligns_the_next_file_and_holds_zeros() {
        let pack = Pack::season("placeholder-pack", 2, 5_000);
        let mut offset = 0;
        for file in pack.files() {
            if !file.padding {
                assert_eq!(offset % (1 << 18), 0, "{}", file.joined());
            }
            offset += file.size;
        }
        let pad = pack.files().iter().find(|file| file.padding).unwrap();
        assert_eq!(pack.bytes(pad.index, 0..50), [0; 50]);
    }

    #[test]
    fn a_magnet_gives_its_hash_in_hex_or_base32() {
        let pack = Pack::season("placeholder pack", 1, 5_000);
        let (hash, name) = parse_magnet(&pack.magnet()).unwrap();
        assert_eq!(hash, pack.hash());
        assert_eq!(name.as_deref(), Some("placeholder pack"));
        // RFC 4648 test vector "foobar" repeated to 20 bytes.
        let base32 = "MZXW6YTBOJTG633CMFZGM33PMJQXEZTP";
        assert_eq!(
            parse_hash(base32).unwrap(),
            super::super::bencode::hex(b"foobarfoobarfoobarfo")
        );
        assert_eq!(parse_magnet("magnet:?dn=placeholder"), None);
    }

    #[test]
    fn broken_torrent_files_are_refused() {
        let torrent = Pack::single("placeholder-file.mkv", 5).torrent().to_vec();
        assert!(Pack::from_torrent(&torrent[..torrent.len() - 1]).is_none());
        assert!(Pack::from_torrent(b"<html>").is_none());
        assert!(Pack::from_torrent(&vec![b'l'; 100_000]).is_none());
        assert!(Pack::from_torrent(b"d4:infod4:name1:aee").is_none());
    }
}
