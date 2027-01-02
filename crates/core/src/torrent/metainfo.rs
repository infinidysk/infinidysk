//! Torrent files.

use std::fmt;

use sha1::{Digest as _, Sha1};

use super::bencode::Raw;
use super::magnet::{plain_name, public_trackers, web_seeds};
use super::manifest::{Layout, clean_name, is_blank};
use super::{Error, InfoHash, MAX_PATH_BYTES, MAX_PATH_DEPTH, MAX_TORRENT_BYTES};
use super::{Magnet, Manifest, ManifestFile};

const PIECE_HASH_LEN: usize = 20;

/// A torrent file with a v1 info hash, reduced to what we keep and forward.
#[derive(Clone, PartialEq, Eq)]
pub struct Metainfo {
    pub hash: InfoHash,
    /// See [`Manifest::name`].
    pub name: String,
    /// Without padding files. See [`ManifestFile::index`].
    pub files: Vec<ManifestFile>,
    /// See [`Magnet::lost_trackers`].
    pub lost_trackers: bool,
    /// The encoded `info` dictionary exactly as received. Its SHA-1 is `hash`. Not kept for
    /// a torrent with v2 fields, whose file is never forwarded.
    info: Option<Vec<u8>>,
    trackers: Vec<String>,
    web_seeds: Vec<String>,
}

/// Leaves out names and trackers, which must not reach a log.
impl fmt::Debug for Metainfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Metainfo")
            .field("hash", &self.hash)
            .field("files", &self.files.len())
            .finish_non_exhaustive()
    }
}

impl Metainfo {
    pub fn parse(input: &[u8]) -> Result<Self, Error> {
        if input.len() > MAX_TORRENT_BYTES {
            return Err(Error::TooLarge);
        }
        Self::read(input)
    }

    /// Reads a torrent file whose size is already bounded. A sanitized file can be a little
    /// longer than the one it was made from.
    pub(super) fn read(input: &[u8]) -> Result<Self, Error> {
        let [info, private, announce, tiers, seeds] = Raw::parse(input)?.fields([
            "info",
            "private",
            "announce",
            "announce-list",
            "url-list",
        ])?;
        let info = info.ok_or(Error::Malformed("it has no info dictionary"))?;
        let encoded = info.encoded();
        let hash = InfoHash(Sha1::digest(encoded).into());
        let info = Info::read(info)?;
        // The flag belongs in the info dictionary. Beside it, it still states the intent.
        if info.private || is_private(private) {
            return Err(Error::Private);
        }
        let (name, files) = info.layout(hash)?;

        // Some files list trackers without tiers, or name one without a list.
        let tiers = tiers.into_iter().flat_map(entries).flat_map(entries);
        let trackers = announce.into_iter().chain(tiers).filter_map(Raw::bytes);
        let trackers: Vec<&[u8]> = trackers.filter(|t| !t.trim_ascii().is_empty()).collect();
        let seeds = seeds.into_iter().flat_map(entries).filter_map(Raw::bytes);
        let web_seeds = web_seeds(&trackers, seeds);
        let (trackers, lost_trackers) = public_trackers(trackers.into_iter());
        Ok(Self {
            hash,
            name: clean_name(&name, hash),
            files,
            lost_trackers,
            info: (!info.v2).then(|| encoded.to_vec()),
            trackers,
            web_seeds,
        })
    }

    pub fn manifest(&self) -> Manifest {
        Manifest {
            hash: self.hash,
            name: self.name.clone(),
            files: self.files.clone(),
            indexed: true,
        }
    }

    pub fn magnet(&self) -> Magnet {
        Magnet {
            hash: self.hash,
            name: plain_name(&self.name),
            trackers: self.trackers.clone(),
            lost_trackers: self.lost_trackers,
        }
    }

    /// A torrent file that is safe to forward: the untouched `info` bytes, the public
    /// trackers and the web seeds beside them. Comments, creation data and every unknown
    /// field are gone, so the info hash fixes everything in the file except these addresses.
    ///
    /// `None` for a torrent with v2 fields, which is forwarded as its magnet link only.
    /// Clients refuse a hybrid file without its `piece layers`. Those are beside `info`, and
    /// we forward no bytes from there that nothing here has checked.
    pub(super) fn sanitized(&self) -> Option<Vec<u8>> {
        let info = self.info.as_ref()?;
        let mut out = b"d".to_vec();
        if let Some(first) = self.trackers.first() {
            out.extend(b"8:announce");
            put(&mut out, first);
            out.extend(b"13:announce-listl");
            for tracker in &self.trackers {
                out.push(b'l');
                put(&mut out, tracker);
                out.push(b'e');
            }
            out.push(b'e');
        }
        out.extend(b"4:info");
        out.extend(info);
        if !self.web_seeds.is_empty() {
            out.extend(b"8:url-listl");
            for seed in &self.web_seeds {
                put(&mut out, seed);
            }
            out.push(b'e');
        }
        out.push(b'e');
        Some(out)
    }
}

