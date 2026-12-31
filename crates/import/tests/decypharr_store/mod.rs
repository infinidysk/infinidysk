//! Writes a debrid library in the files of Decypharr 2.5 and 2.7.2, for items whose ids are
//! known only while a test runs. `fixtures/decypharr/debrid-*` prove the same layout with
//! files that Decypharr itself wrote.
#![allow(dead_code)] // Each test binary uses its own part.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crc::{CRC_32_ISCSI, Crc};
use infinidysk_core::media::is_video;
use infinidysk_testkit::debrid::{Call, FakeDebrid, Pack, PackFile, Shape, Stage, Supply};
use prost::Message;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

pub const MOUNT: &str = "/mnt/decypharr";
pub const SECRET: &str = "placeholder-strm-secret";

#[derive(Clone, PartialEq, Message)]
pub struct File {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(int64, tag = "3")]
    pub added_on: i64,
    #[prost(int64, tag = "4")]
    pub size: i64,
    #[prost(bool, tag = "7")]
    pub has_byte_range: bool,
    #[prost(bool, tag = "8")]
    pub deleted: bool,
    #[prost(string, tag = "9")]
    pub info_hash: String,
    /// Not there before 2.6.
    #[prost(string, tag = "10")]
    pub id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ProviderFile {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub link: String,
    #[prost(string, tag = "3")]
    pub path: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ProviderEntry {
    #[prost(string, tag = "1")]
    pub provider: String,
    #[prost(string, tag = "2")]
    pub id: String,
    #[prost(int64, tag = "3")]
    pub added_at: i64,
    #[prost(string, tag = "6")]
    pub status: String,
    #[prost(double, tag = "7")]
    pub progress: f64,
    #[prost(map = "string, message", tag = "8")]
    pub files: HashMap<String, ProviderFile>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Entry {
    #[prost(string, tag = "1")]
    pub protocol: String,
    #[prost(string, tag = "2")]
    pub info_hash: String,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(string, tag = "4")]
    pub original_filename: String,
    #[prost(string, tag = "7")]
    pub magnet: String,
    #[prost(string, tag = "10")]
    pub active_provider: String,
    #[prost(map = "string, message", tag = "11")]
    pub providers: HashMap<String, ProviderEntry>,
    #[prost(map = "string, message", tag = "12")]
    pub files: HashMap<String, File>,
    #[prost(string, tag = "14")]
    pub status: String,
    #[prost(bool, tag = "18")]
    pub is_complete: bool,
    #[prost(string, tag = "20")]
    pub category: String,
    #[prost(int64, tag = "25")]
    pub added_on: i64,
    #[prost(string, tag = "32")]
    pub action: String,
}

#[derive(Clone, PartialEq, Message)]
struct Item {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(map = "string, message", tag = "2")]
    files: HashMap<String, File>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    V25,
    V272,
}

/// How Decypharr came to know a torrent, which decides the paths it keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// An Arr sent it: only file names.
    Grabbed,
    /// It was in the account: full paths at `TorBox`, only names at Real-Debrid.
    Synced,
}

/// A torrent at a service.
pub struct Torrent<'a> {
    pub hash: &'a str,
    pub name: &'a str,
    pub category: &'a str,
    pub origin: Origin,
    /// `torbox` or `realdebrid`, also the account's name.
    pub service: &'a str,
    pub remote_id: &'a str,
    /// Id, path and size of each file the service serves.
    pub files: &'a [(String, String, u64)],
}

#[derive(Clone)]
pub struct Store {
    version: Version,
    entries: BTreeMap<String, Entry>,
    items: BTreeMap<String, Item>,
}

impl Store {
    pub const fn new(version: Version) -> Self {
        Self {
            version,
            entries: BTreeMap::new(),
            items: BTreeMap::new(),
        }
    }

    /// Adds an entry and returns the names of its files. The mount shows them below a folder
    /// named like the torrent.
    pub fn add(&mut self, torrent: &Torrent<'_>) -> Vec<String> {
        let added_on = 1_790_000_000 + i64::try_from(self.entries.len()).unwrap() * 60;
        let (mut files, mut held) = (HashMap::new(), HashMap::new());
        for (n, (id, path, size)) in torrent.files.iter().enumerate() {
            // Two files of one name leave only the later one, as in Decypharr.
            let name = path.rsplit('/').next().unwrap().to_owned();
            let full = torrent.service == "torbox" && torrent.origin == Origin::Synced;
            let provider = ProviderFile {
                id: id.clone(),
                link: format!("https://files.example/placeholder-link-{id}"),
                path: if full { path.clone() } else { name.clone() },
            };
            held.insert(name.clone(), provider);
            let stable = format!("{:016x}", n + self.entries.len() * 1000);
            let file = File {
                name: name.clone(),
                added_on,
                size: i64::try_from(*size).unwrap(),
                info_hash: torrent.hash.to_owned(),
                id: match self.version {
                    Version::V25 => String::new(),
                    Version::V272 => stable,
                },
                ..File::default()
            };
            files.insert(name, file);
        }
        let mut names: Vec<String> = files.keys().cloned().collect();
        names.sort();
        let provider = ProviderEntry {
            provider: torrent.service.to_owned(),
            id: torrent.remote_id.to_owned(),
            added_at: added_on,
            status: "downloaded".to_owned(),
            progress: 1.0,
            files: held,
        };
        let entry = Entry {
            protocol: "torrent".to_owned(),
            info_hash: torrent.hash.to_owned(),
            name: torrent.name.to_owned(),
            original_filename: torrent.name.to_owned(),
            magnet: format!("magnet:?xt=urn:btih:{}", torrent.hash),
            active_provider: torrent.service.to_owned(),
            providers: HashMap::from([(torrent.service.to_owned(), provider)]),
            files: files.clone(),
            status: "downloaded".to_owned(),
            is_complete: true,
            category: torrent.category.to_owned(),
            added_on,
            action: "symlink".to_owned(),
        };
        self.entries.insert(torrent.hash.to_owned(), entry);
        let item = self.items.entry(torrent.name.to_owned()).or_default();
        torrent.name.clone_into(&mut item.name);
        item.files.extend(files);
        names
    }

