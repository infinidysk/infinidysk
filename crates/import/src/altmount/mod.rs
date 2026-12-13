//! One-time importer of an altmount install, deleted together with altmount support.
//!
//! It reads a stopped install's folder (its `/config`) and never writes to it. Paths in
//! altmount's config and metadata are the ones altmount saw, usually inside its
//! container; [`Paths`] maps them into the folder as it is mounted here.

mod apply;
mod config;
mod meta;
pub mod postgres;
mod proto;
mod survey;

use std::fs::{DirBuilder, File as FsFile};
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Component, Path, PathBuf};

use sqlx::ConnectOptions as _;
use sqlx::SqliteConnection;
use sqlx::sqlite::SqliteConnectOptions;
use uuid::Uuid;

pub use self::apply::{
    InstallSettings, apply, apply_with_progress, apply_with_queue_dir,
    apply_with_queue_dir_and_staged, read_matching_strm_download_key, read_settings,
    read_settings_with_staged, read_strm_download_keys, source_id, source_id_with_staged,
};
pub use self::config::Config;
use self::meta::Stores;
pub use self::meta::{Format, Outcome, Skip};
pub use self::survey::{OLDEST_MIGRATION, Survey, survey, survey_with_staged};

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
    #[error("writing the import: {0}")]
    Write(#[from] infinidysk_db::Error),
    #[error("encoding an NZB or metadata blob: {0}")]
    Blob(#[from] infinidysk_core::blob::Error),
    #[error("reading altmount metadata: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("altmount's database.dsn is missing or malformed")]
    PostgresDsn,
    #[error("cannot reach altmount's PostgreSQL database: {0}")]
    Connect(infinidysk_db::ConnectFailure),
    #[error("timed out connecting to altmount's PostgreSQL database")]
    ConnectTimeout,
    #[error("altmount's PostgreSQL database is missing table {0}")]
    MissingTable(&'static str),
    #[error("staging altmount's PostgreSQL database: {0}")]
    Stage(std::io::Error),
    #[error(
        "altmount database migration {0} is too old; upgrade altmount to migration {OLDEST_MIGRATION} or later first"
    )]
    TooOld(i64),
    #[error("import strategy NONE is not supported; switch altmount to SYMLINK or STRM first")]
    UnsupportedStrategy,
}

