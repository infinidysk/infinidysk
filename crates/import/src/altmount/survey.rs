//! What an altmount install holds and what importing it involves, read without changing it.

use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use infinidysk_core::FileMeta;
use sha2::{Digest as _, Sha256};
use sqlx::SqliteConnection;

use super::config::Config;
use super::{Error, File, MAX_FILE, Outcome, Paths, RESERVED, Skip, SourceDb, Walk, read_limited};
use crate::writer::{Progress, Stage};

/// The oldest altmount database imported: migration 34 gave health rows the download id
/// that ties a file to its job.
pub const OLDEST_MIGRATION: i64 = 34;
/// Names in infinidysk's root that an altmount folder of the same name would hide.
const ROOT_NAMES: [&str; 4] = ["README", "completed-symlinks", "content", "nzbs"];

#[derive(Debug, Default)]
pub struct Survey {
    /// Latest applied altmount database migration; `None` on PostgreSQL, not read yet.
    pub migration: Option<i64>,
    pub postgres: bool,
    /// altmount's import strategy: `NONE`, `SYMLINK` or `STRM`.
    pub strategy: String,
    pub mount_dir: String,
    pub providers: u64,
    pub v1: u64,
    pub v3: u64,
    /// Metadata files or directory entries whose format could not be read.
    pub unreadable: u64,
    /// Files ready to import, by kind.
    pub plain: u64,
    pub members: u64,
    /// Bytes of those files.
    pub decoded: u64,
    /// Of those, files whose segment sizes are not one size, so seeks probe.
    pub untrusted: u64,
    /// Of those, files with segments missing on every provider.
    pub damaged: u64,
    /// Of those, plain files that played through altmount's local repairs, which are not
    /// imported; health checks find their damage again.
    pub patched: u64,
    /// True when the local repair folder existed but could not be fully read.
    pub patches_incomplete: bool,
    /// Files that need one article header per run at import.
    pub probe: u64,
    pub skipped: BTreeMap<Skip, u64>,
    pub failures: BTreeMap<&'static str, u64>,
    /// Files that keep the id an earlier nzbdav install gave them.
    pub ids: u64,
    /// Ids recorded on more than one file; later files get new ids.
    pub duplicate_ids: u64,
    pub bad_ids: u64,
    /// Top-level folders named like a folder of infinidysk's root.
    pub collisions: Vec<String>,
    /// Queue rows by status.
    pub queue: BTreeMap<String, u64>,
    /// Jobs in the download history, and history rows without a download id.
    pub history_jobs: u64,
    pub history_without_id: u64,
    /// Health rows by status.
    pub health: BTreeMap<String, u64>,
}

impl Survey {
    #[must_use]
    pub fn supported(&self) -> bool {
        self.migration.is_some_and(|m| m >= OLDEST_MIGRATION)
    }

    #[must_use]
    pub fn files(&self) -> u64 {
        self.v1 + self.v3 + self.unreadable
    }

    fn add(&mut self, file: &File, patches: &HashSet<String>, seen: &mut HashSet<uuid::Uuid>) {
        match file.format {
            Some(super::Format::V1) => self.v1 += 1,
            Some(super::Format::V3) => self.v3 += 1,
            None => self.unreadable += 1,
        }
        if matches!(file.outcome, Outcome::File(_) | Outcome::Probe)
            && let Some(id) = file.id
        {
            if seen.insert(id) {
                self.ids += 1;
            } else {
                self.duplicate_ids += 1;
            }
        }
        self.bad_ids += u64::from(file.bad_id);
        match &file.outcome {
            Outcome::File(meta) => {
                match meta {
                    FileMeta::Nzb(nzb) => {
                        self.plain += 1;
                        let patched =
                            !patches.is_empty()
                                && nzb.segments.items.iter().any(|s| {
                                    !s.id.is_empty() && patches.contains(&patch_name(&s.id))
                                });
                        self.patched += u64::from(patched);
                    }
                    FileMeta::Multipart(_) | FileMeta::Sliced(_) => self.members += 1,
                }
                self.decoded += meta.size();
                let lists = meta.segment_lists();
                self.untrusted += u64::from(lists.iter().any(|s| !s.sizes_trusted));
                self.damaged += u64::from(lists.iter().any(|s| !s.missing.is_empty()));
            }
            Outcome::Probe => self.probe += 1,
            Outcome::Skipped(skip) => *self.skipped.entry(*skip).or_default() += 1,
            Outcome::Failed(reason) | Outcome::Unavailable(reason) => {
                *self.failures.entry(reason).or_default() += 1;
            }
        }
    }
}

