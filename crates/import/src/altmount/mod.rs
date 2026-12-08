//! One-time importer of an altmount install, deleted together with altmount support.
//!
//! It reads a stopped install's folder (its `/config`) and never writes to it. Paths in
//! altmount's config and metadata are the ones altmount saw, usually inside its
//! container; [`Paths`] maps them into the folder as it is mounted here.

mod config;
mod meta;
mod proto;
mod survey;

use std::fs::File as FsFile;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use uuid::Uuid;

use self::meta::Stores;
pub use self::meta::{Format, Outcome, Skip};
pub use self::survey::{OLDEST_MIGRATION, Survey, survey};

/// Largest `.meta`, `.nzbz` or `config.yaml` read. A store holds about 80 bytes per
/// segment, so this is far above a season pack of 100 GB.
pub(super) const MAX_FILE: u64 = 64 << 20;
/// Largest `.meta.id` sidecar read: a UUID plus surrounding whitespace fits well inside.
const MAX_ID_FILE: u64 = 256;

/// Reads at most `limit` bytes from `path`; fails with `InvalidData` if larger.
pub(super) fn read_limited(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    FsFile::open(path)?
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
/// What altmount calls its config folder in its Docker image.
pub const DEFAULT_SEEN_AS: &str = "/config";
/// Folders in the metadata root that hold no virtual files.
const RESERVED: [&str; 6] = [
    ".ids",
    ".nzbs",
    ".peernet-staging",
    "_migrated",
    "corrupted_metadata",
    "patches",
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no altmount config.yaml at {0}")]
    NoConfig(PathBuf),
    // The parser's message can quote the line it failed on, which may hold a password.
    #[error("altmount's config.yaml is not valid YAML")]
    Config,
    #[error(
        "altmount's {0} {1} is not inside {2}; pass the folder altmount saw as its config folder"
    )]
    Outside(&'static str, String, PathBuf),
    #[error("no altmount metadata folder at {0}")]
    NoMetadata(PathBuf),
    #[error("no altmount database at {0}")]
    NoDatabase(PathBuf),
    #[error("reading the altmount database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("reading altmount metadata: {0}")]
    Task(#[from] tokio::task::JoinError),
}

/// Maps altmount's paths into its folder as mounted here.
#[derive(Clone, Debug)]
pub struct Paths {
    /// The folder here.
    pub dir: PathBuf,
    /// What altmount called it.
    pub seen_as: PathBuf,
}

impl Paths {
    /// `path` here, or `None` when it lies outside the folder (including through symlinks).
    /// A relative path is relative to the folder, where altmount's `config.yaml` is.
    #[must_use]
    pub fn local(&self, path: &str) -> Option<PathBuf> {
        let path = Path::new(path);
        let rest = if path.is_absolute() {
            path.strip_prefix(&self.seen_as).ok()?
        } else {
            path
        };
        if !rest.components().all(|c| matches!(c, Component::Normal(_))) {
            return None;
        }
        let root = std::fs::canonicalize(&self.dir).ok()?;
        let candidate = self.dir.join(rest);
        match std::fs::canonicalize(&candidate) {
            Ok(resolved) => resolved.starts_with(&root).then_some(resolved),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(&candidate).is_ok_and(|m| m.file_type().is_symlink()) {
                    return None;
                }
                let mut ancestor = candidate.parent()?;
                loop {
                    match std::fs::canonicalize(ancestor) {
                        Ok(resolved) => return resolved.starts_with(&root).then_some(candidate),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            ancestor = ancestor.parent()?;
                        }
                        Err(_) => return None,
                    }
                }
            }
            Err(_) => None,
        }
    }
}

/// One virtual file of the metadata tree.
#[derive(Debug)]
pub struct File {
    /// Its altmount path: `/`-separated, no leading `/`.
    pub path: String,
    /// `None` when the `.meta` could not be read.
    pub format: Option<Format>,
    /// The id an earlier nzbdav install gave it, from a `.meta.id` sidecar or the
    /// metadata, when that is a UUID.
    pub id: Option<Uuid>,
    /// An id was recorded that is no UUID.
    pub bad_id: bool,
    pub outcome: Outcome,
}

