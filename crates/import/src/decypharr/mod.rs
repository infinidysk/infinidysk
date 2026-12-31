//! One-time importer of a Decypharr library, deleted together with Decypharr support: its
//! Usenet files, and those a `TorBox` or Real-Debrid account serves.
//!
//! Reads a stopped install or consistent snapshot without writing to it, creating lock
//! files, following symlinks inside the source folder, or contacting Arrs or debrid
//! services. Only apply can probe Usenet providers.

mod appendstore;
mod apply;
mod codec;
mod config;
mod convert;
mod debrid;
mod meta;
mod proto;
mod strm;
mod survey;
pub use strm::rollback_config;

use std::fs::File as FsFile;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

pub use self::apply::{Install, prepare};
pub use self::codec::{Encryption, NzbFileMeta, NzbSegmentMeta};
pub use self::config::{
    ArrSummary, Config, Debrid, FolderNaming, OWN_NAMES, ProviderCatalogSummary,
};
pub use self::convert::{ConversionError, convert};
pub use self::debrid::{Counts, DebridSurvey, Home};
pub use self::meta::{Outcome, Skip};
pub use self::survey::{LibraryLinks, Survey, survey, survey_with_library_dirs};

/// Largest `config.json` read.
pub(super) const MAX_CONFIG_BYTES: u64 = 16 << 20;
/// Largest `.meta` blob read.
pub(super) const MAX_META_BYTES: u64 = 64 << 20;
/// Largest `appendstore` log file read.
pub(super) const MAX_DB_BYTES: u64 = 512 << 20;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("writing the import: {0}")]
    Write(#[from] infinidysk_db::Error),
    #[error("encoding a metadata blob: {0}")]
    Blob(#[from] infinidysk_core::blob::Error),
    #[error(
        "Decypharr STRM requires a valid URL base, the original signing secret and unique job/file IDs in the snapshot"
    )]
    Streams,
    #[error("Decypharr metadata changed during import. Restore the stopped source and retry")]
    Changed,
    #[error("the destination content folder is missing")]
    NoContent,
    #[error("a category has too many folders of one name")]
    NoFolder,
    #[error("no Decypharr config.json at {0}")]
    NoConfig(PathBuf),
    // Never quote serde_json's error text: config.json contains provider passwords and tokens.
    #[error("Decypharr's config.json is not valid JSON")]
    Config,
    #[error("no Decypharr db folder at {0}")]
    NoDbDir(PathBuf),
    #[error("no Decypharr database at {0}")]
    NoDatabase(PathBuf),
    #[error(
        "Decypharr {name}.db uses unsupported appendstore format version {version}; upgrade a copy with Decypharr v2.5+ first"
    )]
    UnsupportedDbVersion { name: &'static str, version: u32 },
    #[error(
        "Decypharr {name}.db has unfinished compaction files beside it; open and stop a copy with Decypharr to recover it first"
    )]
    PendingCompaction { name: &'static str },
    #[error("Decypharr {name}.db could not be read: {reason}")]
    Database {
        name: &'static str,
        reason: &'static str,
    },
    #[error("no Decypharr usenet/meta folder at {0}")]
    NoMetaDir(PathBuf),
    #[error("reading {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("reading Decypharr install: {0}")]
    Task(#[from] tokio::task::JoinError),
}

/// Verifies that `path` lies lexically below `root_canon` and that no component from
/// `root_canon` down to `path` (inclusive) is a symlink or traversal segment.
pub(super) fn verify_no_symlinks_under(root_canon: &Path, path: &Path) -> std::io::Result<()> {
    let rel = path.strip_prefix(root_canon).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "path lies outside source root",
        )
    })?;
    let mut cur = root_canon.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                cur.push(part);
                let meta = std::fs::symlink_metadata(&cur)?;
                if meta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "symlink encountered inside source root",
                    ));
                }
            }
            Component::CurDir => {}
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "path lies outside source root",
                ));
            }
        }
    }
    Ok(())
}

/// Checks that `path` is a regular file (with no symlink at any component below
/// `root_canon`) whose canonical location stays inside `root_canon`, then reads at most
/// `limit` bytes.
pub(super) fn read_regular_limited(
    root_canon: &Path,
    path: &Path,
    limit: u64,
) -> std::io::Result<Vec<u8>> {
    verify_no_symlinks_under(root_canon, path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let resolved = std::fs::canonicalize(path)?;
    if !resolved.starts_with(root_canon) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "path lies outside source root",
        ));
    }
    let mut bytes = Vec::new();
    FsFile::open(&resolved)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file too large",
        ));
    }
    Ok(bytes)
}

/// Validates that `name` is a single safe POSIX path component (non-empty, not `.` or `..`,
/// no `/` or NUL). Literal backslashes are allowed because Decypharr preserves Windows
/// archive separators in Linux filenames.
pub(super) fn is_safe_component(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Checks that `dir` is a real directory inside `root_canon` with no symlink in any
/// component below `root_canon`.
pub(super) fn verify_regular_dir(root_canon: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    verify_no_symlinks_under(root_canon, dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a directory",
        ));
    }
    let resolved = std::fs::canonicalize(dir)?;
    if !resolved.starts_with(root_canon) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "directory lies outside source root",
        ));
    }
    Ok(resolved)
}