/// A repaired article's file name in altmount's patch folder.
pub(super) fn patch_name(message_id: &str) -> String {
    let hash = Sha256::digest(message_id.as_bytes());
    let mut name = String::with_capacity(70);
    for b in hash {
        let _ = write!(name, "{b:02x}");
    }
    name.push_str(".patch");
    name
}

/// File names in the patch folder's two-character subfolders, plus whether any
/// existing folder could not be read. A missing patch folder is treated as empty.
pub(super) fn patch_names(dir: &Path) -> (HashSet<String>, bool) {
    let mut names = HashSet::new();
    let mut incomplete = false;
    let subs = match std::fs::read_dir(dir) {
        Ok(subs) => subs,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (names, false),
        Err(_) => return (names, true),
    };
    for sub in subs {
        let Ok(sub) = sub else {
            incomplete = true;
            continue;
        };
        let Ok(kind) = sub.file_type() else {
            incomplete = true;
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(sub.path()) else {
            incomplete = true;
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                incomplete = true;
                continue;
            };
            if let Some(name) = entry.file_name().to_str() {
                names.insert(name.to_owned());
            }
        }
    }
    (names, incomplete)
}

/// `.meta` files under `root` that [`Walk`] reads, for progress.
pub(super) fn count(root: &Path) -> u64 {
    let mut n = 0;
    let mut folders = vec![root.to_owned()];
    while let Some(dir) = folders.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => {
                    let reserved = dir == root
                        && entry
                            .file_name()
                            .to_str()
                            .is_some_and(|n| RESERVED.contains(&n));
                    if !reserved {
                        folders.push(entry.path());
                    }
                }
                Ok(kind) if kind.is_file() => {
                    n += u64::from(entry.path().extension().is_some_and(|e| e == "meta"));
                }
                _ => {}
            }
        }
    }
    n
}

/// Reads altmount's `config.yaml` in `dir`.
pub(super) fn read_config(dir: &Path) -> Result<Config, Error> {
    let path = dir.join("config.yaml");
    let root = std::fs::canonicalize(dir).map_err(|_| Error::NoConfig(path.clone()))?;
    let resolved = std::fs::canonicalize(&path).map_err(|_| Error::NoConfig(path.clone()))?;
    if !resolved.starts_with(&root) {
        return Err(Error::Outside(
            "config.yaml",
            "config.yaml".to_owned(),
            dir.to_owned(),
        ));
    }
    let bytes = read_limited(&resolved, MAX_FILE).map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidData {
            Error::Config
        } else {
            Error::NoConfig(path)
        }
    })?;
    let yaml = String::from_utf8(bytes).map_err(|_| Error::Config)?;
    Config::parse(&yaml).map_err(|_| Error::Config)
}

pub(super) fn local(paths: &Paths, what: &'static str, path: &str) -> Result<PathBuf, Error> {
    paths
        .local(path)
        .ok_or_else(|| Error::Outside(what, path.to_owned(), paths.seen_as.clone()))
}

/// The patch folder, or `None` when an access error hides it: the import goes on and
/// marks plain files for a health recheck, as for a patch folder read only in part. A
/// path outside the altmount folder still fails.
pub(super) fn patch_folder(paths: &Paths, path: &str) -> Result<Option<PathBuf>, Error> {
    match paths.resolve_local(path) {
        Ok(Some(dir)) => Ok(Some(dir)),
        Ok(None) => Err(Error::Outside(
            "patch folder",
            path.to_owned(),
            paths.seen_as.clone(),
        )),
        Err(error) => {
            tracing::debug!(reason = %error, "altmount patch folder could not be reached");
            Ok(None)
        }
    }
}

/// Repaired article names under `dir`, and whether any part could not be read.
pub(super) fn patches_in(dir: Option<&Path>) -> (HashSet<String>, bool) {
    dir.map_or_else(|| (HashSet::new(), true), patch_names)
}

/// Surveys the altmount folder `dir`, which altmount called `seen_as`.
pub async fn survey(
    dir: &Path,
    seen_as: &Path,
    progress: impl Fn(Progress),
) -> Result<Survey, Error> {
    survey_with_staged(dir, seen_as, None, progress).await
}

