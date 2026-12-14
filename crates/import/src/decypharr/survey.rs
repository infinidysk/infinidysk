//! Read-only survey of a Decypharr data folder (`import-report --from decypharr`).
//!
//! Never writes to the source directory, never creates lock files, never follows symlinks
//! inside the source directory, and never contacts Usenet providers or Arrs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::File as FsFile;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use super::appendstore::{StoreIndex, read_value_from};
use super::codec::{self, DecodeError};
use super::config::{ArrSummary, Config, FolderNaming, ProviderCatalogSummary};
use super::meta::{self, Outcome, Skip};
use super::proto::{self, EntryProto};
use super::{
    Error, MAX_CONFIG_BYTES, MAX_META_BYTES, is_safe_component, read_regular_limited,
    verify_regular_dir,
};
use crate::writer::{Progress, Stage};

/// Summary of symlinks found in caller-supplied `--library-dir` folders.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryLinks {
    pub roots_scanned: u64,
    pub roots_unreadable: u64,
    pub dirs_unreadable: u64,
    pub matched_all_links: u64,
    pub matched_nzbs_links: u64,
    pub other_mount_links: u64,
    pub matched_files: u64,
}

/// Complete read-only survey of a Decypharr data folder.
#[derive(Debug, Default)]
pub struct Survey {
    pub entries_db_version: u32,
    pub items_db_version: u32,
    pub queue_db_version: Option<u32>,
    pub mount_dir: String,
    pub mount_type: String,
    pub folder_naming: FolderNaming,
    pub default_download_action: String,
    pub url_base: String,
    pub strm_enabled: bool,
    pub strm_delivery_mode: String,
    pub debrid_accounts: u64,
    pub providers: ProviderCatalogSummary,
    pub arrs: ArrSummary,

    pub entries_total: u64,
    pub entries_nzb: u64,
    pub entries_non_nzb: u64,
    pub entries_bad: u64,
    pub entries_by_action: BTreeMap<String, u64>,

    pub visible_files_nzb: u64,
    pub visible_files_non_nzb: u64,
    pub visible_files_deleted: u64,
    pub folder_name_mismatches: u64,

    pub meta_v2_files: u64,
    pub meta_legacy_files: u64,
    pub meta_unreadable_files: u64,
    pub meta_dir_incomplete: bool,
    pub unmatched_meta_files: u64,
    pub meta_bad_jobs: u64,
    pub queue_active_nzbs: u64,
    pub staged_nzb_files: u64,
    pub staged_nzbs_incomplete: bool,

    pub offline_trusted: u64,
    pub offline_trusted_bytes: u64,
    pub offline_untrusted_tail: u64,
    pub offline_untrusted_tail_bytes: u64,
    pub needs_probe: u64,
    pub needs_probe_bytes: u64,
    pub estimated_probes: u64,
    pub skipped: BTreeMap<Skip, u64>,
    pub skipped_bytes: u64,
    pub failures: BTreeMap<&'static str, u64>,

    pub library_links: Option<LibraryLinks>,
}

impl Survey {
    #[must_use]
    pub const fn importable_files(&self) -> u64 {
        self.offline_trusted + self.offline_untrusted_tail + self.needs_probe
    }

    #[must_use]
    pub const fn importable_bytes(&self) -> u64 {
        self.offline_trusted_bytes + self.offline_untrusted_tail_bytes + self.needs_probe_bytes
    }

    #[must_use]
    pub const fn is_mixed_library(&self) -> bool {
        self.debrid_accounts > 0 || self.entries_non_nzb > 0 || self.visible_files_non_nzb > 0
    }

    #[must_use]
    pub fn has_direct_mount_mode(&self) -> bool {
        self.default_download_action.eq_ignore_ascii_case("none")
            || self.entries_by_action.get("none").copied().unwrap_or(0) > 0
    }

    fn record_skip(&mut self, skip: Skip, size: i64) {
        *self.skipped.entry(skip).or_default() += 1;
        if let Ok(n) = u64::try_from(size) {
            self.skipped_bytes = self.skipped_bytes.saturating_add(n);
        }
    }