    /// Shows the files of entry `hash` in `folder` too, as an earlier folder setting did.
    pub fn show(&mut self, folder: &str, hash: &str) {
        let files = self.entries[hash].files.clone();
        let item = self.items.entry(folder.to_owned()).or_default();
        folder.clone_into(&mut item.name);
        item.files.extend(files);
    }

    pub fn entry(&mut self, hash: &str) -> &mut Entry {
        self.entries.get_mut(hash).unwrap()
    }

    /// The row that the mount reads for a file.
    pub fn row(&mut self, folder: &str, name: &str) -> &mut File {
        let item = self.items.get_mut(folder).unwrap();
        item.files.get_mut(name).unwrap()
    }

    /// The path and query of the signed link to a file.
    pub fn signed(&self, hash: &str, name: &str) -> String {
        use hmac::{KeyInit as _, Mac as _};
        let id = &self.entries[hash].files[name].id;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(format!("{hash}/{id}").as_bytes());
        let mut hex = String::new();
        for byte in mac.finalize().into_bytes() {
            write!(hex, "{byte:02x}").unwrap();
        }
        format!("/stream/{hash}/{id}/{name}?s={hex}")
    }

    pub fn write(&self, dir: &Path, config: &Value) {
        fs::create_dir_all(dir.join("db")).unwrap();
        fs::write(dir.join("config.json"), config.to_string()).unwrap();
        let entries = self.entries.iter().map(|(key, entry)| {
            let attributes = [
                ("category", entry.category.as_str()),
                ("name", entry.name.as_str()),
                ("protocol", "torrent"),
                ("provider", entry.active_provider.as_str()),
            ];
            record(key, &attributes, &entry.encode_to_vec())
        });
        fs::write(dir.join("db/entries.db"), log(entries)).unwrap();
        let items = self.items.iter();
        let items = items.map(|(key, item)| record(key, &[], &item.encode_to_vec()));
        fs::write(dir.join("db/items.db"), log(items)).unwrap();
    }
}

/// The settings of an install with one account at each service.
pub fn config(torbox: &str, real_debrid: &str, mount: &str) -> Value {
    json!({
        "app_url": "http://old.example",
        "debrids": [
            {"provider": "torbox", "name": "torbox", "api_key": torbox},
            {"provider": "realdebrid", "name": "realdebrid", "api_key": real_debrid}
        ],
        "arrs": [{"name": "tv", "host": "http://sonarr:8989", "token": "placeholder-sonarr"}],
        "categories": ["tv", "movies"],
        "folder_naming": "filename",
        "mount": {"type": "dfs", "mount_path": mount},
        "strm": {"enabled": true, "path": "/export", "secret": SECRET}
    })
}

/// An `appendstore` file of version 5.
fn log(records: impl Iterator<Item = Vec<u8>>) -> Vec<u8> {
    let mut out = b"HYBR".to_vec();
    out.extend(5_u32.to_le_bytes());
    out.extend([0; 8]);
    out.extend(records.flatten());
    out
}

fn record(key: &str, attributes: &[(&str, &str)], value: &[u8]) -> Vec<u8> {
    let len = |bytes: &[u8]| u32::try_from(bytes.len()).unwrap().to_le_bytes();
    let mut attrs = Vec::new();
    if !attributes.is_empty() {
        attrs.extend(u32::try_from(attributes.len()).unwrap().to_le_bytes());
    }
    for (name, value) in attributes {
        attrs.extend(u16::try_from(name.len()).unwrap().to_le_bytes());
        attrs.extend(len(value.as_bytes()));
        attrs.extend(name.as_bytes());
        attrs.extend(value.as_bytes());
    }
    // Flags, then the lengths and contents of key, attributes and value.
    let mut body = vec![0; 4];
    body.extend(len(key.as_bytes()));
    body.extend(len(&attrs));
    body.extend(len(value));
    body.extend(key.as_bytes());
    body.extend(attrs);
    body.extend(value);
    let crc = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&body);
    body.extend(crc.to_le_bytes());
    let mut out = len(&body).to_vec();
    out.extend(body);
    out
}