/// Like [`survey`], reusing a pre-staged PostgreSQL SQLite snapshot when provided.
pub async fn survey_with_staged(
    dir: &Path,
    seen_as: &Path,
    staged: Option<&Path>,
    progress: impl Fn(Progress),
) -> Result<Survey, Error> {
    progress(Progress::counting(Stage::Checking));
    let config = read_config(dir)?;
    let paths = Paths {
        dir: dir.to_owned(),
        seen_as: seen_as.to_owned(),
    };
    let root = local(&paths, "metadata root", config.metadata_root())?;
    if !root.is_dir() {
        return Err(Error::NoMetadata(root));
    }
    let mut s = Survey {
        postgres: config.postgres(),
        strategy: config.strategy().to_owned(),
        mount_dir: config.mount_path.clone(),
        providers: u64::try_from(config.providers.len()).unwrap_or(u64::MAX),
        ..Survey::default()
    };
    if s.postgres {
        if let Some(staged_path) = staged.filter(|p| p.is_file()) {
            database(&mut s, staged_path).await?;
        } else {
            let dsn = config.database_dsn().ok_or(Error::PostgresDsn)?;
            super::postgres::read_survey_counts(&mut s, dsn).await?;
        }
    } else {
        database(&mut s, &local(&paths, "database", config.database_path())?).await?;
    }
    let patch_dir = patch_folder(&paths, &config.patch_dir())?;

    let (tx, mut rx) = tokio::sync::watch::channel((0, None));
    let walk = tokio::task::spawn_blocking(move || {
        let total = count(&root);
        let _ = tx.send((0, Some(total)));
        let (patches, patches_incomplete) = patches_in(patch_dir.as_deref());
        let mut s = Survey {
            patches_incomplete,
            ..Survey::default()
        };
        let mut seen = HashSet::new();
        for (done, file) in (1..).zip(Walk::new(root.clone(), paths)) {
            s.add(&file, &patches, &mut seen);
            if done % 100 == 0 {
                let _ = tx.send((done, Some(total)));
            }
        }
        s.collisions = top_level_collisions(&root);
        (s, total)
    });
    tokio::pin!(walk);
    let (files, total) = loop {
        tokio::select! {
            joined = &mut walk => break joined?,
            changed = rx.changed() => {
                if changed.is_ok() {
                    let (done, total) = *rx.borrow_and_update();
                    if let Some(total) = total {
                        progress(Progress::at(Stage::Checking, done, total));
                    }
                }
            }
        }
    };
    progress(Progress::at(Stage::Checking, total, total));
    Ok(Survey {
        migration: s.migration,
        postgres: s.postgres,
        strategy: s.strategy,
        mount_dir: s.mount_dir,
        providers: s.providers,
        queue: s.queue,
        history_jobs: s.history_jobs,
        history_without_id: s.history_without_id,
        health: s.health,
        ..files
    })
}

fn top_level_collisions(root: &Path) -> Vec<String> {
    ROOT_NAMES
        .iter()
        .filter(|name| root.join(name).exists())
        .map(|&name| name.to_owned())
        .collect()
}

/// Reads the database counts the report shows without writing to the source folder.
async fn database(s: &mut Survey, path: &Path) -> Result<(), Error> {
    let mut source = SourceDb::open(path).await?;
    read_database_counts(s, &mut source.conn).await
}

async fn read_database_counts(s: &mut Survey, db: &mut SqliteConnection) -> Result<(), Error> {
    let count = |n: i64| u64::try_from(n).unwrap_or_default();
    s.migration =
        sqlx::query_scalar("SELECT MAX(version_id) FROM goose_db_version WHERE is_applied")
            .fetch_one(&mut *db)
            .await?;
    // Older schemas lack columns the queries below read.
    if !s.supported() {
        return Ok(());
    }
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT status, COUNT(*) FROM import_queue GROUP BY status")
            .fetch_all(&mut *db)
            .await?;
    s.queue = rows.into_iter().map(|(k, n)| (k, count(n))).collect();
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT status, COUNT(*) FROM file_health GROUP BY status")
            .fetch_all(&mut *db)
            .await?;
    s.health = rows.into_iter().map(|(k, n)| (k, count(n))).collect();
    let (jobs, without): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(DISTINCT download_id), \
                COALESCE(SUM(CASE WHEN download_id IS NULL THEN 1 ELSE 0 END), 0) \
         FROM import_history",
    )
    .fetch_one(&mut *db)
    .await?;
    s.history_jobs = count(jobs);
    s.history_without_id = count(without);
    Ok(())
}

