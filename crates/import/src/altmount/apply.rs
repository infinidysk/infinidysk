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
use super::survey::{
    OLDEST_MIGRATION, count, local, patch_folder, patch_name, patches_in, read_config,
};
use super::{Error, Outcome, Paths, SourceDb, Walk, read_limited};
use crate::writer::{Imported, ItemBatch, Progress, Stage, cap_next_check, write_history};

/// Category used when an altmount file has no parent folder.
const UNCATEGORIZED: &str = "uncategorized";
/// Largest `.nzb` file read from disk (256 MiB, matching the C# importer).
const MAX_NZB_BYTES: u64 = 256 << 20;
/// Bounded channel between the blocking `.meta` walker and the async DB writer.
const WALK_CHANNEL: usize = 64;

/// Parses timestamps written by SQLite (`YYYY-MM-DD HH:MM:SS`), PostgreSQL
/// (`YYYY-MM-DD HH:MM:SS[.ffffff]+00`), or Go's `mattn/go-sqlite3` driver
/// (`YYYY-MM-DD HH:MM:SS[.fff][Z|+HH:MM|-HH:MM]` or `... +0000 UTC`).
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
        None => {
            // PostgreSQL `TIMESTAMPTZ::text` attaches `±HH` or `±HH:MM` directly to `time`.
            if let Some(sign_pos) = time.rfind(['+', '-']) {
                let tail = &time[sign_pos..];
                if tail.len() == 3 && tail[1..].bytes().all(|b| b.is_ascii_digit()) {
                    format!("{date}T{time}:00")
                } else {
                    format!("{date}T{time}")
                }
            } else {
                format!("{date}T{time}Z")
            }
        }
        Some(off)
            if off.len() == 5
                && matches!(off.as_bytes()[0], b'+' | b'-')
                && off.as_bytes()[1..].iter().all(u8::is_ascii_digit) =>
        {
            format!("{date}T{time}{}:{}", &off[..3], &off[3..])
        }
        Some(off)
            if off.len() == 3
                && matches!(off.as_bytes()[0], b'+' | b'-')
                && off.as_bytes()[1..].iter().all(u8::is_ascii_digit) =>
        {
            format!("{date}T{time}{off}:00")
        }
        Some(off) => format!("{date}T{time}{off}"),
    };
    iso.parse::<Timestamp>().ok().map(Timestamp::as_millisecond)
}

/// Settings, hashed STRM keys, and persisted provider quota usage read from a stopped
/// altmount install. No `Debug`: contains provider/WebDAV passwords and the SAB API key.
pub struct InstallSettings {
    pub config: Config,
    /// Effective SABnzbd API key (`api.key_override`, else first admin user's key).
    pub sab_api_key: Option<String>,
    /// Lowercase hex SHA-256 of each altmount STRM `download_key`
    /// (`sha256(sha256(api_key))`), for `upgrade.altmount_strm`. Hashing the
    /// `download_key` ensures the stored config row cannot be replayed as a stream credential.
    pub strm_key_hashes: Vec<String>,
    /// Consumed quota bytes carried over from altmount's `system_stats` table, aligned
    /// with `config.providers`.
    pub provider_quota_used: Vec<u64>,
}

impl InstallSettings {
    /// Providers mapped into the source-neutral [`crate::model::Provider`] list with
    /// carried-over quota usage attached.
    #[must_use]
    pub fn model_providers(&self) -> Vec<crate::model::Provider> {
        self.config
            .model_providers_with_quota(&self.provider_quota_used)
    }
}

async fn open_source_db(
    config: &Config,
    paths: &Paths,
    staged: Option<&Path>,
    progress: &(dyn Fn(Progress) + Sync),
) -> Result<SourceDb, Error> {
    if config.postgres() {
        // A supplied snapshot is the one the caller validated: never fall back to live
        // data when it is gone (`SourceDb::open` fails on a missing file).
        if let Some(staged_path) = staged {
            SourceDb::open(staged_path).await
        } else {
            let dsn = config.database_dsn().ok_or(Error::PostgresDsn)?;
            super::postgres::stage_temp(dsn, progress).await
        }
    } else {
        let db_path = local(paths, "database", config.database_path())?;
        SourceDb::open(&db_path).await
    }
}