/// Every virtual file under altmount's metadata root, in path order. Symlinks and
/// files that are not `.meta` are passed over.
pub struct Walk {
    paths: Paths,
    stores: Stores,
    /// Folders left to read, as `(folder, virtual path)`, last first.
    folders: Vec<(PathBuf, String)>,
    /// `.meta` files of the folder read last, last first.
    files: Vec<(PathBuf, String)>,
    /// Folders that could not be read, last first.
    unreadable: Vec<String>,
}

impl Walk {
    #[must_use]
    pub fn new(root: PathBuf, paths: Paths) -> Self {
        Self {
            paths,
            stores: Stores::default(),
            folders: vec![(root, String::new())],
            files: Vec::new(),
            unreadable: Vec::new(),
        }
    }

    /// Reads the next folder; `false` once none is left.
    fn read_folder(&mut self) -> bool {
        let Some((dir, prefix)) = self.folders.pop() else {
            return false;
        };
        let Ok(dir_entries) = std::fs::read_dir(&dir) else {
            self.unreadable.push(prefix);
            return true;
        };
        let mut entries = Vec::new();
        for entry in dir_entries {
            match entry {
                Ok(entry) => entries.push(entry),
                Err(_) => self.unreadable.push(prefix.clone()),
            }
        }
        entries.sort_by_key(std::fs::DirEntry::file_name);
        let (mut folders, mut files) = (Vec::new(), Vec::new());
        for entry in entries {
            let Ok(kind) = entry.file_type() else {
                self.unreadable.push(prefix.clone());
                continue;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                self.unreadable.push(prefix.clone());
                continue;
            };
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if kind.is_dir() {
                if !(prefix.is_empty() && RESERVED.contains(&name)) {
                    folders.push((entry.path(), path));
                }
            } else if kind.is_file()
                && let Some(virtual_path) = path.strip_suffix(".meta")
            {
                files.push((entry.path(), virtual_path.to_owned()));
            }
        }
        // Popped from the end: files and folders come out in name order.
        self.files.extend(files.into_iter().rev());
        self.folders.extend(folders.into_iter().rev());
        true
    }

    fn file(&mut self, meta_path: &Path, path: String) -> File {
        let (format, meta) = match meta::read(meta_path) {
            Ok(read) => read,
            Err(reason) => {
                return File {
                    path,
                    format: None,
                    id: None,
                    bad_id: false,
                    outcome: Outcome::Failed(reason),
                };
            }
        };
        let mut sidecar = meta_path.as_os_str().to_owned();
        sidecar.push(".id");
        let sidecar_path = Path::new(&sidecar);
        let recorded = match std::fs::symlink_metadata(sidecar_path) {
            Ok(m) if m.file_type().is_file() => match read_limited(sidecar_path, MAX_ID_FILE) {
                Ok(bytes) => Some(String::from_utf8(bytes).unwrap_or_default()),
                Err(_) => Some(String::new()),
            },
            Ok(_) => Some(String::new()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (!meta.nzbdav_id.is_empty()).then(|| meta.nzbdav_id.clone())
            }
            Err(_) => Some(String::new()),
        };
        let id = recorded
            .as_deref()
            .and_then(|s| Uuid::parse_str(s.trim()).ok());
        File {
            path,
            format: Some(format),
            id,
            bad_id: recorded.is_some() && id.is_none(),
            outcome: meta::convert(format, &meta, &mut self.stores, &self.paths),
        }
    }
}

impl Iterator for Walk {
    type Item = File;

    fn next(&mut self) -> Option<File> {
        loop {
            if let Some(path) = self.unreadable.pop() {
                return Some(File {
                    path,
                    format: None,
                    id: None,
                    bad_id: false,
                    outcome: Outcome::Failed("a folder or file name could not be read"),
                });
            }
            if let Some((meta_path, path)) = self.files.pop() {
                return Some(self.file(&meta_path, path));
            }
            if !self.read_folder() {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_limited_rejects_oversized_files() {
        let dir = std::env::temp_dir().join(format!("infinidysk-altmount-lim-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("small");
        std::fs::write(&path, b"0123456789abcdef").unwrap();
        assert_eq!(read_limited(&path, 16).unwrap().len(), 16);
        let err = read_limited(&path, 15).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
