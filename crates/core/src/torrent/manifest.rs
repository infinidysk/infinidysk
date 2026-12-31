//! The file layout of a torrent and its stored form.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::{
    Error, InfoHash, MAX_FILES, MAX_LAYOUT_BYTES, MAX_PATH_BYTES, MAX_PATH_DEPTH, MAX_TOTAL_SIZE,
};
use crate::blob::{self, Blob, Kind};
use crate::name;

const VERSION: u16 = 1;
/// Room for [`MAX_LAYOUT_BYTES`] of paths and the numbers around them.
const MAX_PAYLOAD: usize = 16_000_000;

/// Longest cleaned name. A folder name may have 255 bytes, and a publisher may add to it.
const MAX_NAME_BYTES: usize = 230;

/// The files of a torrent. In every manifest this module returns, no path leads outside
/// its folder and no two of them fold to the same path. The names are still the source's
/// own, so a publisher has to clean them and check for collisions again.
#[derive(Clone, PartialEq, Eq)]
pub struct Manifest {
    pub hash: InfoHash,
    /// The torrent's name, cleaned so that it is safe to show and to use as one folder
    /// name. The info hash if the torrent has no usable name.
    pub name: String,
    /// In torrent order, without padding files.
    pub files: Vec<ManifestFile>,
    /// Whether the layout came from the torrent itself. If not, a provider listed it.
    pub indexed: bool,
}

/// Leaves out the names, which must not reach a log.
impl fmt::Debug for Manifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Manifest")
            .field("hash", &self.hash)
            .field("files", &self.files.len())
            .field("indexed", &self.indexed)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    /// Place among all files, padding included: the torrent's own order when the manifest
    /// is [`indexed`](Manifest::indexed), else the order of the provider's listing.
    pub index: u32,
    /// Folder names, then the file name, as the source spells them. In a torrent the first
    /// is its name, also for a single file, with `_` for `/`. Two spellings of one folder
    /// can differ in case.
    pub path: Vec<String>,
    /// Where the file starts when all files, padding included, are laid end to end. That
    /// is a place in the torrent's data only when the manifest is
    /// [`indexed`](Manifest::indexed): a listing can have another order or miss files.
    pub offset: u64,
    pub size: u64,
}

/// Leaves out the path, which must not reach a log.
impl fmt::Debug for ManifestFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManifestFile")
            .field("index", &self.index)
            .field("offset", &self.offset)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Whether a provider's listing names a padding file. BEP 47 calls them `.pad/<number>`,