    fn record_failure(&mut self, reason: &'static str) {
        *self.failures.entry(reason).or_default() += 1;
    }
}

/// Surveys a Decypharr data directory without scanning library folders.
pub async fn survey(dir: &Path, progress: impl Fn(Progress)) -> Result<Survey, Error> {
    survey_with_library_dirs(dir, &[], progress).await
}

/// Surveys a Decypharr data directory and optionally checks symlinks inside `library_dirs`.
pub async fn survey_with_library_dirs(
    dir: &Path,
    library_dirs: &[PathBuf],
    progress: impl Fn(Progress),
) -> Result<Survey, Error> {
    progress(Progress::counting(Stage::Checking));
    let dir = dir.to_owned();
    let library_dirs = library_dirs.to_vec();

    let (tx, mut rx) = tokio::sync::watch::channel((0u64, None::<u64>));
    let work = tokio::task::spawn_blocking(move || survey_blocking(&dir, &library_dirs, &tx));

    while rx.changed().await.is_ok() {
        let (done, total) = *rx.borrow_and_update();
        if let Some(total) = total {
            progress(Progress::at(Stage::Checking, done, total));
        }
    }
    work.await?
}

struct NzbEntryRecord {
    entry: EntryProto,
    attr_folder: String,
}

struct PendingFile {
    folder: String,
    filename: String,
    size: i64,
}

