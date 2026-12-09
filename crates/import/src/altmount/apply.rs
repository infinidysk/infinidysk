//! Writes an altmount install's metadata tree, regenerated NZBs, `legacy_paths`, history,
//! and pending queue into our database. Resumable: rows already written are skipped.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use infinidysk_core::{BlobId, FileMeta, ItemId, ItemKind, JobId, blob};
use infinidysk_db::{
    Db, HealthState, HealthStatus, HistoryEntry, Item, JobStatus, QueueEntry, now_ms,
};
use infinidysk_nntp::Client;
use jiff::Timestamp;
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::config::{Config, non_empty};
use super::meta::{Stores, probe_convert, read_store_nzb_xml};
use super::survey::{OLDEST_MIGRATION, count, local, patch_name, patch_names, read_config};
use super::{Error, Outcome, Paths, SourceDb, Walk, read_limited};
use crate::writer::{Imported, ItemBatch, Progress, Stage, cap_next_check, write_history};

/// Category used when an altmount file has no parent folder.
const UNCATEGORIZED: &str = "uncategorized";
/// Largest `.nzb` file read from disk (256 MiB, matching the C# importer).
const MAX_NZB_BYTES: u64 = 256 << 20;
/// Bounded channel between the blocking `.meta` walker and the async DB writer.
const WALK_CHANNEL: usize = 64;

/// Parses timestamps written by SQLite (`YYYY-MM-DD HH:MM:SS`) or Go's `mattn/go-sqlite3`
/// driver (`YYYY-MM-DD HH:MM:SS[.fff][Z|+HH:MM|-HH:MM]` or `... +0000 UTC`).
pub(super) fn parse_timestamp(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(ts) = s.parse::<Timestamp>() {
        return Some(ts.as_millisecond());
    }
    let s = s.split(" m=").next().unwrap_or(s).trim();
    let mut parts = s.split_whitespace();
    let date = parts.next()?;
    let time = parts.next()?;
    let offset = parts.next();
    let iso = match offset {
        None => format!("{date}T{time}Z"),
        Some(off) if off.len() == 5 && (off.starts_with('+') || off.starts_with('-')) => {
            format!("{date}T{time}{}:{}", &off[..3], &off[3..])
        }
        Some(off) => format!("{date}T{time}{off}"),
    };
    iso.parse::<Timestamp>().ok().map(Timestamp::as_millisecond)
}

/// Settings and hashed STRM keys read from a stopped altmount install.
/// No `Debug`: contains provider/WebDAV passwords and the SAB API key.
pub struct InstallSettings {
    pub config: Config,
    /// Effective SABnzbd API key (`api.key_override`, else first admin user's key).
    pub sab_api_key: Option<String>,
    /// Lowercase hex SHA-256 hashes of every admin API key (for `upgrade.altmount_strm`).
    pub strm_key_hashes: Vec<String>,
}