/// Removes a temporary directory on drop, even if an async task is cancelled.
pub(super) struct TempDir(pub(super) PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Read-only connection to a stopped altmount SQLite database without mutating the source
/// folder. Uses `immutable=true` when no `-wal` sidecar exists, and a drop-cleaned temp
/// snapshot when `-wal` is present so committed WAL rows are preserved.
pub(super) struct SourceDb {
    pub(super) conn: SqliteConnection,
    _snapshot: Option<TempDir>,
}

impl SourceDb {
    pub(super) async fn open(path: &Path) -> Result<Self, Error> {
        if !path.is_file() {
            return Err(Error::NoDatabase(path.to_owned()));
        }
        let wal_path = {
            let mut os = path.as_os_str().to_owned();
            os.push("-wal");
            PathBuf::from(os)
        };
        let snapshot = if wal_path.is_file() {
            let dir =
                std::env::temp_dir().join(format!("infinidysk-altmount-db-{}", Uuid::new_v4()));
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            builder
                .create(&dir)
                .map_err(|_| Error::NoDatabase(path.to_owned()))?;
            let guard = TempDir(dir);
            let name = path
                .file_name()
                .ok_or_else(|| Error::NoDatabase(path.to_owned()))?;
            let copy_if_present = |suffix: &str| -> std::io::Result<()> {
                let mut src = path.as_os_str().to_owned();
                src.push(suffix);
                let src = PathBuf::from(src);
                if src.is_file() {
                    let mut dst = name.to_owned();
                    dst.push(suffix);
                    std::fs::copy(&src, guard.0.join(dst))?;
                }
                Ok(())
            };
            std::fs::copy(path, guard.0.join(name))
                .map_err(|_| Error::NoDatabase(path.to_owned()))?;
            copy_if_present("-wal").map_err(|_| Error::NoDatabase(path.to_owned()))?;
            copy_if_present("-shm").map_err(|_| Error::NoDatabase(path.to_owned()))?;
            Some((guard, name.to_owned()))
        } else {
            None
        };
        let options = match &snapshot {
            Some((guard, name)) => SqliteConnectOptions::new()
                .filename(guard.0.join(name))
                .read_only(true),
            None => SqliteConnectOptions::new()
                .filename(path)
                .read_only(true)
                .immutable(true),
        };
        let conn = options.connect().await?;
        Ok(Self {
            conn,
            _snapshot: snapshot.map(|(guard, _)| guard),
        })
    }

    pub(super) async fn open_with_guard(path: &Path, guard: TempDir) -> Result<Self, Error> {
        let conn = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .immutable(true)
            .connect()
            .await?;
        Ok(Self {
            conn,
            _snapshot: Some(guard),
        })
    }
}

/// Returns the PostgreSQL DSN from `dir/config.yaml` when altmount uses PostgreSQL, or
/// `None` for SQLite.
pub fn postgres_dsn(dir: &Path) -> Result<Option<String>, Error> {
    let config = survey::read_config(dir)?;
    if !config.postgres() {
        return Ok(None);
    }
    let dsn = config.database_dsn().ok_or(Error::PostgresDsn)?.to_owned();
    Ok(Some(dsn))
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
        self.resolve_local(path).ok().flatten()
    }

    /// Like [`Self::local`], keeping I/O errors (such as `PermissionDenied`) distinct from
    /// paths genuinely outside the folder so callers can retry temporary access errors.
    pub(super) fn resolve_local(&self, path: &str) -> std::io::Result<Option<PathBuf>> {
        let path = Path::new(path);
        let rest = if path.is_absolute() {
            let Ok(rest) = path.strip_prefix(&self.seen_as) else {
                return Ok(None);
            };
            rest
        } else {
            path
        };
        if !rest.components().all(|c| matches!(c, Component::Normal(_))) {
            return Ok(None);
        }
        let root = std::fs::canonicalize(&self.dir)?;
        let candidate = self.dir.join(rest);
        match std::fs::canonicalize(&candidate) {
            Ok(resolved) => Ok(resolved.starts_with(&root).then_some(resolved)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_symlink() => return Ok(None),
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
                let Some(mut ancestor) = candidate.parent() else {
                    return Ok(None);
                };
                loop {
                    match std::fs::canonicalize(ancestor) {
                        Ok(resolved) => {
                            return Ok(resolved.starts_with(&root).then_some(candidate));
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            let Some(parent) = ancestor.parent() else {
                                return Ok(None);
                            };
                            ancestor = parent;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Resolves a queued NZB path against the config folder first, then (for altmount's
    /// default temp queue folder `<tmp>/.altmount-queue/<file>`) against an explicitly
    /// mounted read-only `queue_dir`. A file that exists in the config folder wins; when
    /// it is missing there, the `queue_dir` copy is used.
    pub(super) fn resolve_queue_nzb(
        &self,
        queue_dir: Option<&Path>,
        path: &str,
    ) -> std::io::Result<Option<PathBuf>> {
        let local = self.resolve_local(path)?;
        if let Some(found) = &local
            && found.try_exists()?
        {
            return Ok(local);
        }
        let Some(qdir) = queue_dir else {
            return Ok(local);
        };
        let normalized = path.replace('\\', "/");
        let Some((_, rest)) = normalized.rsplit_once("/.altmount-queue/") else {
            return Ok(local);
        };
        if rest.is_empty() {
            return Ok(local);
        }
        let qpaths = Self {
            dir: qdir.to_owned(),
            seen_as: PathBuf::from("/.altmount-queue"),
        };
        Ok(qpaths.resolve_local(rest)?.or(local))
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
    /// Unix seconds from `.meta`, or `0` when absent.
    pub(super) created_at: i64,
    pub(super) release_date: i64,
    /// v3 shared `.nzbz` store path (as altmount saw it).
    pub(super) store_ref: String,
    /// Original `.nzb` path recorded in `.meta` (as altmount saw it).
    pub(super) source_nzb_path: String,
    /// Kept only when `outcome` is [`Outcome::Probe`] so `apply` does not reread the file.
    pub(super) probe_meta: Option<proto::FileMetadata>,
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
                    created_at: 0,
                    release_date: 0,
                    store_ref: String::new(),
                    source_nzb_path: String::new(),
                    probe_meta: None,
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
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (!meta.nzbdav_id.is_empty()).then(|| meta.nzbdav_id.clone())
            }
            Ok(_) | Err(_) => Some(String::new()),
        };
        let id = recorded
            .as_deref()
            .and_then(|s| Uuid::parse_str(s.trim()).ok());
        let outcome = meta::convert(format, &meta, &mut self.stores, &self.paths);
        let created_at = meta.created_at;
        let release_date = meta.release_date;
        let store_ref = meta.store_ref.clone();
        let source_nzb_path = meta.source_nzb_path.clone();
        let probe_meta = matches!(outcome, Outcome::Probe).then_some(meta);
        File {
            path,
            format: Some(format),
            id,
            bad_id: recorded.is_some() && id.is_none(),
            outcome,
            created_at,
            release_date,
            store_ref,
            source_nzb_path,
            probe_meta,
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
                    created_at: 0,
                    release_date: 0,
                    store_ref: String::new(),
                    source_nzb_path: String::new(),
                    probe_meta: None,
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

    #[test]
    fn a_queued_nzb_missing_from_the_config_copy_comes_from_the_queue_mount() {
        let root = std::env::temp_dir().join(format!("infinidysk-altmount-q-{}", Uuid::new_v4()));
        let config = root.join("config");
        let queue = root.join("queue");
        std::fs::create_dir_all(config.join(".altmount-queue")).unwrap();
        std::fs::create_dir_all(&queue).unwrap();
        std::fs::write(queue.join("3.nzb"), b"q").unwrap();
        let paths = Paths {
            dir: config.clone(),
            seen_as: PathBuf::from("/tmp"),
        };
        let nzb = "/tmp/.altmount-queue/3.nzb";
        let resolved = paths.resolve_queue_nzb(Some(&queue), nzb).unwrap().unwrap();
        assert_eq!(std::fs::read(resolved).unwrap(), b"q");

        // A copy in the config folder wins over the queue mount.
        std::fs::write(config.join(".altmount-queue/3.nzb"), b"c").unwrap();
        let resolved = paths.resolve_queue_nzb(Some(&queue), nzb).unwrap().unwrap();
        assert_eq!(std::fs::read(resolved).unwrap(), b"c");
        std::fs::remove_dir_all(root).unwrap();
    }
}
