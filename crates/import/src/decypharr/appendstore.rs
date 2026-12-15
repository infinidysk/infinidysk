//! Read-only reader for Decypharr's `appendstore` (`HYBR`) v4 and v5 log files.
//!
//! Matches `github.com/sirrobot01/appendstore` v0.6.0 (`log.go`). Never opens for writing,
//! never truncates torn tails, and never touches compaction artifacts.

use std::collections::HashMap;
use std::fs::File as FsFile;
use std::io::{BufReader, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use crc::{CRC_32_ISCSI, Crc};

use super::{Error, MAX_DB_BYTES, verify_no_symlinks_under};

const LOG_MAGIC: &[u8; 4] = b"HYBR";
const LOG_HEADER_SIZE: u64 = 16;
const RECORD_FIXED_BODY_SIZE: usize = 16;
const RECORD_MINIMUM_LENGTH: usize = RECORD_FIXED_BODY_SIZE + 4;
const EXTENSION_HEADER_SIZE: usize = 6;

const MAX_KEY_SIZE: usize = 1 << 20;
const MAX_ATTRIBUTES_SIZE: usize = 16 << 20;
const MAX_ATTRIBUTE_COUNT: usize = 4096;
const MAX_EXTENSIONS_SIZE: usize = 16 << 20;
const MAX_VALUE_SIZE: usize = 64 << 20;
const MAX_RECORDS: usize = 5_000_000;
const MAX_LIVE_KEYS: usize = 500_000;

const COMPACTION_SUFFIXES: [&str; 4] = [
    ".compact.tmp",
    ".compact.ready",
    ".compact.backup",
    ".compact",
];

const CRC32C: Crc<u32> = Crc::<u32>::new(&CRC_32_ISCSI);

/// One live (non-tombstoned) record indexed by its latest position in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveEntry {
    pub value_offset: u64,
    pub value_len: usize,
    pub attributes: HashMap<String, String>,
}

/// Index built by sequentially validating every record of an `appendstore` log.
#[derive(Debug)]
pub struct StoreIndex {
    pub version: u32,
    pub entries: HashMap<String, LiveEntry>,
    path: PathBuf,
}