fn survey_blocking(
    dir: &Path,
    library_dirs: &[PathBuf],
    progress: &tokio::sync::watch::Sender<(u64, Option<u64>)>,
) -> Result<Survey, Error> {
    let config_path = dir.join("config.json");
    let root_canon =
        std::fs::canonicalize(dir).map_err(|_| Error::NoConfig(config_path.clone()))?;
    let config = read_config(&root_canon, &config_path)?;

    let db_dir = dir.join("db");
    let db_canon = verify_regular_dir(&root_canon, &db_dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NoDbDir(db_dir)
        } else {
            Error::Io {
                path: db_dir,
                source: e,
            }
        }
    })?;

    let meta_dir = dir.join("usenet").join("meta");
    let meta_canon = verify_regular_dir(&root_canon, &meta_dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NoMetaDir(meta_dir)
        } else {
            Error::Io {
                path: meta_dir,
                source: e,
            }
        }
    })?;

    let entries_store = StoreIndex::open(&root_canon, &db_canon.join("entries.db"), "entries")?;
    let items_store = StoreIndex::open(&root_canon, &db_canon.join("items.db"), "items")?;
    let queue_store = match StoreIndex::open(&root_canon, &db_canon.join("queue.db"), "queue") {
        Ok(store) => Some(store),
        Err(Error::NoDatabase(_)) => None,
        Err(err) => return Err(err),
    };

    let folder_naming = config.folder_naming();
    let mut s = Survey {
        entries_db_version: entries_store.version,
        items_db_version: items_store.version,
        queue_db_version: queue_store.as_ref().map(|q| q.version),
        mount_dir: config.mount_dir().to_owned(),
        mount_type: config.mount.kind.clone(),
        folder_naming,
        default_download_action: config.default_download_action().to_owned(),
        url_base: config.url_base.clone(),
        strm_enabled: config.strm.enabled,
        strm_delivery_mode: config.strm.delivery_mode.clone(),
        debrid_accounts: u64::try_from(config.debrids.len()).unwrap_or(u64::MAX),
        providers: config.provider_catalog_summary(),
        arrs: config.infer_arrs().1,
        ..Survey::default()
    };

    if let Some(queue) = &queue_store {
        s.queue_active_nzbs = count_active_queue_nzbs(queue)?;
    }

    let nzbs_dir = dir.join("usenet").join("nzbs");
    (s.staged_nzb_files, s.staged_nzbs_incomplete) = count_staged_nzbs(&root_canon, &nzbs_dir);

    // Inventory `.meta` files on disk so we can classify v2 vs legacy and report unmatched ones.
    let meta_files = scan_meta_dir(&meta_canon, &mut s);

    // Decode all live `entries.db` records once.
    let mut entries_reader = entries_store.open_reader()?;
    let mut nzb_entries: HashMap<String, NzbEntryRecord> = HashMap::new();
    let mut non_nzb_keys: HashSet<String> = HashSet::new();
    for (key, live) in &entries_store.entries {
        let raw = read_value_from(&mut entries_reader, live, "entries")?;
        let entry = proto::decode_entry(&raw).map_err(|reason| Error::Database {
            name: "entries",
            reason,
        })?;
        s.entries_total += 1;
        if entry.protocol.eq_ignore_ascii_case("nzb") {
            s.entries_nzb += 1;
            if entry.bad {
                s.entries_bad += 1;
            }
            let action = if entry.action.is_empty() {
                "symlink".to_owned()
            } else {
                entry.action.to_ascii_lowercase()
            };
            *s.entries_by_action.entry(action).or_default() += 1;
            let attr_folder = live.attributes.get("name").cloned().unwrap_or_default();
            nzb_entries.insert(
                key.to_ascii_lowercase(),
                NzbEntryRecord { entry, attr_folder },
            );
        } else {
            s.entries_non_nzb += 1;
            non_nzb_keys.insert(key.to_ascii_lowercase());
        }
    }

    // Walk `items.db` deterministically and group live NZB files by job ID so each `.meta`
    // file is decoded at most once and dropped immediately after classification.
    let mut item_keys: Vec<&String> = items_store.entries.keys().collect();
    item_keys.sort();

    let mut items_reader = items_store.open_reader()?;
    let mut pending_by_job: BTreeMap<String, Vec<PendingFile>> = BTreeMap::new();
    for item_key in item_keys {
        let live = &items_store.entries[item_key];
        let raw = read_value_from(&mut items_reader, live, "items")?;
        let item = proto::decode_entry_item(&raw).map_err(|reason| Error::Database {
            name: "items",
            reason,
        })?;
        let folder = if item.name.is_empty() {
            item_key.as_str()
        } else {
            item.name.as_str()
        };

        let mut file_keys: Vec<&String> = item.files.keys().collect();
        file_keys.sort();

        for file_key in file_keys {
            let file_proto = &item.files[file_key];
            if file_proto.deleted {
                s.visible_files_deleted += 1;
                continue;
            }
            if file_proto.info_hash.is_empty() {
                s.visible_files_nzb += 1;
                s.record_failure("visible file has empty info hash");
                continue;
            }
            let lower_hash = file_proto.info_hash.to_ascii_lowercase();
            if non_nzb_keys.contains(&lower_hash) {
                s.visible_files_non_nzb += 1;
                continue;
            }
            let Some(rec) = nzb_entries.get(&lower_hash) else {
                s.record_failure("visible file references missing entry");
                continue;
            };

            let filename = if file_proto.name.is_empty() {
                file_key.as_str()
            } else {
                file_proto.name.as_str()
            };

            // Respect deletion in `entries.db` as well as `items.db`.
            if rec
                .entry
                .files
                .get(filename)
                .is_some_and(|entry_file| entry_file.deleted)
            {
                s.visible_files_deleted += 1;
                continue;
            }

            s.visible_files_nzb += 1;

            if !file_proto.name.is_empty() && file_proto.name != *file_key {
                s.record_failure("file key disagrees with file name");
                continue;
            }
            if !is_safe_component(folder) || !is_safe_component(filename) {
                s.record_failure("unsafe path component in items index");
                continue;
            }
            if !rec
                .entry
                .info_hash
                .eq_ignore_ascii_case(&file_proto.info_hash)
            {
                s.record_failure("entry info hash disagrees with index");
                continue;
            }

            let expected_folder = if rec.attr_folder.is_empty() {
                folder_naming.folder_for(
                    &rec.entry.name,
                    &rec.entry.original_filename,
                    &rec.entry.info_hash,
                )
            } else {
                rec.attr_folder.clone()
            };
            if expected_folder != folder {
                s.folder_name_mismatches += 1;
            }

            if rec.entry.action.eq_ignore_ascii_case("download") {
                s.record_skip(Skip::LocalDownload, file_proto.size);
                continue;
            }
            if file_proto.has_byte_range {
                s.record_skip(Skip::UnexpectedByteRange, file_proto.size);
                continue;
            }

            pending_by_job
                .entry(rec.entry.info_hash.clone())
                .or_default()
                .push(PendingFile {
                    folder: folder.to_owned(),
                    filename: filename.to_owned(),
                    size: file_proto.size,
                });
        }
    }

    let total_jobs = u64::try_from(pending_by_job.len()).unwrap_or(u64::MAX);
    let _ = progress.send((0, Some(total_jobs)));

    let mut referenced_stems: HashSet<String> = nzb_entries
        .values()
        .map(|rec| rec.entry.info_hash.clone())
        .collect();
    let mut importable_paths: HashSet<(String, String)> = HashSet::new();

    for (idx, (job_id, files)) in pending_by_job.into_iter().enumerate() {
        referenced_stems.insert(job_id.clone());
        classify_job(
            &root_canon,
            &meta_canon,
            &job_id,
            &files,
            &mut s,
            &mut importable_paths,
        );
        let done = u64::try_from(idx + 1).unwrap_or(u64::MAX);
        if done.is_multiple_of(32) || done == total_jobs {
            let _ = progress.send((done, Some(total_jobs)));
        }
    }

    s.unmatched_meta_files = u64::try_from(
        meta_files
            .iter()
            .filter(|stem| !referenced_stems.contains(*stem))
            .count(),
    )
    .unwrap_or(u64::MAX);

    if !library_dirs.is_empty() {
        s.library_links = Some(scan_library_dirs(
            library_dirs,
            &s.mount_dir,
            &importable_paths,
        ));
    }

    Ok(s)
}

