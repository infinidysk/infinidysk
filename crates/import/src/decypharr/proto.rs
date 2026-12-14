//! Hand-written `prost` types for Decypharr's `pkg/storage/storage.proto` (`v2.5`–`v2.7.2`).
//!
//! Only the fields the importer reads are declared; proto3 skips unknown fields cleanly
//! and defaults `FileProto.id` (field 10, added after v2.5) to empty when absent.

use std::collections::HashMap;

use prost::Message as _;

/// Maximum protobuf fields walked across a single decoded record.
const MAX_PROTO_FIELDS: usize = 250_000;

/// Counts wire fields (and one nested level for map entries) before decoding so crafted
/// protobuf payloads cannot trigger unbounded map/string allocations.
fn check_proto_budget(mut buf: &[u8], nested_tags: &[u32]) -> Result<(), &'static str> {
    let mut fields = 0usize;
    let ctx = prost::encoding::DecodeContext::default();
    while !buf.is_empty() {
        let (tag, wire_type) =
            prost::encoding::decode_key(&mut buf).map_err(|_| "corrupt protobuf record")?;
        fields += 1;
        if fields > MAX_PROTO_FIELDS {
            return Err("protobuf record exceeds field limit");
        }
        if nested_tags.contains(&tag) && wire_type == prost::encoding::WireType::LengthDelimited {
            let len = prost::encoding::decode_varint(&mut buf)
                .ok()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n <= buf.len())
                .ok_or("corrupt protobuf record")?;
            let (mut inner, rest) = buf.split_at(len);
            buf = rest;
            while !inner.is_empty() {
                let (inner_tag, inner_wt) = prost::encoding::decode_key(&mut inner)
                    .map_err(|_| "corrupt protobuf record")?;
                fields += 1;
                if fields > MAX_PROTO_FIELDS {
                    return Err("protobuf record exceeds field limit");
                }
                prost::encoding::skip_field(inner_wt, inner_tag, &mut inner, ctx.clone())
                    .map_err(|_| "corrupt protobuf record")?;
            }
        } else {
            prost::encoding::skip_field(wire_type, tag, &mut buf, ctx.clone())
                .map_err(|_| "corrupt protobuf record")?;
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
    #[prost(bool, tag = "8")]
    pub is_downloading: bool,
    #[prost(string, tag = "10")]
    pub active_provider: String,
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
    #[prost(bool, tag = "29")]
    pub has_completed_at: bool,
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

pub fn decode_entry(buf: &[u8]) -> Result<EntryProto, &'static str> {
    check_proto_budget(buf, &[12])?;
    EntryProto::decode(buf).map_err(|_| "corrupt entry protobuf")
}

pub fn decode_entry_item(buf: &[u8]) -> Result<EntryItemProto, &'static str> {
    check_proto_budget(buf, &[2])?;
    EntryItemProto::decode(buf).map_err(|_| "corrupt item protobuf")
}
