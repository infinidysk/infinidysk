//! Read-only survey of a Decypharr data folder (`import-report --from decypharr`).
//!
//! Never writes to the source directory, never creates lock files, never follows symlinks
//! inside the source directory, and never contacts Usenet providers or Arrs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map};
use std::fmt;
use std::fs::File as FsFile;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use infinidysk_core::format_decimal_bytes;

use super::appendstore::{StoreIndex, read_value_from};
use super::apply::{Candidate, Manifest};
use super::codec::{self, DecodeError};
use super::config::{ArrSummary, Config, FolderNaming, ProviderCatalogSummary, custom_url_base_of};
use super::debrid::{self, DebridSurvey, HostedFile, Logins, Shown};
use super::meta::{self, Outcome, Skip};
use super::proto::{self, EntryItemProto, EntryProto, FileProto};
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
    pub links_unreadable: u64,
    pub matched_all_links: u64,
    pub matched_nzbs_links: u64,
    /// Through any other folder of the old mount, such as `torrents/` or an account's.
    pub matched_group_links: u64,
    pub other_mount_links: u64,
    pub matched_files: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum QueueScan {
    #[default]
    Skipped,
    Complete,
    StagingIncomplete,
}

/// Complete read-only survey of a Decypharr data folder.
#[derive(Debug, Default)]
pub struct Survey {
    pub entries_db_version: u32,
    pub items_db_version: u32,
    pub queue_db_version: Option<u32>,
    queue_scan: QueueScan,
    pub mount_dir: String,
    pub mount_type: String,
    pub folder_naming: FolderNaming,
    pub default_download_action: String,
    pub url_base: String,
    pub strm_enabled: bool,
    pub strm_ready: bool,
    pub strm_delivery_mode: String,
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
    pub queue_failed_nzbs: u64,
    /// Debrid jobs whose files are not handed to an Arr yet.
    pub queue_active_debrid: u64,
    pub staged_nzb_files: u64,

    pub offline_untrusted_tail: u64,
    pub offline_untrusted_tail_bytes: u64,
    pub needs_probe: u64,
    pub needs_probe_bytes: u64,
    pub estimated_probes: u64,
    pub skipped: BTreeMap<Skip, u64>,
    pub skipped_bytes: u64,
    /// Files the import cannot join between the indexes, of either kind.
    pub failures: BTreeMap<&'static str, u64>,

    pub debrid: DebridSurvey,

    pub library_links: Option<LibraryLinks>,
}

impl Survey {
    #[must_use]
    pub fn importable_files(&self) -> u64 {
        self.offline_untrusted_tail + self.needs_probe + self.debrid.importable().files
    }

    #[must_use]
    pub fn importable_bytes(&self) -> u64 {
        self.offline_untrusted_tail_bytes + self.needs_probe_bytes + self.debrid.importable().bytes
    }

    /// Whether an export of signed links explains that Decypharr has no mount. The type
    /// `none` alone does not: symlinks lead to the path whatever the type is, and another
    /// program can mount it.
    #[must_use]
    pub fn is_export_only(&self) -> bool {
        self.strm_ready
            && (self.mount_dir.is_empty() || self.mount_type.eq_ignore_ascii_case("none"))
    }

    /// Whether files of Decypharr are read below a path that the settings name.
    #[must_use]
    pub fn has_mount(&self) -> bool {
        !self.mount_dir.is_empty() && !self.is_export_only()
    }

    /// Whether Decypharr has to go on: for debrid files that the import leaves behind, or
    /// because something of ours cannot stand in for its mount. A library may read debrid
    /// files straight from it, or through a folder that is named like one of ours.
    #[must_use]
    pub fn needs_source(&self) -> bool {
        self.debrid.needs_source()
            || (self.has_mount() && (self.debrid.direct > 0 || self.debrid.own_names))
    }

    /// Whether its mount has to stay where it is for that.
    #[must_use]
    pub fn needs_source_mount(&self) -> bool {
        self.has_mount() && self.needs_source()
    }

    /// Why a library that is read straight from the old mount cannot be imported, and what
    /// to do about it. A single debrid download is no reason: it is imported, and
    /// [`needs_source_mount`](Self::needs_source_mount) keeps the mount for it.
    #[must_use]
    pub fn direct_mount_problem(&self) -> Option<String> {
        if self.is_export_only() {
            return None;
        }
        if self.default_download_action.eq_ignore_ascii_case("none") {
            return Some(
                "Decypharr direct mount mode is unsupported. Switch to symlinks before importing"
                    .to_owned(),
            );
        }
        let count = self.entries_by_action.get("none").copied().unwrap_or(0);
        (count > 0).then(|| {
            format!(
                "Decypharr has Usenet downloads with the action \"none\" ({count}), whose files are read straight from its mount. Add them again there with symlinks, or remove them there. Then import again"
            )
        })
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
    let dir = dir.to_owned();
    let library_dirs = library_dirs.to_vec();
    checking(progress, move |tx| {
        survey_blocking(&dir, &library_dirs, tx, None)
    })
    .await
}

type JobProgress = tokio::sync::watch::Sender<(u64, Option<u64>)>;

pub(super) async fn checking<T: Send + 'static>(
    progress: impl Fn(Progress),
    scan: impl FnOnce(&JobProgress) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    progress(Progress::counting(Stage::Checking));
    let (tx, mut rx) = tokio::sync::watch::channel((0, None));
    let work = tokio::task::spawn_blocking(move || scan(&tx));

    while rx.changed().await.is_ok() {
        let (done, total) = *rx.borrow_and_update();
        if let Some(total) = total {
            progress(Progress::at(Stage::Checking, done, total));
        }
    }
    work.await?
}

struct EntryRecord {
    entry: EntryProto,
    attr_folder: String,
}

impl EntryRecord {
    /// The folder the mount shows the entry in.
    fn folder(&self, naming: FolderNaming) -> String {
        if self.attr_folder.is_empty() {
            naming.folder_for(
                &self.entry.name,
                &self.entry.original_filename,
                &self.entry.info_hash,
            )
        } else {
            self.attr_folder.clone()
        }
    }
}

enum EntrySlot {
    Nzb(Box<EntryRecord>),
    Debrid(Box<EntryRecord>),
    /// Several entries whose keys differ only in case; whether one is of a debrid service.
    Conflict(bool),
}

/// A row of `items.db` joined with its entry.
enum Joined<'a> {
    Deleted,
    /// The two databases contradict each other.
    Broken(&'static str),
    File(&'a str, &'a FileProto),
}

const NOT_IN_ENTRY: &str = "visible file missing from entry";
const UNSAFE_NAME: &str = "unsafe path component in items index";