impl StoreIndex {
    /// Checks for compaction artifacts, validates containment inside `root_canon`, and
    /// scans the log sequentially.
    pub fn open(root_canon: &Path, path: &Path, name: &'static str) -> Result<Self, Error> {
        for suffix in COMPACTION_SUFFIXES {
            let mut os = path.as_os_str().to_owned();
            os.push(suffix);
            let artifact = PathBuf::from(os);
            match std::fs::symlink_metadata(&artifact) {
                Ok(_) => return Err(Error::PendingCompaction { name }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(Error::Io {
                        path: artifact,
                        source,
                    });
                }
            }
        }

        if let Err(err) = verify_no_symlinks_under(root_canon, path) {
            return Err(match err.kind() {
                std::io::ErrorKind::NotFound => Error::NoDatabase(path.to_owned()),
                std::io::ErrorKind::InvalidData => Error::Database {
                    name,
                    reason: "database path traverses a symlink",
                },
                std::io::ErrorKind::PermissionDenied => Error::Database {
                    name,
                    reason: "database path lies outside source root",
                },
                _ => Error::Io {
                    path: path.to_owned(),
                    source: err,
                },
            });
        }

        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::NoDatabase(path.to_owned()));
            }
            Err(source) => {
                return Err(Error::Io {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        if !meta.file_type().is_file() {
            return Err(Error::Database {
                name,
                reason: "database path is not a regular file",
            });
        }
        let resolved = std::fs::canonicalize(path).map_err(|source| Error::Io {
            path: path.to_owned(),
            source,
        })?;
        if !resolved.starts_with(root_canon) {
            return Err(Error::Database {
                name,
                reason: "database path lies outside source root",
            });
        }
        let file_len = meta.len();
        if file_len > MAX_DB_BYTES {
            return Err(Error::Database {
                name,
                reason: "database file exceeds size limit",
            });
        }

        let file = FsFile::open(&resolved).map_err(|source| Error::Io {
            path: resolved.clone(),
            source,
        })?;
        let mut reader = BufReader::with_capacity(256 << 10, file);
        let (version, _total_records, entries) = scan_reader(&mut reader, file_len, name)?;
        Ok(Self {
            version,
            entries,
            path: resolved,
        })
    }

    /// Opens one reusable handle for sequential reads across many entries.
    pub fn open_reader(&self) -> Result<FsFile, Error> {
        FsFile::open(&self.path).map_err(|source| Error::Io {
            path: self.path.clone(),
            source,
        })
    }
}

pub fn read_value_from(
    file: &mut FsFile,
    entry: &LiveEntry,
    name: &'static str,
) -> Result<Vec<u8>, Error> {
    if entry.value_len > MAX_VALUE_SIZE {
        return Err(Error::Database {
            name,
            reason: "record value exceeds size limit",
        });
    }
    file.seek(SeekFrom::Start(entry.value_offset))
        .map_err(|_| Error::Database {
            name,
            reason: "failed to seek to record value",
        })?;
    let mut buf = vec![0u8; entry.value_len];
    file.read_exact(&mut buf).map_err(|_| Error::Database {
        name,
        reason: "unexpected EOF reading record value",
    })?;
    Ok(buf)
}

/// Pure in-memory scanner used by unit tests and file loading.
#[cfg(test)]
pub fn scan_bytes(
    data: &[u8],
    name: &'static str,
) -> Result<(u32, u64, HashMap<String, LiveEntry>), Error> {
    let mut cursor = std::io::Cursor::new(data);
    scan_reader(&mut cursor, data.len() as u64, name)
}

fn scan_reader<R: std::io::Read>(
    reader: &mut R,
    file_len: u64,
    name: &'static str,
) -> Result<(u32, u64, HashMap<String, LiveEntry>), Error> {
    if file_len < LOG_HEADER_SIZE {
        return Err(Error::Database {
            name,
            reason: "truncated appendstore header",
        });
    }
    let mut header = [0u8; 16];
    reader
        .read_exact(&mut header)
        .map_err(|_| Error::Database {
            name,
            reason: "truncated appendstore header",
        })?;
    if &header[0..4] != LOG_MAGIC {
        return Err(Error::Database {
            name,
            reason: "invalid appendstore magic",
        });
    }
    let version = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    match version {
        0 => {
            return Err(Error::Database {
                name,
                reason: "invalid appendstore version 0",
            });
        }
        4 => {}
        5 => {
            let incompatible = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
            if incompatible != 0 {
                return Err(Error::Database {
                    name,
                    reason: "unsupported appendstore incompatible feature bits",
                });
            }
        }
        _ => return Err(Error::UnsupportedDbVersion { name, version }),
    }

    let mut pos = LOG_HEADER_SIZE;
    let mut total_records = 0u64;
    let mut entries: HashMap<String, LiveEntry> = HashMap::new();
    let mut len_buf = [0u8; 4];
    let mut fixed = [0u8; RECORD_FIXED_BODY_SIZE];
    let mut key_buf = Vec::new();
    let mut attr_buf = Vec::new();
    let mut ext_buf = Vec::new();
    let mut scratch = vec![0u8; 32 * 1024];

    while pos < file_len {
        total_records += 1;
        if total_records > MAX_RECORDS as u64 {
            return Err(Error::Database {
                name,
                reason: "record count exceeds limit",
            });
        }
        if file_len - pos < 4 {
            return Err(Error::Database {
                name,
                reason: "torn tail at record length",
            });
        }
        reader
            .read_exact(&mut len_buf)
            .map_err(|_| Error::Database {
                name,
                reason: "torn tail at record length",
            })?;
        pos += 4;

        let record_len = u32::from_le_bytes(len_buf) as usize;
        if record_len < RECORD_MINIMUM_LENGTH {
            return Err(Error::Database {
                name,
                reason: "invalid record length",
            });
        }
        if (record_len as u64) > file_len - pos {
            return Err(Error::Database {
                name,
                reason: "torn tail inside record",
            });
        }

        reader.read_exact(&mut fixed).map_err(|_| Error::Database {
            name,
            reason: "torn tail at record header",
        })?;
        let mut digest = CRC32C.digest();
        digest.update(&fixed);

        let deleted = (fixed[0] & 1) != 0;
        let key_len = u32::from_le_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]) as usize;
        let attr_len = u32::from_le_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]) as usize;
        let val_len = u32::from_le_bytes([fixed[12], fixed[13], fixed[14], fixed[15]]) as usize;

        if key_len > MAX_KEY_SIZE || attr_len > MAX_ATTRIBUTES_SIZE || val_len > MAX_VALUE_SIZE {
            return Err(Error::Database {
                name,
                reason: "record field exceeds size limit",
            });
        }
        let known = RECORD_MINIMUM_LENGTH
            .checked_add(key_len)
            .and_then(|n| n.checked_add(attr_len))
            .and_then(|n| n.checked_add(val_len))
            .ok_or(Error::Database {
                name,
                reason: "record field lengths overflow",
            })?;
        if known > record_len {
            return Err(Error::Database {
                name,
                reason: "record field lengths exceed record length",
            });
        }
        let ext_len = record_len - known;
        if ext_len > MAX_EXTENSIONS_SIZE {
            return Err(Error::Database {
                name,
                reason: "record extensions exceed size limit",
            });
        }
        if version == 4 && ext_len != 0 {
            return Err(Error::Database {
                name,
                reason: "v4 record contains unexpected extension bytes",
            });
        }

        key_buf.resize(key_len, 0);
        reader
            .read_exact(&mut key_buf)
            .map_err(|_| Error::Database {
                name,
                reason: "torn tail in record key",
            })?;
        digest.update(&key_buf);

        attr_buf.resize(attr_len, 0);
        reader
            .read_exact(&mut attr_buf)
            .map_err(|_| Error::Database {
                name,
                reason: "torn tail in record attributes",
            })?;
        digest.update(&attr_buf);

        let value_offset = pos
            .checked_add(RECORD_FIXED_BODY_SIZE as u64)
            .and_then(|n| n.checked_add(key_len as u64))
            .and_then(|n| n.checked_add(attr_len as u64))
            .ok_or(Error::Database {
                name,
                reason: "record offset overflow",
            })?;

        // Stream value bytes into CRC32C without retaining them in memory.
        let mut remaining = val_len;
        while remaining > 0 {
            let chunk = remaining.min(scratch.len());
            reader
                .read_exact(&mut scratch[..chunk])
                .map_err(|_| Error::Database {
                    name,
                    reason: "torn tail in record value",
                })?;
            digest.update(&scratch[..chunk]);
            remaining -= chunk;
        }

        ext_buf.resize(ext_len, 0);
        if ext_len > 0 {
            reader
                .read_exact(&mut ext_buf)
                .map_err(|_| Error::Database {
                    name,
                    reason: "torn tail in record extensions",
                })?;
            digest.update(&ext_buf);
        }

        let mut crc_buf = [0u8; 4];
        reader
            .read_exact(&mut crc_buf)
            .map_err(|_| Error::Database {
                name,
                reason: "torn tail at record checksum",
            })?;
        let want_crc = u32::from_le_bytes(crc_buf);
        let got_crc = digest.finalize();
        if got_crc != want_crc {
            return Err(Error::Database {
                name,
                reason: "CRC32C checksum mismatch",
            });
        }

        validate_extensions(&ext_buf).map_err(|reason| Error::Database { name, reason })?;

        let key = std::str::from_utf8(&key_buf)
            .map_err(|_| Error::Database {
                name,
                reason: "record key is not valid UTF-8",
            })?
            .to_owned();

        if deleted {
            entries.remove(&key);
        } else {
            let attributes =
                decode_attributes(&attr_buf).map_err(|reason| Error::Database { name, reason })?;
            if !entries.contains_key(&key) && entries.len() >= MAX_LIVE_KEYS {
                return Err(Error::Database {
                    name,
                    reason: "live key count exceeds limit",
                });
            }
            entries.insert(
                key,
                LiveEntry {
                    value_offset,
                    value_len: val_len,
                    attributes,
                },
            );
        }

        pos = pos.checked_add(record_len as u64).ok_or(Error::Database {
            name,
            reason: "log offset overflow",
        })?;
    }

    Ok((version, total_records, entries))
}

