//! Hand-written `prost` types for Decypharr's `pkg/storage/storage.proto` (`v2.5`–`v2.7.2`).
//!
//! Only the fields the importer reads are declared; proto3 skips unknown fields cleanly
//! and defaults `FileProto.id` (field 10, added after v2.5) to empty when absent.

use std::collections::HashMap;

use prost::Message as _;

const CORRUPT: &str = "corrupt protobuf record";
/// Maximum protobuf fields walked across a single decoded record.
const MAX_PROTO_FIELDS: usize = 250_000;

/// The length-delimited fields of a message to look into, each with those of its own.
struct Nested(&'static [(u32, Self)]);

/// A map entry, whose own fields count but not those of its value.
const MAP: Nested = Nested(&[]);
/// `EntryItemProto`: its files.
const ITEM: Nested = Nested(&[(2, MAP)]);
/// `EntryProto`: its files, and the accounts that hold it with the files of each.
const ENTRY: Nested = Nested(&[(12, MAP), (11, Nested(&[(2, Nested(&[(8, MAP)]))]))]);

/// Counts wire fields before decoding, so crafted protobuf payloads cannot trigger
/// unbounded map/string allocations.
fn check_proto_budget(buf: &[u8], nested: &Nested) -> Result<(), &'static str> {
    count_fields(buf, nested, &mut 0)
}

fn count_fields(mut buf: &[u8], nested: &Nested, fields: &mut usize) -> Result<(), &'static str> {
    let ctx = prost::encoding::DecodeContext::default();
    while !buf.is_empty() {
        let (tag, wire_type) = prost::encoding::decode_key(&mut buf).map_err(|_| CORRUPT)?;
        *fields += 1;
        if *fields > MAX_PROTO_FIELDS {
            return Err("protobuf record exceeds field limit");
        }
        let inside = nested.0.iter().find(|(known, _)| *known == tag);
        if let Some((_, inside)) = inside
            && wire_type == prost::encoding::WireType::LengthDelimited
        {
            let len = prost::encoding::decode_varint(&mut buf)
                .ok()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n <= buf.len())
                .ok_or(CORRUPT)?;
            let (inner, rest) = buf.split_at(len);
            buf = rest;
            count_fields(inner, inside, fields)?;
        } else {
            prost::encoding::skip_field(wire_type, tag, &mut buf, ctx.clone())
                .map_err(|_| CORRUPT)?;
        }
    }
    Ok(())
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FileProto {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub path: String,
    #[prost(int64, tag = "3")]
    pub added_on_unix: i64,
    #[prost(int64, tag = "4")]
    pub size: i64,
    #[prost(int64, tag = "5")]
    pub byte_range_start: i64,
    #[prost(int64, tag = "6")]
    pub byte_range_end: i64,
    #[prost(bool, tag = "7")]
    pub has_byte_range: bool,
    #[prost(bool, tag = "8")]
    pub deleted: bool,
    #[prost(string, tag = "9")]
    pub info_hash: String,
    /// Added after v2.5; empty on v2.5 installs.
    #[prost(string, tag = "10")]
    pub id: String,
}

/// A file as one account holds it.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ProviderFileProto {
    /// The service's id of the file.
    #[prost(string, tag = "1")]
    pub id: String,
    /// A delivery link is a secret, so [`decode_entry`] keeps only whether there is one.
    #[prost(string, tag = "2")]
    pub link: String,
    /// Often only the file name, without the folders the service lists.
    #[prost(string, tag = "3")]
    pub path: String,
}

/// An entry as one account holds it.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ProviderEntryProto {
    /// The service's id of the item.
    #[prost(string, tag = "2")]
    pub id: String,
    #[prost(int64, tag = "3")]
    pub added_at_unix: i64,
    #[prost(string, tag = "6")]
    pub status: String,
    #[prost(map = "string, message", tag = "8")]
    pub files: HashMap<String, ProviderFileProto>,
    #[prost(int64, tag = "9")]
    pub downloaded_at_unix: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct EntryProto {
    #[prost(string, tag = "1")]
    pub protocol: String,
    #[prost(string, tag = "2")]
    pub info_hash: String,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(string, tag = "4")]
    pub original_filename: String,
    #[prost(int64, tag = "5")]
    pub size: i64,
    #[prost(int64, tag = "6")]
    pub bytes: i64,
    #[prost(string, tag = "7")]
    pub magnet: String,
    /// The name of the account it is served from.
    #[prost(string, tag = "10")]
    pub active_provider: String,
    /// By account name.
    #[prost(map = "string, message", tag = "11")]
    pub providers: HashMap<String, ProviderEntryProto>,
    #[prost(map = "string, message", tag = "12")]
    pub files: HashMap<String, FileProto>,
    #[prost(string, tag = "13")]
    pub state: String,
    #[prost(string, tag = "14")]
    pub status: String,
    #[prost(bool, tag = "18")]
    pub is_complete: bool,
    #[prost(bool, tag = "19")]
    pub bad: bool,
    #[prost(string, tag = "20")]
    pub category: String,
    #[prost(string, tag = "22")]
    pub mount_path: String,
    #[prost(string, tag = "23")]
    pub save_path: String,
    #[prost(string, tag = "24")]
    pub content_path: String,
    #[prost(int64, tag = "25")]
    pub added_on_unix: i64,
    #[prost(int64, tag = "26")]
    pub created_at_unix: i64,
    #[prost(int64, tag = "27")]
    pub updated_at_unix: i64,
    #[prost(int64, tag = "28")]
    pub completed_at_unix: i64,
    #[prost(string, tag = "32")]
    pub action: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct EntryItemProto {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(map = "string, message", tag = "2")]
    pub files: HashMap<String, FileProto>,
    #[prost(int64, tag = "3")]
    pub size: i64,
}