/// Joins file `file_key` of `folder` with `entry`, which its row names. Neither database
/// wins over the other: a file is used only when both agree on it.
fn join<'a>(
    folder: &str,
    item: &'a EntryItemProto,
    file_key: &'a str,
    entry: &'a EntryProto,
) -> Joined<'a> {
    let row = &item.files[file_key];
    if !item.name.is_empty() && item.name != folder {
        return Joined::Broken("folder key disagrees with item name");
    }
    let filename = if row.name.is_empty() {
        file_key
    } else {
        row.name.as_str()
    };
    let Some(file) = entry.files.get(filename) else {
        return Joined::Broken(NOT_IN_ENTRY);
    };
    if file.deleted {
        return Joined::Deleted;
    }
    let same_hash = |hash: &str| hash.eq_ignore_ascii_case(&entry.info_hash);
    let broken = if !row.name.is_empty() && row.name != file_key {
        "file key disagrees with file name"
    } else if !file.name.is_empty() && file.name != filename {
        "entry file key disagrees with file name"
    } else if !is_safe_component(folder) || !is_safe_component(filename) {
        UNSAFE_NAME
    } else if !same_hash(&row.info_hash) {
        "entry info hash disagrees with index"
    } else if !file.info_hash.is_empty() && !same_hash(&file.info_hash) {
        "entry file info hash disagrees with entry"
    } else if file.size > 0 && row.size > 0 && file.size != row.size {
        "file size in items.db disagrees with entries.db"
    } else {
        return Joined::File(filename, file);
    };
    Joined::Broken(broken)
}

struct PendingFile {
    file_id: String,
    category: String,
    added: i64,
    folder: String,
    filename: String,
    size: i64,
}