/// The entries of a list, and then `value` itself.
fn entries(value: Raw<'_>) -> impl Iterator<Item = Raw<'_>> {
    value.list().into_iter().flatten().chain([value])
}

fn put(out: &mut Vec<u8>, text: &str) {
    out.extend(text.len().to_string().bytes());
    out.push(b':');
    out.extend(text.bytes());
}

/// The fields of an `info` dictionary that decide identity and layout.
struct Info<'a> {
    private: bool,
    name: Option<Raw<'a>>,
    name_utf8: Option<Raw<'a>>,
    length: Option<Raw<'a>>,
    files: Option<Raw<'a>>,
    attr: Option<Raw<'a>>,
    pieces: Option<Raw<'a>>,
    piece_length: Option<Raw<'a>>,
    v2: bool,
}

impl<'a> Info<'a> {
    fn read(info: Raw<'a>) -> Result<Self, Error> {
        let [
            private,
            name,
            name_utf8,
            length,
            files,
            attr,
            pieces,
            piece_length,
            version,
            tree,
        ] = info.fields([
            "private",
            "name",
            "name.utf-8",
            "length",
            "files",
            "attr",
            "pieces",
            "piece length",
            "meta version",
            "file tree",
        ])?;
        Ok(Self {
            private: is_private(private),
            name,
            name_utf8,
            length,
            files,
            attr,
            pieces,
            piece_length,
            v2: version.is_some() || tree.is_some(),
        })
    }

    /// The torrent's folder, or the name of its only file, and its files without padding.
    fn layout(&self, hash: InfoHash) -> Result<(String, Vec<ManifestFile>), Error> {
        let pieces = self.pieces.and_then(Raw::bytes).ok_or(if self.v2 {
            Error::V2Only
        } else {
            Error::Malformed("it has no piece hashes")
        })?;
        let given = [self.name_utf8.and_then(utf8), self.name.and_then(any_text)];
        if given == [None, None] {
            return Err(Error::Malformed("it has no name"));
        }
        let name = given.into_iter().flatten().find(|name| !is_blank(name));
        let name = name.map_or_else(|| hash.to_string(), |name| name.replace('/', "_"));
        // Every path repeats the name, so bound it before that.
        if name.len() > MAX_PATH_BYTES {
            return Err(Error::PathTooLong);
        }

        let mut layout = Layout::default();
        match (self.length, self.files) {
            _ if has(self.attr, b'l') => return Err(Error::Symlink),
            (length @ Some(_), None) => {
                add(&mut layout, || Ok(vec![name.clone()]), length, self.attr)?;
            }
            (None, Some(files)) => {
                let files = files
                    .list()
                    .ok_or(Error::Malformed("it has no file list"))?;
                for file in files {
                    let [length, path, path_utf8, attr] =
                        file.fields(["length", "path", "path.utf-8", "attr"])?;
                    let path = || {
                        let below = path_utf8
                            .and_then(|path| names(path, utf8))
                            .or_else(|| names(path?, any_text))
                            .ok_or(Error::Malformed("a file has no path"))?;
                        Ok([vec![name.clone()], below].concat())
                    };
                    add(&mut layout, path, length, attr)?;
                }
            }
            _ => return Err(Error::Malformed("it needs either a size or a file list")),
        }
        if layout.files.is_empty() {
            return Err(Error::NoFiles);
        }

        // The hashes cover every byte, so their count proves that the sizes are complete.
        let piece_length = self
            .piece_length
            .and_then(size)
            .filter(|&length| length > 0)
            .ok_or(Error::Malformed("it has no piece size"))?;
        let (hashes, rest) = pieces.as_chunks::<PIECE_HASH_LEN>();
        if !rest.is_empty() || layout.size.div_ceil(piece_length) != hashes.len() as u64 {
            return Err(Error::Malformed("its file sizes do not match its pieces"));
        }
        Ok((name, layout.files))
    }
}

