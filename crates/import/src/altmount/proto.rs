//! altmount's `internal/metadata/proto/metadata.proto`, as `prost` structs written by hand
//! so the build needs no `protoc`. Tags match upstream `5d331d9`; fields the importer does
//! not read are left out and skipped by the decoder like any unknown field.

use prost::Message;

/// `Encryption` values.
pub const ENCRYPTION_NONE: i32 = 0;
pub const ENCRYPTION_RCLONE: i32 = 1;
pub const ENCRYPTION_HEADERS: i32 = 2;
pub const ENCRYPTION_AES: i32 = 3;

/// One segment of a file, with the inclusive range of its decoded bytes the file uses.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct SegmentData {
    /// Decoded bytes, or the NZB's encoded `bytes` when altmount could not read the
    /// article's yEnc header.
    #[prost(int64, tag = "1")]
    pub segment_size: i64,
    #[prost(int64, tag = "3")]
    pub start_offset: i64,
    #[prost(int64, tag = "4")]
    pub end_offset: i64,
    /// Message-ID without angle brackets.
    #[prost(string, tag = "5")]
    pub id: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct NestedSegmentSource {
    #[prost(message, repeated, tag = "1")]
    pub segments: Vec<SegmentData>,
    #[prost(bytes = "vec", tag = "2")]
    pub aes_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub aes_iv: Vec<u8>,
    #[prost(int64, tag = "4")]
    pub inner_offset: i64,
    #[prost(int64, tag = "5")]
    pub inner_length: i64,
    #[prost(int64, tag = "6")]
    pub inner_volume_size: i64,
    /// 1-based index into `FileMetadata::shared_outer_sources`; 0 means inline.
    #[prost(int32, tag = "7")]
    pub shared_outer_source_index: i32,
    /// v3 segment refs against the shared [`NzbStore`].
    #[prost(message, repeated, tag = "8")]
    pub segment_refs: Vec<SegmentRef>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ClipBoundary {
    #[prost(int64, tag = "1")]
    pub byte_len: i64,
}

/// Consecutive segments missing on every provider.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct HoleRun {
    #[prost(int64, tag = "1")]
    pub start_segment: i64,
    #[prost(int64, tag = "2")]
    pub count: i64,
}

/// One virtual file. Its name is the `.meta` file's name.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct FileMetadata {
    #[prost(int64, tag = "1")]
    pub file_size: i64,
    #[prost(string, tag = "2")]
    pub source_nzb_path: String,
    #[prost(int64, tag = "4")]
    pub created_at: i64,
    #[prost(int64, tag = "5")]
    pub modified_at: i64,
    #[prost(int32, tag = "8")]
    pub encryption: i32,
    /// v1: the segments, inline.
    #[prost(message, repeated, tag = "9")]
    pub segment_data: Vec<SegmentData>,
    #[prost(bytes = "vec", tag = "10")]
    pub aes_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "11")]
    pub aes_iv: Vec<u8>,
    #[prost(int64, tag = "12")]
    pub release_date: i64,
    /// An id kept from an nzbdav install; a `.meta.id` sidecar overrides it.
    #[prost(string, tag = "14")]
    pub nzbdav_id: String,
    #[prost(message, repeated, tag = "15")]
    pub nested_sources: Vec<NestedSegmentSource>,
    /// Deduplicated outer sources referenced by 1-based `shared_outer_source_index`.
    #[prost(message, repeated, tag = "16")]
    pub shared_outer_sources: Vec<NestedSegmentSource>,
    #[prost(message, repeated, tag = "17")]
    pub clip_boundaries: Vec<ClipBoundary>,
    /// v3: the shared [`NzbStore`] the refs and runs index.
    #[prost(string, tag = "18")]
    pub store_ref: String,
    #[prost(message, repeated, tag = "19")]
    pub segment_refs: Vec<SegmentRef>,
    #[prost(message, repeated, tag = "20")]
    pub segment_runs: Vec<SegmentRun>,
    #[prost(message, repeated, tag = "21")]
    pub known_holes: Vec<HoleRun>,
}

/// The NZB of a release, zstd-compressed in a `.nzbz` file.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct NzbStore {
    #[prost(message, repeated, tag = "1")]
    pub files: Vec<NzbFileEntry>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct NzbFileEntry {
    #[prost(string, tag = "1")]
    pub subject: String,
    #[prost(string, tag = "2")]
    pub poster: String,
    #[prost(int64, tag = "3")]
    pub date: i64,
    #[prost(string, repeated, tag = "4")]
    pub groups: Vec<String>,
    #[prost(message, repeated, tag = "5")]
    pub segments: Vec<NzbSeg>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct NzbSeg {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(int32, tag = "2")]
    pub number: i32,
    /// Encoded bytes, as the NZB lists them.
    #[prost(int64, tag = "3")]
    pub bytes: i64,
}

/// A segment by its index in the store's files, in order, then their segments.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct SegmentRef {
    #[prost(int64, tag = "1")]
    pub store_index: i64,
    #[prost(int64, tag = "2")]
    pub start_offset: i64,
    #[prost(int64, tag = "3")]
    pub end_offset: i64,
    /// 0 means the NZB's encoded `bytes`.
    #[prost(int64, tag = "4")]
    pub decoded_bytes: i64,
}

/// `count` whole segments from `base_store_index` on, each `decoded_bytes` long.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct SegmentRun {
    #[prost(int64, tag = "1")]
    pub base_store_index: i64,
    #[prost(int64, tag = "2")]
    pub count: i64,
    /// 0 means the NZB's encoded `bytes`.
    #[prost(int64, tag = "3")]
    pub decoded_bytes: i64,
}