pub(super) fn survey_blocking(
    dir: &Path,
    library_dirs: &[PathBuf],
    progress: &JobProgress,
    mut manifest: Option<&mut Manifest>,
) -> Result<Survey, Error> {
    let raw_config_path = dir.join("config.json");
    let root_canon = std::fs::canonicalize(dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NoConfig(raw_config_path)
        } else {
            Error::Io {
                path: dir.to_owned(),
                source: e,
            }
        }
    })?;
    let config_path = root_canon.join("config.json");
    let config = read_config(&root_canon, &config_path)?;

    let db_dir = root_canon.join("db");
    let db_canon = verify_regular_dir(&root_canon, &db_dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NoDbDir(dir.join("db"))
        } else {
            Error::Io {
                path: dir.join("db"),
                source: e,
            }
        }
    })?;

    // An install without Usenet need not have one.
    let meta_dir = root_canon.join("usenet").join("meta");
    let meta_canon = match verify_regular_dir(&root_canon, &meta_dir) {
        Ok(canon) => Some(canon),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => {
            return Err(Error::Io {
                path: dir.join("usenet").join("meta"),
                source,
            });
        }
    };

    let entries_store = StoreIndex::open(&root_canon, &db_canon.join("entries.db"), "entries")?;
    let items_store = StoreIndex::open(&root_canon, &db_canon.join("items.db"), "items")?;
    let folder_naming = config.folder_naming();
    let logins = Logins::of(&config);
    let mut s = Survey {
        entries_db_version: entries_store.version,
        items_db_version: items_store.version,
        mount_dir: config.mount_dir().to_owned(),
        mount_type: config.mount.kind.clone(),
        folder_naming,
        default_download_action: config.default_download_action().to_owned(),
        url_base: config.url_base.clone(),
        strm_enabled: config.strm.enabled,
        strm_ready: config.strm_active() && config.can_sign_streams(),
        strm_delivery_mode: config.strm.delivery_mode.clone(),
        providers: config.provider_catalog_summary(),
        arrs: config.infer_arrs().1,
        ..Survey::default()
    };

    // The queue is diagnostic only. It cannot affect completed files on startup.
    if manifest.is_none() {
        match StoreIndex::open(&root_canon, &db_canon.join("queue.db"), "queue") {
            Ok(queue) => {
                s.queue_db_version = Some(queue.version);
                let counts = count_queue(&queue)?;
                s.queue_active_nzbs = counts.active_nzbs;
                s.queue_failed_nzbs = counts.failed_nzbs;
                s.queue_active_debrid = counts.active_debrid;
            }
            Err(Error::NoDatabase(_)) => {}
            Err(err) => return Err(err),
        }
        let nzbs_dir = root_canon.join("usenet").join("nzbs");
        let (staged, incomplete) = count_staged_nzbs(&root_canon, &nzbs_dir);
        s.staged_nzb_files = staged;
        s.queue_scan = if incomplete {
            QueueScan::StagingIncomplete
        } else {
            QueueScan::Complete
        };
    }

    // Inventory `.meta` files on disk so we can classify v2 vs legacy and report unmatched ones.
    let meta_files = meta_canon
        .as_deref()
        .map_or_else(HashSet::new, |meta| scan_meta_dir(meta, &mut s));

    // Visit live keys in deterministic order. Mark case-insensitive collisions between
    // library entries as `EntrySlot::Conflict` so neither wins silently.
    let mut entry_keys: Vec<&String> = entries_store.entries.keys().collect();
    entry_keys.sort();
    let mut entries_reader = entries_store.open_reader()?;
    let mut entry_slots: HashMap<String, EntrySlot> = HashMap::new();
    let mut referenced_stems: HashSet<String> = HashSet::new();
    for key in entry_keys {
        let live = &entries_store.entries[key];
        let raw = read_value_from(&mut entries_reader, live, "entries")?;
        if let Some(m) = &mut manifest {
            m.record(key, &raw);
        }
        // Keep system records such as __migration_status__ in the resume fingerprint.
        // Their values use a different protobuf schema.
        if key.starts_with("__") {
            continue;
        }
        let entry = proto::decode_entry(&raw).map_err(|reason| Error::Database {
            name: "entries",
            reason,
        })?;
        s.entries_total += 1;
        s.entries_bad += u64::from(entry.bad);
        let lower = key.to_ascii_lowercase();
        let attr_folder = live.attributes.get("name").cloned().unwrap_or_default();
        let slot = if entry.protocol.eq_ignore_ascii_case("nzb") {
            s.entries_nzb += 1;
            let action = if entry.action.is_empty() {
                "symlink".to_owned()
            } else {
                entry.action.to_ascii_lowercase()
            };
            *s.entries_by_action.entry(action).or_default() += 1;
            referenced_stems.insert(entry.info_hash.clone());
            EntrySlot::Nzb(Box::new(EntryRecord { entry, attr_folder }))
        } else {
            s.entries_non_nzb += 1;
            s.debrid.bad += u64::from(entry.bad);
            s.debrid.direct += u64::from(entry.action.eq_ignore_ascii_case("none"));
            EntrySlot::Debrid(Box::new(EntryRecord { entry, attr_folder }))
        };
        match entry_slots.entry(lower) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                let debrid = [e.get(), &slot]
                    .into_iter()
                    .any(|slot| matches!(slot, EntrySlot::Debrid(_) | EntrySlot::Conflict(true)));
                e.insert(EntrySlot::Conflict(debrid));
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(slot);
            }
        }
    }

    if meta_canon.is_none() && s.entries_nzb > 0 {
        return Err(Error::NoMetaDir(dir.join("usenet").join("meta")));
    }

    // Walk `items.db` deterministically and group live NZB files by job ID so each `.meta`
    // file is decoded at most once and dropped immediately after classification.
    let mut item_keys: Vec<&String> = items_store.entries.keys().collect();
    item_keys.sort();

    let mut items_reader = items_store.open_reader()?;
    let mut pending_by_job: BTreeMap<String, Vec<PendingFile>> = BTreeMap::new();
    // By entry and file name.
    let mut hosted: BTreeMap<String, BTreeMap<String, Shown>> = BTreeMap::new();
    for item_key in item_keys {
        let live = &items_store.entries[item_key];
        let raw = read_value_from(&mut items_reader, live, "items")?;
        if let Some(m) = &mut manifest {
            m.record(item_key, &raw);
        }
        let item = proto::decode_entry_item(&raw).map_err(|reason| Error::Database {
            name: "items",
            reason,
        })?;
        // Decypharr resolves library folders by the items.db key.
        let folder = item_key.as_str();

        let mut file_keys: Vec<&String> = item.files.keys().collect();
        file_keys.sort();

        for file_key in file_keys {
            let row = &item.files[file_key];
            let hash = row.info_hash.to_ascii_lowercase();
            let slot = entry_slots.get(&hash);
            if row.deleted {
                s.visible_files_deleted += 1;
                s.debrid.deleted += u64::from(matches!(slot, Some(EntrySlot::Debrid(_))));
                continue;
            }
            if hash.is_empty() {
                s.visible_files_nzb += 1;
                s.record_failure("visible file has empty info hash");
                continue;
            }
            let (rec, debrid) = match slot {
                Some(EntrySlot::Nzb(rec)) => (rec, false),
                Some(EntrySlot::Debrid(rec)) => (rec, true),
                Some(EntrySlot::Conflict(debrid)) => {
                    s.debrid.inconsistent += u64::from(*debrid);
                    s.record_failure("conflicting case-insensitive entry keys");
                    continue;
                }
                None => {
                    s.record_failure("visible file references missing entry");
                    continue;
                }
            };
            let joined = join(folder, &item, file_key, &rec.entry);
            if matches!(joined, Joined::Deleted) {
                s.visible_files_deleted += 1;
                s.debrid.deleted += u64::from(debrid);
                continue;
            }
            if debrid {
                s.visible_files_non_nzb += 1;
            } else {
                s.visible_files_nzb += 1;
            }
            let (filename, entry_file) = match joined {
                Joined::File(filename, file) => (filename, file),
                Joined::Broken(reason) => {
                    s.record_failure(reason);
                    // Decypharr itself cannot open these two.
                    let served = !matches!(reason, NOT_IN_ENTRY | UNSAFE_NAME);
                    s.debrid.inconsistent += u64::from(debrid && served);
                    continue;
                }
                Joined::Deleted => continue,
            };
            let expected = rec.folder(folder_naming) == folder;
            if !expected {
                s.folder_name_mismatches += 1;
            }

            let file_size = if row.size > 0 {
                row.size
            } else {
                entry_file.size
            };
            let added = added(&rec.entry, row.added_on_unix, entry_file.added_on_unix);

            let ranged = row.has_byte_range || entry_file.has_byte_range;
            // One folder name repeats for all its files, so it is measured before it is copied.
            if debrid && folder.len() + filename.len() > debrid::MAX_PATH {
                *s.debrid.skipped.entry(Skip::InvalidNames).or_default() += 1;
                continue;
            }
            if debrid {
                let legacy = format!("__all__/{folder}/{filename}");
                // An earlier folder setting can have left the same file in a second folder.
                match hosted.entry(hash).or_default().entry(filename.to_owned()) {
                    btree_map::Entry::Occupied(mut known) => {
                        let known = known.get_mut();
                        known.ranged |= ranged;
                        let at = if expected { 0 } else { known.legacy.len() };
                        known.legacy.insert(at, legacy);
                    }
                    btree_map::Entry::Vacant(new) => {
                        new.insert(Shown {
                            name: filename.to_owned(),
                            size: file_size,
                            added,
                            file_id: entry_file.id.clone(),
                            ranged,
                            legacy: vec![legacy],
                        });
                    }
                }
                continue;
            }

            // The library has copies of these files, so only the export still streams any. It
            // uses the entry's folder. The index can still list one from an earlier naming.
            if rec.entry.action.eq_ignore_ascii_case("download")
                && !(expected && config.exports(filename, &entry_file.id))
            {
                s.record_skip(Skip::LocalDownload, file_size);
                if let Some(m) = &mut manifest {
                    m.skip(folder, filename, Skip::LocalDownload.reason());
                }
                continue;
            }
            if ranged {
                s.record_skip(Skip::UnexpectedByteRange, file_size);
                if let Some(m) = &mut manifest {
                    m.skip(folder, filename, Skip::UnexpectedByteRange.reason());
                }
                continue;
            }

            pending_by_job
                .entry(rec.entry.info_hash.clone())
                .or_default()
                .push(PendingFile {
                    file_id: entry_file.id.clone(),
                    folder: folder.to_owned(),
                    filename: filename.to_owned(),
                    size: file_size,
                    category: rec.entry.category.clone(),
                    added,
                });
        }
    }

    let total_jobs = u64::try_from(pending_by_job.len()).unwrap_or(u64::MAX);
    let _ = progress.send((0, Some(total_jobs)));

    let mut importable_paths: HashSet<(String, String)> = HashSet::new();

    for (idx, (job_id, files)) in pending_by_job.into_iter().enumerate() {
        referenced_stems.insert(job_id.clone());
        classify_job(
            &root_canon,
            &meta_dir,
            &job_id,
            &files,
            &mut s,
            &mut importable_paths,
            manifest.as_deref_mut(),
        );
        let done = u64::try_from(idx + 1).unwrap_or(u64::MAX);
        if done.is_multiple_of(32) || done == total_jobs {
            let _ = progress.send((done, Some(total_jobs)));
        }
    }

    let debrid = DebridEntries {
        config: &config,
        slots: &entry_slots,
        naming: folder_naming,
        logins: &logins,
    };
    debrid.classify(
        hosted,
        &mut s.debrid,
        &mut importable_paths,
        manifest.as_deref_mut(),
    );

    s.unmatched_meta_files = u64::try_from(
        meta_files
            .iter()
            .filter(|stem| !referenced_stems.contains(*stem))
            .count(),
    )
    .unwrap_or(u64::MAX);

    let mount = Path::new(&s.mount_dir);
    if !library_dirs.is_empty() && mount.is_absolute() {
        let groups = config.mount_groups();
        let links = scan_library_dirs(library_dirs, mount, &groups, &importable_paths);
        s.library_links = Some(links);
    }

    if let Some(m) = manifest {
        m.root = root_canon;
        m.config = config;
    }
    Ok(s)
}

/// When a file was added, in Unix seconds; 0 when no record says.
fn added(entry: &EntryProto, row: i64, file: i64) -> i64 {
    [row, file, entry.added_on_unix, entry.created_at_unix]
        .into_iter()
        .find(|&t| t > 0)
        .unwrap_or_default()
}

/// The entries of debrid services, with what decides about them.
struct DebridEntries<'a> {
    config: &'a Config,
    slots: &'a HashMap<String, EntrySlot>,
    naming: FolderNaming,
    logins: &'a Logins,
}