/// Adds one file, or counts it if BEP 47 marks it as padding. Padding often repeats one
/// path, so that path is never looked at.
fn add(
    layout: &mut Layout,
    path: impl FnOnce() -> Result<Vec<String>, Error>,
    length: Option<Raw>,
    attr: Option<Raw>,
) -> Result<(), Error> {
    // A link needs no size.
    if has(attr, b'l') {
        return Err(Error::Symlink);
    }
    let length = length
        .and_then(size)
        .ok_or(Error::Malformed("a file has no size"))?;
    if has(attr, b'p') {
        layout.skip(length)
    } else {
        layout.push(path()?, length)
    }
}

/// Whether BEP 47's `attr` holds `flag`.
fn has(attr: Option<Raw>, flag: u8) -> bool {
    attr.and_then(Raw::bytes)
        .is_some_and(|flags| flags.contains(&flag))
}

/// Anything but a plain zero counts as private.
fn is_private(flag: Option<Raw>) -> bool {
    flag.is_some_and(|flag| flag.int() != Some(0))
}

fn size(value: Raw) -> Option<u64> {
    value.int()?.try_into().ok()
}

/// The parts of a path, or `None` if one is not text or none names anything.
fn names(path: Raw, decode: fn(Raw) -> Option<String>) -> Option<Vec<String>> {
    let parts = path.list()?.map(decode);
    let parts = parts.filter(|part| !part.as_deref().is_some_and(is_blank));
    // One name over the limit is enough for the layout to refuse the path.
    let parts: Vec<_> = parts.take(MAX_PATH_DEPTH + 1).collect::<Option<_>>()?;
    (!parts.is_empty()).then_some(parts)
}

fn utf8(value: Raw) -> Option<String> {
    std::str::from_utf8(value.bytes()?).ok().map(str::to_owned)
}

/// A name in UTF-8, or else one character per byte. That keeps different names different,
/// where replacement characters would not.
// ponytail: ignores the torrent's `encoding` field, so an old name in another encoding is
// unreadable. Decode it with `encoding_rs` if such torrents turn up.
fn any_text(value: Raw) -> Option<String> {
    utf8(value).or_else(|| Some(value.bytes()?.iter().copied().map(char::from).collect()))
}

#[cfg(test)]
mod tests {
    use super::super::Source;
    use super::super::testing::*;
    use super::*;

    fn refusal(input: &[u8]) -> Error {
        Metainfo::parse(input).expect_err("a refusal")
    }

    fn paths(metainfo: &Metainfo) -> Vec<(u32, u64, u64, String)> {
        let files = metainfo.files.iter();
        files
            .map(|f| (f.index, f.offset, f.size, f.path.join("/")))
            .collect()
    }

    #[test]
    fn hashes_the_exact_info_bytes() {
        let info = "d6:lengthi5e4:name5:a.bin12:piece lengthi16384e\
                    6:pieces20:01234567890123456789e";
        // From another SHA-1 implementation.
        let hash = "febb81daf2a61311a75f49c17cf723cb54be0ffb";
        let parsed = Metainfo::parse(format!("d4:info{info}e").as_bytes()).unwrap();
        assert_eq!(parsed.hash.to_string(), hash);
        assert_eq!(paths(&parsed), [(0, 0, 5, "a.bin".into())]);

        // Unknown and unsorted fields are part of the identity, and nothing around the
        // dictionary is.
        let unsorted = info.replacen('d', "d1:zi1e", 1);
        let other = Metainfo::parse(format!("d4:info{unsorted}e").as_bytes()).unwrap();
        assert_ne!(other.hash, parsed.hash);
        assert_eq!(other.files, parsed.files);
        let around = format!("d7:comment2:hi4:info{info}1:zle1:adee\r\n");
        assert_eq!(Metainfo::parse(around.as_bytes()).unwrap(), parsed);
    }

    #[test]
    fn a_nested_pack_keeps_indexes_offsets_and_full_paths() {
        let files = [
            file("one/a.bin", 10),
            padding(6),
            file("two/a.bin", 20),
            padding(6),
            padding(6),
            file("two/sub/empty.bin", 0),
            file("b.bin", 1),
        ];
        let parsed = Metainfo::parse(&pack(49, files)).unwrap();
        assert_eq!(
            paths(&parsed),
            [
                (0, 0, 10, "pack/one/a.bin".into()),
                (2, 16, 20, "pack/two/a.bin".into()),
                (5, 48, 0, "pack/two/sub/empty.bin".into()),
                (6, 48, 1, "pack/b.bin".into()),
            ]
        );
        let manifest = parsed.manifest();
        assert!(manifest.indexed);
        assert_eq!((manifest.hash, manifest.files), (parsed.hash, parsed.files));
    }