/// The first field of an entry.
#[derive(Clone, PartialEq, prost::Message)]
struct Protocol {
    #[prost(string, tag = "1")]
    name: String,
}

/// The message without its fields `dropped`.
fn without(mut buf: &[u8], dropped: u32) -> Result<Vec<u8>, &'static str> {
    let ctx = prost::encoding::DecodeContext::default();
    let mut kept = Vec::new();
    while !buf.is_empty() {
        let field = buf;
        let (tag, wire_type) = prost::encoding::decode_key(&mut buf).map_err(|_| CORRUPT)?;
        prost::encoding::skip_field(wire_type, tag, &mut buf, ctx.clone()).map_err(|_| CORRUPT)?;
        if tag != dropped {
            kept.extend_from_slice(&field[..field.len() - buf.len()]);
        }
    }
    Ok(kept)
}

/// A Usenet entry comes without accounts: Decypharr stores one for each of its files, and
/// each has all of the files again.
pub fn decode_entry(buf: &[u8]) -> Result<EntryProto, &'static str> {
    let protocol = Protocol::decode(buf).map_err(|_| CORRUPT)?.name;
    let usenet = protocol.eq_ignore_ascii_case("nzb");
    let buf = if usenet { &without(buf, 11)? } else { buf };
    check_proto_budget(buf, &ENTRY)?;
    let mut entry = EntryProto::decode(buf).map_err(|_| "corrupt entry protobuf")?;
    let files = entry
        .providers
        .values_mut()
        .flat_map(|p| p.files.values_mut());
    for file in files.filter(|file| !file.link.is_empty()) {
        "x".clone_into(&mut file.link);
    }
    Ok(entry)
}

impl EntryProto {
    /// Whether an account stored a link that still serves the file `name`.
    pub fn has_link(&self, name: &str) -> bool {
        let mut held = self.providers.values().filter_map(|p| p.files.get(name));
        held.any(|file| !file.link.is_empty())
    }
}

pub fn decode_entry_item(buf: &[u8]) -> Result<EntryItemProto, &'static str> {
    check_proto_budget(buf, &ITEM)?;
    EntryItemProto::decode(buf).map_err(|_| "corrupt item protobuf")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delivery_link_is_known_but_not_kept() {
        let file = |link: &str| ProviderFileProto {
            link: link.to_owned(),
            ..ProviderFileProto::default()
        };
        let files = [("1", file("https://placeholder-link")), ("2", file(""))];
        let account = ProviderEntryProto {
            files: files.map(|(name, file)| (name.to_owned(), file)).into(),
            ..ProviderEntryProto::default()
        };
        let entry = EntryProto {
            providers: HashMap::from([("a".to_owned(), account)]),
            ..EntryProto::default()
        };
        let entry = decode_entry(&entry.encode_to_vec()).unwrap();
        assert!(entry.has_link("1") && !entry.has_link("2") && !entry.has_link("3"));
        assert!(!format!("{entry:?}").contains("placeholder"));
    }

    #[test]
    fn a_large_usenet_pack_is_read_without_its_accounts() {
        let names = || (0..400).map(|n: u32| n.to_string());
        let account = ProviderEntryProto {
            files: names().map(|n| (n, ProviderFileProto::default())).collect(),
            ..ProviderEntryProto::default()
        };
        let mut entry = EntryProto {
            protocol: "nzb".to_owned(),
            files: names().map(|n| (n, FileProto::default())).collect(),
            providers: names().map(|n| (n, account.clone())).collect(),
            category: "tv".to_owned(),
            ..EntryProto::default()
        };
        let stored = entry.encode_to_vec();
        entry.providers.clear();
        assert_eq!(decode_entry(&stored), Ok(entry.clone()));
        // One of a service needs them, so there the limit counts them.
        entry.protocol = "torrent".to_owned();
        entry.providers = names().map(|n| (n, account.clone())).collect();
        assert!(decode_entry(&entry.encode_to_vec()).is_err());
    }

    #[test]
    fn the_field_limit_counts_the_files_of_every_account() {
        let entry = |accounts: usize, files: usize| {
            let files: HashMap<_, _> = (0..files)
                .map(|n| (n.to_string(), ProviderFileProto::default()))
                .collect();
            let account = ProviderEntryProto {
                files,
                ..ProviderEntryProto::default()
            };
            EntryProto {
                providers: (0..accounts)
                    .map(|n| (n.to_string(), account.clone()))
                    .collect(),
                ..EntryProto::default()
            }
            .encode_to_vec()
        };
        assert!(decode_entry(&entry(4, 20_000)).is_ok());
        assert_eq!(
            decode_entry(&entry(9, 20_000)),
            Err("protobuf record exceeds field limit")
        );
    }
}