impl DebridEntries<'_> {
    fn classify(
        &self,
        mut shown: BTreeMap<String, BTreeMap<String, Shown>>,
        s: &mut DebridSurvey,
        importable: &mut HashSet<(String, String)>,
        mut manifest: Option<&mut Manifest>,
    ) {
        (s.accounts, s.accounts_without_token) = self.logins.counts();
        s.more_tokens = self.config.debrids.iter().any(debrid::has_more_tokens);
        s.own_names = self.config.has_own_names();
        let mut categories = BTreeSet::new();
        for (hash, slot) in self.slots {
            let EntrySlot::Debrid(rec) = slot else {
                continue;
            };
            if !rec.entry.category.is_empty() && self.logins.takes(&rec.entry) {
                categories.insert(rec.entry.category.clone());
            }
            if self.config.strm_active() {
                let hidden = hidden(&rec.entry);
                let mut hidden = hidden.peekable();
                if hidden.peek().is_some() {
                    let files = shown.entry(hash.clone()).or_default();
                    for file in hidden {
                        files.entry(file.name.clone()).or_insert(file);
                    }
                }
            }
        }
        let clients = self.logins.clients(self.config, &categories);
        s.clients = clients.len() as u64;

        for (hash, files) in shown {
            let Some(EntrySlot::Debrid(rec)) = self.slots.get(&hash) else {
                continue;
            };
            let files: Vec<Shown> = files.into_values().collect();
            let total = files.iter().map(|f| u64::try_from(f.size).unwrap_or(0));
            let (count, total) = (files.len() as u64, total.sum::<u64>());
            let folder = rec.folder(self.naming);
            let plan = debrid::plan(&rec.entry, folder, files, self.logins, self.config);
            let known = s.shown.entry(plan.home).or_default();
            known.jobs += 1;
            known.files += count;
            known.bytes = known.bytes.saturating_add(total);
            s.several_accounts += u64::from(plan.several_accounts);
            for (file, skip) in &plan.skipped {
                *s.skipped.entry(*skip).or_default() += 1;
                let unbound = matches!(skip, Skip::NoRemoteItem | Skip::NotFinished);
                s.linked += u64::from(unbound && rec.entry.has_link(&file.name));
                if let (Some(m), Some(path)) = (&mut manifest, file.legacy.first()) {
                    m.skip_path(path.clone(), skip.reason());
                }
            }
            let Some(job) = plan.job else { continue };
            s.private += u64::from(plan.private);
            let imported = s.imported.entry(plan.home).or_default();
            imported.jobs += 1;
            for file in &job.files {
                imported.add_file(file.size);
                let mut in_mount = false;
                for path in &file.shown.legacy {
                    if let Some((folder, name)) = split_two(path.strip_prefix("__all__/")) {
                        in_mount = true;
                        importable.insert((folder.to_owned(), name.to_owned()));
                    }
                }
                s.stream_only += u64::from(!in_mount);
            }
            if let Some(m) = &mut manifest {
                m.hosted.push(job);
            }
        }
        if let Some(m) = manifest {
            // What the mount showed keeps its folder name before what it hid.
            m.hosted.sort_by_key(|job| {
                let shown = |f: &HostedFile| f.shown.legacy[0].starts_with("__all__/");
                !job.files.iter().any(shown)
            });
            m.accounts.clone_from(&self.logins.accounts);
            m.clients = clients;
        }
    }
}

/// The files of an entry that signed links can name, as files that no path of the mount
/// shows. Decypharr writes and serves those links from the entry alone, also when a newer
/// entry has the same folder and file name.
fn hidden(entry: &EntryProto) -> impl Iterator<Item = Shown> {
    // Each path repeats the hash, so nothing else may stand in its place.
    let valid = matches!(
        debrid::info_hash(&entry.info_hash),
        Ok(_) | Err(Skip::Version2)
    );
    let signed =
        move |(_, file): &(&String, &FileProto)| valid && !file.deleted && !file.id.is_empty();
    entry.files.iter().filter(signed).map(|(name, file)| Shown {
        name: name.clone(),
        size: file.size,
        added: added(entry, 0, file.added_on_unix),
        file_id: file.id.clone(),
        ranged: file.has_byte_range,
        // The name is there for a rollback, which writes it into the link.
        legacy: vec![format!("stream/{}/{}/{name}", entry.info_hash, file.id)],
    })
}

pub(super) fn read_config(root_canon: &Path, path: &Path) -> Result<Config, Error> {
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

#[derive(Debug, Default, PartialEq, Eq)]
struct QueueCounts {
    active_nzbs: u64,
    failed_nzbs: u64,
    active_debrid: u64,
}

fn count_queue(queue: &StoreIndex) -> Result<QueueCounts, Error> {
    let mut reader = queue.open_reader()?;
    let mut counts = QueueCounts::default();
    for live in queue.entries.values() {
        let raw = read_value_from(&mut reader, live, "queue")?;
        let entry = proto::decode_entry(&raw).map_err(|reason| Error::Database {
            name: "queue",
            reason,
        })?;
        // Decypharr sets `status = downloaded` before the download action (e.g. symlink
        // creation) finishes, and sets `is_complete = true` afterward.
        let is = |word: &str| {
            entry.status.eq_ignore_ascii_case(word) || entry.state.eq_ignore_ascii_case(word)
        };
        if entry.is_complete || is("completed") {
            continue;
        }
        let failed = is("failed") || is("error") || is("cancelled");
        match (entry.protocol.eq_ignore_ascii_case("nzb"), failed) {
            (true, true) => counts.failed_nzbs += 1,
            (true, false) => counts.active_nzbs += 1,
            (false, true) => {}
            (false, false) => counts.active_debrid += 1,
        }
    }
    Ok(counts)
}

fn strip_suffix_ignore_ascii_case<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    let start = value.len().checked_sub(suffix.len())?;
    if !value.is_char_boundary(start) {
        return None;
    }
    value[start..]
        .eq_ignore_ascii_case(suffix)
        .then_some(&value[..start])
}

/// Counts distinct pending/in-flight staged NZB jobs in `usenet/nzbs/`, deduplicating
/// companion markers. Decypharr checks terminal markers only for unclaimed NZBs.
fn count_staged_nzbs(root_canon: &Path, nzbs_dir: &Path) -> (u64, bool) {
    let resolved = match verify_regular_dir(root_canon, nzbs_dir) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (0, false),
        Err(_) => return (0, true),
    };
    let Ok(entries) = std::fs::read_dir(resolved) else {
        return (0, true);
    };
    let mut staged_ids = HashSet::new();
    let mut plain_ids = HashSet::new();
    let mut terminal_ids: HashSet<String> = HashSet::new();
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
        if let Some(stem) = strip_suffix_ignore_ascii_case(name, ".nzb.processed")
            .or_else(|| strip_suffix_ignore_ascii_case(name, ".nzb.failed"))
        {
            if !stem.is_empty() {
                terminal_ids.insert(stem.to_owned());
            }
        } else if let Some(stem) = strip_suffix_ignore_ascii_case(name, ".nzb")
            && !stem.is_empty()
        {
            plain_ids.insert(stem.to_owned());
        } else if let Some(stem) = strip_suffix_ignore_ascii_case(name, ".nzb.importing")
            .or_else(|| strip_suffix_ignore_ascii_case(name, ".nzb.processing"))
            .or_else(|| strip_suffix_ignore_ascii_case(name, ".processing"))
            .or_else(|| strip_suffix_ignore_ascii_case(name, ".queued"))
            && !stem.is_empty()
        {
            staged_ids.insert(stem.to_owned());
        }
    }
    staged_ids.extend(
        plain_ids
            .into_iter()
            .filter(|id| !terminal_ids.contains(id)),
    );
    let count = u64::try_from(staged_ids.len()).unwrap_or(u64::MAX);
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
            Ok(1) => s.meta_legacy_files += 1,
            Ok(_) | Err(_) => s.meta_unreadable_files += 1,
        }
    }
    stems
}