    #[test]
    fn hybrids_are_forwarded_as_links_and_v2_only_is_refused() {
        let v2 = [("meta version", int(2)), ("file tree", dict([]))];
        for v2 in [&v2[..1], &v2[1..], &v2] {
            let hybrid = [&info(5)[..], &[("length", int(5))], v2].concat();
            let hash = InfoHash(Sha1::digest(dict(hybrid.clone())).into());
            let parsed = Metainfo::parse(&torrent(hybrid)).unwrap();
            assert_eq!(parsed.hash, hash);
            assert_eq!(paths(&parsed), [(0, 0, 5, "pack".into())]);
            let source = Source::from(&parsed);
            assert_eq!(source.magnet(), &parsed.magnet());
            assert_eq!(source.torrent(), None);

            let only = [("name", text("pack")), ("piece length", int(16_384))];
            let only = [&only[..], v2].concat();
            assert_eq!(refusal(&torrent(only)), Error::V2Only);
        }
    }

    #[test]
    fn private_torrents_are_refused_however_they_say_it() {
        let with = |flag: Vec<u8>| {
            let mut info = info(5);
            info.extend([("length", int(5)), ("private", flag)]);
            info
        };
        assert!(Metainfo::parse(&torrent(with(int(0)))).is_ok());
        for flag in [int(1), int(2), int(-1), text("1"), text("0"), list([])] {
            assert_eq!(refusal(&torrent(with(flag.clone()))), Error::Private);
            let beside = dict([("info", dict(with(int(0)))), ("private", flag)]);
            assert_eq!(refusal(&beside), Error::Private);
        }
        // Another reader could take the first flag, so neither may win.
        let mut twice = with(int(0));
        twice.push(("private", int(1)));
        assert!(matches!(refusal(&torrent(twice)), Error::Malformed(_)));
    }

    #[test]
    fn prefers_utf8_names_and_never_fails_on_others() {
        let mut fields = info(3);
        fields[0].1 = text(b"p\xe4ck");
        let old = |extra: Vec<(&'static str, Vec<u8>)>| {
            let path = list([text(b"\xc4.bin")]);
            dict(
                [("length", int(1)), ("path", path)]
                    .into_iter()
                    .chain(extra),
            )
        };
        fields.push((
            "files",
            list([
                old(vec![("path.utf-8", path("sub/Ä.bin"))]),
                // Not UTF-8 after all, so the other field decides.
                old(vec![("path.utf-8", list([text(b"\xff")]))]),
                dict([("length", int(1)), ("path", list([text(b"\x95\x5c.bin")]))]),
            ]),
        ));
        let parsed = Metainfo::parse(&torrent(fields.clone())).unwrap();
        let names: Vec<_> = paths(&parsed).into_iter().map(|f| f.3).collect();
        assert_eq!(names, ["päck/sub/Ä.bin", "päck/Ä.bin", "päck/\u{95}\\.bin"]);
        fields.push(("name.utf-8", text("päck two")));
        let parsed = Metainfo::parse(&torrent(fields)).unwrap();
        assert_eq!(parsed.name, "päck two");
        assert_eq!(parsed.files[0].path[0], "päck two");
    }

    #[test]
    fn unsafe_and_colliding_paths_are_refused() {
        assert_eq!(refusal(&pack(1, [file("../a", 1)])), Error::UnsafePath);
        let mut fields = info(1);
        fields[0].1 = text("..");
        fields.push(("length", int(1)));
        assert_eq!(refusal(&torrent(fields)), Error::UnsafePath);
        let two = [file("a.bin", 1), file("A.bin", 1)];
        assert_eq!(refusal(&pack(2, two)), Error::NameCollision);
    }