fn read_config(root_canon: &Path, path: &Path) -> Result<Config, Error> {
    let bytes =
        read_regular_limited(root_canon, path, MAX_CONFIG_BYTES).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::NoConfig(path.to_owned()),
            std::io::ErrorKind::InvalidData => Error::Config,
            _ => Error::Io {
                path: path.to_owned(),
                source: e,
            },
        })?;
    let text = String::from_utf8(bytes).map_err(|_| Error::Config)?;
    Config::parse(&text)
}

fn count_active_queue_nzbs(queue: &StoreIndex) -> Result<u64, Error> {
    let mut reader = queue.open_reader()?;
    let mut active = 0u64;
    for live in queue.entries.values() {
        let raw = read_value_from(&mut reader, live, "queue")?;
        let entry = proto::decode_entry(&raw).map_err(|reason| Error::Database {
            name: "queue",
            reason,
        })?;
        let is_nzb = entry.protocol.eq_ignore_ascii_case("nzb");
        let completed = entry.is_complete
            || entry.status.eq_ignore_ascii_case("completed")
            || entry.state.eq_ignore_ascii_case("completed");
        if is_nzb && !completed {
            active += 1;
        }
    }
    Ok(active)
}

fn count_staged_nzbs(root_canon: &Path, nzbs_dir: &Path) -> (u64, bool) {
    let resolved = match verify_regular_dir(root_canon, nzbs_dir) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (0, false),
        Err(_) => return (0, true),
    };
    let Ok(entries) = std::fs::read_dir(resolved) else {
        return (0, true);
    };
    let mut count = 0u64;
    let mut incomplete = false;
    for entry in entries {
        let Ok(entry) = entry else {
            incomplete = true;
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            incomplete = true;
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_staged = Path::new(name).extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("nzb")
                || ext.eq_ignore_ascii_case("queued")
                || ext.eq_ignore_ascii_case("processing")
        });
        if is_staged {
            count += 1;
        }
    }
    (count, incomplete)
}