fn validate_extensions(extensions: &[u8]) -> Result<(), &'static str> {
    let mut pos = 0usize;
    while pos < extensions.len() {
        if extensions.len() - pos < EXTENSION_HEADER_SIZE {
            return Err("truncated record extension entry");
        }
        let len = u32::from_le_bytes([
            extensions[pos + 2],
            extensions[pos + 3],
            extensions[pos + 4],
            extensions[pos + 5],
        ]) as usize;
        pos += EXTENSION_HEADER_SIZE;
        if len > extensions.len() - pos {
            return Err("record extension length exceeds area");
        }
        pos += len;
    }
    Ok(())
}

fn decode_attributes(buf: &[u8]) -> Result<HashMap<String, String>, &'static str> {
    if buf.is_empty() {
        return Ok(HashMap::new());
    }
    if buf.len() < 4 {
        return Err("attribute block is too short");
    }
    let count = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if count > MAX_ATTRIBUTE_COUNT {
        return Err("attribute count exceeds limit");
    }
    let mut attrs = HashMap::with_capacity(count.min(64));
    let mut pos = 4usize;
    for _ in 0..count {
        if buf.len() - pos < 6 {
            return Err("truncated attribute header");
        }
        let klen = u16::from_le_bytes([buf[pos], buf[pos + 1]]) as usize;
        let vlen =
            u32::from_le_bytes([buf[pos + 2], buf[pos + 3], buf[pos + 4], buf[pos + 5]]) as usize;
        pos += 6;
        if klen == 0 || klen > buf.len() - pos {
            return Err("invalid attribute name length");
        }
        let key = std::str::from_utf8(&buf[pos..pos + klen])
            .map_err(|_| "attribute name is not valid UTF-8")?
            .to_owned();
        pos += klen;
        if vlen > buf.len() - pos {
            return Err("truncated attribute value");
        }
        let val = std::str::from_utf8(&buf[pos..pos + vlen])
            .map_err(|_| "attribute value is not valid UTF-8")?
            .to_owned();
        pos += vlen;
        if attrs.insert(key, val).is_some() {
            return Err("duplicate attribute name");
        }
    }
    if pos != buf.len() {
        return Err("trailing bytes in attribute block");
    }
    Ok(attrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_record(
        key: &str,
        attrs: &[(&str, &str)],
        val: &[u8],
        deleted: bool,
        extensions: &[u8],
    ) -> Vec<u8> {
        let mut attr_bytes = Vec::new();
        attr_bytes.extend_from_slice(&u32::try_from(attrs.len()).unwrap().to_le_bytes());
        for (k, v) in attrs {
            attr_bytes.extend_from_slice(&u16::try_from(k.len()).unwrap().to_le_bytes());
            attr_bytes.extend_from_slice(&u32::try_from(v.len()).unwrap().to_le_bytes());
            attr_bytes.extend_from_slice(k.as_bytes());
            attr_bytes.extend_from_slice(v.as_bytes());
        }
        let record_len =
            RECORD_MINIMUM_LENGTH + key.len() + attr_bytes.len() + val.len() + extensions.len();
        let mut out = Vec::with_capacity(4 + record_len);
        out.extend_from_slice(&u32::try_from(record_len).unwrap().to_le_bytes());
        out.push(u8::from(deleted));
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&u32::try_from(key.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&u32::try_from(attr_bytes.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&u32::try_from(val.len()).unwrap().to_le_bytes());
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(&attr_bytes);
        out.extend_from_slice(val);
        out.extend_from_slice(extensions);
        let crc = CRC32C.checksum(&out[4..]);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    fn header(version: u32, incompat: u32, ro: u32) -> Vec<u8> {
        let mut h = Vec::with_capacity(16);
        h.extend_from_slice(LOG_MAGIC);
        h.extend_from_slice(&version.to_le_bytes());
        h.extend_from_slice(&incompat.to_le_bytes());
        h.extend_from_slice(&ro.to_le_bytes());
        h
    }

    #[test]
    fn scans_v5_updates_tombstones_extensions_and_v4() {
        let mut ext = Vec::new();
        ext.extend_from_slice(&1u16.to_le_bytes());
        ext.extend_from_slice(&3u32.to_le_bytes());
        ext.extend_from_slice(b"abc");

        let mut buf = header(5, 0, 1);
        buf.extend_from_slice(&encode_record(
            "k1",
            &[("protocol", "nzb")],
            b"v1",
            false,
            &[],
        ));
        buf.extend_from_slice(&encode_record("k2", &[], b"v2", false, &ext));
        buf.extend_from_slice(&encode_record(
            "k1",
            &[("protocol", "nzb")],
            b"v1-new",
            false,
            &[],
        ));
        buf.extend_from_slice(&encode_record("k2", &[], b"", true, &[]));

        let (ver, count, map) = scan_bytes(&buf, "entries").unwrap();
        assert_eq!(ver, 5);
        assert_eq!(count, 4);
        assert_eq!(map.len(), 1);
        let k1 = &map["k1"];
        let offset = usize::try_from(k1.value_offset).unwrap();
        assert_eq!(&buf[offset..offset + k1.value_len], b"v1-new");
        assert_eq!(
            k1.attributes.get("protocol").map(String::as_str),
            Some("nzb")
        );

        // v4 with empty extensions is accepted too.
        let mut v4 = header(4, 0, 0);
        v4.extend_from_slice(&encode_record("a", &[], b"ok", false, &[]));
        let (ver, _, map) = scan_bytes(&v4, "items").unwrap();
        assert_eq!(ver, 4);
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn rejects_bad_crc_torn_tail_incompat_features_and_old_version() {
        let mut bad_crc = header(5, 0, 0);
        bad_crc.extend_from_slice(&encode_record("k", &[], b"val", false, &[]));
        *bad_crc.last_mut().unwrap() ^= 0xff;
        assert!(matches!(
            scan_bytes(&bad_crc, "entries"),
            Err(Error::Database {
                reason: "CRC32C checksum mismatch",
                ..
            })
        ));

        let mut torn = header(5, 0, 0);
        let rec = encode_record("k", &[], b"val", false, &[]);
        torn.extend_from_slice(&rec[..rec.len() - 2]);
        assert!(matches!(
            scan_bytes(&torn, "entries"),
            Err(Error::Database { .. })
        ));

        let incompat = header(5, 1, 0);
        assert!(matches!(
            scan_bytes(&incompat, "entries"),
            Err(Error::Database { .. })
        ));

        let old = header(3, 0, 0);
        assert!(matches!(
            scan_bytes(&old, "entries"),
            Err(Error::UnsupportedDbVersion { version: 3, .. })
        ));
    }
}