    #[test]
    fn a_name_is_never_a_path_and_falls_back_to_the_hash() {
        let read = |name: &str| {
            let mut fields = info(1);
            fields[0].1 = text(name);
            fields.push(("length", int(1)));
            Metainfo::parse(&torrent(fields)).unwrap()
        };
        let slash = read("a/../b: c");
        assert_eq!(slash.name, "a_.._b_ c");
        // The path keeps the torrent's spelling, so that a listing can match it.
        assert_eq!(slash.files[0].path, ["a_.._b: c"]);
        assert_eq!(slash.manifest().name, slash.name);
        for nothing in ["", "."] {
            let unnamed = read(nothing);
            assert_eq!(unnamed.name, unnamed.hash.to_string());
            assert_eq!(unnamed.files[0].path, [unnamed.hash.to_string()]);
        }
    }

    #[test]
    fn a_path_that_names_nothing_counts_as_absent() {
        let read = |paths: Vec<(&'static str, Vec<u8>)>| {
            let file = dict([("length", int(1))].into_iter().chain(paths));
            Metainfo::parse(&pack(1, [file])).map(|m| m.files[0].path.join("/"))
        };
        for nothing in [list([]), path(""), path("./")] {
            let hidden = vec![("path", path("a")), ("path.utf-8", nothing.clone())];
            assert_eq!(read(hidden).unwrap(), "pack/a");
            for paths in [
                vec![("path", nothing.clone())],
                vec![("path", nothing.clone()), ("path.utf-8", nothing)],
            ] {
                assert_eq!(read(paths), Err(Error::Malformed("a file has no path")));
            }
        }
        assert_eq!(read(vec![("path", path("/x//./a"))]).unwrap(), "pack/x/a");
    }

    #[test]
    fn links_and_torrents_without_real_files_are_refused() {
        let link = [
            ("attr", text("lx")),
            ("path", path("a")),
            ("symlink path", path("etc/passwd")),
        ];
        let sized = dict([("length", int(0))].into_iter().chain(link.clone()));
        for link in [dict(link), sized] {
            assert_eq!(refusal(&pack(1, [file("b", 1), link])), Error::Symlink);
        }
        let mut single = info(1);
        single.push(("attr", text("l")));
        assert_eq!(refusal(&torrent(single)), Error::Symlink);
        assert_eq!(refusal(&pack(6, [padding(6)])), Error::NoFiles);
        assert_eq!(refusal(&pack(0, [])), Error::NoFiles);
    }

    #[test]
    fn counts_and_sizes_are_bounded_before_they_are_used() {
        assert_eq!(refusal(&vec![b'd'; MAX_TORRENT_BYTES + 1]), Error::TooLarge);
        // Padding counts too, or it would be free work.
        let pads = (0..super::super::MAX_FILES).map(|_| padding(0));
        let files = pads.chain([file("a", 1)]);
        assert_eq!(refusal(&pack(1, files)), Error::TooManyFiles);
        let files = [file("a", 1), padding(i64::MAX)];
        assert_eq!(refusal(&pack(1, files)), Error::TooBig);
        let deep = vec!["d"; 1_000].join("/");
        assert_eq!(refusal(&pack(1, [file(&deep, 1)])), Error::PathTooLong);

        for size in [int(-1), text("5"), b"i05e".to_vec()] {
            let mut fields = info(5);
            fields.push(("length", size));
            assert!(matches!(refusal(&torrent(fields)), Error::Malformed(_)));
        }
    }

    #[test]
    fn sizes_must_fit_the_piece_hashes() {
        for (size, ok) in [(16_384, true), (16_385, false), (1, true), (0, false)] {
            let mut fields = info(1);
            fields.push(("length", int(size)));
            assert_eq!(Metainfo::parse(&torrent(fields)).is_ok(), ok, "{size}");
        }
        for (field, value) in [
            (1, int(0)),
            (1, int(-1)),
            (2, text([7; 19])),
            (2, text([7; 40])),
        ] {
            let mut fields = info(1);
            fields.push(("length", int(1)));
            fields[field].1 = value;
            assert!(matches!(refusal(&torrent(fields)), Error::Malformed(_)));
        }
    }

    #[test]
    fn missing_or_contradicting_fields_are_refused() {
        let mut full = info(1);
        full.push(("length", int(1)));
        assert!(Metainfo::parse(&torrent(full.clone())).is_ok());
        for i in 0..full.len() {
            let mut fields = full.clone();
            let (missing, _) = fields.remove(i);
            assert!(
                matches!(refusal(&torrent(fields)), Error::Malformed(_)),
                "{missing}"
            );
        }
        full.push(("files", list([file("a", 1)])));
        assert!(matches!(refusal(&torrent(full)), Error::Malformed(_)));
        for file in [
            dict([("length", int(1))]),
            dict([("path", path("a"))]),
            dict([("length", int(1)), ("path", list([int(1)]))]),
            int(1),
        ] {
            assert!(matches!(refusal(&pack(1, [file])), Error::Malformed(_)));
        }
        for input in [&b"le"[..], b"de", b"d4:infoi1ee"] {
            assert!(matches!(refusal(input), Error::Malformed(_)));
        }
    }

