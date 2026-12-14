//! One-time importer of a Decypharr Usenet library, deleted together with Decypharr
//! support.
//!
//! Reads a stopped install or consistent snapshot without writing to it, creating lock
//! files, following symlinks inside the source folder, or contacting providers or Arrs.

mod appendstore;
mod codec;
mod config;
mod meta;
mod proto;
mod survey;

use std::fs::File as FsFile;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

pub use self::config::{ArrSummary, Config, FolderNaming, ProviderCatalogSummary};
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

/// Checks that `path` is a regular file (never a symlink) whose canonical location stays
/// inside `root_canon`, then reads at most `limit` bytes.
pub(super) fn read_regular_limited(
    root_canon: &Path,
    path: &Path,
    limit: u64,
) -> std::io::Result<Vec<u8>> {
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

/// Checks that `dir` is a real directory (not a symlink) inside `root_canon`.
pub(super) fn verify_regular_dir(root_canon: &Path, dir: &Path) -> std::io::Result<PathBuf> {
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