fn scan_meta_dir(meta_canon: &Path, s: &mut Survey) -> HashSet<String> {
    let mut stems = HashSet::new();
    let Ok(entries) = std::fs::read_dir(meta_canon) else {
        s.meta_dir_incomplete = true;
        return stems;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            s.meta_dir_incomplete = true;
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            s.meta_dir_incomplete = true;
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(stem) = name_str.strip_suffix(".meta") else {
            continue;
        };
        stems.insert(stem.to_owned());

        let mut magic = [0u8; 1];
        match FsFile::open(entry.path()).and_then(|mut f| f.read(&mut magic)) {
            Ok(1) if magic[0] == codec::CODEC_MAGIC_V2 => s.meta_v2_files += 1,
            Ok(_) => s.meta_legacy_files += 1,
            Err(_) => s.meta_unreadable_files += 1,
        }
    }
    stems
}

fn classify_job(
    root_canon: &Path,
    meta_canon: &Path,
    job_id: &str,
    files: &[PendingFile],
    s: &mut Survey,
    importable_paths: &mut HashSet<(String, String)>,
) {
    if !is_safe_component(job_id) {
        tracing::warn!(
            reason = "unsafe job id in entries database",
            "skipping Decypharr job"
        );
        for _ in files {
            s.record_failure("unsafe job id in entries database");
        }
        return;
    }

    let meta_path = meta_canon.join(format!("{job_id}.meta"));
    let bytes = match read_regular_limited(root_canon, &meta_path, MAX_META_BYTES) {
        Ok(b) => b,
        Err(err) => {
            let reason = if err.kind() == std::io::ErrorKind::NotFound {
                "missing .meta file for job"
            } else {
                "unreadable .meta file"
            };
            tracing::warn!(job_id = %job_id, reason, "skipping Decypharr job");
            for _ in files {
                s.record_failure(reason);
            }
            return;
        }
    };

    let nzb_meta = match codec::decode_v2(&bytes) {
        Ok(m) => m,
        Err(DecodeError::LegacyProto) => {
            tracing::warn!(
                job_id = %job_id,
                reason = Skip::LegacyMetaFormat.reason(),
                "skipping Decypharr job"
            );
            for file in files {
                s.record_skip(Skip::LegacyMetaFormat, file.size);
            }
            return;
        }
        Err(DecodeError::Corrupt(reason)) => {
            tracing::warn!(job_id = %job_id, reason, "skipping Decypharr job");
            for _ in files {
                s.record_failure(reason);
            }
            return;
        }
    };

    if !nzb_meta.id.is_empty() && !nzb_meta.id.eq_ignore_ascii_case(job_id) {
        const REASON: &str = "job id in .meta disagrees with entry";
        tracing::warn!(job_id = %job_id, reason = REASON, "skipping Decypharr job");
        for _ in files {
            s.record_failure(REASON);
        }
        return;
    }

    if nzb_meta.is_bad {
        s.meta_bad_jobs += 1;
    }

    if !nzb_meta.status.eq_ignore_ascii_case("completed") {
        tracing::warn!(
            job_id = %job_id,
            reason = Skip::IncompleteJob.reason(),
            "skipping Decypharr job"
        );
        for file in files {
            s.record_skip(Skip::IncompleteJob, file.size);
        }
        return;
    }

    // Index non-deleted files by exact name, flagging duplicates so we never silently pick
    // between two conflicting segment maps.
    let mut live_files: HashMap<&str, Option<&codec::NzbFileMeta>> = HashMap::new();
    let mut deleted_names: HashSet<&str> = HashSet::new();
    for meta_file in &nzb_meta.files {
        if meta_file.is_deleted {
            deleted_names.insert(meta_file.name.as_str());
            continue;
        }
        live_files
            .entry(meta_file.name.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(meta_file));
    }

    for pending in files {
        let Some(slot) = live_files.get(pending.filename.as_str()) else {
            if deleted_names.contains(pending.filename.as_str()) {
                s.visible_files_deleted += 1;
                s.visible_files_nzb = s.visible_files_nzb.saturating_sub(1);
            } else {
                s.record_failure("file missing from .meta");
            }
            continue;
        };
        let Some(meta_file) = slot else {
            s.record_failure("duplicate file name in .meta");
            continue;
        };
        if pending.size > 0 && meta_file.size != pending.size {
            s.record_failure("file size in items.db disagrees with .meta");
            continue;
        }

        match meta::classify(meta_file) {
            Outcome::OfflineTrusted(fm) => {
                s.offline_trusted += 1;
                s.offline_trusted_bytes = s.offline_trusted_bytes.saturating_add(fm.size());
                importable_paths.insert((pending.folder.clone(), pending.filename.clone()));
            }
            Outcome::OfflineUntrustedTail(fm) => {
                s.offline_untrusted_tail += 1;
                s.offline_untrusted_tail_bytes =
                    s.offline_untrusted_tail_bytes.saturating_add(fm.size());
                importable_paths.insert((pending.folder.clone(), pending.filename.clone()));
            }
            Outcome::Probe { estimated_probes } => {
                s.needs_probe += 1;
                if let Ok(n) = u64::try_from(meta_file.size) {
                    s.needs_probe_bytes = s.needs_probe_bytes.saturating_add(n);
                }
                s.estimated_probes = s.estimated_probes.saturating_add(estimated_probes);
                importable_paths.insert((pending.folder.clone(), pending.filename.clone()));
            }
            Outcome::Skipped(skip) => s.record_skip(skip, meta_file.size),
            Outcome::Failed(reason) => s.record_failure(reason),
        }
    }
}