/// Stable SHA-256 identity of a stopped altmount installation, derived from its database
/// state and non-secret config layout rather than metadata directory traversal or the
/// local mount path. Keeps remounting and queue-file repair working while rejecting a
/// different installation on resume without letting one unreadable metadata folder block
/// readable siblings.
pub async fn source_id(dir: &Path, seen_as: &Path) -> Result<String, Error> {
    source_id_with_staged(dir, seen_as, None).await
}

/// Like [`source_id`], reusing a pre-staged PostgreSQL SQLite snapshot when provided.
pub async fn source_id_with_staged(
    dir: &Path,
    seen_as: &Path,
    staged: Option<&Path>,
) -> Result<String, Error> {
    let config = read_config(dir)?;
    let paths = Paths {
        dir: dir.to_owned(),
        seen_as: seen_as.to_owned(),
    };
    let mut source = open_source_db(&config, &paths, staged, &|_| {}).await?;

    let migrations: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT version_id, CAST(tstamp AS TEXT) FROM goose_db_version ORDER BY id ASC",
    )
    .fetch_all(&mut source.conn)
    .await?;
    let users: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT id, user_id, CAST(created_at AS TEXT) FROM users ORDER BY id ASC")
            .fetch_all(&mut source.conn)
            .await?;
    let state: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM system_state ORDER BY key ASC")
            .fetch_all(&mut source.conn)
            .await?;
    let history: Vec<(Option<String>, String, Option<String>)> = sqlx::query_as(
        "SELECT download_id, virtual_path, CAST(completed_at AS TEXT) \
         FROM import_history ORDER BY id ASC",
    )
    .fetch_all(&mut source.conn)
    .await?;
    let health: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT file_path, status, CAST(last_checked AS TEXT) FROM file_health ORDER BY id ASC",
    )
    .fetch_all(&mut source.conn)
    .await?;
    let queue: Vec<(Option<String>, String, Option<String>)> = sqlx::query_as(
        "SELECT download_id, nzb_path, CAST(created_at AS TEXT) FROM import_queue ORDER BY id ASC",
    )
    .fetch_all(&mut source.conn)
    .await?;
    drop(source);

    let db_ident = if config.postgres() {
        "postgres"
    } else {
        config.database_path()
    };
    let mut hasher = Sha256::new();
    hasher.update(b"altmount-source-v2\0");
    for field in [
        config.metadata_root(),
        db_ident,
        config.complete_dir_prefix().unwrap_or(""),
        config.mount_dir(),
    ] {
        hasher.update(b"c\0");
        hasher.update(field.as_bytes());
        hasher.update(b"\0");
    }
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
    for (k, v) in state {
        hasher.update(b"s\0");
        hasher.update(k.as_bytes());
        hasher.update(b"\0");
        hasher.update(v.as_bytes());
        hasher.update(b"\0");
    }
    for (did, vpath, ts) in history {
        hasher.update(b"h\0");
        hasher.update(did.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
        hasher.update(vpath.as_bytes());
        hasher.update(b"\0");
        hasher.update(ts.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
    }
    for (fpath, status, checked) in health {
        hasher.update(b"f\0");
        hasher.update(fpath.as_bytes());
        hasher.update(b"\0");
        hasher.update(status.as_bytes());
        hasher.update(b"\0");
        hasher.update(checked.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
    }
    for (did, nzb, created) in queue {
        hasher.update(b"q\0");
        hasher.update(did.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
        hasher.update(nzb.as_bytes());
        hasher.update(b"\0");
        hasher.update(created.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

/// Reads `config.yaml`, admin API keys, and persisted provider quota usage from the
/// stopped altmount install in `dir`.
pub async fn read_settings(dir: &Path, seen_as: &Path) -> Result<InstallSettings, Error> {
    read_settings_with_staged(dir, seen_as, None).await
}

/// Like [`read_settings`], reusing a pre-staged PostgreSQL SQLite snapshot when provided.
pub async fn read_settings_with_staged(
    dir: &Path,
    seen_as: &Path,
    staged: Option<&Path>,
) -> Result<InstallSettings, Error> {
    let config = read_config(dir)?;
    let paths = Paths {
        dir: dir.to_owned(),
        seen_as: seen_as.to_owned(),
    };
    let mut admin_keys: Vec<String> = Vec::new();
    let mut quota_stats: HashMap<String, i64> = HashMap::new();
    let maybe_source = if config.postgres() {
        Some(open_source_db(&config, &paths, staged, &|_| {}).await?)
    } else {
        let db_path = local(&paths, "database", config.database_path())?;
        if db_path.is_file() {
            Some(SourceDb::open(&db_path).await?)
        } else {
            None
        }
    };
    if let Some(mut source) = maybe_source {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT api_key FROM users \
             WHERE is_admin = 1 AND api_key IS NOT NULL AND api_key != '' \
             ORDER BY id ASC",
        )
        .fetch_all(&mut source.conn)
        .await?;
        admin_keys = rows;
        let stats: Vec<(String, i64)> = sqlx::query_as(
            "SELECT key, value FROM system_stats \
             WHERE key LIKE 'quota_used:%' OR key LIKE 'quota_reset_at:%'",
        )
        .fetch_all(&mut source.conn)
        .await?;
        quota_stats = stats.into_iter().collect();
    }
    let provider_quota_used = resolve_provider_quota_used(&config, &quota_stats, now_ms());
    let override_key = non_empty(&config.api.key_override).map(str::to_owned);
    let sab_api_key = override_key.clone().or_else(|| admin_keys.first().cloned());
    let mut strm_key_hashes = Vec::new();
    for key in override_key.into_iter().chain(admin_keys) {
        // altmount's STRM URLs carry `download_key = sha256(api_key)`. Hash that credential
        // once more so the stored config entry is a one-way verifier and cannot be replayed.
        let download_key = sha256_hex(key.trim());
        let verifier = sha256_hex(&download_key);
        if !strm_key_hashes.contains(&verifier) {
            strm_key_hashes.push(verifier);
        }
    }
    Ok(InstallSettings {
        config,
        sab_api_key,
        strm_key_hashes,
        provider_quota_used,
    })
}

/// Reads altmount STRM `download_key` values (`sha256(api_key)`) from a stopped altmount
/// install in `dir`, for post-sweep rollback (`import-rollback --to altmount`).
/// Never returns raw API keys.
pub async fn read_strm_download_keys(dir: &Path, seen_as: &Path) -> Result<Vec<String>, Error> {
    let config = read_config(dir)?;
    let paths = Paths {
        dir: dir.to_owned(),
        seen_as: seen_as.to_owned(),
    };
    let mut admin_keys: Vec<String> = Vec::new();
    if config.postgres() {
        let dsn = config.database_dsn().ok_or(Error::PostgresDsn)?;
        admin_keys = super::postgres::read_admin_api_keys(dsn).await?;
    } else {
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
    let mut out = Vec::new();
    for key in override_key.into_iter().chain(admin_keys) {
        let download_key = sha256_hex(key.trim());
        if !out.contains(&download_key) {
            out.push(download_key);
        }
    }
    Ok(out)
}

/// Finds the first altmount STRM `download_key` (`sha256(api_key)`) in `dir` satisfying
/// `matches`. Checks `config.yaml`'s `api.key_override` before opening SQLite, so a
/// matching override still succeeds even if altmount's SQLite database is unavailable.
pub async fn read_matching_strm_download_key(
    dir: &Path,
    seen_as: &Path,
    matches: impl Fn(&str) -> bool,
) -> Result<Option<String>, Error> {
    let config = read_config(dir)?;
    if let Some(override_key) = non_empty(&config.api.key_override) {
        let download_key = sha256_hex(override_key.trim());
        if matches(&download_key) {
            return Ok(Some(download_key));
        }
    }
    let paths = Paths {
        dir: dir.to_owned(),
        seen_as: seen_as.to_owned(),
    };
    if config.postgres() {
        let dsn = config.database_dsn().ok_or(Error::PostgresDsn)?;
        for key in super::postgres::read_admin_api_keys(dsn).await? {
            let download_key = sha256_hex(key.trim());
            if matches(&download_key) {
                return Ok(Some(download_key));
            }
        }
    } else {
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
            for key in rows {
                let download_key = sha256_hex(key.trim());
                if matches(&download_key) {
                    return Ok(Some(download_key));
                }
            }
        }
    }
    Ok(None)
}

/// Resolves altmount's `quota_used:<name>` and `quota_reset_at:<name>` rows from
/// `system_stats` to each provider in `config.providers`, matching altmount's own
/// `injectQuotaState` lookup (primary `provider.id` with unique legacy `host:port[+user]`
/// fallback, discarding usage whose reset timestamp has already passed).
fn resolve_provider_quota_used(
    config: &Config,
    stats: &HashMap<String, i64>,
    now_ms: i64,
) -> Vec<u64> {
    let keys = config.provider_quota_keys();
    let mut legacy_counts: HashMap<&str, usize> = HashMap::new();
    for (primary, legacy) in &keys {
        if primary != legacy {
            *legacy_counts.entry(legacy.as_str()).or_default() += 1;
        }
    }
    let lookup = |prefix: &str, primary: &str, legacy: &str| -> Option<i64> {
        if let Some(&v) = stats.get(&format!("{prefix}{primary}")) {
            return Some(v);
        }
        if primary != legacy && legacy_counts.get(legacy).copied() == Some(1) {
            return stats.get(&format!("{prefix}{legacy}")).copied();
        }
        None
    };
    let now_ns = i128::from(now_ms).saturating_mul(1_000_000);
    keys.iter()
        .map(|(primary, legacy)| {
            let reset_ns = lookup("quota_reset_at:", primary, legacy).unwrap_or(0);
            if reset_ns > 0 && i128::from(reset_ns) <= now_ns {
                return 0;
            }
            lookup("quota_used:", primary, legacy)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0)
        })
        .collect()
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
pub async fn apply_with_progress(
    dir: &Path,
    seen_as: &Path,
    db: &Db,
    client: &Client,
    progress: impl Fn(Progress) + Sync,
) -> Result<Imported, Error> {
    apply_with_queue_dir(dir, seen_as, None, db, client, progress).await
}

/// Like [`apply_with_progress`], also accepting an optional read-only mount of altmount's
/// staged queue folder (normally `/tmp/.altmount-queue`).
pub async fn apply_with_queue_dir(
    dir: &Path,
    seen_as: &Path,
    queue_dir: Option<&Path>,
    db: &Db,
    client: &Client,
    progress: impl Fn(Progress) + Sync,
) -> Result<Imported, Error> {
    apply_with_queue_dir_and_staged(dir, seen_as, queue_dir, None, db, client, progress).await
}

/// Like [`apply_with_queue_dir`], reusing a pre-staged PostgreSQL SQLite snapshot when
/// provided.
#[allow(
    clippy::too_many_lines,
    reason = "sequential import pipeline stages share state cleanly in one flow"
)]
pub async fn apply_with_queue_dir_and_staged(
    dir: &Path,
    seen_as: &Path,
    queue_dir: Option<&Path>,
    staged: Option<&Path>,
    db: &Db,
    client: &Client,
    progress: impl Fn(Progress) + Sync,
) -> Result<Imported, Error> {
    progress(Progress::counting(Stage::Checking));
    let config = read_config(dir)?;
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
    let patch_dir = patch_folder(&paths, &config.patch_dir())?;

    let mut source = open_source_db(&config, &paths, staged, &progress).await?;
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
            let (patches, incomplete) = patches_in(patch_c.as_deref());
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
    let mut path_to_dest: HashMap<String, String> = HashMap::with_capacity(persisted.len());
    let mut item_owner: HashMap<ItemId, String> = HashMap::with_capacity(persisted.len());
    let mut path_to_nzb: HashMap<String, BlobId> = HashMap::new();
    for entry in persisted {
        existing_legacy.insert(entry.virtual_path.clone());
        dest_owner.insert(entry.item_path.clone(), entry.virtual_path.clone());
        path_to_dest.insert(entry.virtual_path.clone(), entry.item_path);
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
            Outcome::Unavailable(reason) => {
                unresolved_provider_files += 1;
                done.retryable_failures += 1;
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
            dest_owner.insert(item_path.clone(), file.path.clone());
            path_to_dest.insert(file.path.clone(), item_path);
            item_owner.insert(existing.id, file.path);
            continue;
        }

        let nzb_blob = match resolve_nzb_blob(
            &file.store_ref,
            &file.source_nzb_path,
            &paths,
            &mut nzb_cache,
            &mut batch,
            &mut done.nzbs,
        ) {
            Ok(id) => id,
            Err(reason) => {
                unresolved_provider_files += 1;
                done.retryable_failures += 1;
                done.skip(file.path, reason);
                continue;
            }
        };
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
        dest_owner.insert(item_path.clone(), file.path.clone());
        path_to_dest.insert(file.path.clone(), item_path);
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
        done.history =
            import_history(&mut source.conn, db, &path_to_nzb, &path_to_dest, now).await?;
    }
    done.queued = import_queue(&mut source.conn, db, &paths, queue_dir, now, &mut done).await?;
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
) -> Result<Option<BlobId>, String> {
    if let Some(store_path) = non_empty(store_ref).and_then(|s| paths.local(s)) {
        if let Some(&id) = cache.get(&store_path) {
            return Ok(Some(id));
        }
        match read_store_nzb_xml(&store_path).and_then(|xml| {
            blob::encode_nzb(&xml).map_err(|_| "could not compress regenerated NZB")
        }) {
            Ok(encoded) => {
                let id = BlobId::new();
                batch.push_blob(id, encoded);
                cache.insert(store_path, id);
                *nzb_count += 1;
                return Ok(Some(id));
            }
            Err(reason) => {
                tracing::warn!(reason, "altmount import: continuing without store NZB");
            }
        }
    }
    if let Some(raw_path) = non_empty(source_nzb_path) {
        let nzb_path = match paths.resolve_local(raw_path) {
            Ok(Some(path)) => path,
            Ok(None) => return Ok(None),
            Err(error) => {
                return Err(format!("source NZB path could not be accessed: {error}"));
            }
        };
        if let Some(&id) = cache.get(&nzb_path) {
            return Ok(Some(id));
        }
        match read_limited(&nzb_path, MAX_NZB_BYTES) {
            Ok(raw) => match infinidysk_queue::nzb::decompress(&raw) {
                Ok(xml) => match blob::encode_nzb(&xml) {
                    Ok(encoded) => {
                        let id = BlobId::new();
                        batch.push_blob(id, encoded);
                        cache.insert(nzb_path, id);
                        *nzb_count += 1;
                        return Ok(Some(id));
                    }
                    Err(error) => {
                        tracing::warn!(reason = %error, "altmount import: continuing without source NZB");
                    }
                },
                Err(error) => {
                    tracing::warn!(reason = %error, "altmount import: continuing without compressed source NZB");
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                tracing::warn!(reason = %error, "altmount import: continuing without oversized source NZB");
            }
            Err(error) => {
                return Err(format!("source NZB could not be read: {error}"));
            }
        }
    }
    Ok(None)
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
    path_to_dest: &HashMap<String, String>,
    now: i64,
) -> Result<u64, Error> {
    struct Group {
        nzb_name: String,
        category: String,
        completed_at: i64,
        total_bytes: u64,
        paths: Vec<String>,
        external_ids: Vec<String>,
    }
    let finished: HashSet<JobId> = db.history_ids(false).await?.into_iter().collect();
    let mut claimed_dirs: HashSet<ItemId> = db.claimed_history_dirs().await?;
    let rows: Vec<HistoryRow> = sqlx::query_as(
        "SELECT download_id, nzb_name, file_size, virtual_path, category, \
         CAST(completed_at AS TEXT) AS completed_at FROM import_history \
         WHERE download_id IS NOT NULL AND download_id != ''",
    )
    .fetch_all(&mut *conn)
    .await?;

    // Group by canonical JobId so bare and `SABnzbd_nzo_`-prefixed forms merge into one row.
    let mut groups: BTreeMap<Uuid, Group> = BTreeMap::new();
    for row in rows {
        let raw_id = row.download_id.trim();
        if raw_id.is_empty() {
            continue;
        }
        let id = parse_job_id(raw_id);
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
        let external = (raw_id != id.to_string()).then(|| raw_id.to_owned());
        groups
            .entry(id.0)
            .and_modify(|g| {
                g.total_bytes = g.total_bytes.saturating_add(bytes);
                g.completed_at = g.completed_at.max(ts);
                g.paths.push(vpath.clone());
                if let Some(ext) = &external
                    && !g.external_ids.contains(ext)
                {
                    g.external_ids.push(ext.clone());
                }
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
                external_ids: external.into_iter().collect(),
            });
    }

    // Count how many mapped files sit directly inside each folder, and which folders
    // contain subdirectories, so a download only claims a folder it owns exclusively.
    let mut dir_file_counts: HashMap<&str, usize> = HashMap::new();
    let mut dirs_with_subdirs: HashSet<&str> = HashSet::new();
    for dest in path_to_dest.values() {
        if let Some((parent, _)) = dest.rsplit_once('/')
            && !parent.is_empty()
        {
            *dir_file_counts.entry(parent).or_default() += 1;
            let mut cur = parent;
            while let Some((anc, _)) = cur.rsplit_once('/') {
                if anc.is_empty() {
                    break;
                }
                dirs_with_subdirs.insert(anc);
                cur = anc;
            }
        }
    }
    let mut dir_jobs: HashMap<&str, HashSet<Uuid>> = HashMap::new();
    for (&uuid, group) in &groups {
        for p in &group.paths {
            if let Some(dest) = path_to_dest.get(p)
                && let Some((dir, _)) = dest.rsplit_once('/')
                && !dir.is_empty()
            {
                dir_jobs.entry(dir).or_default().insert(uuid);
            }
        }
    }

    let mut entries = Vec::new();
    let mut legacy_ids = Vec::new();
    for (uuid, group) in groups {
        let id = JobId(uuid);
        for ext in group.external_ids {
            legacy_ids.push((ext, id));
        }
        if finished.contains(&id) {
            continue;
        }
        let nzb_blob = group.paths.iter().find_map(|p| path_to_nzb.get(p).copied());
        let mut parent_dirs: HashSet<&str> = HashSet::new();
        let mut mapped_dests: HashSet<&str> = HashSet::new();
        for p in &group.paths {
            if let Some(dest) = path_to_dest.get(p)
                && let Some((dir, _)) = dest.rsplit_once('/')
                && !dir.is_empty()
            {
                parent_dirs.insert(dir);
                mapped_dests.insert(dest.as_str());
            }
        }
        let download_dir = if parent_dirs.len() == 1
            && let Some(dir_path) = parent_dirs.into_iter().next()
            && dir_path
                .strip_prefix("/content/")
                .is_some_and(|rest| rest.contains('/'))
            && !dirs_with_subdirs.contains(dir_path)
            && dir_jobs.get(dir_path).is_some_and(|jobs| jobs.len() == 1)
            && dir_file_counts.get(dir_path).copied() == Some(mapped_dests.len())
        {
            match db
                .item_by_path(dir_path)
                .await?
                .filter(|item| item.kind == ItemKind::Directory)
                .map(|item| item.id)
            {
                Some(dir_id) if claimed_dirs.insert(dir_id) => Some(dir_id),
                _ => None,
            }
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
    let written = write_history(db, &entries).await?;
    db.import_legacy_job_ids(&legacy_ids).await?;
    Ok(written)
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
    queue_dir: Option<&Path>,
    now: i64,
    done: &mut Imported,
) -> Result<u64, Error> {
    let mut queued: HashSet<JobId> = db.queue().await?.into_iter().map(|q| q.id).collect();
    let rows: Vec<QueueRow> = sqlx::query_as(
        "SELECT download_id, nzb_path, status, category, priority, file_size, \
         CAST(created_at AS TEXT) AS created_at FROM import_queue \
         WHERE status IN ('pending', 'processing', 'paused') ORDER BY priority ASC, id ASC",
    )
    .fetch_all(&mut *conn)
    .await?;

    // History IDs, persisted or still to import on a later resume, are taken: a pending job
    // that reuses one could never finish, because its history row would collide.
    let mut history_ids: HashSet<JobId> = db.history_ids(false).await?.into_iter().collect();
    let source_history: Vec<String> = sqlx::query_scalar(
        "SELECT download_id FROM import_history \
         WHERE download_id IS NOT NULL AND download_id != ''",
    )
    .fetch_all(&mut *conn)
    .await?;
    history_ids.extend(
        source_history
            .iter()
            .map(|raw| raw.trim())
            .filter(|raw| !raw.is_empty())
            .map(parse_job_id),
    );

    let mut claimed_source_ids: HashSet<JobId> = HashSet::new();
    let mut legacy_ids = Vec::new();
    let mut count = 0u64;
    for row in rows {
        let raw_download_id = row.download_id.as_deref().and_then(non_empty);
        let fallback_id = JobId(deterministic_uuid("altmount:queue", &row.nzb_path));
        let (id, external_id) = if let Some(raw) = raw_download_id {
            let candidate = parse_job_id(raw);
            if !history_ids.contains(&candidate) && claimed_source_ids.insert(candidate) {
                let ext = (raw != candidate.to_string()).then(|| raw.to_owned());
                (candidate, ext)
            } else {
                // Two distinct pending NZBs share a download_id, or a finished job already
                // owns it; assign a stable per-path ID so this job is neither dropped nor
                // collides.
                claimed_source_ids.insert(fallback_id);
                (fallback_id, None)
            }
        } else {
            claimed_source_ids.insert(fallback_id);
            (fallback_id, None)
        };
        if queued.contains(&id) {
            if let Some(ext) = external_id {
                legacy_ids.push((ext, id));
            }
            continue;
        }
        let nzb_path = match paths.resolve_queue_nzb(queue_dir, &row.nzb_path) {
            Ok(Some(path)) => path,
            Ok(None) => {
                done.omit_queue(
                    row.nzb_path,
                    "queued NZB is outside the altmount config folder; mount altmount's \
                     .altmount-queue folder read-only with INFINIDYSK_IMPORT_QUEUE_DIR and \
                     restart (do not change altmount's queue: a resumed import only accepts \
                     the install it started from)"
                        .to_owned(),
                    true,
                );
                continue;
            }
            Err(err) => {
                done.omit_queue(
                    row.nzb_path,
                    format!("queued NZB path could not be accessed: {err}"),
                    true,
                );
                continue;
            }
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
        let xml = match infinidysk_queue::nzb::decompress(&raw) {
            Ok(xml) => xml,
            Err(err) => {
                done.omit_queue(
                    row.nzb_path,
                    format!("queued NZB could not be decompressed: {err}"),
                    false,
                );
                continue;
            }
        };
        let parsed = match infinidysk_queue::nzb::parse(&xml) {
            Ok(parsed) => parsed,
            Err(err) => {
                done.omit_queue(
                    row.nzb_path,
                    format!("queued NZB is not valid NZB XML: {err}"),
                    false,
                );
                continue;
            }
        };
        let encoded = blob::encode_nzb(&xml)?;
        let file_name = nzb_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("queued.nzb")
            .to_owned();
        let job_name = file_name
            .strip_suffix(".nzb")
            .unwrap_or(&file_name)
            .to_owned();
        let parsed_bytes: u64 = parsed
            .files
            .iter()
            .map(infinidysk_queue::nzb::File::bytes)
            .sum();
        let total_bytes = row
            .file_size
            .and_then(|b| u64::try_from(b).ok())
            .filter(|&b| b > 0)
            .unwrap_or(parsed_bytes);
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
            nzb_size: xml.len() as u64,
            total_bytes,
            paused: row.status.eq_ignore_ascii_case("paused"),
            retry_at: None,
            attempts: 0,
            stuck_count: 0,
            last_error: None,
            content_hash: Some(parsed.content_hash()),
        };
        db.enqueue(&job, &encoded).await?;
        if let Some(ext) = external_id {
            legacy_ids.push((ext, id));
        }
        queued.insert(id);
        count += 1;
    }
    db.import_legacy_job_ids(&legacy_ids).await?;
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
        // PostgreSQL TIMESTAMPTZ::text two-digit hour offsets.
        assert_eq!(parse_timestamp("2026-12-08 03:08:18+00"), Some(expected));
        assert_eq!(
            parse_timestamp("2026-12-08 03:08:18.000000+00"),
            Some(expected)
        );
        assert_eq!(parse_timestamp("2026-12-07 20:08:18-07"), Some(expected));
        assert_eq!(
            parse_timestamp("2026-12-08 03:08:18 +0000 UTC m=+1.234"),
            Some(expected)
        );
        assert_eq!(parse_timestamp(""), None);
        // Non-ASCII 5-byte offset must return None instead of panicking on UTF-8 slice.
        assert_eq!(parse_timestamp("2026-12-08 03:08:18 +1é2"), None);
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