impl fmt::Display for Survey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let migration = self
            .migration
            .map_or_else(|| "unknown".to_owned(), |m| m.to_string());
        let verdict = if self.supported() {
            "supported"
        } else {
            "too old; upgrade altmount first"
        };
        if self.postgres {
            writeln!(
                f,
                "altmount PostgreSQL database migration {migration}: {verdict}"
            )?;
        } else {
            writeln!(f, "altmount database migration {migration}: {verdict}")?;
        }
        writeln!(
            f,
            "Import strategy {}; mount path {}; {} providers",
            self.strategy,
            if self.mount_dir.is_empty() {
                "none"
            } else {
                &self.mount_dir
            },
            self.providers
        )?;
        if self.strategy.eq_ignore_ascii_case("NONE") {
            writeln!(
                f,
                "  Import strategy NONE is not supported: switch altmount to SYMLINK or STRM first"
            )?;
        }
        writeln!(
            f,
            "Metadata: {} files ({} v1, {} v3)",
            self.files(),
            self.v1,
            self.v3
        )?;
        let tenths = self.decoded.div_ceil(100_000_000);
        writeln!(
            f,
            "Ready: {} plain files, {} archive members, {}.{} GB",
            self.plain,
            self.members,
            tenths / 10,
            tenths % 10
        )?;
        writeln!(
            f,
            "  {} with segment sizes that are not one size; seeks probe",
            self.untrusted
        )?;
        writeln!(
            f,
            "  {} with segments missing on every provider",
            self.damaged
        )?;
        writeln!(
            f,
            "  {} played through altmount's local repairs; health checks repair them again",
            self.patched
        )?;
        if self.patches_incomplete {
            writeln!(
                f,
                "  local repair folder could not be fully read; the repair count above may be incomplete"
            )?;
        }
        writeln!(
            f,
            "  {} keep the id of an earlier nzbdav install; {} duplicate ids get new ones; {} ids are invalid",
            self.ids, self.duplicate_ids, self.bad_ids
        )?;
        writeln!(
            f,
            "Import must read one article header per segment run of {} files",
            self.probe
        )?;
        if !self.skipped.is_empty() {
            writeln!(f, "Not carried over:")?;
            for (skip, n) in &self.skipped {
                writeln!(f, "  {n}: {}", skip.reason())?;
            }
        }
        if !self.failures.is_empty() {
            writeln!(f, "Failed:")?;
            for (reason, n) in &self.failures {
                writeln!(f, "  {n}: {reason}")?;
            }
        }
        if !self.collisions.is_empty() {
            writeln!(
                f,
                "Folders named like infinidysk's own root folders: {}; their old paths cannot be served",
                self.collisions.join(", ")
            )?;
        }
        let list = |m: &BTreeMap<String, u64>| {
            if m.is_empty() {
                "none".to_owned()
            } else {
                m.iter()
                    .map(|(k, n)| format!("{n} {k}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        };
        writeln!(f, "Queue: {}", list(&self.queue))?;
        writeln!(
            f,
            "History: {} jobs; {} rows without a download id",
            self.history_jobs, self.history_without_id
        )?;
        writeln!(f, "Health: {}", list(&self.health))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn an_unreachable_patch_folder_marks_patches_incomplete() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!(
            "infinidysk-altmount-patch-{}",
            uuid::Uuid::new_v4()
        ));
        let locked = dir.join("locked");
        std::fs::create_dir_all(locked.join("patches")).unwrap();
        let paths = Paths {
            dir: dir.clone(),
            seen_as: PathBuf::from("/config"),
        };
        assert!(matches!(
            patch_folder(&paths, "/elsewhere/patches"),
            Err(Error::Outside(..))
        ));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root ignores folder permissions; the check only holds for other users.
        let root = std::fs::read_dir(&locked).is_ok();
        let found = patch_folder(&paths, "/config/locked/patches");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !root {
            let found = found.unwrap();
            assert_eq!(found, None);
            assert_eq!(patches_in(found.as_deref()), (HashSet::new(), true));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