/// Stable SHA-256 identity of a stopped altmount installation, independent of where its
/// config folder is mounted locally. Used to bind an interrupted import to its original
/// source so a restart cannot mix two installations into one database.
pub async fn source_id(dir: &Path, seen_as: &Path) -> Result<String, Error> {
    let config = read_config(dir)?;
    if config.postgres() {
        return Err(Error::PostgresNotSupported);
    }
    let paths = Paths {
        dir: dir.to_owned(),
        seen_as: seen_as.to_owned(),
    };
    let root = local(&paths, "metadata root", config.metadata_root())?;
    if !root.is_dir() {
        return Err(Error::NoMetadata(root));
    }
    let db_path = local(&paths, "database", config.database_path())?;
    let mut source = SourceDb::open(&db_path).await?;

    let migrations: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT version_id, CAST(tstamp AS TEXT) FROM goose_db_version ORDER BY id ASC",
    )
    .fetch_all(&mut source.conn)
    .await?;
    let users: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT id, user_id, CAST(created_at AS TEXT) FROM users ORDER BY id ASC")
            .fetch_all(&mut source.conn)
            .await?;
    let history: Vec<(Option<String>, String)> =
        sqlx::query_as("SELECT download_id, virtual_path FROM import_history ORDER BY id ASC")
            .fetch_all(&mut source.conn)
            .await?;
    let health: Vec<(String, String)> =
        sqlx::query_as("SELECT file_path, status FROM file_health ORDER BY id ASC")
            .fetch_all(&mut source.conn)
            .await?;
    let queue: Vec<(Option<String>, String)> =
        sqlx::query_as("SELECT download_id, nzb_path FROM import_queue ORDER BY id ASC")
            .fetch_all(&mut source.conn)
            .await?;
    drop(source);

    let root_for_err = root.clone();
    let meta_entries = tokio::task::spawn_blocking(move || collect_meta_fingerprint(&root))
        .await?
        .map_err(|_| Error::NoMetadata(root_for_err))?;

    let mut hasher = Sha256::new();
    hasher.update(b"altmount-source-v1\0");
    for (ver, ts) in migrations {
        hasher.update(b"m\0");
        hasher.update(ver.to_le_bytes());
        hasher.update(ts.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
    }
    for (id, uid, created) in users {
        hasher.update(b"u\0");
        hasher.update(id.to_le_bytes());
        hasher.update(uid.as_bytes());
        hasher.update(b"\0");
        hasher.update(created.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
    }
    for (did, vpath) in history {
        hasher.update(b"h\0");
        hasher.update(did.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
        hasher.update(vpath.as_bytes());
        hasher.update(b"\0");
    }
    for (fpath, status) in health {
        hasher.update(b"f\0");
        hasher.update(fpath.as_bytes());
        hasher.update(b"\0");
        hasher.update(status.as_bytes());
        hasher.update(b"\0");
    }
    for (did, nzb) in queue {
        hasher.update(b"q\0");
        hasher.update(did.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
        hasher.update(nzb.as_bytes());
        hasher.update(b"\0");
    }
    for (rel, len) in meta_entries {
        hasher.update(b"t\0");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(len.to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

fn collect_meta_fingerprint(root: &Path) -> std::io::Result<Vec<(String, u64)>> {
    let mut entries = Vec::new();
    let mut stack = vec![(root.to_owned(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if ft.is_dir() {
                if prefix.is_empty() && super::RESERVED.contains(&name) {
                    continue;
                }
                let next = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                stack.push((entry.path(), next));
            } else if ft.is_file()
                && let Some(stem) = name.strip_suffix(".meta")
            {
                let rel = if prefix.is_empty() {
                    stem.to_owned()
                } else {
                    format!("{prefix}/{stem}")
                };
                let len = entry.metadata()?.len();
                entries.push((rel, len));
            }
        }
    }
    entries.sort_unstable();
    Ok(entries)
}

/// Reads `config.yaml` and the admin API keys from the stopped altmount install in `dir`.
pub async fn read_settings(dir: &Path, seen_as: &Path) -> Result<InstallSettings, Error> {
    let config = read_config(dir)?;
    let paths = Paths {
        dir: dir.to_owned(),
        seen_as: seen_as.to_owned(),
    };
    let mut admin_keys: Vec<String> = Vec::new();
    if !config.postgres() {
        let db_path = local(&paths, "database", config.database_path())?;
        if db_path.is_file() {
            let mut source = SourceDb::open(&db_path).await?;
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT api_key FROM users \
                 WHERE is_admin = 1 AND api_key IS NOT NULL AND api_key != '' \
                 ORDER BY id ASC",
            )
            .fetch_all(&mut source.conn)
            .await?;
            admin_keys = rows;
        }
    }
    let override_key = non_empty(&config.api.key_override).map(str::to_owned);
    let sab_api_key = override_key.clone().or_else(|| admin_keys.first().cloned());
    let mut strm_key_hashes = Vec::new();
    for key in override_key.into_iter().chain(admin_keys) {
        let hash = sha256_hex(key.trim());
        if !strm_key_hashes.contains(&hash) {
            strm_key_hashes.push(hash);
        }
    }
    Ok(InstallSettings {
        config,
        sab_api_key,
        strm_key_hashes,
    })
}

fn sha256_hex(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[derive(sqlx::FromRow)]
struct HealthRow {
    file_path: String,
    status: String,
    last_checked: Option<String>,
    scheduled_check_at: Option<String>,
}

#[derive(sqlx::FromRow)]
struct HistoryRow {
    download_id: String,
    nzb_name: String,
    file_size: Option<i64>,
    virtual_path: String,
    category: Option<String>,
    completed_at: Option<String>,
}

#[derive(sqlx::FromRow)]
struct QueueRow {
    download_id: Option<String>,
    nzb_path: String,
    status: String,
    category: Option<String>,
    priority: i64,
    file_size: Option<i64>,
    created_at: Option<String>,
}

/// Imports the stopped altmount install at `dir` (which altmount saw as `seen_as`) into
/// `db`, using `client` only for files whose metadata needs article header probing.
pub async fn apply(
    dir: &Path,
    seen_as: &Path,
    db: &Db,
    client: &Client,
) -> Result<Imported, Error> {
    apply_with_progress(dir, seen_as, db, client, |_| {}).await
}

/// Like [`apply`], reporting progress through each stage.
#[allow(
    clippy::too_many_lines,
    reason = "sequential import pipeline stages share state cleanly in one flow"
)]
pub async fn apply_with_progress(
    dir: &Path,
    seen_as: &Path,
    db: &Db,
    client: &Client,
    progress: impl Fn(Progress) + Sync,
) -> Result<Imported, Error> {
    progress(Progress::counting(Stage::Checking));
    let config = read_config(dir)?;
    if config.postgres() {
        return Err(Error::PostgresNotSupported);
    }
    if config.strategy().eq_ignore_ascii_case("NONE") {
        return Err(Error::UnsupportedStrategy);
    }
    let paths = Paths {
        dir: dir.to_owned(),
        seen_as: seen_as.to_owned(),
    };
    let root = local(&paths, "metadata root", config.metadata_root())?;
    if !root.is_dir() {
        return Err(Error::NoMetadata(root));
    }
    let db_path = local(&paths, "database", config.database_path())?;
    let patch_dir = local(&paths, "patch folder", &config.patch_dir())?;

    let mut source = SourceDb::open(&db_path).await?;
    let migration: Option<i64> =
        sqlx::query_scalar("SELECT MAX(version_id) FROM goose_db_version WHERE is_applied")
            .fetch_one(&mut source.conn)
            .await?;
    let version = migration.unwrap_or(0);
    if version < OLDEST_MIGRATION {
        return Err(Error::TooOld(version));
    }

    let health_rows: Vec<HealthRow> = sqlx::query_as(
        "SELECT file_path, status, CAST(last_checked AS TEXT) AS last_checked, \
         CAST(scheduled_check_at AS TEXT) AS scheduled_check_at FROM file_health",
    )
    .fetch_all(&mut source.conn)
    .await?;
    let health_map: HashMap<String, HealthRow> = health_rows
        .into_iter()
        .map(|row| (normalize_virtual_path(&row.file_path), row))
        .collect();
    let complete_prefix = config.complete_dir_prefix().map(str::to_owned);

    let (total_files, patches, patches_incomplete) = {
        let root_c = root.clone();
        let patch_c = patch_dir.clone();
        tokio::task::spawn_blocking(move || {
            let total = count(&root_c);
            let (patches, incomplete) = patch_names(&patch_c);
            (total, patches, incomplete)
        })
        .await?
    };
    if patches_incomplete {
        tracing::warn!(
            "altmount patch folder could not be fully read; marking plain files unchecked for health recheck"
        );
    }

    let persisted = db.legacy_path_items().await?;
    let mut existing_legacy: HashSet<String> = HashSet::with_capacity(persisted.len());
    let mut dest_owner: HashMap<String, String> = HashMap::with_capacity(persisted.len());
    let mut item_owner: HashMap<ItemId, String> = HashMap::with_capacity(persisted.len());
    let mut path_to_nzb: HashMap<String, BlobId> = HashMap::new();
    for entry in persisted {
        existing_legacy.insert(entry.virtual_path.clone());
        dest_owner.insert(entry.item_path, entry.virtual_path.clone());
        item_owner.insert(entry.item_id, entry.virtual_path.clone());
        if let Some(nzb) = entry.nzb_blob {
            path_to_nzb.insert(entry.virtual_path, nzb);
        }
    }
    let mut existing_ids: HashSet<Uuid> = db.item_ids().await?.into_iter().map(|i| i.0).collect();
    let content = db
        .item(ItemId::CONTENT)
        .await?
        .ok_or_else(|| Error::NoMetadata(PathBuf::from("/content")))?;
    let mut dir_cache: HashMap<String, Item> = HashMap::new();
    dir_cache.insert(content.path.clone(), content);

    let mut done = Imported::default();
    let mut unresolved_provider_files = 0u64;
    let remaining = total_files.saturating_sub(existing_legacy.len() as u64);
    progress(Progress {
        stage: Stage::Files,
        done: 0,
        total: Some(remaining),
        skipped: 0,
    });

    let (tx, mut rx) = mpsc::channel(WALK_CHANNEL);
    let walk_root = root.clone();
    let walk_paths = paths.clone();
    let walker = tokio::task::spawn_blocking(move || {
        for file in Walk::new(walk_root, walk_paths) {
            if tx.blocking_send(file).is_err() {
                break;
            }
        }
    });

    let mut batch = ItemBatch::default();
    let mut nzb_cache: HashMap<PathBuf, BlobId> = HashMap::new();
    let mut probe_stores = Stores::default();
    let now = now_ms();

    while let Some(file) = rx.recv().await {
        if existing_legacy.contains(&file.path) {
            continue;
        }
        let meta = match file.outcome {
            Outcome::File(meta) => meta,
            Outcome::Probe => {
                let (Some(format), Some(raw_meta)) = (file.format, file.probe_meta.as_ref()) else {
                    done.skip(file.path, "missing metadata for article probe".to_owned());
                    continue;
                };
                match probe_convert(
                    format,
                    raw_meta,
                    &mut probe_stores,
                    &paths,
                    client,
                    &mut done.fetched,
                    &mut done.provider_errors,
                )
                .await
                {
                    Ok(meta) => meta,
                    Err(err) => {
                        if err.provider_error {
                            unresolved_provider_files += 1;
                            done.retryable_failures += 1;
                        }
                        done.skip(file.path, err.reason);
                        continue;
                    }
                }
            }
            Outcome::Skipped(skip) => {
                done.skip(file.path, skip.reason().to_owned());
                continue;
            }
            Outcome::Failed(reason) => {
                done.skip(file.path, reason.to_owned());
                continue;
            }
        };

        let Some((parent_parts, file_name)) =
            split_content_path(&file.path, complete_prefix.as_deref())
        else {
            done.skip(file.path, "invalid virtual path".to_owned());
            continue;
        };

        let Some(parent) = ensure_parent_dirs(
            &parent_parts,
            db,
            &mut dir_cache,
            &dest_owner,
            &mut batch,
            &mut existing_ids,
            &mut done.directories,
        )
        .await?
        else {
            done.skip(
                file.path,
                "a file already occupies one of its parent folders".to_owned(),
            );
            continue;
        };

        let item_path = format!("{}/{file_name}", parent.path);
        if dir_cache.contains_key(&item_path) {
            done.skip(file.path, "a folder already occupies this path".to_owned());
            continue;
        }
        if let Some(owner) = dest_owner.get(&item_path)
            && owner != &file.path
        {
            done.skip(
                file.path,
                "destination path collides with another altmount file".to_owned(),
            );
            continue;
        }
        if let Some(existing) = db.item_by_path(&item_path).await? {
            if existing.kind == ItemKind::Directory {
                done.skip(file.path, "a folder already occupies this path".to_owned());
                continue;
            }
            let owned_by_other = item_owner
                .get(&existing.id)
                .is_some_and(|owner| owner != &file.path);
            let same_file = !owned_by_other
                && existing.size == Some(meta.size())
                && file.id.is_none_or(|uuid| uuid == existing.id.0);
            if !same_file {
                done.skip(
                    file.path,
                    "destination path collides with another altmount file".to_owned(),
                );
                continue;
            }
            if !batch.is_empty() {
                batch.flush(db).await?;
            }
            db.import_legacy_paths(&[(file.path.clone(), existing.id)])
                .await?;
            if let Some(nzb_id) = existing.nzb_blob {
                path_to_nzb.insert(file.path.clone(), nzb_id);
            }
            existing_legacy.insert(file.path.clone());
            dest_owner.insert(item_path, file.path.clone());
            item_owner.insert(existing.id, file.path);
            continue;
        }

        let nzb_blob = resolve_nzb_blob(
            &file.store_ref,
            &file.source_nzb_path,
            &paths,
            &mut nzb_cache,
            &mut batch,
            &mut done.nzbs,
        );
        if let Some(nzb_id) = nzb_blob {
            path_to_nzb.insert(file.path.clone(), nzb_id);
        }

        let item_id = match file.id {
            Some(uuid) if uuid.as_u128() > 4 && existing_ids.insert(uuid) => ItemId(uuid),
            _ => {
                let fresh = ItemId::new();
                existing_ids.insert(fresh.0);
                fresh
            }
        };

        let kind = match meta {
            FileMeta::Nzb(_) => ItemKind::NzbFile,
            FileMeta::Multipart(_) | FileMeta::Sliced(_) => ItemKind::Multipart,
        };
        let meta_bytes = blob::encode_meta(&meta)?;
        let meta_blob_id = BlobId::new();
        let created_at = if file.created_at > 0 {
            file.created_at.saturating_mul(1000)
        } else {
            now
        };
        let release_date = (file.release_date > 0).then(|| file.release_date.saturating_mul(1000));
        let health = file_health_status(
            &meta,
            &file.path,
            &patches,
            patches_incomplete,
            &health_map,
            now,
        );

        let mut item = Item::child(&parent, &file_name, kind)?;
        item.id = item_id;
        item.size = Some(meta.size());
        item.meta_blob = Some(meta_blob_id);
        item.nzb_blob = nzb_blob;
        item.created_at = created_at;
        item.release_date = release_date;

        existing_legacy.insert(file.path.clone());
        dest_owner.insert(item_path, file.path.clone());
        item_owner.insert(item_id, file.path.clone());
        batch.push(
            item,
            health,
            Some((meta_blob_id, meta_bytes)),
            Some(file.path),
        );
        done.files += 1;

        if batch.is_full() {
            batch.flush(db).await?;
            progress(Progress {
                stage: Stage::Files,
                done: done.files,
                total: Some(remaining),
                skipped: done.skipped_count,
            });
        }
    }
    drop(rx);
    walker.await?;
    batch.flush(db).await?;
    progress(Progress {
        stage: Stage::Files,
        done: done.files,
        total: Some(remaining),
        skipped: done.skipped_count,
    });

    progress(Progress::counting(Stage::Finishing));
    // Defer history until any provider-blocked files can retry, so history rows keep
    // their download_dir and NZB references once those files land.
    if unresolved_provider_files == 0 {
        done.history = import_history(
            &mut source.conn,
            db,
            &path_to_nzb,
            complete_prefix.as_deref(),
            now,
        )
        .await?;
    }
    done.queued = import_queue(&mut source.conn, db, &paths, now, &mut done).await?;
    Ok(done)
}

fn normalize_virtual_path(path: &str) -> String {
    path.trim_matches('/').to_owned()
}

/// Strips `complete_prefix` (from `sabnzbd.complete_dir`, e.g. `"complete"`) from a
/// virtual path so `/content/<category>/<release>/<file>` stays category-rooted while
/// `legacy_paths` keeps the full original virtual path.
fn strip_complete_prefix<'a>(virtual_path: &'a str, complete_prefix: Option<&str>) -> &'a str {
    let path = virtual_path.trim_matches('/');
    let Some(prefix) = complete_prefix.filter(|p| !p.is_empty()) else {
        return path;
    };
    path.strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(path)
}

fn split_content_path(
    virtual_path: &str,
    complete_prefix: Option<&str>,
) -> Option<(Vec<String>, String)> {
    let trimmed = strip_complete_prefix(virtual_path, complete_prefix);
    let parts: Vec<&str> = trimmed.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|&p| p == "." || p == ".." || p.contains('\0'))
    {
        return None;
    }
    if parts.len() == 1 {
        return Some((vec![UNCATEGORIZED.to_owned()], parts[0].to_owned()));
    }
    let (file_name, dirs) = parts.split_last()?;
    Some((
        dirs.iter().map(|&d| d.to_owned()).collect(),
        (*file_name).to_owned(),
    ))
}

async fn ensure_parent_dirs(
    dirs: &[String],
    db: &Db,
    cache: &mut HashMap<String, Item>,
    dest_owner: &HashMap<String, String>,
    batch: &mut ItemBatch,
    existing_ids: &mut HashSet<Uuid>,
    dir_count: &mut u64,
) -> Result<Option<Item>, Error> {
    let mut parent = cache
        .get("/content")
        .cloned()
        .ok_or_else(|| Error::NoMetadata(PathBuf::from("/content")))?;
    for name in dirs {
        let next_path = format!("{}/{name}", parent.path);
        if dest_owner.contains_key(&next_path) {
            return Ok(None);
        }
        if let Some(cached) = cache.get(&next_path) {
            if cached.kind != ItemKind::Directory {
                return Ok(None);
            }
            parent = cached.clone();
            continue;
        }
        if let Some(existing) = db.item_by_path(&next_path).await? {
            if existing.kind != ItemKind::Directory {
                return Ok(None);
            }
            cache.insert(next_path, existing.clone());
            parent = existing;
            continue;
        }
        let dir = Item::child(&parent, name, ItemKind::Directory)?;
        existing_ids.insert(dir.id.0);
        batch.push(dir.clone(), HealthStatus::default(), None, None);
        *dir_count += 1;
        cache.insert(next_path, dir.clone());
        parent = dir;
    }
    Ok(Some(parent))
}

fn resolve_nzb_blob(
    store_ref: &str,
    source_nzb_path: &str,
    paths: &Paths,
    cache: &mut HashMap<PathBuf, BlobId>,
    batch: &mut ItemBatch,
    nzb_count: &mut u64,
) -> Option<BlobId> {
    if let Some(store_path) = non_empty(store_ref).and_then(|s| paths.local(s)) {
        if let Some(&id) = cache.get(&store_path) {
            return Some(id);
        }
        match read_store_nzb_xml(&store_path).and_then(|xml| {
            blob::encode_nzb(&xml).map_err(|_| "could not compress regenerated NZB")
        }) {
            Ok(encoded) => {
                let id = BlobId::new();
                batch.push_blob(id, encoded);
                cache.insert(store_path, id);
                *nzb_count += 1;
                return Some(id);
            }
            Err(reason) => {
                tracing::warn!(reason, "altmount import: continuing without store NZB");
            }
        }
    }
    if let Some(nzb_path) = non_empty(source_nzb_path).and_then(|s| paths.local(s)) {
        if let Some(&id) = cache.get(&nzb_path) {
            return Some(id);
        }
        match read_limited(&nzb_path, MAX_NZB_BYTES) {
            Ok(raw) => match blob::encode_nzb(&raw) {
                Ok(encoded) => {
                    let id = BlobId::new();
                    batch.push_blob(id, encoded);
                    cache.insert(nzb_path, id);
                    *nzb_count += 1;
                    return Some(id);
                }
                Err(error) => {
                    tracing::warn!(reason = %error, "altmount import: continuing without source NZB");
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(reason = %error, "altmount import: continuing without source NZB");
            }
        }
    }
    None
}

fn file_health_status(
    meta: &FileMeta,
    virtual_path: &str,
    patches: &HashSet<String>,
    patches_incomplete: bool,
    health_map: &HashMap<String, HealthRow>,
    now: i64,
) -> HealthStatus {
    let has_holes = meta.segment_lists().iter().any(|s| !s.missing.is_empty());
    let patched = match meta {
        FileMeta::Nzb(_) if patches_incomplete => true,
        FileMeta::Nzb(nzb) if !patches.is_empty() => nzb
            .segments
            .items
            .iter()
            .any(|s| !s.id.is_empty() && patches.contains(&patch_name(&s.id))),
        _ => false,
    };
    if has_holes || patched {
        return HealthStatus {
            state: HealthState::Unchecked,
            last_check: None,
            next_check: Some(now),
            ..HealthStatus::default()
        };
    }
    if let Some(row) = health_map.get(virtual_path)
        && row.status.eq_ignore_ascii_case("healthy")
    {
        return HealthStatus {
            state: HealthState::Healthy,
            last_check: row.last_checked.as_deref().and_then(parse_timestamp),
            next_check: cap_next_check(
                row.scheduled_check_at.as_deref().and_then(parse_timestamp),
                now,
            ),
            ..HealthStatus::default()
        };
    }
    HealthStatus::default()
}

fn deterministic_uuid(namespace: &str, key: &str) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(namespace.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Set RFC 4122 version 5 and variant bits so the UUID is canonical.
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn parse_job_id(download_id: &str) -> JobId {
    let trimmed = download_id.trim();
    let stripped = trimmed.strip_prefix("SABnzbd_nzo_").unwrap_or(trimmed);
    Uuid::parse_str(stripped).map_or_else(
        |_| JobId(deterministic_uuid("altmount:job", trimmed)),
        JobId,
    )
}

async fn import_history(
    conn: &mut sqlx::SqliteConnection,
    db: &Db,
    path_to_nzb: &HashMap<String, BlobId>,
    complete_prefix: Option<&str>,
    now: i64,
) -> Result<u64, Error> {
    struct Group {
        nzb_name: String,
        category: String,
        completed_at: i64,
        total_bytes: u64,
        paths: Vec<String>,
    }
    let finished: HashSet<JobId> = db.history_ids(false).await?.into_iter().collect();
    let rows: Vec<HistoryRow> = sqlx::query_as(
        "SELECT download_id, nzb_name, file_size, virtual_path, category, \
         CAST(completed_at AS TEXT) AS completed_at FROM import_history \
         WHERE download_id IS NOT NULL AND download_id != ''",
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for row in rows {
        let key = row.download_id.trim().to_owned();
        if key.is_empty() {
            continue;
        }
        let bytes = row
            .file_size
            .and_then(|b| u64::try_from(b).ok())
            .unwrap_or(0);
        let vpath = normalize_virtual_path(&row.virtual_path);
        let ts = row
            .completed_at
            .as_deref()
            .and_then(parse_timestamp)
            .unwrap_or(now);
        groups
            .entry(key)
            .and_modify(|g| {
                g.total_bytes = g.total_bytes.saturating_add(bytes);
                g.completed_at = g.completed_at.max(ts);
                g.paths.push(vpath.clone());
            })
            .or_insert_with(|| Group {
                nzb_name: row.nzb_name,
                category: row
                    .category
                    .as_deref()
                    .and_then(non_empty)
                    .unwrap_or(UNCATEGORIZED)
                    .to_owned(),
                completed_at: ts,
                total_bytes: bytes,
                paths: vec![vpath],
            });
    }

    let mut entries = Vec::new();
    for (download_id, group) in groups {
        let id = parse_job_id(&download_id);
        if finished.contains(&id) {
            continue;
        }
        let nzb_blob = group.paths.iter().find_map(|p| path_to_nzb.get(p).copied());
        let mut parent_dirs: HashSet<String> = HashSet::new();
        for p in &group.paths {
            if let Some((dirs, _)) = split_content_path(p, complete_prefix) {
                parent_dirs.insert(format!("/content/{}", dirs.join("/")));
            }
        }
        let download_dir = if parent_dirs.len() == 1
            && let Some(dir_path) = parent_dirs.into_iter().next()
        {
            db.item_by_path(&dir_path)
                .await?
                .filter(|item| item.kind == ItemKind::Directory)
                .map(|item| item.id)
        } else {
            None
        };
        let job_name = group
            .nzb_name
            .strip_suffix(".nzb")
            .unwrap_or(&group.nzb_name)
            .to_owned();
        entries.push(HistoryEntry {
            id,
            created_at: group.completed_at,
            file_name: group.nzb_name,
            job_name,
            category: group.category,
            status: JobStatus::Completed,
            total_bytes: group.total_bytes,
            download_seconds: 0,
            fail_message: None,
            download_dir,
            nzb_blob,
            storage: None,
        });
    }
    Ok(write_history(db, &entries).await?)
}

/// Maps altmount `QueuePriority` (1=High, 2=Normal, 3=Low) to SABnzbd/infinidysk
/// priority (1=High, 0=Normal, -1=Low).
const fn map_queue_priority(altmount_priority: i64) -> i16 {
    match altmount_priority {
        1 => 1,
        3 => -1,
        _ => 0,
    }
}

async fn import_queue(
    conn: &mut sqlx::SqliteConnection,
    db: &Db,
    paths: &Paths,
    now: i64,
    done: &mut Imported,
) -> Result<u64, Error> {
    let queued: HashSet<JobId> = db.queue().await?.into_iter().map(|q| q.id).collect();
    let rows: Vec<QueueRow> = sqlx::query_as(
        "SELECT download_id, nzb_path, status, category, priority, file_size, \
         CAST(created_at AS TEXT) AS created_at FROM import_queue \
         WHERE status IN ('pending', 'processing', 'paused') ORDER BY priority ASC, id ASC",
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut count = 0u64;
    for row in rows {
        let id = row.download_id.as_deref().and_then(non_empty).map_or_else(
            || JobId(deterministic_uuid("altmount:queue", &row.nzb_path)),
            parse_job_id,
        );
        if queued.contains(&id) {
            continue;
        }
        let Some(nzb_path) = paths.local(&row.nzb_path) else {
            done.omit_queue(
                row.nzb_path,
                "queued NZB lies outside the altmount config folder".to_owned(),
                false,
            );
            continue;
        };
        let raw = match read_limited(&nzb_path, MAX_NZB_BYTES) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                done.omit_queue(row.nzb_path, "queued NZB file not found".to_owned(), false);
                continue;
            }
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                done.omit_queue(
                    row.nzb_path,
                    "queued NZB exceeds the 256 MiB limit".to_owned(),
                    false,
                );
                continue;
            }
            Err(err) => {
                done.omit_queue(
                    row.nzb_path,
                    format!("queued NZB could not be read: {err}"),
                    true,
                );
                continue;
            }
        };
        let encoded = blob::encode_nzb(&raw)?;
        let file_name = nzb_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("queued.nzb")
            .to_owned();
        let job_name = file_name
            .strip_suffix(".nzb")
            .unwrap_or(&file_name)
            .to_owned();
        let job = QueueEntry {
            id,
            created_at: row
                .created_at
                .as_deref()
                .and_then(parse_timestamp)
                .unwrap_or(now),
            file_name,
            job_name,
            category: row
                .category
                .as_deref()
                .and_then(non_empty)
                .unwrap_or(UNCATEGORIZED)
                .to_owned(),
            priority: map_queue_priority(row.priority),
            post_processing: 0,
            nzb_blob: BlobId::new(),
            nzb_size: raw.len() as u64,
            total_bytes: row
                .file_size
                .and_then(|b| u64::try_from(b).ok())
                .unwrap_or_default(),
            paused: row.status.eq_ignore_ascii_case("paused"),
            retry_at: None,
            attempts: 0,
            stuck_count: 0,
            last_error: None,
            content_hash: None,
        };
        db.enqueue(&job, &encoded).await?;
        count += 1;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sqlite_and_go_driver_timestamps() {
        let expected = "2026-12-08T03:08:18Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        assert_eq!(parse_timestamp("2026-12-08 03:08:18"), Some(expected));
        assert_eq!(parse_timestamp("2026-12-08T03:08:18Z"), Some(expected));
        assert_eq!(
            parse_timestamp("2026-12-08 03:08:18.000000+00:00"),
            Some(expected)
        );
        assert_eq!(parse_timestamp("2026-12-07 20:08:18-07:00"), Some(expected));
        assert_eq!(
            parse_timestamp("2026-12-08 03:08:18 +0000 UTC m=+1.234"),
            Some(expected)
        );
        assert_eq!(parse_timestamp(""), None);
    }

    #[test]
    fn maps_altmount_priorities_and_complete_dir_prefix() {
        assert_eq!(map_queue_priority(1), 1);
        assert_eq!(map_queue_priority(2), 0);
        assert_eq!(map_queue_priority(3), -1);
        assert_eq!(
            split_content_path("complete/tv/1/1.mkv", Some("complete")),
            Some((vec!["tv".to_owned(), "1".to_owned()], "1.mkv".to_owned()))
        );
        assert_eq!(
            split_content_path("tv/1/1.mkv", Some("complete")),
            Some((vec!["tv".to_owned(), "1".to_owned()], "1.mkv".to_owned()))
        );
    }
}