fn scan_library_dirs(
    roots: &[PathBuf],
    mount_dir: &str,
    importable: &HashSet<(String, String)>,
) -> LibraryLinks {
    let mut out = LibraryLinks::default();
    let mount_prefix = mount_dir.trim_end_matches('/');
    let mut matched_set: HashSet<(String, String)> = HashSet::new();

    for root in roots {
        let Ok(meta) = std::fs::symlink_metadata(root) else {
            out.roots_unreadable += 1;
            continue;
        };
        if !meta.file_type().is_dir() {
            out.roots_unreadable += 1;
            continue;
        }
        out.roots_scanned += 1;

        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                out.dirs_unreadable += 1;
                continue;
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    out.dirs_unreadable += 1;
                    continue;
                };
                let Ok(ft) = entry.file_type() else {
                    out.dirs_unreadable += 1;
                    continue;
                };
                if ft.is_dir() {
                    // Never follows symlinks: `is_dir()` is false on symlink entries.
                    stack.push(entry.path());
                } else if ft.is_symlink() {
                    let link_path = entry.path();
                    let Ok(target) = std::fs::read_link(&link_path) else {
                        continue;
                    };
                    let resolved = if target.is_absolute() {
                        lexical_normalize(&target)
                    } else {
                        lexical_normalize(&dir.join(&target))
                    };
                    let Some(rel) = strip_mount_prefix(&resolved, mount_prefix) else {
                        continue;
                    };
                    if let Some((folder, file)) = split_two(rel.strip_prefix("__all__/"))
                        && importable.contains(&(folder.to_owned(), file.to_owned()))
                    {
                        out.matched_all_links += 1;
                        matched_set.insert((folder.to_owned(), file.to_owned()));
                    } else if let Some((folder, file)) = split_two(rel.strip_prefix("nzbs/"))
                        && importable.contains(&(folder.to_owned(), file.to_owned()))
                    {
                        out.matched_nzbs_links += 1;
                        matched_set.insert((folder.to_owned(), file.to_owned()));
                    } else {
                        out.other_mount_links += 1;
                    }
                }
            }
        }
    }

    out.matched_files = u64::try_from(matched_set.len()).unwrap_or(u64::MAX);
    out
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn strip_mount_prefix<'a>(resolved: &'a Path, mount_prefix: &str) -> Option<&'a str> {
    if mount_prefix.is_empty() {
        return None;
    }
    let s = resolved.to_str()?;
    let rest = s.strip_prefix(mount_prefix)?;
    rest.strip_prefix('/')
}

fn split_two(rest: Option<&str>) -> Option<(&str, &str)> {
    let rest = rest?;
    let (folder, file) = rest.split_once('/')?;
    if folder.is_empty() || file.is_empty() || file.contains('/') {
        return None;
    }
    Some((folder, file))
}