fn fail_job(
    s: &mut Survey,
    files: &[PendingFile],
    mut manifest: Option<&mut Manifest>,
    reason: &'static str,
) {
    for file in files {
        s.record_failure(reason);
        if let Some(m) = &mut manifest {
            m.skip(&file.folder, &file.filename, reason);
        }
    }
}

fn classify_job(
    root_canon: &Path,
    meta_canon: &Path,
    job_id: &str,
    files: &[PendingFile],
    s: &mut Survey,
    importable_paths: &mut HashSet<(String, String)>,
    mut manifest: Option<&mut Manifest>,
) {
    if !is_safe_component(job_id) {
        tracing::warn!(
            reason = "unsafe job id in entries database",
            "skipping Decypharr job"
        );
        fail_job(s, files, manifest, "unsafe job id in entries database");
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
            fail_job(s, files, manifest, reason);
            return;
        }
    };

    let digest = manifest.as_mut().map(|m| m.metadata(job_id, &bytes));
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
                if let Some(m) = &mut manifest {
                    m.skip(
                        &file.folder,
                        &file.filename,
                        Skip::LegacyMetaFormat.reason(),
                    );
                }
            }
            return;
        }
        Err(DecodeError::Corrupt(reason)) => {
            tracing::warn!(job_id = %job_id, reason, "skipping Decypharr job");
            fail_job(s, files, manifest, reason);
            return;
        }
    };

    if !nzb_meta.id.is_empty() && !nzb_meta.id.eq_ignore_ascii_case(job_id) {
        const REASON: &str = "job id in .meta disagrees with entry";
        tracing::warn!(job_id = %job_id, reason = REASON, "skipping Decypharr job");
        fail_job(s, files, manifest, REASON);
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
            if let Some(m) = &mut manifest {
                m.skip(&file.folder, &file.filename, Skip::IncompleteJob.reason());
            }
        }
        return;
    }

    // Index non-deleted files by exact name, flagging duplicates so we never silently pick
    // between two conflicting segment maps.
    let mut live_files: HashMap<&str, Option<usize>> = HashMap::new();
    let mut deleted_names: HashSet<&str> = HashSet::new();
    for (index, meta_file) in nzb_meta.files.iter().enumerate() {
        if meta_file.is_deleted {
            deleted_names.insert(meta_file.name.as_str());
            continue;
        }
        live_files
            .entry(meta_file.name.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(index));
    }

    for pending in files {
        let Some(slot) = live_files.get(pending.filename.as_str()) else {
            if deleted_names.contains(pending.filename.as_str()) {
                s.visible_files_deleted += 1;
                s.visible_files_nzb = s.visible_files_nzb.saturating_sub(1);
            } else {
                fail_job(
                    s,
                    std::slice::from_ref(pending),
                    manifest.as_deref_mut(),
                    "file missing from .meta",
                );
            }
            continue;
        };
        let Some(&index) = slot.as_ref() else {
            fail_job(
                s,
                std::slice::from_ref(pending),
                manifest.as_deref_mut(),
                "duplicate file name in .meta",
            );
            continue;
        };
        let meta_file = &nzb_meta.files[index];
        if pending.size > 0 && meta_file.size != pending.size {
            fail_job(
                s,
                std::slice::from_ref(pending),
                manifest.as_deref_mut(),
                "file size in items.db disagrees with .meta",
            );
            continue;
        }

        match meta::classify(meta_file) {
            Outcome::OfflineUntrustedTail(fm) => {
                s.offline_untrusted_tail += 1;
                s.offline_untrusted_tail_bytes =
                    s.offline_untrusted_tail_bytes.saturating_add(fm.size());
            }
            Outcome::Probe { estimated_probes } => {
                s.needs_probe += 1;
                if let Ok(n) = u64::try_from(meta_file.size) {
                    s.needs_probe_bytes = s.needs_probe_bytes.saturating_add(n);
                }
                s.estimated_probes = s.estimated_probes.saturating_add(estimated_probes);
            }
            Outcome::Skipped(skip) => {
                s.record_skip(skip, meta_file.size);
                if let Some(m) = &mut manifest {
                    m.skip(&pending.folder, &pending.filename, skip.reason());
                }
                continue;
            }
            Outcome::Failed(reason) => {
                s.record_failure(reason);
                if let Some(m) = &mut manifest {
                    m.skip(&pending.folder, &pending.filename, reason);
                }
                continue;
            }
        }
        if let (Some(m), Some(digest)) = (&mut manifest, digest) {
            let category = if pending.category.is_empty() {
                &nzb_meta.category
            } else {
                &pending.category
            };
            m.select(
                job_id,
                digest,
                Candidate {
                    file_id: pending.file_id.clone(),
                    filename: pending.filename.clone(),
                    index,
                    folder: pending.folder.clone(),
                    category: category.clone(),
                    added: if pending.added > 0 {
                        pending.added
                    } else {
                        nzb_meta.added_on_unix
                    },
                },
            );
        } else {
            importable_paths.insert((pending.folder.clone(), pending.filename.clone()));
        }
    }
}