    #[test]
    fn web_addresses_pass_only_beside_public_trackers() {
        let mut fields = info(5);
        fields.push(("length", int(5)));
        let info = dict(fields);
        let seeds = || {
            list([
                text("https://Archive.example/download/"),
                text("http://user:word@a.example/b/"),
                text("http://a.example/b/?key=1"),
                text("ftp://a.example/b/"),
                text("http://a.example/b c/"),
                text("http://a.example/26/items/a%20b.mkv"),
            ])
        };
        let made = |tracker: &str, seeds: Vec<u8>| {
            let input = dict([
                ("announce", text(tracker)),
                ("info", info.clone()),
                ("url-list", seeds),
            ]);
            Metainfo::parse(&input).unwrap()
        };
        let public = made("http://t.example/announce", seeds());
        assert_eq!(
            public.web_seeds,
            [
                "https://archive.example/download/",
                "http://a.example/26/items/a%20b.mkv"
            ]
        );
        let clean = public.sanitized().unwrap();
        assert_eq!(Metainfo::parse(&clean).unwrap(), public);
        // A single address without a list.
        let single = made("http://t.example/announce", text("http://a.example/b/"));
        assert_eq!(single.web_seeds, ["http://a.example/b/"]);
        for tracker in ["http://t.example/announce?key=1", ""] {
            assert!(made(tracker, seeds()).web_seeds.is_empty(), "{tracker}");
        }
    }

    #[test]
    fn sanitizing_leaves_only_public_trackers_and_the_same_info() {
        const SECRET: &str = "0123456789abcdef0123456789abcdef";
        let mut fields = info(5);
        fields.push(("length", int(5)));
        let original = dict(fields);
        let secret = |url: &str| text(url.replace("KEY", SECRET));
        let input = dict([
            ("announce", secret("http://t.example/KEY/announce")),
            (
                "announce-list",
                list([
                    list([
                        secret("https://a.example/announce"),
                        secret("https://a.example/announce?passkey=KEY"),
                    ]),
                    list([secret("udp://B.example:6969/announce"), int(1)]),
                    secret("udp://c.example:1/KEY"),
                    secret("udp://c.example:1"),
                    list([secret("HTTPS://A.example/announce")]),
                ]),
            ),
            ("comment", secret("KEY")),
            ("created by", secret("KEY")),
            ("httpseeds", list([secret("http://s.example/KEY")])),
            ("info", original.clone()),
            ("publisher-url", secret("http://p.example/KEY")),
            ("url-list", secret("http://s.example/KEY")),
            (SECRET, int(1)),
        ]);
        let parsed = Metainfo::parse(&input).unwrap();
        let clean = parsed.sanitized().unwrap();
        let expected = [
            b"d8:announce26:https://a.example/announce13:announce-list".as_slice(),
            b"ll26:https://a.example/announceel29:udp://b.example:6969/announcee",
            b"l17:udp://c.example:1ee4:info",
            &original,
            b"e",
        ]
        .concat();
        assert_eq!(
            String::from_utf8_lossy(&clean),
            String::from_utf8_lossy(&expected)
        );
        assert_eq!(Metainfo::parse(&clean).unwrap(), parsed);
        assert!(!parsed.magnet().to_uri().contains(SECRET));
        assert!(!format!("{parsed:?}").contains("example"));

        let bare = dict([("info", original.clone())]);
        let private = secret("http://t.example/KEY/announce");
        for (key, value, lost) in [
            ("announce", text(""), false),
            ("announce", private.clone(), true),
            ("announce-list", list([list([private.clone()])]), true),
            ("announce-list", list([private.clone()]), true),
            ("announce-list", private, true),
        ] {
            let input = dict([(key, value), ("info", original.clone())]);
            let parsed = Metainfo::parse(&input).unwrap();
            assert_eq!(parsed.lost_trackers, lost, "{key}");
            assert_eq!(parsed.magnet().lost_trackers, lost, "{key}");
            assert_eq!(parsed.sanitized().as_ref(), Some(&bare));
        }
    }
}