/// The hash of every file below `dir`.
pub fn snapshot(dir: &Path) -> BTreeMap<PathBuf, [u8; 32]> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let hash = Sha256::digest(fs::read(&path).unwrap()).into();
                files.insert(path, hash);
            }
        }
    }
    files
}

/// Both services, each with a few torrents, and the old library that names them.
pub struct Services {
    pub torbox: FakeDebrid,
    pub real_debrid: FakeDebrid,
    pub store: Store,
    /// Old path, content, and the file's index in it.
    pub played: Vec<(String, Pack, u32)>,
    /// A video that the mount hides behind a newer torrent of the same names. Only a signed
    /// link leads to it, so 2.5 has none.
    pub hidden: Option<Pack>,
    /// The path and account name of the item to lose, and its id.
    pub lost: (String, String),
}

impl Services {
    /// `other_hash`: `TorBox` shows one torrent under another hash than the one that was added.
    pub async fn start(version: Version, other_hash: bool) -> Self {
        let torbox = FakeDebrid::torbox().await.unwrap();
        let real_debrid = FakeDebrid::real_debrid().await.unwrap();
        let mut store = Store::new(version);
        let mut played = Vec::new();
        let mut lost = None;
        let video = |f: &&PackFile| is_video(f.path.last().unwrap());
        let cases = [
            (
                &torbox,
                "torbox",
                Pack::season("301", 2, 3_000_000),
                Origin::Grabbed,
                "tv",
            ),
            (
                &torbox,
                "torbox",
                Pack::season("302", 2, 2_000_000),
                Origin::Synced,
                "",
            ),
            (
                &torbox,
                "torbox",
                Pack::single("303.mkv", 1_500_000),
                Origin::Grabbed,
                "movies",
            ),
            (
                &real_debrid,
                "realdebrid",
                Pack::builder("305.mkv")
                    .seed(1)
                    .file("305.mkv", 600_000)
                    .build(),
                Origin::Grabbed,
                "movies",
            ),
            (
                &real_debrid,
                "realdebrid",
                Pack::single("305.mkv", 1_500_000),
                Origin::Synced,
                "movies",
            ),
            (
                &real_debrid,
                "realdebrid",
                Pack::season("306", 2, 2_000_000),
                Origin::Grabbed,
                "tv",
            ),
            (
                &real_debrid,
                "realdebrid",
                Pack::single("307.mkv", 700_000),
                Origin::Grabbed,
                "movies",
            ),
        ];
        let mut hidden = None;
        for (fake, service, pack, origin, category) in cases {
            if version == Version::V272 && pack.size() == 600_000 {
                hidden = Some(pack.clone());
            }
            if other_hash && pack.name() == "303.mkv" {
                fake.hold(&pack, Supply::Cached);
                fake.shape(&pack, Shape::OtherHash);
            }
            let torbox = service == "torbox";
            let kept: Vec<&PackFile> = pack.visible().filter(|f| torbox || video(f)).collect();
            let indexes: Vec<u32> = kept.iter().map(|f| f.index).collect();
            let id = fake.users_item_with(&pack, Stage::Ready, &indexes);
            // Numbered from 0 at `TorBox`, where a folder is always on top, and from 1 at
            // Real-Debrid, which leaves it out.
            let files: Vec<(String, String, u64)> = pack
                .visible()
                .zip(u32::from(!torbox)..)
                .filter(|(f, _)| indexes.contains(&f.index))
                .map(|(f, number)| {
                    let top = if torbox {
                        format!("{}/", pack.name())
                    } else {
                        String::new()
                    };
                    (number.to_string(), format!("{top}{}", f.joined()), f.size)
                })
                .collect();
            let names = store.add(&Torrent {
                hash: pack.hash(),
                name: pack.name(),
                category,
                origin,
                service,
                remote_id: &id,
                files: &files,
            });
            for name in names {
                // Decypharr kept the last file of a name.
                let same = |f: &&&PackFile| f.path.last() == Some(&name);
                let file = kept.iter().rfind(same).unwrap();
                let path = format!("__all__/{}/{name}", pack.name());
                if pack.name() == "307.mkv" {
                    lost = Some((path.clone(), id.clone()));
                }
                played.retain(|(older, _, _)| *older != path);
                played.push((path, pack.clone(), file.index));
            }
        }
        Self {
            torbox,
            real_debrid,
            store,
            played,
            hidden,
            lost: lost.unwrap(),
        }
    }

    pub fn requests(&self) -> usize {
        self.torbox.log().len() + self.real_debrid.log().len()
    }

    /// Nothing was added, selected, deleted or changed at either service.
    pub fn untouched(&self) {
        for fake in [&self.torbox, &self.real_debrid] {
            for call in [Call::Add, Call::Select, Call::Control] {
                assert_eq!(fake.calls(call), 0, "{call:?}");
            }
            assert!(fake.submissions().is_empty(), "something was sent to add");
            let changed = [fake.downloads_started(), fake.created(), fake.deleted()].concat();
            assert_eq!(changed, [""; 0]);
            assert_eq!(fake.touched(), []);
        }
    }
}