fn scan_library_dirs(
    roots: &[PathBuf],
    mount: &Path,
    groups: &[String],
    importable: &HashSet<(String, String)>,
) -> LibraryLinks {
    let mut out = LibraryLinks::default();
    let mut matched_set: HashSet<(String, String)> = HashSet::new();
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();

    for root in roots {
        // A configured root can be a symlink. Never descend through one below it.
        let Ok(meta) = std::fs::metadata(root) else {
            out.roots_unreadable += 1;
            continue;
        };
        if !meta.file_type().is_dir() {
            out.roots_unreadable += 1;
            continue;
        }
        let Ok(abs_root) = std::fs::canonicalize(root) else {
            out.roots_unreadable += 1;
            continue;
        };
        out.roots_scanned += 1;

        let mut stack = vec![abs_root];
        while let Some(dir) = stack.pop() {
            let Ok(dir_meta) = std::fs::symlink_metadata(&dir) else {
                out.dirs_unreadable += 1;
                continue;
            };
            if !visited_dirs.insert((dir_meta.dev(), dir_meta.ino())) {
                continue;
            }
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
                        out.links_unreadable += 1;
                        continue;
                    };
                    let resolved = if target.is_absolute() {
                        lexical_normalize(&target)
                    } else {
                        lexical_normalize(&dir.join(&target))
                    };
                    let Ok(relative) = resolved.strip_prefix(mount) else {
                        continue;
                    };
                    let Some(rel) = relative.to_str() else {
                        out.other_mount_links += 1;
                        continue;
                    };
                    // These folders of the mount show entries by the same names.
                    let (group, below) = rel.split_once('/').unwrap_or((rel, ""));
                    if let Some((folder, file)) = split_two(Some(below))
                        && (matches!(group, "__all__" | "nzbs")
                            || groups.iter().any(|g| g == group))
                        && importable.contains(&(folder.to_owned(), file.to_owned()))
                    {
                        match group {
                            "__all__" => out.matched_all_links += 1,
                            "nzbs" => out.matched_nzbs_links += 1,
                            _ => out.matched_group_links += 1,
                        }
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

fn split_two(rest: Option<&str>) -> Option<(&str, &str)> {
    let rest = rest?;
    let (folder, file) = rest.split_once('/')?;
    if folder.is_empty() || file.is_empty() || file.contains('/') {
        return None;
    }
    Some((folder, file))
}

impl fmt::Display for Survey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Decypharr install")?;
        writeln!(
            f,
            "  databases: entries.db v{}, items.db v{}, queue.db {}",
            self.entries_db_version,
            self.items_db_version,
            if self.queue_scan == QueueScan::Skipped {
                "not inspected".to_owned()
            } else {
                self.queue_db_version
                    .map_or_else(|| "absent".to_owned(), |v| format!("v{v}"))
            }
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
        if self.queue_scan != QueueScan::Skipped {
            writeln!(
                f,
                "  queue: {} active NZBs, {} failed NZBs, {} staged NZB jobs, {} active debrid jobs",
                self.queue_active_nzbs,
                self.queue_failed_nzbs,
                self.staged_nzb_files,
                self.queue_active_debrid
            )?;
        }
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
        if self.debrid.total().files > 0 {
            let at_service = self.debrid.importable();
            writeln!(
                f,
                "    at a debrid service: {} ({})",
                at_service.files,
                format_decimal_bytes(at_service.bytes)
            )?;
        }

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

        write!(f, "{}", self.debrid)?;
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
                "  library links ({} roots scanned, {} unreadable roots, {} unreadable folders, {} unreadable links): {} __all__/ links, {} nzbs/ links, {} links through other folders ({} distinct importable files), {} other links under old mount",
                links.roots_scanned,
                links.roots_unreadable,
                links.dirs_unreadable,
                links.links_unreadable,
                links.matched_all_links,
                links.matched_nzbs_links,
                links.matched_group_links,
                links.matched_files,
                links.other_mount_links
            )?;
        } else if self.mount_dir.is_empty() && self.is_export_only() {
            writeln!(f, "  library links: none expected, Decypharr has no mount")?;
        } else if !Path::new(&self.mount_dir).is_absolute() {
            writeln!(
                f,
                "  library links: unavailable (set an absolute Decypharr mount path in the config.json snapshot)"
            )?;
        } else {
            writeln!(
                f,
                "  library links: not scanned (pass --library-dir <folder> to inspect symlinks)"
            )?;
        }

        // Actionable notes and migration caveats.
        let mut notes: Vec<&str> = Vec::new();
        if self.debrid.needs_source() {
            notes.push(if self.has_mount() {
                "some debrid files stay with Decypharr: keep it on its existing mount path and use a separate infinidysk mount path"
            } else {
                "some debrid files stay with Decypharr: keep it running for them"
            });
        }
        if self.has_mount() && self.debrid.direct > 0 {
            notes.push(
                "debrid downloads with the action none made no links. They are imported too, but a library that reads them straight from Decypharr's mount still needs it: keep that mount until the library uses the new one",
            );
        }
        if self.has_mount() && self.debrid.own_names {
            notes.push(
                "an account or filtered folder of Decypharr is named content, completed-symlinks, .ids or README, like a folder of infinidysk, so symlinks through it are not carried over. Rename it there, or point those symlinks through __all__, and import again",
            );
        }
        if self.debrid.importable().files > 0 {
            notes.push(
                "debrid files are imported without asking the service: nothing is added, selected or deleted there, and files start as unchecked",
            );
        }
        if self.debrid.clients > 0 {
            notes.push(
                "every Arr and category that used the qBittorrent interface with a supported account gets a new login, which refuses every torrent until you check its account and choose whether it may download",
            );
        }
        if self.debrid.private > 0 {
            notes.push(
                "some torrents have only trackers with a passkey, as private ones do: their files are imported, but infinidysk does not forward those trackers",
            );
        }
        if self.debrid.bad > 0 {
            notes.push(
                "debrid jobs that are marked bad are imported too: files their account no longer has show as missing after the first look at it",
            );
        }
        if self.debrid.more_tokens {
            notes.push(
                "a debrid account has more download API keys: only its main token is carried over",
            );
        }
        if self.strm_enabled && self.strm_delivery_mode.eq_ignore_ascii_case("redirect") {
            notes.push(
                "STRM delivery mode is redirect: infinidysk always serves the file itself, so the traffic goes through this host",
            );
        }
        let direct = self.direct_mount_problem();
        notes.extend(direct.as_deref());
        if self.strm_enabled && !self.strm_ready {
            notes.push("STRM export needs the original signing secret, export path and a valid URL base in config.json");
        } else if self.strm_ready {
            notes.push(
                "STRM export is enabled. Mount the original export read-only at strm.path and use a separate writable copy as a library folder. Check the source signing key and URL base before cutover.",
            );
        }
        if custom_url_base_of(&self.url_base).is_some() {
            notes.push(
                "non-empty url_base configured: update SAB client URLs in Arrs after cutover",
            );
        }
        if self.queue_active_nzbs > 0 || self.staged_nzb_files > 0 {
            notes.push(
                "active or staged NZB jobs present: drain the Decypharr queue before cutover",
            );
        }
        if self.queue_active_debrid > 0 {
            notes.push(
                "active debrid jobs present: let their Arrs import them before cutover, or the new install does not know them",
            );
        }
        if self.queue_scan == QueueScan::StagingIncomplete {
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
        if self.entries_nzb > 0 {
            notes.push(
                "imported files carry native metadata without original NZB XML or PAR2 proofs (NZB export, reprocessing, and PAR2 repair are unavailable for them)",
            );
        }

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
    fn safe_component_allows_backslash_and_rejects_traversal() {
        assert!(is_safe_component("100"));
        assert!(is_safe_component(r"sub\1.mkv"));
        assert!(!is_safe_component(""));
        assert!(!is_safe_component("."));
        assert!(!is_safe_component(".."));
        assert!(!is_safe_component("a/b"));
        assert!(!is_safe_component("a\0b"));
    }

    #[test]
    fn staged_nzb_counter_deduplicates_markers_and_tracks_importing() {
        let dir = std::env::temp_dir().join(format!("infinidysk-staged-{}", uuid::Uuid::new_v4()));
        let nzbs = dir.join("usenet/nzbs");
        std::fs::create_dir_all(&nzbs).unwrap();
        let root_canon = std::fs::canonicalize(&dir).unwrap();
        let nzbs = root_canon.join("usenet/nzbs");

        // job1 has both .nzb and .nzb.processing -> counts once.
        std::fs::write(nzbs.join("job1.nzb"), b"<nzb/>").unwrap();
        std::fs::write(nzbs.join("job1.nzb.processing"), b"").unwrap();
        // job2 is claimed for import (.nzb.importing) -> counts once.
        std::fs::write(nzbs.join("job2.nzb.importing"), b"<nzb/>").unwrap();
        // job3 finished or failed -> excluded.
        std::fs::write(nzbs.join("job3.nzb"), b"<nzb/>").unwrap();
        std::fs::write(nzbs.join("job3.nzb.failed"), b"").unwrap();
        std::fs::write(nzbs.join("job4.nzb"), b"<nzb/>").unwrap();
        std::fs::write(nzbs.join("job4.nzb.processed"), b"").unwrap();

        assert_eq!(count_staged_nzbs(&root_canon, &nzbs), (2, false));

        // A terminal marker only suppresses a plain .nzb with the same name.
        std::fs::write(nzbs.join("job2.nzb.failed"), b"").unwrap();
        std::fs::write(nzbs.join("job3.queued"), b"").unwrap();
        std::fs::write(nzbs.join("job4.nzb.processing"), b"").unwrap();
        std::fs::write(nzbs.join("job5.nzb"), b"<nzb/>").unwrap();
        std::fs::write(nzbs.join("job5.failed"), b"").unwrap();
        let (count, incomplete) = count_staged_nzbs(&root_canon, &nzbs);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!incomplete);
        assert_eq!(count, 5);
    }

    fn write_test_store(path: &Path, records: &[(&str, &[u8])]) {
        use crc::{CRC_32_ISCSI, Crc};
        const CRC32C: Crc<u32> = Crc::<u32>::new(&CRC_32_ISCSI);

        let mut buf = Vec::new();
        buf.extend_from_slice(b"HYBR");
        buf.extend_from_slice(&5u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        for (key, val) in records {
            let record_len = 20 + key.len() + val.len();
            let start = buf.len();
            buf.extend_from_slice(&u32::try_from(record_len).unwrap().to_le_bytes());
            buf.extend_from_slice(&[0u8; 4]);
            buf.extend_from_slice(&u32::try_from(key.len()).unwrap().to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&u32::try_from(val.len()).unwrap().to_le_bytes());
            buf.extend_from_slice(key.as_bytes());
            buf.extend_from_slice(val);
            let crc = CRC32C.checksum(&buf[start + 4..]);
            buf.extend_from_slice(&crc.to_le_bytes());
        }
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn survey_skips_system_keys_but_rejects_corrupt_entries() {
        use prost::Message as _;

        let dir = std::env::temp_dir().join(format!("infinidysk-status-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("db")).unwrap();
        std::fs::create_dir_all(dir.join("usenet/meta")).unwrap();
        std::fs::write(dir.join("config.json"), b"{}").unwrap();
        write_test_store(&dir.join("db/items.db"), &[]);
        let path = dir.join("db/entries.db");
        let entry = EntryProto {
            protocol: "nzb".to_owned(),
            info_hash: "job".to_owned(),
            ..EntryProto::default()
        }
        .encode_to_vec();
        let status = [0x10, 0x01]; // SystemMigrationStatusProto.total = 1
        write_test_store(
            &path,
            &[
                ("__migration_status__", &status),
                ("__test", &[0x28, 0x01]), // Also skip records that decode as EntryProto.
                ("job", &entry),
            ],
        );
        let (tx, _rx) = tokio::sync::watch::channel((0, None));
        let result = survey_blocking(&dir, &[], &tx, None);

        write_test_store(&path, &[("job", &status)]);
        let corrupt = survey_blocking(&dir, &[], &tx, None);
        let _ = std::fs::remove_dir_all(&dir);

        let report = result.unwrap();
        assert_eq!(report.entries_total, 1);
        assert_eq!(report.entries_nzb, 1);
        assert!(!report.needs_source_mount());
        std::assert_matches!(
            corrupt,
            Err(Error::Database {
                name: "entries",
                reason: "corrupt entry protobuf",
            })
        );
    }

    #[tokio::test]
    async fn a_local_download_comes_along_where_the_strm_export_streams_it() {
        use prost::Message as _;

        let dir = std::env::temp_dir().join(format!("infinidysk-local-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("db")).unwrap();
        std::fs::create_dir_all(dir.join("usenet/meta")).unwrap();
        let meta = "usenet/meta/nzo-2.meta";
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/decypharr/v272");
        std::fs::copy(fixture.join(meta), dir.join(meta)).unwrap();

        // The export names videos with an ID only.
        let files: HashMap<_, _> = [(r"sub\2.mkv", "a2"), ("3.srt", "a3"), ("4.mkv", "")]
            .map(|(name, id)| {
                let file = proto::FileProto {
                    name: name.to_owned(),
                    id: id.to_owned(),
                    info_hash: "nzo-2".to_owned(),
                    ..proto::FileProto::default()
                };
                (name.to_owned(), file)
            })
            .into();
        let entry = EntryProto {
            protocol: "nzb".to_owned(),
            info_hash: "nzo-2".to_owned(),
            name: "101".to_owned(),
            action: "download".to_owned(),
            files: files.clone(),
            ..EntryProto::default()
        };
        write_test_store(
            &dir.join("db/entries.db"),
            &[("nzo-2", &entry.encode_to_vec())],
        );
        // The entry had another folder under an earlier naming, which stays listed.
        let [now, earlier] = ["101", "102"].map(|name| {
            let item = proto::EntryItemProto {
                name: name.to_owned(),
                files: files.clone(),
                ..proto::EntryItemProto::default()
            };
            item.encode_to_vec()
        });
        write_test_store(
            &dir.join("db/items.db"),
            &[("101", &now), ("102", &earlier)],
        );

        for (export, streamed) in [(true, 1), (false, 0)] {
            let config = serde_json::json!({"strm": {
                "enabled": export, "path": "/export", "secret": "placeholder-secret"
            }});
            std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
            let install = super::super::prepare(&dir, |_| {}).await.unwrap();
            assert_eq!(install.survey.importable_files(), streamed);
            let skipped = BTreeMap::from([(Skip::LocalDownload, 6 - streamed)]);
            assert_eq!(install.survey.skipped, skipped);

            let db = infinidysk_db::Db::connect("sqlite::memory:").await.unwrap();
            let client = infinidysk_nntp::Client::new([]);
            let imported = install.apply(&db, &client, |_| {}).await.unwrap();
            assert_eq!(imported.files, streamed);
            assert_eq!(imported.skipped_count, 6 - streamed);
            install.install_streams(&db).await.unwrap();
            let streams = db.decypharr_streams().await.unwrap();
            let ids: Vec<_> = streams.iter().map(|(id, _, _)| id.as_str()).collect();
            assert_eq!(ids, ["nzo-2/a2"][..usize::from(export)]);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn queue_counter_separates_failed_entries_from_active_work() {
        use prost::Message as _;

        let dir = std::env::temp_dir().join(format!("infinidysk-queue-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let root_canon = std::fs::canonicalize(&dir).unwrap();
        let qpath = root_canon.join("queue.db");

        let active = EntryProto {
            protocol: "nzb".to_owned(),
            info_hash: "q1".to_owned(),
            status: "downloading".to_owned(),
            ..EntryProto::default()
        };
        let downloaded_unfinished = EntryProto {
            protocol: "nzb".to_owned(),
            info_hash: "q4".to_owned(),
            status: "downloaded".to_owned(),
            is_complete: false,
            ..EntryProto::default()
        };
        let failed = EntryProto {
            protocol: "nzb".to_owned(),
            info_hash: "q2".to_owned(),
            status: "failed".to_owned(),
            state: "error".to_owned(),
            ..EntryProto::default()
        };
        let done = EntryProto {
            protocol: "nzb".to_owned(),
            info_hash: "q3".to_owned(),
            status: "completed".to_owned(),
            is_complete: true,
            ..EntryProto::default()
        };
        let debrid = EntryProto {
            protocol: "torrent".to_owned(),
            info_hash: "q5".to_owned(),
            status: "downloading".to_owned(),
            ..EntryProto::default()
        };
        write_test_store(
            &qpath,
            &[
                ("q1", &active.encode_to_vec()),
                ("q4", &downloaded_unfinished.encode_to_vec()),
                ("q2", &failed.encode_to_vec()),
                ("q3", &done.encode_to_vec()),
                ("q5", &debrid.encode_to_vec()),
            ],
        );

        let store = StoreIndex::open(&root_canon, &qpath, "queue").unwrap();
        let counts = count_queue(&store).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let expected = QueueCounts {
            active_nzbs: 2,
            failed_nzbs: 1,
            active_debrid: 1,
        };
        assert_eq!(counts, expected);
    }

    #[test]
    fn case_insensitive_entry_key_collisions_fail_deterministically() {
        use prost::Message as _;

        let dir = std::env::temp_dir().join(format!("infinidysk-case-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("db")).unwrap();
        std::fs::create_dir_all(dir.join("usenet/meta")).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"url_base":"///","mount":{"mount_path":"/mnt/d"}}"#,
        )
        .unwrap();

        let mk_file = |name: &str, hash: &str| proto::FileProto {
            name: name.to_owned(),
            size: 4096,
            info_hash: hash.to_owned(),
            ..proto::FileProto::default()
        };
        let nzb_abc = EntryProto {
            protocol: "nzb".to_owned(),
            info_hash: "ABC".to_owned(),
            name: "300".to_owned(),
            files: HashMap::from([("1.mkv".to_owned(), mk_file("1.mkv", "ABC"))]),
            ..EntryProto::default()
        };
        let deb_abc = EntryProto {
            protocol: "torrent".to_owned(),
            info_hash: "abc".to_owned(),
            name: "300".to_owned(),
            files: HashMap::from([("2.mkv".to_owned(), mk_file("2.mkv", "abc"))]),
            ..EntryProto::default()
        };
        let item = proto::EntryItemProto {
            name: "300".to_owned(),
            files: HashMap::from([("1.mkv".to_owned(), mk_file("1.mkv", "ABC"))]),
            size: 4096,
        };

        write_test_store(
            &dir.join("db/entries.db"),
            &[
                ("ABC", &nzb_abc.encode_to_vec()),
                ("abc", &deb_abc.encode_to_vec()),
            ],
        );
        write_test_store(&dir.join("db/items.db"), &[("300", &item.encode_to_vec())]);

        let (tx, _rx) = tokio::sync::watch::channel((0, None));
        let report = survey_blocking(&dir, &[], &tx, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            report
                .failures
                .get("conflicting case-insensitive entry keys"),
            Some(&1)
        );
        assert_eq!(report.visible_files_non_nzb, 0);
        assert_eq!(report.importable_files(), 0);
        assert!(report.needs_source_mount(), "a debrid file stays behind");
        assert!(
            !report.to_string().contains("non-empty url_base configured"),
            "slash-only url_base should not trigger SAB URL note"
        );
    }

    #[test]
    fn items_join_rejects_conflicting_folders_and_inconsistent_files() {
        use prost::Message as _;

        let dir = std::env::temp_dir().join(format!("infinidysk-join-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("db")).unwrap();
        std::fs::create_dir_all(dir.join("usenet/meta")).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"mount":{"mount_path":"/mnt/d"}}"#,
        )
        .unwrap();

        let mut entry_files = HashMap::new();
        entry_files.insert(
            "mismatch.mkv".to_owned(),
            proto::FileProto {
                name: "mismatch.mkv".to_owned(),
                size: 8192,
                info_hash: "job-1".to_owned(),
                ..proto::FileProto::default()
            },
        );
        entry_files.insert(
            "ranged.mkv".to_owned(),
            proto::FileProto {
                name: "ranged.mkv".to_owned(),
                size: 4096,
                has_byte_range: true,
                info_hash: "job-1".to_owned(),
                ..proto::FileProto::default()
            },
        );
        let entry = EntryProto {
            protocol: "nzb".to_owned(),
            info_hash: "job-1".to_owned(),
            name: "200".to_owned(),
            files: entry_files,
            ..EntryProto::default()
        };

        let mut item_files = HashMap::new();
        item_files.insert(
            "stale.mkv".to_owned(),
            proto::FileProto {
                name: "stale.mkv".to_owned(),
                size: 4096,
                info_hash: "job-1".to_owned(),
                ..proto::FileProto::default()
            },
        );
        item_files.insert(
            "mismatch.mkv".to_owned(),
            proto::FileProto {
                name: "mismatch.mkv".to_owned(),
                size: 4096,
                info_hash: "job-1".to_owned(),
                ..proto::FileProto::default()
            },
        );
        item_files.insert(
            "ranged.mkv".to_owned(),
            proto::FileProto {
                name: "ranged.mkv".to_owned(),
                size: 4096,
                has_byte_range: false,
                info_hash: "job-1".to_owned(),
                ..proto::FileProto::default()
            },
        );
        let item = proto::EntryItemProto {
            name: "200".to_owned(),
            files: item_files,
            size: 12_288,
        };

        write_test_store(
            &dir.join("db/entries.db"),
            &[("job-1", &entry.encode_to_vec())],
        );
        // The same payload under another key must never publish the original paths twice.
        let payload = item.encode_to_vec();
        write_test_store(
            &dir.join("db/items.db"),
            &[("200", &payload), ("201", &payload)],
        );

        let (tx, _rx) = tokio::sync::watch::channel((0, None));
        let report = survey_blocking(&dir, &[], &tx, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(report.visible_files_nzb, 6);
        assert_eq!(
            report.failures.get("folder key disagrees with item name"),
            Some(&3)
        );
        assert_eq!(
            report.failures.get("visible file missing from entry"),
            Some(&1)
        );
        assert_eq!(
            report
                .failures
                .get("file size in items.db disagrees with entries.db"),
            Some(&1)
        );
        assert_eq!(report.skipped.get(&Skip::UnexpectedByteRange), Some(&1));
        assert_eq!(report.importable_files(), 0);
    }
}