/// directly below the torrent's folder, which some listings leave out. A listing has no
/// other mark for them.
#[must_use]
pub fn is_padding_path(path: &[String]) -> bool {
    matches!(path, [dir, name] | [_, dir, name]
        if dir == ".pad" && !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `c` turns the direction of the text around it.
pub(super) const fn turns_text(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// `name` with everything replaced that a folder name cannot hold on Linux or Windows, or
/// that changes how the text around it is shown.
pub(super) fn clean_name(name: &str, hash: InfoHash) -> String {
    let name: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() || turns_text(c) => '_',
            c => c,
        })
        .collect();
    let name = name.trim_start();
    let name = &name[..name.floor_char_boundary(MAX_NAME_BYTES)];
    // Windows drops dots and spaces at the end. That also leaves nothing of `..`.
    let name = name.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if name.is_empty() {
        hash.to_string()
    } else {
        name.to_owned()
    }
}

impl Manifest {
    /// The layout a provider listed for a torrent we have no file for. A file's index is
    /// its place in `files`.
    pub fn from_listing(
        hash: InfoHash,
        name: &str,
        files: impl IntoIterator<Item = (Vec<String>, u64)>,
    ) -> Result<Self, Error> {
        let mut layout = Layout::default();
        for (mut path, size) in files {
            path.retain(|part| !is_blank(part));
            if is_padding_path(&path) {
                layout.skip(size)?;
            } else {
                layout.push(path, size)?;
            }
        }
        let manifest = Self {
            hash,
            name: clean_name(name, hash),
            files: layout.files,
            indexed: false,
        };
        manifest.check()?;
        Ok(manifest)
    }

    /// A torrent manifest blob. Version 1 is the postcard tuple (20 hash bytes, name,
    /// indexed, files).
    pub fn encode(&self) -> Result<Vec<u8>, blob::Error> {
        self.check()?;
        let name = clean_name(&self.name, self.hash);
        let v1 = (self.hash.0, name, self.indexed, &self.files);
        blob::encode(Kind::TorrentManifest, VERSION, &postcard::to_stdvec(&v1)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, blob::Error> {
        let blob = Blob::parse(bytes)?;
        let payload = blob.expect(Kind::TorrentManifest, MAX_PAYLOAD)?;
        let (hash, name, indexed, files): (_, &str, _, _) = match blob.version {
            1 => postcard::from_bytes(&payload)?,
            version => {
                return Err(blob::Error::UnsupportedVersion {
                    kind: Kind::TorrentManifest,
                    version,
                });
            }
        };
        let hash = InfoHash(hash);
        let manifest = Self {
            hash,
            name: clean_name(name, hash),
            files,
            indexed,
        };
        manifest.check()?;
        Ok(manifest)
    }

    fn check(&self) -> Result<(), Error> {
        if self.files.is_empty() {
            return Err(Error::NoFiles);
        }
        let mut rules = Rules::default();
        self.files.iter().try_for_each(|file| rules.accept(file))
    }
}

/// Collects a layout file by file, so a hostile one is refused before it grows.
#[derive(Default)]
pub(super) struct Layout {
    pub(super) files: Vec<ManifestFile>,
    /// End of the last file, padding included.
    pub(super) size: u64,
    index: u32,
    rules: Rules,
}

impl Layout {
    pub(super) fn push(&mut self, path: Vec<String>, size: u64) -> Result<(), Error> {
        let file = ManifestFile {
            index: self.index,
            path,
            offset: self.size,
            size,
        };
        self.rules.accept(&file)?;
        self.files.push(file);
        self.skip(size)
    }

    /// Counts a padding file without listing it.
    pub(super) fn skip(&mut self, size: u64) -> Result<(), Error> {
        self.size = end(self.index, self.size, size)?;
        self.index += 1;
        Ok(())
    }
}

/// Where a file ends, if a torrent may have a file at that place.
fn end(index: u32, offset: u64, size: u64) -> Result<u64, Error> {
    if index >= MAX_FILES {
        return Err(Error::TooManyFiles);
    }
    offset
        .checked_add(size)
        .filter(|&end| end <= MAX_TOTAL_SIZE)
        .ok_or(Error::TooBig)
}

/// What every listed file must meet, given the ones before it.
#[derive(Default)]
struct Rules {
    next_index: u32,
    next_offset: u64,
    path_bytes: usize,
    /// Every name so far, by its folder and folded spelling: its own number, and whether
    /// it is a file. Folder 0 is the root.
    names: HashMap<(usize, String), (usize, bool)>,
}

impl Rules {
    fn accept(&mut self, file: &ManifestFile) -> Result<(), Error> {
        if file.index < self.next_index || file.offset < self.next_offset {
            return Err(Error::Malformed("its files are out of order"));
        }
        self.next_offset = end(file.index, file.offset, file.size)?;
        self.next_index = file.index + 1;

        // Lengths first: they bound the work the other rules do.
        let bytes = file.path.iter().map(|part| part.len() + 1).sum::<usize>();
        self.path_bytes += bytes;
        if file.path.len() > MAX_PATH_DEPTH
            || bytes > MAX_PATH_BYTES
            || self.path_bytes > MAX_LAYOUT_BYTES
        {
            return Err(Error::PathTooLong);
        }
        if file.path.is_empty() || !file.path.iter().all(|part| is_safe(part)) {
            return Err(Error::UnsafePath);
        }

        let mut folder = 0;
        for (i, part) in file.path.iter().enumerate() {
            let is_file = i + 1 == file.path.len();
            let id = self.names.len() + 1;
            folder = match self.names.entry((folder, name::fold(part))) {
                Entry::Vacant(free) => free.insert((id, is_file)).0,
                // Spellings of one folder that differ in case are that folder.
                Entry::Occupied(taken) => match *taken.get() {
                    (folder, false) if !is_file => folder,
                    _ => return Err(Error::NameCollision),
                },
            };
        }
        Ok(())
    }
}

/// Whether a path part names nothing. Torrent clients leave such parts out.
pub(super) fn is_blank(part: &str) -> bool {
    matches!(part, "" | ".")
}

/// Whether a path of such names stays below its folder, read by Linux or by Windows.
///
/// A backslash is an ordinary character on Linux and part of some characters in old
/// encodings, so it is refused only where Windows would leave the folder.
fn is_safe(part: &str) -> bool {
    let mut names = part.split('\\');
    let first = names.next().unwrap_or_default();
    let drive = matches!(first.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic());
    !is_blank(part)
        && !first.is_empty()
        && !drive
        && first != ".."
        && names.all(|name| name != "..")
        && !part.contains(['/', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: InfoHash = InfoHash([0xab; 20]);

    fn listing(files: &[(&str, u64)]) -> Result<Manifest, Error> {
        let split = |path: &str| path.split('/').map(str::to_owned).collect();
        let files = files.iter().map(|&(path, size)| (split(path), size));
        Manifest::from_listing(HASH, "pack", files)
    }

    #[test]
    fn a_listing_keeps_its_order_and_leaves_padding_out() {
        let manifest = listing(&[
            ("pack/a.bin", 5),
            (".pad/3", 3),
            ("pack/.pad/3", 3),
            ("pack/sub/.pad/3", 3),
            ("pack/.pad/a.bin", 3),
            ("pack/sub/a.bin", 7),
        ])
        .unwrap();
        assert!(!manifest.indexed);
        let places: Vec<_> = manifest
            .files
            .iter()
            .map(|f| (f.index, f.offset, f.size, f.path.join("/")))
            .collect();
        assert_eq!(
            places,
            [
                (0, 0, 5, "pack/a.bin".into()),
                (3, 11, 3, "pack/sub/.pad/3".into()),
                (4, 14, 3, "pack/.pad/a.bin".into()),
                (5, 17, 7, "pack/sub/a.bin".into())
            ]
        );
        assert_eq!(listing(&[(".pad/3", 3)]), Err(Error::NoFiles));
        assert_eq!(listing(&[]), Err(Error::NoFiles));
    }

    #[test]
    fn a_name_is_cleaned_and_never_refused() {
        let long = format!("{}é", "a".repeat(MAX_NAME_BYTES - 1));
        let hash = HASH.to_string();
        for (name, clean) in [
            ("pack [1] é", "pack [1] é"),
            ("a/b\\c:d", "a_b_c_d"),
            ("a\0b\nc\u{202E}d", "a_b_c_d"),
            (" a. . ", "a"),
            (&long, &long[..MAX_NAME_BYTES - 1]),
            ("", &hash),
            ("..", &hash),
            (" . ", &hash),
        ] {
            let mut manifest = Manifest::from_listing(HASH, name, [(vec!["a".into()], 1)]).unwrap();
            assert_eq!(manifest.name, clean, "{name:?}");
            assert_eq!(clean_name(clean, HASH), clean, "{name:?}");
            name.clone_into(&mut manifest.name);
            let stored = Manifest::decode(&manifest.encode().unwrap()).unwrap();
            assert_eq!(stored.name, clean, "{name:?}");
        }
    }

    #[test]
    fn debug_output_names_nothing() {
        let manifest = listing(&[("pack/a.bin", 1)]).unwrap();
        let shown = format!("{manifest:?} {:?}", manifest.files);
        assert!(
            !shown.contains("pack") && !shown.contains("a.bin"),
            "{shown}"
        );
    }

    #[test]
    fn unsafe_names_are_refused_anywhere_in_a_path() {
        for bad in [
            "..", "a\0b", "\\", "\\srv", "..\\a", "a\\..", "a\\..\\b", "C:", "c:\\a",
        ] {
            for path in [
                vec![bad],
                vec![bad, "a"],
                vec!["a", bad],
                vec!["a", bad, "b"],
            ] {
                let path: Vec<String> = path.into_iter().map(str::to_owned).collect();
                let refused = Manifest::from_listing(HASH, "pack", [(path.clone(), 1)]);
                assert_eq!(refused, Err(Error::UnsafePath), "{path:?}");
            }
        }
        // A separator inside one name, which joining the path would hide.
        for bad in ["/etc", "a/b", "a/../b"] {
            let refused = Manifest::from_listing(HASH, "pack", [(vec![bad.into()], 1)]);
            assert_eq!(refused, Err(Error::UnsafePath), "{bad}");
        }
        for nothing in ["", ".", "/.//"] {
            assert_eq!(listing(&[(nothing, 1)]), Err(Error::UnsafePath));
        }
        for fine in ["...", "..a", ".a", "a: b", "a\\b", "CC:", " "] {
            assert!(listing(&[(fine, 1)]).is_ok(), "{fine}");
        }
    }

    #[test]
    fn blank_path_parts_are_left_out() {
        let manifest = listing(&[("/pack//./a.bin", 1), ("./pack/b.bin/", 1)]).unwrap();
        assert_eq!(manifest.files[0].path, ["pack", "a.bin"]);
        assert_eq!(manifest.files[1].path, ["pack", "b.bin"]);
    }

    #[test]
    fn paths_that_fold_together_are_refused_and_folders_are_shared() {
        for (first, second) in [
            ("p/a.bin", "p/a.bin"),
            ("p/a.bin", "p/A.BIN"),
            ("p/ΣΑΣ", "p/σας"),
            ("p/Sub/a.bin", "p/sub/A.bin"),
            // A file where a folder is, both ways round.
            ("p/a", "p/a/b"),
            ("p/a/b", "p/A"),
        ] {
            let refused = listing(&[(first, 1), (second, 1)]);
            assert_eq!(refused, Err(Error::NameCollision), "{first} {second}");
        }
        assert!(listing(&[("p/x/a.bin", 1), ("p/y/a.bin", 1), ("p/a.bin", 1)]).is_ok());
        // One folder in two spellings, which stay as they are.
        let shared = listing(&[("p/Sub/a.bin", 1), ("P/sub/b.bin", 1)]).unwrap();
        assert_eq!(shared.files[0].path, ["p", "Sub", "a.bin"]);
        assert_eq!(shared.files[1].path, ["P", "sub", "b.bin"]);
    }

    #[test]
    fn counts_and_lengths_are_bounded() {
        let many = |n: u32| {
            let files = (0..n).map(|i| (vec!["p".into(), i.to_string()], 1));
            Manifest::from_listing(HASH, "p", files)
        };
        assert_eq!(many(MAX_FILES).unwrap().files.len(), 20_000);
        assert_eq!(many(MAX_FILES + 1), Err(Error::TooManyFiles));

        assert!(listing(&[("a", MAX_TOTAL_SIZE - 1), ("b", 1)]).is_ok());
        assert_eq!(
            listing(&[("a", MAX_TOTAL_SIZE), ("b", 1)]),
            Err(Error::TooBig)
        );
        assert_eq!(listing(&[("a", 1), ("b", u64::MAX)]), Err(Error::TooBig));

        assert!(listing(&[(&vec!["d"; MAX_PATH_DEPTH].join("/"), 1)]).is_ok());
        let deep = vec!["d"; MAX_PATH_DEPTH + 1].join("/");
        assert_eq!(listing(&[(&deep, 1)]), Err(Error::PathTooLong));
        let long = "a".repeat(MAX_PATH_BYTES);
        assert_eq!(listing(&[(&long, 1)]), Err(Error::PathTooLong));

        // 20,000 files that all repeat one long folder name.
        let folder = "f".repeat(4_000);
        let files = (0..MAX_FILES).map(|i| (vec![folder.clone(), i.to_string()], 1));
        let refused = Manifest::from_listing(HASH, "p", files);
        assert_eq!(refused, Err(Error::PathTooLong));
    }

    #[test]
    fn a_manifest_survives_storage_and_pins_its_bytes() {
        for indexed in [false, true] {
            let mut manifest = listing(&[("p/a", 300), (".pad/1", 1), ("p/é", 2)]).unwrap();
            manifest.indexed = indexed;
            let bytes = manifest.encode().unwrap();
            assert_eq!(&bytes[..6], b"IDB\x03\x01\x00");
            assert_eq!(Manifest::decode(&bytes).unwrap(), manifest);

            // The version 1 layout, written out by hand. It must never change.
            let mut v1 = vec![0xab; 20];
            v1.extend(b"\x04pack");
            v1.push(u8::from(indexed));
            v1.push(2);
            v1.extend(b"\x00\x02\x01p\x01a\x00\xac\x02");
            v1.extend(b"\x02\x02\x01p\x02\xc3\xa9\xad\x02\x02");
            let stored = blob::encode(Kind::TorrentManifest, 1, &v1).unwrap();
            assert_eq!(Manifest::decode(&stored).unwrap(), manifest);
        }
    }

    #[test]
    fn the_largest_layout_survives_storage() {
        let folder = "f".repeat(490);
        let files = (0..MAX_FILES).map(|i| (vec![folder.clone(), format!("{i:05}")], 1 << 32));
        let manifest = Manifest::from_listing(HASH, "p", files).unwrap();
        assert_eq!(
            Manifest::decode(&manifest.encode().unwrap()).unwrap(),
            manifest
        );
    }

    #[test]
    fn storage_refuses_newer_versions_other_kinds_and_broken_layouts() {
        let good = listing(&[("p/a", 1), ("p/b", 1)]).unwrap();
        let mut newer = good.encode().unwrap();
        newer[4] = 2;
        assert!(matches!(
            Manifest::decode(&newer),
            Err(blob::Error::UnsupportedVersion {
                kind: Kind::TorrentManifest,
                version: 2
            })
        ));
        let nzb = blob::encode_nzb(b"<nzb/>").unwrap();
        assert!(matches!(
            Manifest::decode(&nzb),
            Err(blob::Error::WrongKind { .. })
        ));
        assert!(matches!(
            blob::decode_meta(&good.encode().unwrap()),
            Err(blob::Error::WrongKind { .. })
        ));

        let cases: [fn(&mut Manifest); 7] = [
            |m| m.files.clear(),
            |m| m.files[1].index = 0,
            |m| m.files[1].offset = 0,
            |m| m.files[1].path.clear(),
            |m| m.files[1].path[1] = ".".into(),
            |m| m.files[1].path[1] = "..".into(),
            |m| m.files[1].path[1] = "A".into(),
        ];
        for (i, case) in cases.iter().enumerate() {
            let mut bad = good.clone();
            case(&mut bad);
            assert!(
                matches!(bad.encode(), Err(blob::Error::Torrent(_))),
                "case {i}"
            );
            let v1 = (bad.hash.0, &bad.name, bad.indexed, &bad.files);
            let stored = postcard::to_stdvec(&v1).unwrap();
            let stored = blob::encode(Kind::TorrentManifest, 1, &stored).unwrap();
            assert!(
                matches!(Manifest::decode(&stored), Err(blob::Error::Torrent(_))),
                "case {i}"
            );
        }
    }
}
