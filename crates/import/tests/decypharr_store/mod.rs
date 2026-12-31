//! Writes a debrid library in the files of Decypharr 2.5 and 2.7.2, for items whose ids are
//! known only while a test runs. `fixtures/decypharr/debrid-*` prove the same layout with
//! files that Decypharr itself wrote.
#![allow(dead_code)] // Each test binary uses its own part.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use crc::{CRC_32_ISCSI, Crc};
use prost::Message;
use serde_json::{Value, json};

pub const MOUNT: &str = "/mnt/decypharr";
pub const SECRET: &str = "placeholder-strm-secret";

#[derive(Clone, PartialEq, Message)]
struct File {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(int64, tag = "3")]
    added_on: i64,
    #[prost(int64, tag = "4")]
    size: i64,
    #[prost(string, tag = "9")]
    info_hash: String,
    /// Not there before 2.6.
    #[prost(string, tag = "10")]
    id: String,
}

#[derive(Clone, PartialEq, Message)]
struct ProviderFile {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, tag = "2")]
    link: String,
    #[prost(string, tag = "3")]
    path: String,
}

#[derive(Clone, PartialEq, Message)]
struct ProviderEntry {
    #[prost(string, tag = "1")]
    provider: String,
    #[prost(string, tag = "2")]
    id: String,
    #[prost(int64, tag = "3")]
    added_at: i64,
    #[prost(string, tag = "6")]
    status: String,
    #[prost(double, tag = "7")]
    progress: f64,
    #[prost(map = "string, message", tag = "8")]
    files: HashMap<String, ProviderFile>,
}

#[derive(Clone, PartialEq, Message)]
struct Entry {
    #[prost(string, tag = "1")]
    protocol: String,
    #[prost(string, tag = "2")]
    info_hash: String,
    #[prost(string, tag = "3")]
    name: String,
    #[prost(string, tag = "4")]
    original_filename: String,
    #[prost(string, tag = "7")]
    magnet: String,
    #[prost(string, tag = "10")]
    active_provider: String,
    #[prost(map = "string, message", tag = "11")]
    providers: HashMap<String, ProviderEntry>,
    #[prost(map = "string, message", tag = "12")]
    files: HashMap<String, File>,
    #[prost(string, tag = "14")]
    status: String,
    #[prost(bool, tag = "18")]
    is_complete: bool,
    #[prost(string, tag = "20")]
    category: String,
    #[prost(int64, tag = "25")]
    added_on: i64,
    #[prost(string, tag = "32")]
    action: String,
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
        let added_on = 1_790_000_000 + self.entries.len() as i64 * 60;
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

    /// The path and query of the signed link to a file.
    pub fn signed(&self, hash: &str, name: &str) -> String {
        use hmac::{KeyInit as _, Mac as _};
        let id = &self.entries[hash].files[name].id;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(format!("{hash}/{id}").as_bytes());
        let hex: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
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