/// Formats decimal byte sizes (KB = 10^3, MB = 10^6, GB = 10^9, TB = 10^12).
fn format_decimal_bytes(bytes: u64) -> String {
    const KB: u64 = 1_000;
    const MB: u64 = 1_000_000;
    const GB: u64 = 1_000_000_000;
    const TB: u64 = 1_000_000_000_000;

    let (unit, label) = if bytes >= TB {
        (TB, "TB")
    } else if bytes >= GB {
        (GB, "GB")
    } else if bytes >= MB {
        (MB, "MB")
    } else if bytes >= KB {
        (KB, "KB")
    } else {
        return format!("{bytes} B");
    };
    let whole = bytes / unit;
    let tenths = (bytes % unit) / (unit / 10);
    format!("{whole}.{tenths} {label}")
}

impl fmt::Display for Survey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Decypharr install")?;
        writeln!(
            f,
            "  databases: entries.db v{}, items.db v{}, queue.db {}",
            self.entries_db_version,
            self.items_db_version,
            self.queue_db_version
                .map_or_else(|| "absent".to_owned(), |v| format!("v{v}"))
        )?;
        let mount_label = if self.mount_dir.is_empty() {
            "(unset)"
        } else {
            self.mount_dir.as_str()
        };
        let mount_type = if self.mount_type.is_empty() {
            "unspecified"
        } else {
            self.mount_type.as_str()
        };
        writeln!(f, "  mount: {mount_label} ({mount_type})")?;
        writeln!(
            f,
            "  folder naming: {}, default download action: {}",
            self.folder_naming.as_str(),
            self.default_download_action
        )?;
        writeln!(
            f,
            "  entries: {} total ({} NZB, {} non-NZB, {} marked bad)",
            self.entries_total, self.entries_nzb, self.entries_non_nzb, self.entries_bad
        )?;
        if !self.entries_by_action.is_empty() {
            write!(f, "  NZB actions:")?;
            for (action, count) in &self.entries_by_action {
                write!(f, " {action}={count}")?;
            }
            writeln!(f)?;
        }
        writeln!(
            f,
            "  visible files: {} NZB, {} non-NZB, {} deleted",
            self.visible_files_nzb, self.visible_files_non_nzb, self.visible_files_deleted
        )?;
        writeln!(
            f,
            "  metadata: {} codec v2, {} legacy, {} unmatched, {} bad jobs",
            self.meta_v2_files,
            self.meta_legacy_files,
            self.unmatched_meta_files,
            self.meta_bad_jobs
        )?;
        if self.folder_name_mismatches > 0 {
            writeln!(
                f,
                "  folder name mismatches between items.db and entries.db: {}",
                self.folder_name_mismatches
            )?;
        }

        writeln!(
            f,
            "  importable: {} files ({})",
            self.importable_files(),
            format_decimal_bytes(self.importable_bytes())
        )?;
        writeln!(
            f,
            "    offline (trusted sizes): {} ({})",
            self.offline_trusted,
            format_decimal_bytes(self.offline_trusted_bytes)
        )?;
        writeln!(
            f,
            "    offline (untrusted tail): {} ({})",
            self.offline_untrusted_tail,
            format_decimal_bytes(self.offline_untrusted_tail_bytes)
        )?;
        writeln!(
            f,
            "    needs NNTP probe: {} ({}, ~{} probes)",
            self.needs_probe,
            format_decimal_bytes(self.needs_probe_bytes),
            self.estimated_probes
        )?;

        if !self.skipped.is_empty() {
            let total_skipped: u64 = self.skipped.values().sum();
            writeln!(
                f,
                "  skipped: {total_skipped} ({})",
                format_decimal_bytes(self.skipped_bytes)
            )?;
            for (skip, count) in &self.skipped {
                writeln!(f, "    {count}: {}", skip.reason())?;
            }
        }
        if !self.failures.is_empty() {
            let total_failed: u64 = self.failures.values().sum();
            writeln!(f, "  unreadable or inconsistent: {total_failed}")?;
            for (reason, count) in &self.failures {
                writeln!(f, "    {count}: {reason}")?;
            }
        }

        writeln!(
            f,
            "  providers: {} ({} primary, {} backup; {} catalog matched, {} custom with catalog backbone, {} custom without backbone)",
            self.providers.total,
            self.providers.primaries,
            self.providers.backups,
            self.providers.catalog_matched,
            self.providers.custom_with_catalog_backbone,
            self.providers.custom_without_backbone
        )?;
        if self.providers.unmatched_backbones > 0 || self.providers.incomplete_credentials > 0 {
            writeln!(
                f,
                "    attention: {} unmatched backbones, {} with incomplete credentials",
                self.providers.unmatched_backbones, self.providers.incomplete_credentials
            )?;
        }
        writeln!(
            f,
            "  arrs: {} matched, {} unknown profile, {} incomplete, {} Prowlarr skipped, {} Readarr skipped",
            self.arrs.matched,
            self.arrs.unknown_profile,
            self.arrs.incomplete,
            self.arrs.prowlarr_skipped,
            self.arrs.readarr_skipped
        )?;

        if let Some(links) = &self.library_links {
            writeln!(
                f,
                "  library links ({} roots scanned, {} unreadable roots, {} unreadable folders): {} __all__/ links, {} nzbs/ links ({} distinct importable files), {} other links under old mount",
                links.roots_scanned,
                links.roots_unreadable,
                links.dirs_unreadable,
                links.matched_all_links,
                links.matched_nzbs_links,
                links.matched_files,
                links.other_mount_links
            )?;
        } else {
            writeln!(
                f,
                "  library links: not scanned (pass --library-dir <folder> to inspect symlinks)"
            )?;
        }

        // Actionable notes and migration caveats.
        let mut notes: Vec<&str> = Vec::new();
        if self.is_mixed_library() {
            notes.push(
                "mixed library detected (debrid present): keep Decypharr on its existing mount path and use a separate infinidysk mount path",
            );
        }
        if self.has_direct_mount_mode() {
            notes.push(
                "direct mount mode (action=none) detected: switch to symlinks before migrating",
            );
        }
        if self.strm_enabled {
            notes.push(
                "STRM export is enabled: STRM cutover is not yet supported by symlink migration",
            );
        }
        if !self.url_base.is_empty() && self.url_base != "/" {
            notes.push(
                "non-empty url_base configured: update SAB client URLs in Arrs after cutover",
            );
        }
        if self.queue_active_nzbs > 0 || self.staged_nzb_files > 0 {
            notes.push(
                "active or staged NZB jobs present: drain the Decypharr queue before cutover",
            );
        }
        if self.staged_nzbs_incomplete {
            notes.push("could not read all of usenet/nzbs; staged jobs may exist");
        }
        if self.meta_dir_incomplete || self.meta_unreadable_files > 0 {
            notes.push(
                "some files in usenet/meta could not be read; inventory counts may be incomplete",
            );
        }
        if self.meta_legacy_files > 0 {
            notes.push(
                "legacy protobuf .meta files found: open a copy with Decypharr v2.5+ to convert them if needed",
            );
        }
        notes.push(
            "imported files carry native metadata without original NZB XML or PAR2 proofs (NZB export, reprocessing, and PAR2 repair are unavailable for them)",
        );

        writeln!(f, "  notes:")?;
        for note in notes {
            writeln!(f, "    - {note}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_byte_formatting_uses_base_10_units() {
        assert_eq!(format_decimal_bytes(999), "999 B");
        assert_eq!(format_decimal_bytes(1_500), "1.5 KB");
        assert_eq!(format_decimal_bytes(2_500_000), "2.5 MB");
        assert_eq!(format_decimal_bytes(1_200_000_000), "1.2 GB");
        assert_eq!(format_decimal_bytes(3_400_000_000_000), "3.4 TB");
    }

    #[test]
    fn safe_component_allows_backslash_and_rejects_traversal() {
        assert!(is_safe_component("100"));
        assert!(is_safe_component(r"sub\1.mkv"));
        assert!(!is_safe_component(""));
        assert!(!is_safe_component("."));
        assert!(!is_safe_component(".."));
        assert!(!is_safe_component("a/b"));
        assert!(!is_safe_component("a\0b"));
    }
}
