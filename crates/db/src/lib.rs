//! SQLite and PostgreSQL storage behind one API.
//!
//! Queries are runtime-checked strings written in the SQL both backends accept (`$N`
//! placeholders, `ON CONFLICT`, recursive CTEs), so each lives once and runs on the
//! native driver of either backend. The exception is PostgreSQL row locking (`FOR UPDATE`),
//! which SQLite lacks and does not need with its single writer; it runs behind a backend check.

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use infinidysk_core::{BlobId, ItemId, ItemKind, JobId, name::fold};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use tokio::sync::{Mutex, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, broadcast};
use uuid::Uuid;

mod backup;
mod fold;
pub mod legacy_repairs;
pub mod metrics;
pub mod repair;
pub mod repair_jobs;
pub mod replacements;
pub mod transfer;

pub use backup::{FileCheck, check_file, latest_sqlite_schema};

/// The SQLite migrations; [`check_file`] compares a backup's history with them.
static SQLITE_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/sqlite");

/// Buffered change notices per subscriber before it lags.
const CHANGES: usize = 256;
/// Buffered listing changes per subscriber before it lags.
const LISTING_EVENTS: usize = 32;
/// Items one [`ListingChange::Items`] names; more become [`ListingChange::Tree`].
const LISTING_ITEMS: usize = 64;
/// Files per health state; `items_health_summary` covers it.
const HEALTH_SUMMARY: &str = "SELECT health_state, CAST(COUNT(*) AS BIGINT) FROM items \
                              WHERE kind <> $1 AND meta_blob IS NOT NULL GROUP BY health_state";
/// Searches we may ask an Arr to run for one piece of media per [`SEARCH_WINDOW_MS`],
/// shared by health repair and queue management.
pub const SEARCH_LIMIT: i64 = 3;
pub const SEARCH_WINDOW_MS: i64 = 30 * 60 * 1000;
/// How long a SQLite write waits for another connection's lock before it fails.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// A SQLite file's size and how much of it is unused pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteStats {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub free_bytes: u64,
}

/// Refreshes the query planner statistics of tables that changed enough to need it.
async fn sqlite_optimize(pool: &SqlitePool) -> Result<(), Error> {
    sqlx::query("PRAGMA optimize=0x10002").execute(pool).await?;
    Ok(())
}

async fn sqlite_stats(pool: &SqlitePool) -> Result<SqliteStats, Error> {
    let (path, size, free): (String, i64, i64) = sqlx::query_as(
        "SELECT (SELECT file FROM pragma_database_list WHERE name = 'main'), \
         c.page_count * s.page_size, f.freelist_count * s.page_size \
         FROM pragma_page_count c, pragma_page_size s, pragma_freelist_count f",
    )
    .fetch_one(pool)
    .await?;
    Ok(SqliteStats {
        path: path.into(),
        size_bytes: u64::try_from(size).unwrap_or(0),
        free_bytes: u64::try_from(free).unwrap_or(0),
    })
}

/// Rewrites the file without its unused pages, then shrinks the WAL back. Blocks writers
/// on other connections until it ends.
async fn sqlite_compact(pool: &SqlitePool) -> Result<(), Error> {
    sqlx::query("VACUUM").execute(pool).await?;
    sqlite_optimize(pool).await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(pool)
        .await?;
    Ok(())
}

/// Which of an Arr instance's library files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedFile {
    Id(i64),
    Path(String),
    /// Every file under this folder.
    Under(String),
}

/// An Arr library file that is one of our items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArrOwner {
    pub item: ItemId,
    /// Absent where the Arr sends none.
    pub file_id: Option<i64>,
    pub path: String,
}

/// `$head <$2 matches the file> $tail`, as one static SQL string.
macro_rules! by_file {
    ($which:expr, $head:literal, $tail:literal) => {
        match $which {
            OwnedFile::Id(_) => concat!($head, "file_id = $2", $tail),
            OwnedFile::Path(_) => concat!($head, "path = $2", $tail),
            OwnedFile::Under(_) => concat!($head, "substr(path, 1, length($2)) = $2", $tail),
        }
    };
}

fn under(folder: &str) -> String {
    format!("{}/", folder.trim_end_matches('/'))
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Shows what the driver reported (e.g. `(code: 517) database is locked`,
    /// `pool timed out …`); a fixed text hid the cause from logs and run reports.
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error("database migration failed")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error(
        "the database was created by another build: one from an earlier pre-release must be \
         recreated (back it up first), one from a newer version needs that version"
    )]
    OtherSchema(#[source] sqlx::migrate::MigrateError),
    #[error("database url must start with sqlite: or postgres:")]
    UnsupportedUrl,
    /// The parameter's name and value stay out: a mistyped `password` holds the password.
    #[error(
        "database url has a query parameter infinidysk does not support; use only sslmode, \
         sslrootcert, sslcert, sslkey, statement-cache-capacity, host, hostaddr, port, \
         dbname, user, password, application_name and options"
    )]
    UnsupportedUrlParameter,
    #[error("invalid item name {0:?}")]
    InvalidName(String),
    #[error("stored row is invalid: {0}")]
    Corrupt(&'static str),
    #[error("this needs a SQLite database")]
    NotSqlite,
    #[error("stopped on request")]
    Interrupted,
    #[error("the disk is full")]
    DiskFull,
    #[error("this needs a PostgreSQL database")]
    NotPostgres,
    #[error("change capture is not running")]
    NotCapturing,
    #[error("{0} differs between SQLite and PostgreSQL")]
    Mismatch(&'static str),
    #[error("column {0} has a type the copy does not handle")]
    UnsupportedColumn(String),
    #[error("repair descriptor failed validation")]
    RepairDescriptor(#[from] infinidysk_core::repair::Error),
    #[error("repair publication exceeds its {0} bound")]
    RepairBounds(&'static str),
    #[error("the repair queue is full")]
    RepairQueueFull,
    #[error("repair publication conflicts with an immutable reference")]
    RepairConflict,
}

impl Error {
    /// The target may differ from SQLite in a way only a full copy repairs.
    #[must_use]
    pub fn needs_full_copy(&self) -> bool {
        match self {
            Self::Mismatch(_) | Self::NotCapturing => true,
            Self::Sqlx(sqlx::Error::Database(e)) => {
                e.code().is_some_and(|code| code.starts_with("23"))
            }
            _ => false,
        }
    }
}

/// A migration history this build does not know is another build's schema.
fn migrated(result: Result<(), sqlx::migrate::MigrateError>) -> Result<(), Error> {
    match result {
        Err(
            e @ (sqlx::migrate::MigrateError::VersionMissing(_)
            | sqlx::migrate::MigrateError::VersionMismatch(_)),
        ) => Err(Error::OtherSchema(e)),
        result => Ok(result?),
    }
}

#[derive(Clone, Debug)]
pub struct Db {
    pool: Pool,
    changes: broadcast::Sender<Change>,
    listings: broadcast::Sender<ListingChange>,
    // ponytail: serializes reservations within this process; one process owns the
    // database. Multiple writers would need a row lock per media.
    searches: Arc<Mutex<()>>,
    /// Serializes the replacement cap the same way.
    replacements: Arc<Mutex<()>>,
    /// See [`Db::set_nzb_retention_days`].
    nzb_retention_ms: Arc<AtomicI64>,
    /// See [`Db::write_permit`].
    writes: Arc<RwLock<()>>,
    /// Held shared from a history commit until its listing changes are sent; see
    /// [`Db::announced_refreshes`].
    announcing: Arc<RwLock<()>>,
    /// See [`Db::blob_epoch`].
    blob_epoch: Arc<AtomicU64>,
    /// See [`Db::repair_epoch`].
    repair_epoch: Arc<AtomicU64>,
    repair_commits: Arc<RwLock<()>>,
    repair_present: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
enum Pool {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

/// What a write touched, for live UI updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Queue,
    History,
    Health,
}

/// A committed write that changed what a directory listing shows.
#[derive(Clone, Debug)]
pub enum ListingChange {
    /// `/nzbs`.
    Nzbs,
    /// `/completed-symlinks`.
    Completed,
    /// `/content`, `/completed-symlinks` and `/.ids`, not `/nzbs`.
    Tree,
    /// Items by path, with the id of each file.
    Items(Arc<[(String, Option<ItemId>)]>),
    /// A completed link or folder an app deleted hid or shows again, by its `/content`
    /// path.
    Link(String),
}

/// Runs `$body` with `$pool` bound to the native pool of whichever backend is active.
/// Reserves, on transaction `$tx`, one search on Arr `$instance` for every `$kind` media
/// id in `$ids` (a set) at `$now`, as [`Db::reserve_searches`] describes; evaluates to
/// whether it did. The caller holds the `searches` lock.
macro_rules! reserve_in {
    ($tx:expr, $instance:expr, $kind:expr, $ids:expr, $now:expr) => {{
        sqlx::query("DELETE FROM search_reservations WHERE at_ms <= $1")
            .bind($now.saturating_sub($crate::SEARCH_WINDOW_MS))
            .execute(&mut *$tx)
            .await?;
        let mut room = true;
        for &id in $ids {
            let used: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM search_reservations \
                 WHERE instance_id = $1 AND kind = $2 AND media_id = $3",
            )
            .bind($instance)
            .bind($kind)
            .bind(id)
            .fetch_one(&mut *$tx)
            .await?;
            room &= used < $crate::SEARCH_LIMIT;
        }
        if room {
            for &id in $ids {
                sqlx::query(
                    "INSERT INTO search_reservations (instance_id, kind, media_id, at_ms) \
                     VALUES ($1, $2, $3, $4)",
                )
                .bind($instance)
                .bind($kind)
                .bind(id)
                .bind($now)
                .execute(&mut *$tx)
                .await?;
            }
        }
        room
    }};
}

pub(crate) use reserve_in;

macro_rules! on {
    ($db:expr, $pool:ident => $body:expr) => {
        match &$db.pool {
            Pool::Sqlite($pool) => $body,
            Pool::Postgres($pool) => $body,
        }
    };
}

pub(crate) use on;

/// A file or directory in the virtual tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: ItemId,
    /// `None` only for the root.
    pub parent: Option<ItemId>,
    pub name: String,
    pub path: String,
    pub kind: ItemKind,
    pub size: Option<u64>,
    pub meta_blob: Option<BlobId>,
    pub nzb_blob: Option<BlobId>,
    /// Unix milliseconds.
    pub created_at: i64,
    /// When the release was posted, Unix milliseconds.
    pub release_date: Option<i64>,
    pub health_state: HealthState,
    /// An encrypted archive member, read through AES.
    pub encrypted: bool,
}

impl Item {
    /// A new child of `parent`; `name` must be one non-empty path component.
    pub fn child(parent: &Self, name: &str, kind: ItemKind) -> Result<Self, Error> {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
            return Err(Error::InvalidName(name.to_owned()));
        }
        let sep = if parent.path.ends_with('/') { "" } else { "/" };
        Ok(Self {
            id: ItemId::new(),
            parent: Some(parent.id),
            name: name.to_owned(),
            path: format!("{}{sep}{name}", parent.path),
            kind,
            size: None,
            meta_blob: None,
            nzb_blob: None,
            created_at: now_ms(),
            release_date: None,
            health_state: HealthState::Unchecked,
            encrypted: false,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ItemRow {
    id: Uuid,
    parent_id: Option<Uuid>,
    name: String,
    path: String,
    kind: i16,
    size: Option<i64>,
    meta_blob: Option<Uuid>,
    nzb_blob: Option<Uuid>,
    created_at: i64,
    release_date: Option<i64>,
    health_state: i16,
    encrypted: i16,
}

impl TryFrom<ItemRow> for Item {
    type Error = Error;

    fn try_from(r: ItemRow) -> Result<Self, Error> {
        Ok(Self {
            id: ItemId(r.id),
            parent: r.parent_id.map(ItemId),
            name: r.name,
            path: r.path,
            kind: ItemKind::try_from(r.kind).map_err(|_| Error::Corrupt("unknown item kind"))?,
            size: r
                .size
                .map(|s| u64::try_from(s).map_err(|_| Error::Corrupt("negative item size")))
                .transpose()?,
            meta_blob: r.meta_blob.map(BlobId),
            nzb_blob: r.nzb_blob.map(BlobId),
            created_at: r.created_at,
            release_date: r.release_date,
            health_state: HealthState::try_from(r.health_state)?,
            encrypted: r.encrypted != 0,
        })
    }
}

/// Where an item is in the health state machine. Stored as `SMALLINT`; values must never
/// change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(i16)]
pub enum HealthState {
    #[default]
    Unchecked = 0,
    Healthy = 1,
    /// Confirmed damage small enough to play through.
    Degraded = 2,
    /// One confirmed miss, awaiting the confirming re-check.
    Suspect = 3,
    Repairing = 4,
    /// An Arr is replacing it; not served.
    Hidden = 5,
    ActionNeeded = 6,
    /// Not media (subtitles, NFOs, images…); never checked.
    Ignored = 7,
}

impl HealthState {
    pub const ALL: [Self; 8] = [
        Self::Unchecked,
        Self::Healthy,
        Self::Degraded,
        Self::Suspect,
        Self::Repairing,
        Self::Hidden,
        Self::ActionNeeded,
        Self::Ignored,
    ];
}

impl TryFrom<i16> for HealthState {
    type Error = Error;

    fn try_from(v: i16) -> Result<Self, Error> {
        Self::ALL
            .into_iter()
            .find(|s| *s as i16 == v)
            .ok_or(Error::Corrupt("unknown health state"))
    }
}

/// Why an item is due before its schedule. Stored as `SMALLINT`; ordered by urgency.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(i16)]
pub enum Recheck {
    Deferred = -1,
    #[default]
    None = 0,
    User = 1,
    Playback = 2,
}

/// An item's health bookkeeping besides its state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HealthStatus {
    pub state: HealthState,
    /// Unix milliseconds.
    pub last_check: Option<i64>,
    /// Unix milliseconds; also when a repair or reconciliation step is next due.
    pub next_check: Option<i64>,
    pub repair_attempts: i16,
    /// Unix milliseconds.
    pub hidden_until: Option<i64>,
    pub recheck: Recheck,
    /// Unix milliseconds of the first confirmed article miss; stored only while `suspect`.
    pub suspect_since: Option<i64>,
    /// Set while a repair waits for the Arr's grab after blocklisting the release. Read
    /// only: [`Db::set_blocklisted`] stores it, and [`Db::set_health`] keeps the stored one
    /// while the file stays `repairing` and clears it otherwise.
    pub blocklisted: Option<Blocklisted>,
    /// How many times the user asked to repair the file. Read only: [`Db::request_repair`]
    /// raises it, and every write of a status ([`Db::set_health`], [`Db::finish_health`])
    /// stores it only while this is unchanged.
    pub repair_request: i64,
}

/// What [`Db::finish_health`] writes with a health step's status.
#[derive(Clone, Copy, Debug, Default)]
pub struct Finish<'a> {
    /// The step's history row.
    pub check: Option<&'a HealthCheck>,
    /// The step ends the file's repair: a check found it whole, or the repair gave up.
    pub ends_repair: bool,
    /// The step's conclusive check result, kept as the file's first for the files it
    /// replaced and reported to them; see [`Db::report_replacement`].
    pub verdict: Option<CheckVerdict>,
    /// The step asked an Arr for the file's replacement as this attempt, at this time
    /// (Unix ms): the attempt is finished ([`Db::requested_replacement`]) with the file's
    /// state, so a restart cannot leave the file repairing with its attempt finished. The
    /// file's other unfinished attempts are closed with it: this request replaced them,
    /// so no later repair continues their charge without room. Each keeps the time its
    /// own request started, so [`Db::hiding_replacement`] still finds this one, and a grab
    /// wait of one ends: the Arr's next download is this request's, so
    /// [`Db::waiting_replacement`] no longer gives it to the closed attempt.
    pub replaced: Option<(Uuid, i64)>,
    /// The container evidence the step leaves ([`Db::set_structural`]), written only with
    /// the step's state, so a step a repair request superseded leaves no hold.
    pub structural: Option<Structural>,
}

/// A file's container evidence as [`Db::set_structural`] stores it: the defect seen, if
/// any, and whether it holds the file suspect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Structural {
    pub defect: Option<Defect>,
    pub hold: bool,
}

/// A health step's conclusive check result; see [`Finish::verdict`].
#[derive(Clone, Copy, Debug)]
pub struct CheckVerdict {
    pub result: HealthResult,
    /// The message of the outcome reported to a file this one replaced, from this file's
    /// path and the reported result (its kept first one).
    pub message: fn(&str, HealthResult) -> String,
}

/// A repair's release blocklisted in an Arr, so a retry waits for that Arr's grab
/// instead of blocklisting again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Blocklisted {
    /// The Arr instance.
    pub arr: Uuid,
    /// The newest grab id read before the blocklist; the Arr's grab has a larger one.
    pub since: i64,
}

#[derive(sqlx::FromRow)]
struct HealthWorkRow {
    #[sqlx(flatten)]
    item: ItemRow,
    last_health_check: Option<i64>,
    next_health_check: Option<i64>,
    repair_attempts: i16,
    hidden_until: Option<i64>,
    recheck_requested: i16,
    suspect_since: Option<i64>,
    blocklist_arr: Option<Uuid>,
    blocklist_since: Option<i64>,
    repair_request: i64,
}

impl TryFrom<HealthWorkRow> for (Item, HealthStatus) {
    type Error = Error;

    fn try_from(r: HealthWorkRow) -> Result<Self, Error> {
        let item = Item::try_from(r.item)?;
        let status = HealthStatus {
            state: item.health_state,
            last_check: r.last_health_check,
            next_check: r.next_health_check,
            repair_attempts: r.repair_attempts,
            hidden_until: r.hidden_until,
            recheck: match r.recheck_requested {
                -1 => Recheck::Deferred,
                0 => Recheck::None,
                1 => Recheck::User,
                2 => Recheck::Playback,
                _ => return Err(Error::Corrupt("unknown recheck reason")),
            },
            suspect_since: r.suspect_since,
            blocklisted: r
                .blocklist_arr
                .zip(r.blocklist_since)
                .map(|(arr, since)| Blocklisted { arr, since }),
            repair_request: r.repair_request,
        };
        Ok((item, status))
    }
}

/// A download waiting to be imported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueEntry {
    pub id: JobId,
    pub created_at: i64,
    /// The NZB's name as submitted.
    pub file_name: String,
    pub job_name: String,
    pub category: String,
    pub priority: i16,
    pub post_processing: i16,
    pub nzb_blob: BlobId,
    pub nzb_size: u64,
    pub total_bytes: u64,
    /// Held until resumed; separate from `retry_at`.
    pub paused: bool,
    /// Unix milliseconds before which the job is not retried.
    pub retry_at: Option<i64>,
    /// Attempts that ended in a transient error.
    pub attempts: u32,
    /// Attempts cancelled for making no progress.
    pub stuck_count: u32,
    /// Why the last attempt was retried.
    pub last_error: Option<String>,
    /// Hex SHA-256 of the NZB's message-ids; a submission matching it returns this job.
    pub content_hash: Option<String>,
}

#[derive(sqlx::FromRow)]
struct QueueRow {
    id: Uuid,
    created_at: i64,
    file_name: String,
    job_name: String,
    category: String,
    priority: i16,
    post_processing: i16,
    nzb_blob: Uuid,
    nzb_size: i64,
    total_bytes: i64,
    paused: bool,
    retry_at: Option<i64>,
    attempts: i32,
    stuck_count: i32,
    last_error: Option<String>,
    content_hash: Option<String>,
}

impl From<QueueRow> for QueueEntry {
    fn from(r: QueueRow) -> Self {
        Self {
            id: JobId(r.id),
            created_at: r.created_at,
            file_name: r.file_name,
            job_name: r.job_name,
            category: r.category,
            priority: r.priority,
            post_processing: r.post_processing,
            nzb_blob: BlobId(r.nzb_blob),
            nzb_size: r.nzb_size.cast_unsigned(),
            total_bytes: r.total_bytes.cast_unsigned(),
            paused: r.paused,
            retry_at: r.retry_at,
            attempts: r.attempts.try_into().unwrap_or(0),
            stuck_count: r.stuck_count.try_into().unwrap_or(0),
            last_error: r.last_error,
            content_hash: r.content_hash,
        }
    }
}

/// Stored as `SMALLINT`; values must never change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum JobStatus {
    Completed = 1,
    Failed = 2,
}

/// A finished download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: JobId,
    pub created_at: i64,
    pub file_name: String,
    pub job_name: String,
    pub category: String,
    pub status: JobStatus,
    pub total_bytes: u64,
    pub download_seconds: i32,
    pub fail_message: Option<String>,
    /// The job's directory under `/content`, while it exists.
    pub download_dir: Option<ItemId>,
    pub nzb_blob: Option<BlobId>,
    /// The SAB `storage` path fixed when the job was handed off; `None` derives it from
    /// the mount.
    pub storage: Option<String>,
}

#[derive(sqlx::FromRow)]
struct HistoryRow {
    id: Uuid,
    created_at: i64,
    file_name: String,
    job_name: String,
    category: String,
    status: i16,
    total_bytes: i64,
    download_seconds: i32,
    fail_message: Option<String>,
    download_dir: Option<Uuid>,
    nzb_blob: Option<Uuid>,
    storage: Option<String>,
}

impl TryFrom<HistoryRow> for HistoryEntry {
    type Error = Error;

    fn try_from(r: HistoryRow) -> Result<Self, Error> {
        Ok(Self {
            id: JobId(r.id),
            created_at: r.created_at,
            file_name: r.file_name,
            job_name: r.job_name,
            category: r.category,
            status: match r.status {
                1 => JobStatus::Completed,
                2 => JobStatus::Failed,
                _ => return Err(Error::Corrupt("unknown job status")),
            },
            total_bytes: r.total_bytes.cast_unsigned(),
            download_seconds: r.download_seconds,
            fail_message: r.fail_message,
            download_dir: r.download_dir.map(ItemId),
            nzb_blob: r.nzb_blob.map(BlobId),
            storage: r.storage,
        })
    }
}

#[derive(sqlx::FromRow)]
struct HistoryListRow {
    #[sqlx(flatten)]
    entry: HistoryRow,
    dir_path: Option<String>,
}

/// Filters and page for [`Db::history_page`]; `None` matches anything.
#[derive(Clone, Copy, Debug, Default)]
pub struct HistoryQuery<'a> {
    /// Only these jobs.
    pub ids: Option<&'a [JobId]>,
    pub category: Option<&'a str>,
    /// Case-insensitive substring of the job or file name.
    pub search: Option<&'a str>,
    /// As reported: a completed job whose folder is gone counts as failed.
    pub status: Option<JobStatus>,
    /// Leaves out jobs stored as failed that were created before this (Unix ms).
    pub failed_since: Option<i64>,
    pub offset: usize,
    /// `None` means all.
    pub limit: Option<usize>,
}

/// Filters for [`Db::health_checks`]; `None` matches anything.
#[derive(Clone, Copy, Debug, Default)]
pub struct HealthFilter<'a> {
    /// Case-insensitive substring of the checked path.
    pub search: Option<&'a str>,
    pub result: Option<HealthResult>,
}

/// `FROM … WHERE …` of [`Db::history_page`], then `$extra`; binds `$1`-`$4`.
macro_rules! history_filter {
    ($extra:literal) => {
        concat!(
            "FROM history h LEFT JOIN items i ON i.id = h.download_dir \
             WHERE ($1 IS NULL OR h.category = $1) \
             AND ($2 IS NULL OR h.job_name_folded LIKE $2 ESCAPE '\\' \
                  OR h.file_name_folded LIKE $2 ESCAPE '\\') \
             AND ($3 IS NULL \
                  OR (CASE WHEN h.status = 1 AND i.id IS NOT NULL THEN 1 ELSE 2 END) = $3) \
             AND ($4 IS NULL OR h.created_at >= $4 OR h.status <> 2)",
            $extra
        )
    };
}

macro_rules! select_queue {
    ($filter:literal) => {
        concat!(
            "SELECT id, created_at, file_name, job_name, category, priority, post_processing, \
             nzb_blob, nzb_size, total_bytes, paused, retry_at, attempts, stuck_count, \
             last_error, content_hash FROM queue ",
            $filter
        )
    };
}

/// When the unlinked-file cleanup first and last saw a file unlinked, Unix milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnlinkedRecord {
    pub id: ItemId,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

/// A published download that remove unread downloads may consider: a folder right
/// below `/content/<category>` stamped with its job, whose history, while it lasts, says
/// it completed into this folder. See [`Db::unread_roots`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadRoot {
    pub dir: ItemId,
    pub job: JobId,
    pub path: String,
    /// The category folder's name as it is below `/content`.
    pub folder_category: String,
    /// The job's SAB category, while its history row lasts.
    pub history_category: Option<String>,
    /// When the download finished, Unix milliseconds: the later of the folder's creation
    /// and its history row, or the folder's creation once history is gone.
    pub completed_ms: i64,
}

/// One item of an [`UnreadRoot`]'s tree, the root included. See [`Db::unread_members`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadMember {
    pub id: ItemId,
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    /// When a qualifying read through FUSE or `WebDAV` was last recorded, Unix milliseconds.
    pub read_ms: Option<i64>,
    /// An Arr imported it.
    pub owned: bool,
    /// Another job's history row names it as its download folder.
    pub other_history: bool,
}

/// A file written outside the tree for an Arr to import (a STRM or a copied subtitle).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handoff {
    pub path: String,
    /// The item it points at or copies.
    pub item: ItemId,
    /// The job it was handed off with; absent when C# recorded none or its history row
    /// was not imported.
    pub job: Option<JobId>,
    /// Set for copies, which hold the item's bytes.
    pub size: Option<u64>,
}

#[derive(sqlx::FromRow)]
struct HandoffRow {
    path: String,
    item_id: Uuid,
    job_id: Option<Uuid>,
    size: Option<i64>,
}

impl From<HandoffRow> for Handoff {
    fn from(r: HandoffRow) -> Self {
        Self {
            path: r.path,
            item: ItemId(r.item_id),
            job: r.job_id.map(JobId),
            size: r.size.map(i64::cast_unsigned),
        }
    }
}

/// A library pointer being converted to another name, as journalled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversion {
    pub source: String,
    pub target: String,
    pub item: ItemId,
    /// Step reached, as the converter numbers them.
    pub state: i16,
    pub from_link: bool,
    pub to_link: bool,
    pub original: String,
    pub written: String,
    /// The converter's JSON.
    pub owners: String,
    pub reason: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ConversionRow {
    source: String,
    target: String,
    item_id: Uuid,
    state: i16,
    from_link: bool,
    to_link: bool,
    original: String,
    written: String,
    owners: String,
    reason: Option<String>,
}

impl From<ConversionRow> for Conversion {
    fn from(r: ConversionRow) -> Self {
        Self {
            source: r.source,
            target: r.target,
            item: ItemId(r.item_id),
            state: r.state,
            from_link: r.from_link,
            to_link: r.to_link,
            original: r.original,
            written: r.written,
            owners: r.owners,
            reason: r.reason,
        }
    }
}

/// Records handoff row `$f` on executor `$tx`; `$conflict` follows `ON CONFLICT (path)`.
macro_rules! insert_handoff {
    ($tx:expr, $f:expr, $conflict:literal) => {
        sqlx::query(concat!(
            "INSERT INTO handoff_files (path, item_id, job_id, size) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (path) ",
            $conflict
        ))
        .bind(&$f.path)
        .bind($f.item.0)
        .bind($f.job.map(|j| j.0))
        .bind($f.size.map(u64::cast_signed))
        .execute(&mut *$tx)
        .await?;
    };
}

/// Inserts `$blobs` then `$items` (parents before children) on executor `$tx`.
macro_rules! insert_rows {
    ($tx:expr, $items:expr, $blobs:expr) => {
        for (id, data) in $blobs {
            sqlx::query("INSERT INTO blobs (id, data) VALUES ($1, $2)")
                .bind(id.0)
                .bind(*data)
                .execute(&mut *$tx)
                .await?;
        }
        for item in $items {
            sqlx::query(
                "INSERT INTO items (id, parent_id, name, path, kind, size, meta_blob, nzb_blob, \
                 created_at, release_date, health_state, encrypted, name_folded, path_folded) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
            )
            .bind(item.id.0)
            .bind(item.parent.map(|p| p.0))
            .bind(&item.name)
            .bind(&item.path)
            .bind(item.kind as i16)
            .bind(item.size.map(u64::cast_signed))
            .bind(item.meta_blob.map(|b| b.0))
            .bind(item.nzb_blob.map(|b| b.0))
            .bind(item.created_at)
            .bind(item.release_date)
            .bind(item.health_state as i16)
            .bind(i16::from(item.encrypted))
            .bind(fold(&item.name))
            .bind(fold(&item.path))
            .execute(&mut *$tx)
            .await?;
        }
    };
}

/// Inserts the history row `$h` with its output `$items` and `$blobs` on executor `$tx`,
/// stamping the job onto its download directory, and marks its Arrs for a refresh.
macro_rules! insert_history {
    ($tx:expr, $h:expr, $items:expr, $blobs:expr) => {
        insert_rows!($tx, $items, $blobs);
        insert_history_row!($tx, $h);
        sqlx::query(
            "INSERT INTO arr_refresh (category, generation) VALUES ($1, 1) \
             ON CONFLICT (category) DO UPDATE SET generation = arr_refresh.generation + 1",
        )
        .bind($h.category.to_lowercase())
        .execute(&mut *$tx)
        .await?;
    };
}

/// Inserts the history row `$h` on executor `$tx`, stamping the job onto its download
/// directory.
macro_rules! insert_history_row {
    ($tx:expr, $h:expr) => {
        sqlx::query(
            "INSERT INTO history (id, created_at, file_name, job_name, category, status, \
             total_bytes, download_seconds, fail_message, download_dir, nzb_blob, storage, \
             job_name_folded, file_name_folded) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind($h.id.0)
        .bind($h.created_at)
        .bind(&$h.file_name)
        .bind(&$h.job_name)
        .bind(&$h.category)
        .bind($h.status as i16)
        .bind($h.total_bytes.cast_signed())
        .bind($h.download_seconds)
        .bind(&$h.fail_message)
        .bind($h.download_dir.map(|d| d.0))
        .bind($h.nzb_blob.map(|b| b.0))
        .bind(&$h.storage)
        .bind(fold(&$h.job_name))
        .bind(fold(&$h.file_name))
        .execute(&mut *$tx)
        .await?;
        if let Some(dir) = $h.download_dir {
            sqlx::query("UPDATE items SET job_id = $2, job_name = $3 WHERE id = $1")
                .bind(dir.0)
                .bind($h.id.0)
                .bind(&$h.job_name)
                .execute(&mut *$tx)
                .await?;
        }
    };
}

macro_rules! item_columns {
    () => {
        "id, parent_id, name, path, kind, size, meta_blob, nzb_blob, created_at, release_date, \
         health_state, encrypted"
    };
}

macro_rules! select_items {
    ($filter:literal) => {
        concat!("SELECT ", item_columns!(), " FROM items ", $filter)
    };
}

macro_rules! select_health {
    ($filter:literal) => {
        concat!(
            "SELECT ",
            item_columns!(),
            ", last_health_check, next_health_check, repair_attempts, hidden_until, \
             recheck_requested, suspect_since, blocklist_arr, blocklist_since, repair_request \
             FROM items ",
            $filter
        )
    };
}

/// Adds a [`HealthCheck`] to the history; [`bind_health_check!`] binds it.
const INSERT_HEALTH_CHECK: &str = "INSERT INTO health_checks \
    (id, created_at, item_id, path, result, repair, message, path_folded) \
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8)";

/// Stores [`Structural`] evidence of item `$1`; skipped once the item is gone. Bound by
/// [`bind_structural!`].
const SET_STRUCTURAL: &str = "INSERT INTO media_probes (item_id, defect_offset, defect_size, \
                              defect_seen_at, defect_source, structural_hold) \
                              SELECT $1, $2, $3, $4, $5, $6 \
                              WHERE EXISTS (SELECT 1 FROM items WHERE id = $1) \
                              ON CONFLICT (item_id) DO UPDATE \
                              SET defect_offset = excluded.defect_offset, \
                              defect_size = excluded.defect_size, \
                              defect_seen_at = excluded.defect_seen_at, \
                              defect_source = excluded.defect_source, \
                              structural_hold = excluded.structural_hold";

/// Binds item `$id`'s [`Structural`] evidence `$structural` to [`SET_STRUCTURAL`].
macro_rules! bind_structural {
    ($query:expr, $id:expr, $structural:expr) => {{
        let Structural { defect, hold } = $structural;
        $query
            .bind($id.0)
            .bind(defect.map(|d| d.offset.cast_signed()))
            .bind(defect.map(|d| d.size.cast_signed()))
            .bind(defect.map(|d| d.seen_at))
            .bind(defect.map(|d| d.source))
            .bind(i16::from(hold))
    }};
}

/// Binds `$check` to [`INSERT_HEALTH_CHECK`] `$query`, on either database.
macro_rules! bind_health_check {
    ($query:expr, $check:expr) => {{
        let check: &HealthCheck = $check;
        $query
            .bind(Uuid::now_v7())
            .bind(check.created_at)
            .bind(check.item_id.0)
            .bind(check.path.clone())
            .bind(check.result as i16)
            .bind(check.repair as i16)
            .bind(check.message.clone())
            .bind(fold(&check.path))
    }};
}

/// The newest health check of item `$id`.
macro_rules! latest_check {
    ($id:literal) => {
        concat!(
            "(SELECT x.id FROM health_checks x WHERE x.item_id = ",
            $id,
            " ORDER BY x.created_at DESC, x.id DESC LIMIT 1)"
        )
    };
}

/// `FROM … WHERE …` of [`Db::files`]; `bind_file_filter!` binds `$1`-`$13`.
// `kind = 1` is `ItemKind::Directory`. The latest check is only looked up when `$11` or
// `$12` filters on it, and then from the matching checks: most files are healthy, so the
// filter is usually far more selective than the rest.
macro_rules! file_filter {
    () => {
        concat!(
            "FROM items i WHERE i.path LIKE '/content/%' \
             AND ($1 IS NULL OR i.parent_id = $1) \
             AND (NOT $2 OR i.kind <> 1) \
             AND ($3 IS NULL OR i.kind = $3) \
             AND ($4 IS NULL OR i.path_folded LIKE $4 ESCAPE '\\') \
             AND ($5 IS NULL OR i.path LIKE $5 ESCAPE '\\') \
             AND ($6 IS NULL OR i.size >= $6) AND ($7 IS NULL OR i.size <= $7) \
             AND ($8 IS NULL OR i.created_at >= $8) AND ($9 IS NULL OR i.created_at < $9) \
             AND (($10 IS NULL AND i.health_state <> 5) OR i.health_state = $10) \
             AND ($13 IS NULL OR i.encrypted = $13) \
             AND (($11 IS NULL AND $12 IS NULL) OR i.id IN (SELECT h.item_id \
             FROM health_checks h WHERE ($11 IS NULL OR h.result = $11) \
             AND ($12 IS NULL OR h.repair = $12) AND h.id = ",
            latest_check!("h.item_id"),
            "))"
        )
    };
}

macro_rules! bind_file_filter {
    ($query:expr, $q:expr, $search:expr, $category:expr) => {
        $query
            .bind($q.parent.map(|p| p.0))
            .bind($q.files_only)
            .bind($q.kind.map(|k| k as i16))
            .bind($search.as_deref())
            .bind($category.as_deref())
            .bind($q.min_size.map(u64::cast_signed))
            .bind($q.max_size.map(u64::cast_signed))
            .bind($q.added_after)
            .bind($q.added_before)
            .bind($q.state.map(|s| s as i16))
            .bind($q.result.map(|r| r as i16))
            .bind($q.repair.map(|r| r as i16))
            .bind($q.encrypted.map(i16::from))
    };
}

/// Blob ids in the subtree rooted at `$1`.
const SUBTREE_BLOBS: &str = "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE id = $1 \
        UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
    SELECT meta_blob, nzb_blob FROM items WHERE id IN (SELECT id FROM sub)";

/// `(parent, nzb)` of folder `$1` when nothing but `$2` is left in it.
const EMPTY_DIR: &str = "SELECT parent_id, nzb_blob FROM items d WHERE id = $1 AND kind = 1 \
    AND NOT EXISTS (SELECT 1 FROM items c WHERE c.parent_id = d.id AND c.id <> $2)";

/// Ids of every item in a download that history still lists.
macro_rules! in_history {
    () => {
        "(WITH RECURSIVE kept (id) AS ( \
            SELECT download_dir FROM history WHERE download_dir IS NOT NULL \
            UNION ALL SELECT i.id FROM items i JOIN kept ON i.parent_id = kept.id) \
         SELECT id FROM kept)"
    };
}

/// `1` when file `$1` is under `/content`, created before `$2`, in no download history
/// lists.
const STILL_OUTSIDE_HISTORY: &str = "WITH RECURSIVE up (id, parent_id) AS ( \
        SELECT id, parent_id FROM items WHERE id = $1 \
        UNION ALL SELECT p.id, p.parent_id FROM items p JOIN up ON p.id = up.parent_id) \
    SELECT 1 FROM items WHERE id = $1 AND kind <> 1 AND path LIKE '/content/%' \
    AND created_at < $2 \
    AND NOT EXISTS (SELECT 1 FROM history h JOIN up ON h.download_dir = up.id)";

/// `1` when the cleanup first saw file `$1` unlinked at `$2` or earlier and saw it again
/// at `$3` or later.
const SEEN_UNLINKED: &str = "SELECT 1 FROM unlinked_files \
    WHERE item_id = $1 AND first_seen_at <= $2 AND last_seen_at >= $3";

/// Records file `$1` as seen unlinked at `$2`, if it still exists. A record last seen
/// before `$3` starts over at `$2`.
const NOTE_UNLINKED: &str = "INSERT INTO unlinked_files (item_id, first_seen_at, last_seen_at) \
    SELECT $1, $2, $2 WHERE EXISTS (SELECT 1 FROM items WHERE id = $1) \
    ON CONFLICT (item_id) DO UPDATE SET \
    first_seen_at = CASE WHEN unlinked_files.last_seen_at < $3 \
        THEN excluded.first_seen_at ELSE unlinked_files.first_seen_at END, \
    last_seen_at = excluded.last_seen_at";

/// `1` when a file is anywhere below item `$1`.
const HOLDS_FILES: &str = "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE parent_id = $1 \
        UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
    SELECT 1 FROM items WHERE id IN (SELECT id FROM sub) AND kind <> 1 LIMIT 1";

/// Empty folders below `/content/<category>` created before `$1` in no download history
/// lists.
const EMPTY_DIRS_OUTSIDE_HISTORY: &str = concat!(
    "SELECT id FROM items d WHERE kind = 1 AND path LIKE '/content/%/%' AND created_at < $1 \
     AND NOT EXISTS (SELECT 1 FROM items c WHERE c.parent_id = d.id) AND id NOT IN ",
    in_history!(),
    " LIMIT 500"
);

/// Published downloads below `/content` (`$1`) that finished at `$2` or earlier, oldest
/// first, as [`UnreadRoot`]s; `$extra` narrows the folders further. A download qualifies
/// while it has no queue entry, no other job's history names its folder, and its own
/// history row, if it is still there, completed into this folder.
macro_rules! unread_roots {
    ($extra:literal) => {
        concat!(
            "WITH roots AS ( \
                SELECT d.id, d.job_id, d.path, c.name AS folder_category, \
                    h.category AS history_category, \
                    CASE WHEN h.created_at > d.created_at THEN h.created_at \
                        ELSE d.created_at END AS completed_ms \
                FROM items d JOIN items c ON c.id = d.parent_id \
                LEFT JOIN history h ON h.id = d.job_id \
                WHERE c.parent_id = $1 AND c.kind = 1 AND d.kind = 1 AND d.job_id IS NOT NULL \
                AND (h.id IS NULL OR (h.status = 1 AND h.download_dir = d.id)) \
                AND NOT EXISTS (SELECT 1 FROM history h2 \
                    WHERE h2.download_dir = d.id AND h2.id <> d.job_id) \
                AND NOT EXISTS (SELECT 1 FROM queue q WHERE q.id = d.job_id) ",
            $extra,
            ") SELECT id, job_id, path, folder_category, history_category, completed_ms \
             FROM roots WHERE completed_ms <= $2 ORDER BY completed_ms, id"
        )
    };
}

/// Every item of the tree at `$1`, the root included, in id order, with whether an Arr
/// owns it and whether a history row other than job `$2`'s names it as its folder.
const UNREAD_MEMBERS: &str = "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE id = $1 \
        UNION ALL SELECT child.id FROM items child JOIN sub ON child.parent_id = sub.id) \
    SELECT i.id, i.path, i.kind, i.size, i.last_read_at, \
        EXISTS (SELECT 1 FROM arr_owners a WHERE a.item_id = i.id) AS owned, \
        EXISTS (SELECT 1 FROM history other \
            WHERE other.download_dir = i.id AND other.id <> $2) AS other_history \
    FROM items i JOIN sub ON sub.id = i.id ORDER BY i.id";

type UnreadRootRow = (Uuid, Uuid, String, String, Option<String>, i64);
type UnreadMemberRow = (Uuid, String, i16, Option<i64>, Option<i64>, bool, bool);

fn unread_root(row: UnreadRootRow) -> UnreadRoot {
    let (dir, job, path, folder_category, history_category, completed_ms) = row;
    UnreadRoot {
        dir: ItemId(dir),
        job: JobId(job),
        path,
        folder_category,
        history_category,
        completed_ms,
    }
}

fn unread_member(row: UnreadMemberRow) -> UnreadMember {
    let (id, path, kind, size, read_ms, owned, other_history) = row;
    UnreadMember {
        id: ItemId(id),
        path,
        is_dir: kind == ItemKind::Directory as i16,
        size_bytes: size.map_or(0, i64::cast_unsigned),
        read_ms,
        owned,
        other_history,
    }
}

/// Nothing references the blob `$id`.
macro_rules! unreferenced {
    ($id:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM items WHERE meta_blob = ",
            $id,
            " OR nzb_blob = ",
            $id,
            ") \
             AND NOT EXISTS (SELECT 1 FROM queue WHERE nzb_blob = ",
            $id,
            ") \
             AND NOT EXISTS (SELECT 1 FROM history WHERE nzb_blob = ",
            $id,
            ") AND NOT EXISTS (SELECT 1 FROM repair_jobs WHERE nzb_blob = ",
            $id,
            " AND state IN (0, 1, 4))"
        )
    };
}

const DELETE_UNUSED_BLOB: &str =
    concat!("DELETE FROM blobs WHERE id = $1 AND ", unreferenced!("$1"));

/// Starts the retention clock of an NZB blob that just lost its last reference.
const RELEASE_NZB: &str = concat!(
    "UPDATE blobs SET unreferenced_at = $2 WHERE id = $1 AND unreferenced_at IS NULL AND ",
    unreferenced!("$1")
);

/// Up to `$2` NZB blobs unreferenced since `$1` or earlier, rechecked as they go.
const DELETE_EXPIRED_NZBS: &str = concat!(
    "DELETE FROM blobs WHERE id IN (SELECT id FROM blobs WHERE unreferenced_at <= $1 \
     ORDER BY unreferenced_at LIMIT $2) AND unreferenced_at <= $1 AND ",
    unreferenced!("blobs.id")
);

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Releases an NZB blob after a reference to it went in `$tx`: deleted at once with no
/// retention, otherwise kept until the daily cleanup finds it expired.
macro_rules! release_nzb {
    ($db:expr, $tx:ident, $blob:expr) => {
        if $db.nzb_retention_ms.load(Ordering::Relaxed) <= 0 {
            sqlx::query(DELETE_UNUSED_BLOB)
                .bind($blob)
                .execute(&mut *$tx)
                .await?;
        } else {
            sqlx::query(RELEASE_NZB)
                .bind($blob)
                .bind(now_ms())
                .execute(&mut *$tx)
                .await?;
        }
    };
}
pub(crate) use release_nzb;

/// Deletes item `$id` (a `Uuid`), its subtree, the job folders this leaves empty, and the
/// blobs nothing references anymore, in `$tx`. Evaluates to how many of `$id` and the
/// folders above it went.
macro_rules! delete_subtree {
    ($db:expr, $tx:ident, $id:expr) => {{
        let id: Uuid = $id;
        let refs: Vec<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(SUBTREE_BLOBS)
            .bind(id)
            .fetch_all(&mut *$tx)
            .await?;
        let mut parent: Option<Uuid> =
            sqlx::query_scalar("SELECT parent_id FROM items WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *$tx)
                .await?
                .flatten();
        let mut removed = sqlx::query("DELETE FROM items WHERE id = $1")
            .bind(id)
            .execute(&mut *$tx)
            .await?
            .rows_affected();
        let (mut meta, mut nzbs): (Vec<Uuid>, Vec<Uuid>) = (Vec::new(), Vec::new());
        for (m, n) in refs {
            meta.extend(m);
            nzbs.extend(n);
        }
        // Climb empty folders to the job folder (the one carrying the NZB) and delete it
        // with them; an empty chain that ends anywhere else (a category) stays.
        let mut below = id;
        let mut climbed = 0;
        while let Some(dir) = parent {
            let empty: Option<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(EMPTY_DIR)
                .bind(dir)
                .bind(below)
                .fetch_optional(&mut *$tx)
                .await?;
            let Some((up, nzb)) = empty else { break };
            climbed += 1;
            if let Some(nzb) = nzb {
                sqlx::query("DELETE FROM items WHERE id = $1")
                    .bind(dir)
                    .execute(&mut *$tx)
                    .await?;
                nzbs.push(nzb);
                removed += climbed;
                break;
            }
            (below, parent) = (dir, up);
        }
        for list in [&mut meta, &mut nzbs] {
            list.sort_unstable();
            list.dedup();
        }
        for blob in meta {
            sqlx::query(DELETE_UNUSED_BLOB)
                .bind(blob)
                .execute(&mut *$tx)
                .await?;
        }
        for blob in nzbs {
            release_nzb!($db, $tx, blob);
        }
        removed
    }};
}

/// The query parameters the PostgreSQL driver reads, with its aliases.
const POSTGRES_PARAMETERS: [&str; 18] = [
    "sslmode",
    "ssl-mode",
    "sslrootcert",
    "ssl-root-cert",
    "ssl-ca",
    "sslcert",
    "ssl-cert",
    "sslkey",
    "ssl-key",
    "statement-cache-capacity",
    "host",
    "hostaddr",
    "port",
    "dbname",
    "user",
    "password",
    "application_name",
    "options",
];

/// Refuses a `postgres:` URL with a query parameter the driver does not read. The driver
/// logs such a parameter's name and value as a warning, and a mistyped `password` would
/// put the password in the log. Every caller that hands a URL to the driver checks first.
/// Other URLs pass unchanged.
pub fn check_postgres_url(url: &str) -> Result<(), Error> {
    if !(url.starts_with("postgres:") || url.starts_with("postgresql:")) {
        return Ok(());
    }
    // As the URL parser reads it: the query runs from the first `?` to the fragment,
    // pairs split on `&`, and names decode `+` and percent escapes.
    let before_fragment = url.split('#').next().unwrap_or_default();
    let Some((_, query)) = before_fragment.split_once('?') else {
        return Ok(());
    };
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let name = pair.split_once('=').map_or(pair, |(name, _)| name);
        let name = name.replace('+', " ");
        let name = percent_encoding::percent_decode_str(&name).decode_utf8_lossy();
        let known = POSTGRES_PARAMETERS.contains(&&*name)
            || (name.starts_with("options[") && name.ends_with(']'));
        if !known {
            return Err(Error::UnsupportedUrlParameter);
        }
    }
    Ok(())
}

impl Db {
    /// Opens `sqlite:<path>` (created if missing) or `postgres://…` and applies migrations.
    pub async fn connect(url: &str) -> Result<Self, Error> {
        check_postgres_url(url)?;
        let pool = if url.starts_with("sqlite:") {
            let options = SqliteConnectOptions::from_str(url)?
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Normal)
                .busy_timeout(BUSY_TIMEOUT)
                .foreign_keys(true);
            // No server can drop an idle in-process connection, so skip the checkout
            // ping: it nearly doubled single-lookup latency in measurements.
            Pool::Sqlite(
                SqlitePoolOptions::new()
                    .test_before_acquire(false)
                    .connect_with(options)
                    .await?,
            )
        } else if url.starts_with("postgres:") || url.starts_with("postgresql:") {
            Pool::Postgres(PgPoolOptions::new().connect(url).await?)
        } else {
            return Err(Error::UnsupportedUrl);
        };
        migrated(match &pool {
            Pool::Sqlite(pool) => SQLITE_MIGRATOR.run(pool).await,
            Pool::Postgres(pool) => sqlx::migrate!("./migrations/postgres").run(pool).await,
        })?;
        fold::backfill(&pool).await?;
        let repair_query = "SELECT EXISTS (SELECT 1 FROM repair_patches)";
        let repair_present: bool = match &pool {
            Pool::Sqlite(pool) => sqlx::query_scalar(repair_query).fetch_one(pool).await?,
            Pool::Postgres(pool) => sqlx::query_scalar(repair_query).fetch_one(pool).await?,
        };
        Ok(Self {
            pool,
            changes: broadcast::channel(CHANGES).0,
            listings: broadcast::channel(LISTING_EVENTS).0,
            searches: Arc::default(),
            replacements: Arc::default(),
            nzb_retention_ms: Arc::new(AtomicI64::new(30 * DAY_MS)),
            writes: Arc::default(),
            announcing: Arc::default(),
            blob_epoch: Arc::default(),
            repair_epoch: Arc::default(),
            repair_commits: Arc::default(),
            repair_present: Arc::new(AtomicBool::new(repair_present)),
        })
    }

    /// Held by background work around one unit of writes, so [`Db::pause_writes`] can
    /// wait for it to finish. Never acquire one while holding a permit or a pause: the
    /// lock is write-preferring, so a nested permit deadlocks behind a waiting pause.
    pub async fn write_permit(&self) -> OwnedRwLockReadGuard<()> {
        Arc::clone(&self.writes).read_owned().await
    }

    /// Clones share publication/maintenance admission; independent owners do not.
    pub fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.writes, &other.writes)
    }

    /// Waits for every [`Db::write_permit`] to drop and holds new ones back until the
    /// guard drops.
    pub async fn pause_writes(&self) -> OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.writes).write_owned().await
    }

    /// Refreshes stale query planner statistics; PostgreSQL's autovacuum does this itself.
    pub async fn optimize(&self) -> Result<(), Error> {
        match &self.pool {
            Pool::Sqlite(pool) => sqlite_optimize(pool).await,
            Pool::Postgres(_) => Ok(()),
        }
    }

    /// The SQLite file's size and unused space; `None` on PostgreSQL.
    pub async fn sqlite_stats(&self) -> Result<Option<SqliteStats>, Error> {
        match &self.pool {
            Pool::Sqlite(pool) => sqlite_stats(pool).await.map(Some),
            Pool::Postgres(_) => Ok(None),
        }
    }

    /// Rewrites the SQLite file without its unused pages (`VACUUM`); writes wait until it
    /// ends. Does nothing on PostgreSQL.
    pub async fn compact(&self) -> Result<(), Error> {
        match &self.pool {
            Pool::Sqlite(pool) => sqlite_compact(pool).await,
            Pool::Postgres(_) => Ok(()),
        }
    }

    /// How long an NZB nothing references anymore is kept (default 30 days). `0` deletes
    /// it with its last reference.
    pub fn set_nzb_retention_days(&self, days: u32) {
        self.nzb_retention_ms
            .store(i64::from(days) * DAY_MS, Ordering::Relaxed);
    }

    /// Deletes NZBs unreferenced longer than the retention window, in bounded batches.
    /// Returns how many went.
    pub async fn delete_expired_nzbs(&self) -> Result<u64, Error> {
        const BATCH: u16 = 500;
        let cutoff = now_ms() - self.nzb_retention_ms.load(Ordering::Relaxed);
        let mut deleted = 0;
        loop {
            let n = on!(self, pool => sqlx::query(DELETE_EXPIRED_NZBS)
                .bind(cutoff)
                .bind(i64::from(BATCH))
                .execute(pool)
                .await?
                .rows_affected());
            deleted += n;
            if n < u64::from(BATCH) {
                return Ok(deleted);
            }
        }
    }

    /// Forgets finished jobs older than `before` (Unix milliseconds) like
    /// [`Db::delete_history`], in bounded batches; their downloads stay. Returns how many.
    pub async fn prune_history(&self, before: i64) -> Result<u64, Error> {
        const BATCH: u16 = 500;
        let mut pruned = 0;
        loop {
            let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(
                "SELECT id FROM history WHERE created_at < $1 ORDER BY created_at LIMIT $2",
            )
            .bind(before)
            .bind(i64::from(BATCH))
            .fetch_all(pool)
            .await?);
            let ids: Vec<JobId> = ids.into_iter().map(JobId).collect();
            pruned += self.delete_history(&ids).await?;
            if ids.len() < usize::from(BATCH) {
                return Ok(pruned);
            }
        }
    }

    /// Stored NZBs with this content hash, to reuse for an identical submission.
    pub async fn nzbs_with_content(&self, hash: &str) -> Result<Vec<BlobId>, Error> {
        let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT id FROM blobs WHERE content_hash = $1",
        )
        .bind(hash)
        .fetch_all(pool)
        .await?);
        Ok(ids.into_iter().map(BlobId).collect())
    }

    /// Changes from now on. A lagging receiver gets `Lagged` and should assume everything
    /// changed.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.changes.subscribe()
    }

    /// Announces a change that is not a write here, e.g. a job starting to import.
    pub fn notify(&self, change: Change) {
        // No receivers is fine.
        let _ = self.changes.send(change);
    }

    /// Listing changes from now on. A lagging receiver gets `Lagged` and should assume
    /// every listing changed.
    #[must_use]
    pub fn subscribe_listings(&self) -> broadcast::Receiver<ListingChange> {
        self.listings.subscribe()
    }

    /// Whether anyone receives [`Self::subscribe_listings`].
    #[must_use]
    pub fn listings_heard(&self) -> bool {
        self.listings.receiver_count() != 0
    }

    /// Announces a listing change; `make` runs only when someone listens.
    pub fn listing_changed(&self, make: impl FnOnce() -> ListingChange) {
        if self.listings_heard() {
            let _ = self.listings.send(make());
        }
    }

    /// Announces that `items` appeared, went or changed visibility.
    pub fn items_changed<'a, I>(&self, items: I)
    where
        I: IntoIterator<Item = &'a Item>,
        I::IntoIter: ExactSizeIterator,
    {
        let items = items.into_iter();
        if items.len() != 0 {
            self.listing_changed(|| {
                if items.len() > LISTING_ITEMS {
                    return ListingChange::Tree;
                }
                ListingChange::Items(
                    items
                        .map(|item| {
                            let file = (item.kind != ItemKind::Directory).then_some(item.id);
                            (item.path.clone(), file)
                        })
                        .collect(),
                )
            });
        }
    }

    pub async fn close(&self) {
        on!(self, pool => pool.close().await);
    }

    /// Starts a transaction that reads, then writes. A deferred SQLite one fails with
    /// `SQLITE_BUSY_SNAPSHOT` (517) when another writer commits between the two.
    const fn begin_write(&self) -> &'static str {
        match self.pool {
            Pool::Sqlite(_) => "BEGIN IMMEDIATE",
            Pool::Postgres(_) => "BEGIN",
        }
    }

    pub async fn item(&self, id: ItemId) -> Result<Option<Item>, Error> {
        let sql = select_items!("WHERE id = $1");
        let row: Option<ItemRow> =
            on!(self, pool => sqlx::query_as(sql).bind(id.0).fetch_optional(pool).await?);
        row.map(Item::try_from).transpose()
    }

    pub async fn item_by_path(&self, path: &str) -> Result<Option<Item>, Error> {
        let sql = select_items!("WHERE path = $1");
        let row: Option<ItemRow> =
            on!(self, pool => sqlx::query_as(sql).bind(path).fetch_optional(pool).await?);
        row.map(Item::try_from).transpose()
    }

    /// Children of `parent`, ordered by name.
    pub async fn children(&self, parent: ItemId) -> Result<Vec<Item>, Error> {
        let sql = select_items!("WHERE parent_id = $1 ORDER BY name");
        let rows: Vec<ItemRow> =
            on!(self, pool => sqlx::query_as(sql).bind(parent.0).fetch_all(pool).await?);
        rows.into_iter().map(Item::try_from).collect()
    }

    /// Whether `parent` has a child named `name`, compared case-insensitively with
    /// [`fold`] as Windows clients do.
    pub async fn has_child_named(&self, parent: ItemId, name: &str) -> Result<bool, Error> {
        let sql = "SELECT EXISTS (SELECT 1 FROM items WHERE parent_id = $1 AND name_folded = $2)";
        Ok(on!(self, pool => sqlx::query_scalar(sql)
            .bind(parent.0)
            .bind(fold(name))
            .fetch_one(pool)
            .await?))
    }

    /// Files (not directories) with ids in `start..end`, ordered by id.
    pub async fn files_in_id_range(
        &self,
        start: ItemId,
        end: Option<ItemId>,
    ) -> Result<Vec<Item>, Error> {
        let sql =
            select_items!("WHERE id >= $1 AND ($2 IS NULL OR id < $2) AND kind <> $3 ORDER BY id");
        let rows: Vec<ItemRow> = on!(self, pool => sqlx::query_as(sql)
            .bind(start.0)
            .bind(end.map(|e| e.0))
            .bind(ItemKind::Directory as i16)
            .fetch_all(pool)
            .await?);
        rows.into_iter().map(Item::try_from).collect()
    }

    /// Children of `parent` that are the directory of a completed download, by name.
    pub async fn completed_dirs(&self, parent: ItemId) -> Result<Vec<Item>, Error> {
        let sql = select_items!(
            "WHERE parent_id = $1 AND id IN (SELECT download_dir FROM history WHERE status = $2) ORDER BY name"
        );
        let rows: Vec<ItemRow> = on!(self, pool => sqlx::query_as(sql)
            .bind(parent.0)
            .bind(JobStatus::Completed as i16)
            .fetch_all(pool)
            .await?);
        rows.into_iter().map(Item::try_from).collect()
    }

    /// Whether `id` is the directory of a completed download.
    pub async fn is_completed_dir(&self, id: ItemId) -> Result<bool, Error> {
        let found: Option<i32> = on!(self, pool => sqlx::query_scalar(
            "SELECT 1 FROM history WHERE download_dir = $1 AND status = $2 LIMIT 1",
        )
        .bind(id.0)
        .bind(JobStatus::Completed as i16)
        .fetch_optional(pool)
        .await?);
        Ok(found.is_some())
    }

    /// Inserts `blobs` then `items` (parents before children) in one transaction.
    pub async fn insert(&self, items: &[Item], blobs: &[(BlobId, &[u8])]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            insert_rows!(tx, items, blobs);
            tx.commit().await?;
        });
        self.items_changed(items);
        Ok(())
    }

    /// Reads the root folder's row: the database answers and holds our schema.
    pub async fn ping(&self) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("SELECT 1 FROM items WHERE id = $1")
                .bind(ItemId::ROOT.0)
                .fetch_optional(pool)
                .await?;
        });
        Ok(())
    }

    /// Whether nothing was written yet besides the seeded folders: no items, jobs,
    /// settings or admin.
    pub async fn is_fresh(&self) -> Result<bool, Error> {
        let used: Option<i32> = on!(self, pool => sqlx::query_scalar(
            "SELECT 1 WHERE EXISTS (SELECT 1 FROM items WHERE id NOT IN ($1, $2)) \
             OR EXISTS (SELECT 1 FROM queue) OR EXISTS (SELECT 1 FROM history) \
             OR EXISTS (SELECT 1 FROM config) OR EXISTS (SELECT 1 FROM accounts)",
        )
        .bind(ItemId::ROOT.0)
        .bind(ItemId::CONTENT.0)
        .fetch_optional(pool)
        .await?);
        Ok(used.is_none())
    }

    pub async fn item_ids(&self) -> Result<Vec<ItemId>, Error> {
        let ids: Vec<Uuid> =
            on!(self, pool => sqlx::query_scalar("SELECT id FROM items").fetch_all(pool).await?);
        Ok(ids.into_iter().map(ItemId).collect())
    }

    pub async fn blob_ids(&self) -> Result<Vec<BlobId>, Error> {
        let ids: Vec<Uuid> =
            on!(self, pool => sqlx::query_scalar("SELECT id FROM blobs").fetch_all(pool).await?);
        Ok(ids.into_iter().map(BlobId).collect())
    }

    /// Writes `blobs`, then items carried over from another install with their health
    /// bookkeeping (parents before children), in one transaction.
    pub async fn import_items(
        &self,
        items: &[(Item, HealthStatus)],
        blobs: &[(BlobId, &[u8])],
    ) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            insert_rows!(tx, &[] as &[Item], blobs);
            for (item, h) in items {
                sqlx::query(
                    "INSERT INTO items (id, parent_id, name, path, kind, size, meta_blob, \
                     nzb_blob, created_at, release_date, health_state, last_health_check, \
                     next_health_check, encrypted, name_folded, path_folded) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                     $16)",
                )
                .bind(item.id.0)
                .bind(item.parent.map(|p| p.0))
                .bind(&item.name)
                .bind(&item.path)
                .bind(item.kind as i16)
                .bind(item.size.map(u64::cast_signed))
                .bind(item.meta_blob.map(|b| b.0))
                .bind(item.nzb_blob.map(|b| b.0))
                .bind(item.created_at)
                .bind(item.release_date)
                .bind(h.state as i16)
                .bind(h.last_check)
                .bind(h.next_check)
                .bind(i16::from(item.encrypted))
                .bind(fold(&item.name))
                .bind(fold(&item.path))
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        });
        self.items_changed(items.iter().map(|(item, _)| item));
        Ok(())
    }

    /// Records finished jobs carried over from another install, in one transaction.
    /// Unlike [`Db::add_history`], no Arr hears about them: they finished long ago.
    pub async fn import_history(&self, entries: &[HistoryEntry]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for h in entries {
                insert_history_row!(tx, h);
            }
            tx.commit().await?;
        });
        if !entries.is_empty() {
            self.listing_changed(|| ListingChange::Completed);
        }
        self.notify(Change::History);
        Ok(())
    }

    /// Stamps download directories carried over without a job, as `(path, job)`, with
    /// that job and their own name, in one transaction. Directories that already have a
    /// job, and jobs another directory has, are left alone. Returns how many changed.
    pub async fn stamp_jobs(&self, dirs: &[(String, JobId)]) -> Result<u64, Error> {
        let sql = "UPDATE items SET job_id = $2, job_name = name WHERE path = $1 \
                   AND job_id IS NULL AND NOT EXISTS (SELECT 1 FROM items WHERE job_id = $2)";
        let mut stamped = 0;
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for (path, job) in dirs {
                let done = sqlx::query(sql).bind(path).bind(job.0).execute(&mut *tx).await?;
                stamped += done.rows_affected();
            }
            tx.commit().await?;
        });
        Ok(stamped)
    }

    /// Records files written outside the tree for an Arr to import; an existing path is
    /// left alone.
    pub async fn record_handoffs(&self, files: &[Handoff]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for f in files {
                insert_handoff!(tx, f, "DO NOTHING");
            }
            tx.commit().await?;
        });
        Ok(())
    }

    /// Sets the job of recorded handoffs that have none, where the recorded path and item
    /// both match and the job's history row exists. A handoff without a job is skipped.
    /// Returns how many rows changed.
    pub async fn fill_handoff_jobs(&self, files: &[Handoff]) -> Result<u64, Error> {
        let sql = "UPDATE handoff_files SET job_id = $3 \
                   WHERE path = $1 AND item_id = $2 AND job_id IS NULL \
                   AND EXISTS (SELECT 1 FROM history WHERE id = $3)";
        let mut filled = 0;
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for f in files {
                let Some(job) = f.job else { continue };
                let done = sqlx::query(sql)
                    .bind(&f.path)
                    .bind(f.item.0)
                    .bind(job.0)
                    .execute(&mut *tx)
                    .await?;
                filled += done.rows_affected();
            }
            tx.commit().await?;
        });
        Ok(filled)
    }

    /// The item a handoff file at `path` points at.
    pub async fn handoff_item(&self, path: &str) -> Result<Option<ItemId>, Error> {
        let id: Option<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT item_id FROM handoff_files WHERE path = $1",
        )
        .bind(path)
        .fetch_optional(pool)
        .await?);
        Ok(id.map(ItemId))
    }

    /// Handoff files whose item, or whose job's history row, is gone.
    pub async fn stale_handoffs(&self) -> Result<Vec<Handoff>, Error> {
        let rows: Vec<HandoffRow> = on!(self, pool => sqlx::query_as(
            "SELECT path, item_id, job_id, size FROM handoff_files f \
             WHERE NOT EXISTS (SELECT 1 FROM items WHERE id = f.item_id) \
             OR (job_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM history WHERE id = f.job_id))",
        )
        .fetch_all(pool)
        .await?);
        Ok(rows.into_iter().map(Handoff::from).collect())
    }

    pub async fn forget_handoffs(&self, paths: &[String]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for path in paths {
                sqlx::query("DELETE FROM handoff_files WHERE path = $1")
                    .bind(path)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    /// Queues the job with its NZB blob. A stored blob with the job's `nzb_blob` id is
    /// reused (and kept from expiring), so pass an existing id only for identical content.
    pub async fn enqueue(&self, job: &QueueEntry, nzb: &[u8]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            let reused = sqlx::query("UPDATE blobs SET unreferenced_at = NULL WHERE id = $1")
                .bind(job.nzb_blob.0)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if reused == 0 {
                sqlx::query("INSERT INTO blobs (id, data, content_hash) VALUES ($1, $2, $3)")
                    .bind(job.nzb_blob.0)
                    .bind(nzb)
                    .bind(&job.content_hash)
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query(
                "INSERT INTO queue (id, created_at, sort_order, file_name, job_name, category, \
                 priority, post_processing, nzb_blob, nzb_size, total_bytes, paused, retry_at, \
                 attempts, stuck_count, last_error, content_hash) \
                 VALUES ($1, $2, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
            )
            .bind(job.id.0)
            .bind(job.created_at)
            .bind(&job.file_name)
            .bind(&job.job_name)
            .bind(&job.category)
            .bind(job.priority)
            .bind(job.post_processing)
            .bind(job.nzb_blob.0)
            .bind(job.nzb_size.cast_signed())
            .bind(job.total_bytes.cast_signed())
            .bind(job.paused)
            .bind(job.retry_at)
            .bind(i32::try_from(job.attempts).unwrap_or(i32::MAX))
            .bind(i32::try_from(job.stuck_count).unwrap_or(i32::MAX))
            .bind(&job.last_error)
            .bind(&job.content_hash)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        self.listing_changed(|| ListingChange::Nzbs);
        self.notify(Change::Queue);
        Ok(())
    }

    /// The oldest queued job with this content hash.
    pub async fn job_with_content(&self, hash: &str) -> Result<Option<JobId>, Error> {
        let id: Option<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT id FROM queue WHERE content_hash = $1 ORDER BY sort_order, id LIMIT 1",
        )
        .bind(hash)
        .fetch_optional(pool)
        .await?);
        Ok(id.map(JobId))
    }

    /// Queued jobs without a content hash, with their NZB blob.
    pub async fn unhashed_jobs(&self) -> Result<Vec<(JobId, BlobId)>, Error> {
        let rows: Vec<(Uuid, Uuid)> = on!(self, pool => sqlx::query_as(
            "SELECT id, nzb_blob FROM queue WHERE content_hash IS NULL",
        )
        .fetch_all(pool)
        .await?);
        Ok(rows
            .into_iter()
            .map(|(id, blob)| (JobId(id), BlobId(blob)))
            .collect())
    }

    pub async fn set_content_hash(&self, id: JobId, hash: &str) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("UPDATE queue SET content_hash = $2 WHERE id = $1")
                .bind(id.0)
                .bind(hash)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Up to `limit` jobs neither paused nor waiting to retry at `now` (Unix milliseconds),
    /// in processing order.
    pub async fn next_jobs(&self, now: i64, limit: usize) -> Result<Vec<QueueEntry>, Error> {
        let sql = select_queue!(
            "WHERE NOT paused AND (retry_at IS NULL OR retry_at <= $1) \
             ORDER BY priority DESC, sort_order, id LIMIT $2"
        );
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows: Vec<QueueRow> = on!(self, pool => sqlx::query_as(sql)
            .bind(now)
            .bind(limit)
            .fetch_all(pool)
            .await?);
        Ok(rows.into_iter().map(QueueEntry::from).collect())
    }

    /// Queued jobs in processing order.
    pub async fn queue(&self) -> Result<Vec<QueueEntry>, Error> {
        let sql = select_queue!("ORDER BY priority DESC, sort_order");
        let rows: Vec<QueueRow> = on!(self, pool => sqlx::query_as(sql).fetch_all(pool).await?);
        Ok(rows.into_iter().map(QueueEntry::from).collect())
    }

    /// Drops a queued job and its NZB; `false` when it was not queued.
    pub async fn remove_job(&self, id: JobId) -> Result<bool, Error> {
        let removed = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let blob: Option<Uuid> = sqlx::query_scalar("DELETE FROM queue WHERE id = $1 RETURNING nzb_blob")
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(blob) = blob {
                release_nzb!(self, tx, blob);
            }
            tx.commit().await?;
            blob.is_some()
        });
        if removed {
            self.listing_changed(|| ListingChange::Nzbs);
            self.notify(Change::Queue);
        }
        Ok(removed)
    }

    /// Counts a failed attempt and holds the job until `at` (Unix milliseconds).
    pub async fn retry_job(&self, id: JobId, at: i64, error: &str) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query(
                "UPDATE queue SET retry_at = $2, last_error = $3, \
                 attempts = CASE WHEN attempts < 2147483647 THEN attempts + 1 ELSE attempts END \
                 WHERE id = $1",
            )
            .bind(id.0)
            .bind(at)
            .bind(error)
            .execute(pool)
            .await?;
        });
        self.notify(Change::Queue);
        Ok(())
    }

    /// Counts a stalled attempt and moves the job behind every other job of its priority.
    pub async fn requeue_stuck(&self, id: JobId, error: &str) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query(
                "UPDATE queue SET last_error = $2, retry_at = NULL, \
                 stuck_count = CASE WHEN stuck_count < 2147483647 THEN stuck_count + 1 ELSE stuck_count END, \
                 sort_order = (SELECT MAX(q.sort_order) + 1 FROM queue q) \
                 WHERE id = $1",
            )
            .bind(id.0)
            .bind(error)
            .execute(pool)
            .await?;
        });
        self.notify(Change::Queue);
        Ok(())
    }

    /// Holds or releases queued jobs; returns how many exist.
    pub async fn pause_jobs(&self, ids: &[JobId], paused: bool) -> Result<u64, Error> {
        let changed = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let mut changed = 0;
            for id in ids {
                changed += sqlx::query("UPDATE queue SET paused = $2 WHERE id = $1")
                    .bind(id.0)
                    .bind(paused)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            }
            tx.commit().await?;
            changed
        });
        self.notify(Change::Queue);
        Ok(changed)
    }

    /// Moves a queued job to history, inserting its output, the first health `checks` of
    /// its files and the files it was handed off with in the same transaction. `false`,
    /// writing nothing, when the job is no longer queued (it was removed meanwhile).
    pub async fn finish_job(
        &self,
        history: &HistoryEntry,
        items: &[Item],
        blobs: &[(BlobId, &[u8])],
        checks: &[(ItemId, FirstCheck)],
        handoffs: &[Handoff],
    ) -> Result<bool, Error> {
        let _announcing = self.announcing.read().await;
        let finished = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let queued: Option<Uuid> = sqlx::query_scalar("DELETE FROM queue WHERE id = $1 RETURNING nzb_blob")
                .bind(history.id.0)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(blob) = queued {
                insert_history!(tx, history, items, blobs);
                for (id, check) in checks {
                    let at = check.status.last_check.unwrap_or(history.created_at);
                    sqlx::query(
                        "UPDATE items SET health_state = $2, last_health_check = $3, \
                         next_health_check = $4 WHERE id = $1",
                    )
                    .bind(id.0)
                    .bind(check.status.state as i16)
                    .bind(at)
                    .bind(check.status.next_check)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "INSERT INTO health_checks (id, created_at, item_id, path, path_folded, \
                         result, repair, message) SELECT $1, $2, id, path, path_folded, $3, $4, \
                         $5 FROM items WHERE id = $6",
                    )
                    .bind(Uuid::now_v7())
                    .bind(at)
                    .bind(check.result as i16)
                    .bind(Repair::None as i16)
                    .bind(check.message.as_deref())
                    .bind(id.0)
                    .execute(&mut *tx)
                    .await?;
                    // A passing import check is conclusive: kept for the Arr's import
                    // webhook, which links this file to the one it replaced later.
                    if matches!(check.status.state, HealthState::Healthy | HealthState::Degraded) {
                        sqlx::query(
                            "INSERT INTO replacement_results (item_id, result, checked_at) \
                             VALUES ($1, $2, $3) ON CONFLICT (item_id) DO NOTHING",
                        )
                        .bind(id.0)
                        .bind(check.result as i16)
                        .bind(at)
                        .execute(&mut *tx)
                        .await?;
                    }
                    if check.defect.is_some() || check.analyze {
                        let defect = check.defect.as_ref();
                        sqlx::query(
                            "INSERT INTO media_probes (item_id, requested_at, defect_offset, \
                             defect_size, defect_seen_at, defect_source, structural_hold) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7)",
                        )
                        .bind(id.0)
                        .bind(check.analyze.then_some(at))
                        .bind(defect.map(|d| d.offset.cast_signed()))
                        .bind(defect.map(|d| d.size.cast_signed()))
                        .bind(defect.map(|d| d.seen_at))
                        .bind(defect.map(|d| d.source))
                        .bind(i16::from(defect.is_some()))
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                // A path left by an earlier job holds this job's file now.
                for f in handoffs {
                    insert_handoff!(tx, f, "DO UPDATE SET item_id = excluded.item_id, \
                        job_id = excluded.job_id, size = excluded.size");
                }
                // Usually history keeps it; a no-op then.
                release_nzb!(self, tx, blob);
                tx.commit().await?;
            }
            queued.is_some()
        });
        if finished {
            self.listing_changed(|| ListingChange::Nzbs);
            self.history_listed(history, items);
            self.notify(Change::Queue);
            self.notify(Change::History);
            if !checks.is_empty() {
                self.notify(Change::Health);
            }
        }
        Ok(finished)
    }

    /// Records a finished job that was never queued here (imported or seeded), with its
    /// output.
    pub async fn add_history(
        &self,
        history: &HistoryEntry,
        items: &[Item],
        blobs: &[(BlobId, &[u8])],
    ) -> Result<(), Error> {
        let _announcing = self.announcing.read().await;
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            insert_history!(tx, history, items, blobs);
            tx.commit().await?;
        });
        self.history_listed(history, items);
        self.notify(Change::History);
        Ok(())
    }

    /// Announces the output of a job that went to history; a download directory that
    /// already existed now shows in `/completed-symlinks`.
    fn history_listed(&self, history: &HistoryEntry, items: &[Item]) {
        if items.is_empty() {
            if history.download_dir.is_some() {
                self.listing_changed(|| ListingChange::Completed);
            }
        } else {
            self.items_changed(items);
        }
    }

    pub async fn history_entry(&self, id: JobId) -> Result<Option<HistoryEntry>, Error> {
        let row: Option<HistoryRow> = on!(self, pool => sqlx::query_as(
            "SELECT id, created_at, file_name, job_name, category, status, total_bytes, \
             download_seconds, fail_message, download_dir, nzb_blob, storage FROM history \
             WHERE id = $1",
        )
        .bind(id.0)
        .fetch_optional(pool)
        .await?);
        row.map(HistoryEntry::try_from).transpose()
    }

    /// Every finished job, newest first, with the path of its download directory while it
    /// exists.
    pub async fn history(&self) -> Result<Vec<(HistoryEntry, Option<String>)>, Error> {
        Ok(self.history_page(&HistoryQuery::default()).await?.0)
    }

    /// One page of finished jobs matching `q`, newest first, with the path of each
    /// download directory while it exists, and how many match in total.
    pub async fn history_page(
        &self,
        q: &HistoryQuery<'_>,
    ) -> Result<(Vec<(HistoryEntry, Option<String>)>, u64), Error> {
        macro_rules! select {
            ($extra:literal) => {
                concat!(
                    "SELECT h.id, h.created_at, h.file_name, h.job_name, h.category, h.status, \
                     h.total_bytes, h.download_seconds, h.fail_message, h.download_dir, \
                     h.nzb_blob, h.storage, i.path AS dir_path ",
                    history_filter!($extra)
                )
            };
        }
        let search = q.search.map(|s| format!("%{}%", like_escape(&fold(s))));
        let status = q.status.map(|s| s as i16);
        let limit = q.limit.unwrap_or(usize::MAX);
        let (rows, total) = if let Some(ids) = q.ids {
            // ponytail: one lookup per id; clients ask for the few jobs they track.
            let mut rows: Vec<HistoryListRow> = Vec::with_capacity(ids.len());
            on!(self, pool => for id in ids {
                rows.extend(
                    sqlx::query_as(select!(" AND h.id = $5"))
                        .bind(q.category)
                        .bind(search.as_deref())
                        .bind(status)
                        .bind(q.failed_since)
                        .bind(id.0)
                        .fetch_optional(pool)
                        .await?,
                );
            });
            rows.sort_by(|a, b| {
                (b.entry.created_at, a.entry.id).cmp(&(a.entry.created_at, b.entry.id))
            });
            let total = rows.len() as u64;
            let rows = rows.into_iter().skip(q.offset).take(limit).collect();
            (rows, total)
        } else {
            let page = select!(" ORDER BY h.created_at DESC, h.id LIMIT $5 OFFSET $6");
            let count = concat!("SELECT COUNT(*) ", history_filter!(""));
            let (rows, total): (Vec<HistoryListRow>, i64) = on!(self, pool => {
                let rows = sqlx::query_as(page)
                    .bind(q.category)
                    .bind(search.as_deref())
                    .bind(status)
                    .bind(q.failed_since)
                    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
                    .bind(i64::try_from(q.offset).unwrap_or(i64::MAX))
                    .fetch_all(pool)
                    .await?;
                let total = sqlx::query_scalar(count)
                    .bind(q.category)
                    .bind(search.as_deref())
                    .bind(status)
                    .bind(q.failed_since)
                    .fetch_one(pool)
                    .await?;
                (rows, total)
            });
            (rows, total.cast_unsigned())
        };
        let rows = rows
            .into_iter()
            .map(|r| Ok((HistoryEntry::try_from(r.entry)?, r.dir_path)))
            .collect::<Result<_, Error>>()?;
        Ok((rows, total))
    }

    /// Ids of every finished job, or only of those that failed.
    pub async fn history_ids(&self, failed_only: bool) -> Result<Vec<JobId>, Error> {
        let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT id FROM history WHERE status = 2 OR NOT $1",
        )
        .bind(failed_only)
        .fetch_all(pool)
        .await?);
        Ok(ids.into_iter().map(JobId).collect())
    }

    /// Forgets finished jobs; their downloads stay. Returns how many were removed.
    pub async fn delete_history(&self, ids: &[JobId]) -> Result<u64, Error> {
        let removed = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let mut removed = 0;
            for id in ids {
                let blob: Option<Option<Uuid>> =
                    sqlx::query_scalar("DELETE FROM history WHERE id = $1 RETURNING nzb_blob")
                        .bind(id.0)
                        .fetch_optional(&mut *tx)
                        .await?;
                if let Some(blob) = blob {
                    removed += 1;
                    if let Some(blob) = blob {
                        release_nzb!(self, tx, blob);
                    }
                }
            }
            tx.commit().await?;
            removed
        });
        if removed > 0 {
            self.listing_changed(|| ListingChange::Completed);
            self.notify(Change::History);
        }
        Ok(removed)
    }

    /// Deletes `id`, its subtree, the job folders this leaves empty, and the blobs nothing
    /// references anymore.
    pub async fn delete_item(&self, id: ItemId) -> Result<(), Error> {
        let removed = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let removed = delete_subtree!(self, tx, id.0);
            tx.commit().await?;
            removed
        });
        if removed > 0 {
            self.listing_changed(|| ListingChange::Tree);
        }
        // A job whose download directory is gone reports as failed.
        self.notify(Change::History);
        Ok(())
    }

    /// Files under `/content` created before `before` that no download in history holds,
    /// in path order: what the unlinked-file cleanup may remove.
    pub async fn files_outside_history(&self, before: i64) -> Result<Vec<Item>, Error> {
        const SQL: &str = concat!(
            select_items!(
                "WHERE kind <> 1 AND path LIKE '/content/%' AND created_at < $1 AND id NOT IN "
            ),
            in_history!(),
            " ORDER BY path"
        );
        let rows: Vec<ItemRow> =
            on!(self, pool => sqlx::query_as(SQL).bind(before).fetch_all(pool).await?);
        rows.into_iter().map(Item::try_from).collect()
    }

    /// When the unlinked-file cleanup first and last saw each file unlinked.
    pub async fn unlinked_records(&self) -> Result<Vec<UnlinkedRecord>, Error> {
        const SQL: &str = "SELECT item_id, first_seen_at, last_seen_at FROM unlinked_files";
        let rows: Vec<(Uuid, i64, i64)> =
            on!(self, pool => sqlx::query_as(SQL).fetch_all(pool).await?);
        Ok(rows
            .into_iter()
            .map(|(id, first_seen_at, last_seen_at)| UnlinkedRecord {
                id: ItemId(id),
                first_seen_at,
                last_seen_at,
            })
            .collect())
    }

    /// Records that a cleanup run at `at` saw `seen` unlinked, and forgets the record of
    /// every file not in `unlinked` (linked again, or back in history). A record last
    /// seen before `stale_before` starts over at `at`; one of a file in `unlinked` but not
    /// in `seen` is forgotten, so that file starts over when a run next sees it. One
    /// transaction.
    pub async fn note_unlinked(
        &self,
        unlinked: &[ItemId],
        seen: &[ItemId],
        at: i64,
        stale_before: i64,
    ) -> Result<(), Error> {
        let unlinked: std::collections::HashSet<Uuid> = unlinked.iter().map(|id| id.0).collect();
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let recorded: Vec<Uuid> = sqlx::query_scalar("SELECT item_id FROM unlinked_files")
                .fetch_all(&mut *tx)
                .await?;
            for id in recorded.into_iter().filter(|id| !unlinked.contains(id)) {
                sqlx::query("DELETE FROM unlinked_files WHERE item_id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            let seen_ids: std::collections::HashSet<Uuid> = seen.iter().map(|id| id.0).collect();
            for id in unlinked.iter().filter(|id| !seen_ids.contains(id)) {
                sqlx::query("DELETE FROM unlinked_files WHERE item_id = $1 AND last_seen_at < $2")
                    .bind(id)
                    .bind(stale_before)
                    .execute(&mut *tx)
                    .await?;
            }
            for id in seen {
                sqlx::query(NOTE_UNLINKED)
                    .bind(id.0)
                    .bind(at)
                    .bind(stale_before)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    /// Deletes file `id` like [`Db::delete_item`] if it still is one of
    /// [`Db::files_outside_history`] for `before`, and the cleanup run at `before` saw it
    /// unlinked after first seeing it at `seen_by` or earlier, checked in the same
    /// transaction. Returns whether it went.
    pub async fn delete_unlinked(
        &self,
        id: ItemId,
        before: i64,
        seen_by: i64,
    ) -> Result<bool, Error> {
        // History keeps a file through its download folder, any folder above it. A history
        // insert's foreign-key check share-locks that folder's row; SQLite has one writer.
        // The lock skips busy rows instead of waiting: other deletes lock a file before its
        // folder (removing the job folder it empties) or a folder before its files (the
        // cascade), so waiting in either order can deadlock. A file whose file or folder row
        // is busy stays, and its sighting stays for the next run.
        const ISOLATION: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
        const LOCK: &str = "WITH RECURSIVE up (id, parent_id) AS ( \
                SELECT id, parent_id FROM items WHERE id = $1 \
                UNION ALL SELECT p.id, p.parent_id FROM items p JOIN up ON p.id = up.parent_id), \
            locked AS (SELECT id FROM items WHERE id IN (SELECT id FROM up) \
                FOR UPDATE SKIP LOCKED) \
            SELECT (SELECT count(*) FROM locked) = (SELECT count(*) FROM up)";
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let deleted = on!(self, pool => {
            let still: Option<i32> = sqlx::query_scalar(STILL_OUTSIDE_HISTORY)
                .bind(id.0)
                .bind(before)
                .fetch_optional(pool)
                .await?;
            if still.is_none() {
                return Ok(false);
            }
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(ISOLATION).execute(&mut *tx).await?;
                let all: bool = sqlx::query_scalar(LOCK).bind(id.0).fetch_one(&mut *tx).await?;
                if !all {
                    return Ok(false);
                }
            }
            let still: Option<i32> = sqlx::query_scalar(STILL_OUTSIDE_HISTORY)
                .bind(id.0)
                .bind(before)
                .fetch_optional(&mut *tx)
                .await?;
            let seen: Option<i32> = sqlx::query_scalar(SEEN_UNLINKED)
                .bind(id.0)
                .bind(seen_by)
                .bind(before)
                .fetch_optional(&mut *tx)
                .await?;
            let removed = if still.is_some() && seen.is_some() {
                let removed = delete_subtree!(self, tx, id.0);
                tx.commit().await?;
                removed
            } else {
                0
            };
            removed > 0
        });
        if deleted {
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
        }
        Ok(deleted)
    }

    /// Deletes folder `id` like [`Db::delete_item`] if no file is below it, checked in the
    /// same transaction. Returns whether it went.
    pub async fn delete_without_files(&self, id: ItemId) -> Result<bool, Error> {
        let deleted = on!(self, pool => {
            let holds: Option<i32> = sqlx::query_scalar(HOLDS_FILES)
                .bind(id.0)
                .fetch_optional(pool)
                .await?;
            if holds.is_some() {
                return Ok(false);
            }
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let holds: Option<i32> = sqlx::query_scalar(HOLDS_FILES)
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            let removed = if holds.is_none() {
                let removed = delete_subtree!(self, tx, id.0);
                tx.commit().await?;
                removed
            } else {
                0
            };
            if removed > 0 {
                self.listing_changed(|| ListingChange::Tree);
            }
            holds.is_none()
        });
        if deleted {
            self.notify(Change::History);
        }
        Ok(deleted)
    }

    /// Deletes `id` like [`Db::delete_item`] if its subtree still holds exactly `files`
    /// files, checked in the same transaction. Returns whether it went.
    pub async fn delete_item_holding(&self, id: ItemId, files: u64) -> Result<bool, Error> {
        // A child insert's foreign-key check share-locks its parent row, so locking every
        // folder in the subtree holds new files out; SQLite has one writer. READ COMMITTED
        // lets the count below see files committed while the lock waited.
        const ISOLATION: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
        const LOCK: &str = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
            SELECT id FROM items WHERE id IN (SELECT id FROM sub) FOR UPDATE";
        const COUNT: &str = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
            SELECT CAST(COUNT(*) AS BIGINT) FROM items \
            WHERE id IN (SELECT id FROM sub) AND kind <> $2";
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let deleted = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(ISOLATION).execute(&mut *tx).await?;
                sqlx::query(LOCK).bind(id.0).execute(&mut *tx).await?;
            }
            let held: i64 = sqlx::query_scalar(COUNT)
                .bind(id.0)
                .bind(ItemKind::Directory as i16)
                .fetch_one(&mut *tx)
                .await?;
            let matches = held.cast_unsigned() == files;
            if matches {
                delete_subtree!(self, tx, id.0);
                tx.commit().await?;
            }
            matches
        });
        if deleted {
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
        }
        Ok(deleted)
    }

    /// Deletes `id` like [`Db::delete_item`] if it exists and no Arr owns it, checked in the
    /// same transaction. Returns whether it went.
    pub async fn delete_unowned(&self, id: ItemId) -> Result<bool, Error> {
        // An owner insert's foreign-key check share-locks the item row; SQLite has one writer.
        // READ COMMITTED lets the check below see an owner committed while the lock waited.
        const ISOLATION: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
        const LOCK: &str = "SELECT 1 FROM items WHERE id = $1 FOR UPDATE";
        const UNOWNED: &str = "SELECT 1 FROM items WHERE id = $1 \
                               AND NOT EXISTS (SELECT 1 FROM arr_owners WHERE item_id = $1)";
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let deleted = on!(self, pool => {
            let unowned: Option<i32> = sqlx::query_scalar(UNOWNED)
                .bind(id.0)
                .fetch_optional(pool)
                .await?;
            if unowned.is_none() {
                return Ok(false);
            }
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(ISOLATION).execute(&mut *tx).await?;
                sqlx::query(LOCK).bind(id.0).execute(&mut *tx).await?;
            }
            let unowned: Option<i32> = sqlx::query_scalar(UNOWNED)
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            if unowned.is_some() {
                delete_subtree!(self, tx, id.0);
                tx.commit().await?;
            }
            unowned.is_some()
        });
        if deleted {
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
        }
        Ok(deleted)
    }

    /// Deletes one batch of the empty folders below `/content/<category>` created before
    /// `before` that no download in history holds, and the folders that leaves empty up to
    /// their job folder. Returns how many folders went; 0 once none is left.
    pub async fn delete_empty_dirs(&self, before: i64) -> Result<u64, Error> {
        let removed = on!(self, pool => {
            let any: Vec<Uuid> = sqlx::query_scalar(EMPTY_DIRS_OUTSIDE_HISTORY)
                .bind(before)
                .fetch_all(pool)
                .await?;
            if any.is_empty() {
                return Ok(0);
            }
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let dirs: Vec<Uuid> = sqlx::query_scalar(EMPTY_DIRS_OUTSIDE_HISTORY)
                .bind(before)
                .fetch_all(&mut *tx)
                .await?;
            let mut removed = 0;
            for &dir in &dirs {
                removed += delete_subtree!(self, tx, dir);
            }
            tx.commit().await?;
            removed
        });
        if removed > 0 {
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
        }
        Ok(removed)
    }

    /// Records a qualifying external read of file `id` at `at_ms`, at most once a day:
    /// a stamp less than a day older than `at_ms`, or newer, stays. Returns the stamp the
    /// file has now, or `None` when it is gone or a folder.
    pub async fn note_external_read(&self, id: ItemId, at_ms: i64) -> Result<Option<i64>, Error> {
        // Only a row that changes is updated, so an unchanged one fires no transfer trigger.
        const NOTE: &str = "UPDATE items SET last_read_at = $2 \
            WHERE id = $1 AND kind <> 1 AND (last_read_at IS NULL OR last_read_at <= $3) \
            RETURNING last_read_at";
        const CURRENT: &str = "SELECT last_read_at FROM items WHERE id = $1 AND kind <> 1";
        on!(self, pool => {
            let noted: Option<Option<i64>> = sqlx::query_scalar(NOTE)
                .bind(id.0)
                .bind(at_ms)
                .bind(at_ms.saturating_sub(DAY_MS))
                .fetch_optional(pool)
                .await?;
            if let Some(stamp) = noted {
                return Ok(stamp);
            }
            // The outer option is whether the file exists; the inner one is SQL NULL.
            let current: Option<Option<i64>> = sqlx::query_scalar(CURRENT)
                .bind(id.0)
                .fetch_optional(pool)
                .await?;
            Ok(current.flatten())
        })
    }

    /// Published downloads that finished at `cutoff` or earlier, oldest first; see
    /// [`UnreadRoot`]. Their files, owners and reads are checked one download at a time
    /// with [`Db::unread_members`].
    pub async fn unread_roots(&self, cutoff: i64) -> Result<Vec<UnreadRoot>, Error> {
        const SQL: &str = unread_roots!("");
        let rows: Vec<UnreadRootRow> = on!(self, pool => sqlx::query_as(SQL)
            .bind(ItemId::CONTENT.0)
            .bind(cutoff)
            .fetch_all(pool)
            .await?);
        Ok(rows.into_iter().map(unread_root).collect())
    }

    /// Every item of `root`'s tree, the folder included, in id order.
    pub async fn unread_members(&self, root: &UnreadRoot) -> Result<Vec<UnreadMember>, Error> {
        let rows: Vec<UnreadMemberRow> = on!(self, pool => sqlx::query_as(UNREAD_MEMBERS)
            .bind(root.dir.0)
            .bind(root.job.0)
            .fetch_all(pool)
            .await?);
        Ok(rows.into_iter().map(unread_member).collect())
    }

    /// Deletes download `root` with its completed history row and every item below it, if,
    /// checked in the same transaction, it is still `root` for `cutoff`, its tree is
    /// exactly `expected` (ids and paths), no member has an owner or another job's history,
    /// and no file was read after `cutoff` less a day. Returns whether it went.
    pub async fn delete_unread_download(
        &self,
        root: &UnreadRoot,
        expected: &[UnreadMember],
        cutoff: i64,
    ) -> Result<bool, Error> {
        // As in `delete_unlinked`: locking every row of the tree holds out new children,
        // owners and history rows that would reference it, and busy rows skip the download
        // instead of waiting. SQLite has one writer.
        const ISOLATION: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
        const LOCK: &str = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id), \
            locked AS (SELECT id FROM items WHERE id IN (SELECT id FROM sub) \
                FOR UPDATE SKIP LOCKED) \
            SELECT (SELECT count(*) FROM locked) = (SELECT count(*) FROM sub)";
        const ROOT: &str = unread_roots!("AND d.id = $3");
        const DELETE_HISTORY: &str = "DELETE FROM history \
            WHERE id = $1 AND download_dir = $2 AND status = 1 RETURNING nzb_blob";
        let read_by = cutoff.saturating_sub(DAY_MS);
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let deleted = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(ISOLATION).execute(&mut *tx).await?;
                let all: bool = sqlx::query_scalar(LOCK)
                    .bind(root.dir.0)
                    .fetch_one(&mut *tx)
                    .await?;
                if !all {
                    return Ok(false);
                }
            }
            let now: Option<UnreadRootRow> = sqlx::query_as(ROOT)
                .bind(ItemId::CONTENT.0)
                .bind(cutoff)
                .bind(root.dir.0)
                .fetch_optional(&mut *tx)
                .await?;
            if now.map(unread_root).as_ref() != Some(root) {
                return Ok(false);
            }
            let members: Vec<UnreadMemberRow> = sqlx::query_as(UNREAD_MEMBERS)
                .bind(root.dir.0)
                .bind(root.job.0)
                .fetch_all(&mut *tx)
                .await?;
            let members: Vec<UnreadMember> = members.into_iter().map(unread_member).collect();
            let same = members.len() == expected.len()
                && members
                    .iter()
                    .zip(expected)
                    .all(|(m, e)| m.id == e.id && m.path == e.path);
            let free = members.iter().all(|m| {
                !m.owned && !m.other_history && m.read_ms.is_none_or(|ms| ms <= read_by)
            });
            if !same || !free || members.iter().all(|m| m.is_dir) {
                return Ok(false);
            }
            // Pruned history leaves no row, which is normal.
            let blob: Option<Option<Uuid>> = sqlx::query_scalar(DELETE_HISTORY)
                .bind(root.job.0)
                .bind(root.dir.0)
                .fetch_optional(&mut *tx)
                .await?;
            if delete_subtree!(self, tx, root.dir.0) == 0 {
                return Ok(false);
            }
            if let Some(Some(blob)) = blob {
                release_nzb!(self, tx, blob);
            }
            tx.commit().await?;
            true
        });
        if deleted {
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
        }
        Ok(deleted)
    }

    pub async fn blob(&self, id: BlobId) -> Result<Option<Vec<u8>>, Error> {
        Ok(
            on!(self, pool => sqlx::query_scalar("SELECT data FROM blobs WHERE id = $1")
            .bind(id.0)
            .fetch_optional(pool)
            .await?),
        )
    }

    /// A blob's bytes with the generation every write of them advances.
    pub async fn blob_with_generation(&self, id: BlobId) -> Result<Option<(i64, Vec<u8>)>, Error> {
        Ok(
            on!(self, pool => sqlx::query_as("SELECT generation, data FROM blobs WHERE id = $1")
            .bind(id.0)
            .fetch_optional(pool)
            .await?),
        )
    }

    /// The metadata blob `item` links to now, with its generation.
    pub async fn item_meta_generation(&self, item: ItemId) -> Result<Option<(BlobId, i64)>, Error> {
        let row: Option<(Uuid, i64)> = on!(self, pool => sqlx::query_as(
            "SELECT b.id, b.generation FROM items i JOIN blobs b ON b.id = i.meta_blob WHERE i.id = $1")
            .bind(item.0)
            .fetch_optional(pool)
            .await?);
        Ok(row.map(|(id, generation)| (BlobId(id), generation)))
    }

    /// Replaces a blob's bytes, e.g. after health checks record missing segments.
    pub async fn update_blob(&self, id: BlobId, data: &[u8]) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("UPDATE blobs SET data = $2, generation = generation + 1 WHERE id = $1")
                .bind(id.0)
                .bind(data)
                .execute(pool)
                .await?;
        });
        self.blob_epoch.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Replaces a blob's bytes only while it is still at `generation`, so a write
    /// computed from older bytes never replaces a newer one. `false` when it changed.
    pub async fn update_blob_if(
        &self,
        id: BlobId,
        generation: i64,
        data: &[u8],
    ) -> Result<bool, Error> {
        let updated = on!(self, pool => sqlx::query(
            "UPDATE blobs SET data = $2, generation = generation + 1 WHERE id = $1 AND generation = $3")
            .bind(id.0)
            .bind(data)
            .bind(generation)
            .execute(pool)
            .await?
            .rows_affected());
        if updated == 0 {
            return Ok(false);
        }
        self.blob_epoch.fetch_add(1, Ordering::Release);
        Ok(true)
    }

    /// Changes after blob updates or repair publication in this process. Cached metadata
    /// and health observations must be refreshed when their epoch changes.
    pub fn blob_epoch(&self) -> u64 {
        self.blob_epoch.load(Ordering::Acquire)
    }

    /// Changes after repair patches are published or evicted in this process.
    pub fn repair_epoch(&self) -> u64 {
        self.repair_epoch.load(Ordering::Acquire)
    }

    /// Keep an observed repair catalog stable, or decline while a writer is pending.
    pub fn repair_observation(&self, epoch: u64) -> Option<tokio::sync::RwLockReadGuard<'_, ()>> {
        let stable = self.repair_commits.try_read().ok()?;
        (epoch == self.repair_epoch()).then_some(stable)
    }

    /// Every stored config entry as `(key, value)`.
    pub async fn config(&self) -> Result<Vec<(String, String)>, Error> {
        Ok(
            on!(self, pool => sqlx::query_as("SELECT key, value FROM config ORDER BY key")
            .fetch_all(pool)
            .await?),
        )
    }

    /// Upserts `set` and deletes `remove` in one transaction.
    pub async fn write_config(&self, set: &[(&str, &str)], remove: &[&str]) -> Result<(), Error> {
        self.config_write(set, remove, false).await
    }

    /// [`write_config`](Self::write_config), durable once it returns. Other SQLite
    /// commits use `synchronous=NORMAL`, which a power loss can roll back; this one
    /// syncs the WAL. PostgreSQL commits it with `synchronous_commit` on.
    pub async fn write_config_durable(
        &self,
        set: &[(&str, &str)],
        remove: &[&str],
    ) -> Result<(), Error> {
        self.config_write(set, remove, true).await
    }

    async fn config_write(
        &self,
        set: &[(&str, &str)],
        remove: &[&str],
        durable: bool,
    ) -> Result<(), Error> {
        let postgres = matches!(self.pool, Pool::Postgres(_));
        on!(self, pool => {
            // Never return a connection with a changed durability setting to the pool,
            // including when this future is cancelled before COMMIT.
            let mut conn = pool.acquire().await?;
            if durable && !postgres {
                conn.close_on_drop();
                sqlx::query("PRAGMA synchronous = FULL").execute(&mut *conn).await?;
            }
            let mut tx = sqlx::Connection::begin(&mut *conn).await?;
            if durable && postgres {
                sqlx::query("SET LOCAL synchronous_commit = on").execute(&mut *tx).await?;
            }
            for (key, value) in set {
                sqlx::query(
                    "INSERT INTO config (key, value) VALUES ($1, $2) \
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                )
                .bind(*key)
                .bind(*value)
                .execute(&mut *tx)
                .await?;
            }
            for key in remove {
                sqlx::query("DELETE FROM config WHERE key = $1").bind(*key).execute(&mut *tx).await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    /// The admin login as `(username, password_hash)`.
    pub async fn admin(&self) -> Result<Option<(String, String)>, Error> {
        let sql = "SELECT username, password_hash FROM accounts WHERE kind = $1";
        Ok(on!(self, pool => sqlx::query_as(sql).bind(ADMIN).fetch_optional(pool).await?))
    }

    /// Creates the admin login unless one exists; `false` if one did.
    pub async fn create_admin(&self, username: &str, password_hash: &str) -> Result<bool, Error> {
        let sql = "INSERT INTO accounts (kind, username, password_hash) VALUES ($1, $2, $3) \
                   ON CONFLICT DO NOTHING";
        let done = on!(self, pool => sqlx::query(sql)
            .bind(ADMIN)
            .bind(username)
            .bind(password_hash)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(done == 1)
    }

    pub async fn set_admin(&self, username: &str, password_hash: &str) -> Result<(), Error> {
        let sql = "UPDATE accounts SET username = $2, password_hash = $3 WHERE kind = $1";
        on!(self, pool => sqlx::query(sql)
            .bind(ADMIN)
            .bind(username)
            .bind(password_hash)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(())
    }

    /// Up to `limit` items with health work due at `now`, most urgent first: playback
    /// reports; due confirming re-checks of `suspect` files, repairs and hidden
    /// follow-ups; never checked; user rechecks; then by schedule (newest release on
    /// ties). Without `routine` only rechecks, confirming re-checks of `suspect` files
    /// and pending repairs are returned.
    pub async fn due_health_work(
        &self,
        now: i64,
        routine: bool,
        limit: i64,
    ) -> Result<Vec<(Item, HealthStatus)>, Error> {
        self.health_work(now, now, routine, limit).await
    }

    /// Up to `limit` items with health work at any time, in the order
    /// [`Self::due_health_work`] takes them at `now`, then later work by due time.
    pub async fn health_schedule(
        &self,
        now: i64,
        routine: bool,
        limit: i64,
    ) -> Result<Vec<(Item, HealthStatus)>, Error> {
        self.health_work(i64::MAX, now, routine, limit).await
    }

    // ponytail: never-checked rows are not in the `next_health_check` index; a scan is
    // fine at library scale and polls are rare.
    async fn health_work(
        &self,
        until: i64,
        now: i64,
        routine: bool,
        limit: i64,
    ) -> Result<Vec<(Item, HealthStatus)>, Error> {
        // 3 = suspect, 4 = repairing, 5 = hidden, 7 = ignored. A suspect file's
        // confirming re-check is repair work, so it runs with routine checks off.
        let sql = select_health!(
            "WHERE kind <> $1 AND meta_blob IS NOT NULL AND ( \
                (recheck_requested > 0 AND health_state NOT IN (4, 5)) \
                OR (COALESCE(next_health_check, 0) <= $2 \
                    AND (recheck_requested = -1 OR health_state IN (3, 4, 5) OR ($3 AND health_state <> 7)))) \
             ORDER BY CASE WHEN COALESCE(next_health_check, 0) > $5 \
                    AND (recheck_requested <= 0 OR health_state IN (4, 5)) THEN 5 \
                WHEN recheck_requested = 2 THEN 0 \
                WHEN health_state IN (4, 5) \
                    OR (health_state = 3 AND COALESCE(next_health_check, 0) <= $5) THEN 1 \
                WHEN health_state = 0 THEN 2 WHEN recheck_requested = 1 THEN 3 ELSE 4 END, \
                COALESCE(next_health_check, 0), COALESCE(release_date, created_at) DESC \
             LIMIT $4"
        );
        let rows: Vec<HealthWorkRow> = on!(self, pool => sqlx::query_as(sql)
            .bind(ItemKind::Directory as i16)
            .bind(until)
            .bind(routine)
            .bind(limit)
            .bind(now)
            .fetch_all(pool)
            .await?);
        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// `id` with its health bookkeeping.
    pub async fn health(&self, id: ItemId) -> Result<Option<(Item, HealthStatus)>, Error> {
        let sql = select_health!("WHERE id = $1");
        let row: Option<HealthWorkRow> =
            on!(self, pool => sqlx::query_as(sql).bind(id.0).fetch_optional(pool).await?);
        row.map(TryInto::try_into).transpose()
    }

    /// Stores or clears the blocklist marker of `id` while the file is `repairing`. `false`
    /// when it is not: a reset or the end of the repair has cleared the marker, and this
    /// write must not bring it back.
    pub async fn set_blocklisted(
        &self,
        id: ItemId,
        marker: Option<Blocklisted>,
    ) -> Result<bool, Error> {
        let sql = "UPDATE items SET blocklist_arr = $2, blocklist_since = $3 \
                   WHERE id = $1 AND health_state = $4";
        let stored = on!(self, pool => sqlx::query(sql)
            .bind(id.0)
            .bind(marker.map(|b| b.arr))
            .bind(marker.map(|b| b.since))
            .bind(HealthState::Repairing as i16)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(stored > 0)
    }

    /// Stores `status`, only while no repair request arrived since it was read (the stored
    /// [`HealthStatus::repair_request`] is still the one it carries). `false` when one
    /// did: nothing is written, so the request keeps its state and its due time, and the
    /// requested repair runs next.
    ///
    /// The recheck request is cleared only while it is still `handled`, so one that
    /// arrived meanwhile survives. The blocklist marker is not taken from `status`, which
    /// may be older than a reset: a `repairing` file keeps its stored marker, and every
    /// other state clears it.
    pub async fn set_health(
        &self,
        id: ItemId,
        status: &HealthStatus,
        handled: Recheck,
    ) -> Result<bool, Error> {
        self.set_health_recheck(id, status, handled, Recheck::None)
            .await
    }

    /// [`Self::set_health`] that leaves `pending` as the recheck request once `handled`
    /// is cleared.
    pub async fn set_health_recheck(
        &self,
        id: ItemId,
        status: &HealthStatus,
        handled: Recheck,
        pending: Recheck,
    ) -> Result<bool, Error> {
        self.finish_health(id, status, handled, pending, Finish::default())
            .await
    }

    /// Stores a health step's result as [`Self::set_health_recheck`] does, with what
    /// `finish` names: all of it, or nothing when a repair request arrived since the step
    /// read `status` (`false`).
    ///
    /// With [`Finish::ends_repair`], the file's unused grant is retired, so no later
    /// automatic repair uses it, and its unfinished attempts and pending fallbacks are
    /// closed, so none is continued without room; the media they charged stays counted in
    /// the window. A [`Finish::verdict`] is kept as the file's first conclusive result if
    /// none is kept yet, and reported to the files this one replaced as
    /// [`Self::report_replacement`] does. With [`Finish::replaced`], that attempt is
    /// finished. Everything commits together, so a failed write leaves the file as it was.
    pub async fn finish_health(
        &self,
        id: ItemId,
        status: &HealthStatus,
        handled: Recheck,
        pending: Recheck,
        finish: Finish<'_>,
    ) -> Result<bool, Error> {
        const STORED: &str = "SELECT path, health_state, repair_request FROM items WHERE id = $1";
        const STORED_LOCKED: &str =
            "SELECT path, health_state, repair_request FROM items WHERE id = $1 FOR UPDATE";
        let sql = "UPDATE items SET health_state = $2, last_health_check = $3, \
                   next_health_check = $4, repair_attempts = $5, hidden_until = $6, \
                   recheck_requested = CASE WHEN recheck_requested = $7 THEN $9 \
                   ELSE recheck_requested END, suspect_since = $8, \
                   blocklist_arr = CASE WHEN $10 THEN blocklist_arr END, \
                   blocklist_since = CASE WHEN $10 THEN blocklist_since END WHERE id = $1";
        let grants = "DELETE FROM replacement_attempts \
                      WHERE item_id = $1 AND instance_id IS NULL AND requested_at IS NULL";
        let attempts = "UPDATE replacement_attempts SET requested_at = $2 \
                        WHERE item_id = $1 AND instance_id IS NOT NULL AND requested_at IS NULL";
        let fallbacks = "UPDATE replacement_attempts SET fallback_pending = NULL \
                         WHERE item_id = $1 AND fallback_pending IS NOT NULL";
        let superseded = "UPDATE replacement_attempts \
                          SET requested_at = COALESCE(eligible_from, created_at), grab_wait = NULL \
                          WHERE item_id = $1 AND instance_id IS NOT NULL AND requested_at IS NULL";
        let suspect_since = status
            .suspect_since
            .filter(|_| status.state == HealthState::Suspect);
        let stored = if matches!(self.pool, Pool::Postgres(_)) {
            STORED_LOCKED
        } else {
            STORED
        };
        let Finish {
            check,
            ends_repair,
            verdict,
            replaced,
            structural,
        } = finish;
        // Grants and attempts change under this lock; see `replacements`. A verdict is
        // reported to the attempts linked to this file, so no link commits beside it: a
        // link the report did not see yet would read no kept result either, and neither
        // side would report.
        let _serial = if ends_repair || replaced.is_some() || verdict.is_some() {
            Some(self.replacements.lock().await)
        } else {
            None
        };
        let now = now_ms();
        let before: Option<(String, i16)> = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let before: Option<(String, i16, i64)> = sqlx::query_as(stored)
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            if before
                .as_ref()
                .is_some_and(|(_, _, request)| *request != status.repair_request)
            {
                tx.rollback().await?;
                return Ok(false);
            }
            sqlx::query(sql)
                .bind(id.0)
                .bind(status.state as i16)
                .bind(status.last_check)
                .bind(status.next_check)
                .bind(status.repair_attempts)
                .bind(status.hidden_until)
                .bind(handled as i16)
                .bind(suspect_since)
                .bind(pending as i16)
                .bind(status.state == HealthState::Repairing)
                .execute(&mut *tx)
                .await?;
            if let Some((attempt, now)) = replaced {
                // Its search reached the Arr, so a fallback it started is no longer pending.
                sqlx::query(
                    "UPDATE replacement_attempts SET requested_at = $2, fallback_pending = NULL \
                     WHERE id = $1",
                )
                    .bind(attempt)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(superseded).bind(id.0).execute(&mut *tx).await?;
            }
            if ends_repair {
                sqlx::query(grants).bind(id.0).execute(&mut *tx).await?;
                sqlx::query(attempts)
                    .bind(id.0)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(fallbacks).bind(id.0).execute(&mut *tx).await?;
            }
            if let Some(check) = check {
                bind_health_check!(sqlx::query(INSERT_HEALTH_CHECK), check)
                    .execute(&mut *tx)
                    .await?;
            }
            // The file exists, and the read above keeps it so until the commit.
            if let Some(structural) = structural
                && before.is_some()
            {
                bind_structural!(sqlx::query(SET_STRUCTURAL), id, structural)
                    .execute(&mut *tx)
                    .await?;
            }
            if let Some(verdict) = verdict
                && let Some((path, _, _)) = &before
            {
                sqlx::query(replacements::KEEP_RESULT)
                    .bind(id.0)
                    .bind(verdict.result as i16)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                // Reported with the state it decides, so a restart cannot lose the outcome
                // once the file moved on (a damaged successor is replaced in turn).
                let message = |result| (verdict.message)(path, result);
                replacements::report_in!(tx, id.0, verdict.result, message, now);
            }
            tx.commit().await?;
            before.map(|(path, state, _)| (path, state))
        });
        // Listings filter hidden files, so a change of visibility changes them.
        if let Some((path, state)) = before
            && (state == HealthState::Hidden as i16) != (status.state == HealthState::Hidden)
        {
            self.listing_changed(|| ListingChange::Items(vec![(path, Some(id))].into()));
        }
        self.notify(Change::Health);
        Ok(true)
    }

    /// Moves `id`'s next health work to `next_check` and drops its recheck request,
    /// leaving its state alone, unless the user asked for a repair since the step read
    /// `repair_request` ([`HealthStatus::repair_request`]): that repair stays due.
    pub async fn postpone_health(
        &self,
        id: ItemId,
        next_check: i64,
        repair_request: i64,
    ) -> Result<(), Error> {
        let sql = "UPDATE items SET next_health_check = $2, recheck_requested = 0 \
                   WHERE id = $1 AND repair_request = $3";
        on!(self, pool => sqlx::query(sql)
            .bind(id.0)
            .bind(next_check)
            .bind(repair_request)
            .execute(pool)
            .await?
            .rows_affected());
        self.notify(Change::Health);
        Ok(())
    }

    /// Asks for a check of `id` ahead of its schedule; a more urgent pending reason wins.
    pub async fn request_recheck(&self, id: ItemId, reason: Recheck) -> Result<(), Error> {
        let sql = "UPDATE items SET recheck_requested = $2 \
                   WHERE id = $1 AND recheck_requested < $2";
        on!(self, pool => sqlx::query(sql)
            .bind(id.0)
            .bind(reason as i16)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(())
    }

    /// Files per health state.
    pub async fn health_summary(&self) -> Result<Vec<(HealthState, u64)>, Error> {
        let rows: Vec<(i16, i64)> = on!(self, pool => sqlx::query_as(HEALTH_SUMMARY)
            .bind(ItemKind::Directory as i16)
            .fetch_all(pool)
            .await?);
        rows.into_iter()
            .map(|(s, n)| Ok((HealthState::try_from(s)?, n.cast_unsigned())))
            .collect()
    }

    /// Remembers, at `now`, a release we asked an Arr to replace until `expires_at`, by
    /// name and article ids. A name is remembered once while it is rejected: rejecting it
    /// again adds the ids to what is remembered and only moves its expiry later, so a
    /// repair step that runs twice (its state write was refused, or its file was repaired
    /// again) leaves one release. A rejection that expired is not used again: its ids
    /// stay expired, and the name is remembered anew with the ids given now.
    pub async fn reject_release(
        &self,
        name: &str,
        message_ids: &[&str],
        now: i64,
        expires_at: i64,
    ) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let remembered: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM rejected_releases WHERE name = $1 AND expires_at > $2 \
                 ORDER BY id DESC LIMIT 1",
            )
            .bind(name)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            let id = if let Some(id) = remembered {
                sqlx::query(
                    "UPDATE rejected_releases SET expires_at = $2 \
                     WHERE id = $1 AND expires_at < $2",
                )
                .bind(id)
                .bind(expires_at)
                .execute(&mut *tx)
                .await?;
                id
            } else {
                let id = Uuid::now_v7();
                sqlx::query(
                    "INSERT INTO rejected_releases (id, name, expires_at) VALUES ($1, $2, $3)",
                )
                .bind(id)
                .bind(name)
                .bind(expires_at)
                .execute(&mut *tx)
                .await?;
                id
            };
            for message_id in message_ids {
                sqlx::query(
                    "INSERT INTO rejected_articles (message_id, release_id) VALUES ($1, $2) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(*message_id)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    /// Whether a release named `name` or carrying any of `message_ids` was rejected and
    /// has not expired at `now`.
    pub async fn is_rejected(
        &self,
        name: &str,
        message_ids: &[&str],
        now: i64,
    ) -> Result<bool, Error> {
        let by_name: Option<i32> = on!(self, pool => sqlx::query_scalar(
            "SELECT 1 FROM rejected_releases WHERE name = $1 AND expires_at > $2 LIMIT 1",
        )
        .bind(name)
        .bind(now)
        .fetch_optional(pool)
        .await?);
        if by_name.is_some() {
            return Ok(true);
        }
        for message_id in message_ids {
            let hit: Option<i32> = on!(self, pool => sqlx::query_scalar(
                "SELECT 1 FROM rejected_articles a JOIN rejected_releases r ON r.id = a.release_id \
                 WHERE a.message_id = $1 AND r.expires_at > $2 LIMIT 1",
            )
            .bind(*message_id)
            .bind(now)
            .fetch_optional(pool)
            .await?);
            if hit.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Rejected releases not expired at `now`, newest first.
    pub async fn rejected_releases(&self, now: i64) -> Result<Vec<RejectedRelease>, Error> {
        let rows: Vec<(Uuid, String, i64)> = on!(self, pool => sqlx::query_as(
            "SELECT id, name, expires_at FROM rejected_releases WHERE expires_at > $1 \
             ORDER BY id DESC",
        )
        .bind(now)
        .fetch_all(pool)
        .await?);
        Ok(rows
            .into_iter()
            .map(|(id, name, expires_at)| RejectedRelease {
                name,
                // The id is a v7 UUID, stamped when the release was rejected.
                rejected_at: id.get_timestamp().map_or(0, |t| {
                    let (secs, nanos) = t.to_unix();
                    i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000)
                        + i64::from(nanos / 1_000_000)
                }),
                expires_at,
            })
            .collect())
    }

    /// Forgets rejected releases expired at `now`.
    pub async fn prune_rejected_releases(&self, now: i64) -> Result<(), Error> {
        on!(self, pool => sqlx::query("DELETE FROM rejected_releases WHERE expires_at <= $1")
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(())
    }

    pub async fn record_health_check(&self, check: &HealthCheck) -> Result<(), Error> {
        on!(self, pool => bind_health_check!(sqlx::query(INSERT_HEALTH_CHECK), check)
            .execute(pool)
            .await?
            .rows_affected());
        self.notify(Change::Health);
        Ok(())
    }

    /// The newest `limit` health check results matching `filter`, newest first, each with
    /// whether its item is still in the library.
    pub async fn health_checks(
        &self,
        filter: HealthFilter<'_>,
        limit: i64,
    ) -> Result<Vec<(HealthCheck, bool)>, Error> {
        type Row = (i64, Uuid, String, i16, i16, Option<String>, bool);
        let sql = "SELECT c.created_at, c.item_id, c.path, c.result, c.repair, c.message, \
                   i.id IS NOT NULL FROM health_checks c LEFT JOIN items i ON i.id = c.item_id \
                   WHERE ($1 IS NULL OR c.path_folded LIKE $1 ESCAPE '\\') \
                   AND ($2 IS NULL OR c.result = $2) \
                   ORDER BY c.created_at DESC, c.id DESC LIMIT $3";
        let search = filter
            .search
            .map(|s| format!("%{}%", like_escape(&fold(s))));
        let result = filter.result.map(|r| r as i16);
        let rows: Vec<Row> = on!(self, pool => sqlx::query_as(sql)
            .bind(search.as_deref())
            .bind(result)
            .bind(limit)
            .fetch_all(pool)
            .await?);
        rows.into_iter()
            .map(
                |(created_at, item, path, result, repair, message, exists)| {
                    let check = HealthCheck {
                        created_at,
                        item_id: ItemId(item),
                        path,
                        result: health_result(result)?,
                        repair: repair_action(repair)?,
                        message,
                    };
                    Ok((check, exists))
                },
            )
            .collect()
    }

    /// Forgets health check results older than `before`.
    pub async fn prune_health_checks(&self, before: i64) -> Result<(), Error> {
        on!(self, pool => sqlx::query("DELETE FROM health_checks WHERE created_at < $1")
            .bind(before)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(())
    }

    /// The job, as `(id, name)`, that created the download directory at `dir_path`; it
    /// outlives the job's history row.
    pub async fn job_at(&self, dir_path: &str) -> Result<Option<(JobId, String)>, Error> {
        let sql = "SELECT job_id, job_name FROM items \
                   WHERE path = $1 AND job_id IS NOT NULL AND job_name IS NOT NULL";
        let row: Option<(Uuid, String)> =
            on!(self, pool => sqlx::query_as(sql).bind(dir_path).fetch_optional(pool).await?);
        Ok(row.map(|(id, name)| (JobId(id), name)))
    }

    /// Lowercased categories with finished jobs their Arrs have not been told about, with
    /// the generation to pass to [`Self::refreshed`].
    pub async fn pending_refreshes(&self) -> Result<Vec<(String, i64)>, Error> {
        let sql = "SELECT category, generation FROM arr_refresh ORDER BY category";
        Ok(on!(self, pool => sqlx::query_as(sql).fetch_all(pool).await?))
    }

    /// [`Self::pending_refreshes`], read when every job they cover has sent its listing
    /// changes to [`Self::subscribe_listings`].
    pub async fn announced_refreshes(&self) -> Result<Vec<(String, i64)>, Error> {
        let _settled = self.announcing.write().await;
        self.pending_refreshes().await
    }

    /// Marks `category` told, unless a job finished in it since `generation` was read.
    pub async fn refreshed(&self, category: &str, generation: i64) -> Result<(), Error> {
        let sql = "DELETE FROM arr_refresh WHERE category = $1 AND generation = $2";
        on!(self, pool => {
            sqlx::query(sql).bind(category).bind(generation).execute(pool).await?;
        });
        Ok(())
    }

    /// Reserves one search on Arr `instance` for every `kind` media id in `ids` at `now`:
    /// all of them, or none when any already had [`SEARCH_LIMIT`] searches within
    /// [`SEARCH_WINDOW_MS`]. A reservation is never given back.
    pub async fn reserve_searches(
        &self,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        now: i64,
    ) -> Result<bool, Error> {
        let ids: std::collections::BTreeSet<i64> = ids.iter().copied().collect();
        let _serial = self.searches.lock().await;
        let reserved = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let reserved = reserve_in!(tx, instance, kind, &ids, now);
            tx.commit().await?;
            reserved
        });
        Ok(reserved)
    }

    /// The path of the download directory job `job` created, while it exists.
    pub async fn job_dir(&self, job: JobId) -> Result<Option<String>, Error> {
        let sql = "SELECT path FROM items WHERE job_id = $1";
        Ok(on!(self, pool => sqlx::query_scalar(sql).bind(job.0).fetch_optional(pool).await?))
    }

    /// Records that Arr `instance` imported `item` as its library file `file_id` at `path`.
    pub async fn record_owner(
        &self,
        instance: Uuid,
        item: ItemId,
        file_id: Option<i64>,
        path: &str,
        job: Option<JobId>,
    ) -> Result<(), Error> {
        let sql = "INSERT INTO arr_owners (instance_id, item_id, file_id, path, job_id) \
                   VALUES ($1, $2, $3, $4, $5) ON CONFLICT (instance_id, item_id) DO UPDATE \
                   SET file_id = excluded.file_id, path = excluded.path, job_id = excluded.job_id";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(item.0)
                .bind(file_id)
                .bind(path)
                .bind(job.map(|j| j.0))
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Forgets the files of Arr `instance` matching `which`; returns their items no Arr
    /// owns anymore.
    pub async fn forget_owners(
        &self,
        instance: Uuid,
        which: &OwnedFile,
    ) -> Result<Vec<ItemId>, Error> {
        let sql = by_file!(
            which,
            "DELETE FROM arr_owners WHERE instance_id = $1 AND ",
            " RETURNING item_id"
        );
        let unowned = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let query = sqlx::query_scalar(sql).bind(instance);
            let items: Vec<Uuid> = match which {
                OwnedFile::Id(id) => query.bind(*id),
                OwnedFile::Path(p) => query.bind(p.as_str()),
                OwnedFile::Under(p) => query.bind(under(p)),
            }
            .fetch_all(&mut *tx)
            .await?;
            let mut unowned = Vec::new();
            for item in items {
                let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM arr_owners WHERE item_id = $1")
                    .bind(item)
                    .fetch_one(&mut *tx)
                    .await?;
                if left == 0 {
                    unowned.push(ItemId(item));
                }
            }
            tx.commit().await?;
            unowned
        });
        Ok(unowned)
    }

    /// Moves the files of Arr `instance` matching `which` to `path`.
    pub async fn rename_owner(
        &self,
        instance: Uuid,
        which: &OwnedFile,
        path: &str,
    ) -> Result<(), Error> {
        let sql = by_file!(
            which,
            "UPDATE arr_owners SET path = $3 WHERE instance_id = $1 AND ",
            ""
        );
        on!(self, pool => {
            let query = sqlx::query(sql).bind(instance);
            match which {
                OwnedFile::Id(id) => query.bind(*id),
                OwnedFile::Path(p) => query.bind(p.as_str()),
                OwnedFile::Under(p) => query.bind(under(p)),
            }
            .bind(path)
            .execute(pool)
            .await?;
        });
        Ok(())
    }

    /// The Arr instances that own `item`.
    pub async fn owner_instances(&self, item: ItemId) -> Result<Vec<Uuid>, Error> {
        let sql = "SELECT instance_id FROM arr_owners WHERE item_id = $1";
        Ok(on!(self, pool => sqlx::query_scalar(sql).bind(item.0).fetch_all(pool).await?))
    }

    /// The download each Arr instance recorded for `item`, where it sent one.
    pub async fn owner_jobs(&self, item: ItemId) -> Result<Vec<(Uuid, JobId)>, Error> {
        let sql = "SELECT instance_id, job_id FROM arr_owners \
                   WHERE item_id = $1 AND job_id IS NOT NULL";
        let rows: Vec<(Uuid, Uuid)> =
            on!(self, pool => sqlx::query_as(sql).bind(item.0).fetch_all(pool).await?);
        Ok(rows.into_iter().map(|(i, j)| (i, JobId(j))).collect())
    }

    /// The id of Arr `instance`'s file that is `item`, where it sent one.
    pub async fn owner_file(&self, instance: Uuid, item: ItemId) -> Result<Option<i64>, Error> {
        let sql = "SELECT file_id FROM arr_owners WHERE instance_id = $1 AND item_id = $2";
        let id: Option<Option<i64>> = on!(self, pool => sqlx::query_scalar(sql)
            .bind(instance)
            .bind(item.0)
            .fetch_optional(pool)
            .await?);
        Ok(id.flatten())
    }

    /// Every file Arr `instance` owns.
    pub async fn owners(&self, instance: Uuid) -> Result<Vec<ArrOwner>, Error> {
        let sql = "SELECT item_id, file_id, path FROM arr_owners WHERE instance_id = $1";
        let rows: Vec<(Uuid, Option<i64>, String)> =
            on!(self, pool => sqlx::query_as(sql).bind(instance).fetch_all(pool).await?);
        Ok(rows
            .into_iter()
            .map(|(item, file_id, path)| ArrOwner {
                item: ItemId(item),
                file_id,
                path,
            })
            .collect())
    }

    /// Forgets exactly `owner` of Arr `instance`, unless it changed since it was read.
    /// Returns its item when no Arr owns it anymore.
    pub async fn forget_owner(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
    ) -> Result<Option<ItemId>, Error> {
        let sql = "DELETE FROM arr_owners WHERE instance_id = $1 AND item_id = $2 \
                   AND file_id IS NOT DISTINCT FROM $3 AND path = $4";
        let unowned = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let gone = sqlx::query(sql)
                .bind(instance)
                .bind(owner.item.0)
                .bind(owner.file_id)
                .bind(&owner.path)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM arr_owners WHERE item_id = $1")
                .bind(owner.item.0)
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            gone > 0 && left == 0
        });
        Ok(unowned.then_some(owner.item))
    }

    /// Gives `owner` of Arr `instance` library file id `file_id`, unless it changed since
    /// it was read.
    pub async fn refile_owner(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
        file_id: i64,
    ) -> Result<(), Error> {
        let sql = "UPDATE arr_owners SET file_id = $5 WHERE instance_id = $1 AND item_id = $2 \
                   AND file_id IS NOT DISTINCT FROM $3 AND path = $4";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(owner.item.0)
                .bind(owner.file_id)
                .bind(&owner.path)
                .bind(file_id)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Every Arr file that is `item`, with its instance.
    pub async fn item_owners(&self, item: ItemId) -> Result<Vec<(Uuid, ArrOwner)>, Error> {
        let sql = "SELECT instance_id, file_id, path FROM arr_owners WHERE item_id = $1";
        let rows: Vec<(Uuid, Option<i64>, String)> =
            on!(self, pool => sqlx::query_as(sql).bind(item.0).fetch_all(pool).await?);
        Ok(rows
            .into_iter()
            .map(|(instance, file_id, path)| {
                (
                    instance,
                    ArrOwner {
                        item,
                        file_id,
                        path,
                    },
                )
            })
            .collect())
    }

    /// Moves Arr `instance`'s file that is `item` from `from` to `to`, waiting for a new
    /// file id when `pending`. Does nothing when it is no longer at `from`.
    pub async fn move_owner(
        &self,
        instance: Uuid,
        item: ItemId,
        from: &str,
        to: &str,
        pending: bool,
    ) -> Result<(), Error> {
        let sql = "UPDATE arr_owners SET path = $4, remap_pending = $5 \
                   WHERE instance_id = $1 AND item_id = $2 AND path = $3";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(item.0)
                .bind(from)
                .bind(to)
                .bind(pending)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Gives Arr `instance`'s file that is `item` the id its rescan gave it.
    pub async fn settle_owner(
        &self,
        instance: Uuid,
        item: ItemId,
        file_id: i64,
    ) -> Result<(), Error> {
        let sql = "UPDATE arr_owners SET file_id = $3, remap_pending = FALSE \
                   WHERE instance_id = $1 AND item_id = $2";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(item.0)
                .bind(file_id)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// How many Arr files wait for a new file id, of `instance` or of any.
    pub async fn remap_pending(&self, instance: Option<Uuid>) -> Result<u64, Error> {
        let sql = "SELECT COUNT(*) FROM arr_owners WHERE remap_pending \
                   AND ($1 IS NULL OR instance_id = $1)";
        let n: i64 =
            on!(self, pool => sqlx::query_scalar(sql).bind(instance).fetch_one(pool).await?);
        Ok(n.cast_unsigned())
    }

    /// Whether an Arr file that is `item` waits for a new file id.
    pub async fn item_remap_pending(&self, item: ItemId) -> Result<bool, Error> {
        let sql = "SELECT 1 FROM arr_owners WHERE item_id = $1 AND remap_pending LIMIT 1";
        let found: Option<i32> =
            on!(self, pool => sqlx::query_scalar(sql).bind(item.0).fetch_optional(pool).await?);
        Ok(found.is_some())
    }

    /// Records or updates a library conversion journal row.
    pub async fn put_conversion(&self, c: &Conversion) -> Result<(), Error> {
        let sql = "INSERT INTO library_files (source, target, item_id, state, from_link, \
                   to_link, original, written, owners, reason, updated_at) \
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
                   ON CONFLICT (source) DO UPDATE SET target = excluded.target, \
                   item_id = excluded.item_id, state = excluded.state, \
                   from_link = excluded.from_link, to_link = excluded.to_link, \
                   original = excluded.original, written = excluded.written, \
                   owners = excluded.owners, reason = excluded.reason, \
                   updated_at = excluded.updated_at";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(&c.source)
                .bind(&c.target)
                .bind(c.item.0)
                .bind(c.state)
                .bind(c.from_link)
                .bind(c.to_link)
                .bind(&c.original)
                .bind(&c.written)
                .bind(&c.owners)
                .bind(&c.reason)
                .bind(now_ms())
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Every library conversion journal row, oldest change first.
    pub async fn conversions(&self) -> Result<Vec<Conversion>, Error> {
        let sql = "SELECT source, target, item_id, state, from_link, to_link, original, \
                   written, owners, reason FROM library_files ORDER BY updated_at, source";
        let rows: Vec<ConversionRow> =
            on!(self, pool => sqlx::query_as(sql).fetch_all(pool).await?);
        Ok(rows.into_iter().map(Conversion::from).collect())
    }

    pub async fn forget_conversion(&self, source: &str) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("DELETE FROM library_files WHERE source = $1")
                .bind(source)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Forgets the journal rows in `state`.
    pub async fn forget_conversions(&self, state: i16) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("DELETE FROM library_files WHERE state = $1")
                .bind(state)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Stores a webhook delivery from Arr `instance` until it is applied.
    pub async fn push_arr_event(&self, instance: Uuid, body: &[u8]) -> Result<(), Error> {
        let sql = "INSERT INTO arr_events (id, instance_id, body) VALUES ($1, $2, $3)";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(Uuid::now_v7())
                .bind(instance)
                .bind(body)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// The oldest stored delivery as `(id, instance, body)`.
    pub async fn next_arr_event(&self) -> Result<Option<(Uuid, Uuid, Vec<u8>)>, Error> {
        let sql = "SELECT id, instance_id, body FROM arr_events ORDER BY id LIMIT 1";
        Ok(on!(self, pool => sqlx::query_as(sql).fetch_optional(pool).await?))
    }

    pub async fn drop_arr_event(&self, id: Uuid) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("DELETE FROM arr_events WHERE id = $1")
                .bind(id)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// One page of items under `/content` matching `q`, directories first, and how many
    /// match in total.
    pub async fn files(&self, q: &FileQuery<'_>) -> Result<(Vec<FileRow>, u64), Error> {
        // The page is chosen first, so only its rows look up their latest check.
        macro_rules! sql {
            ($order:literal) => {
                concat!(
                    "SELECT i.*, h.created_at AS h_created_at, h.result AS h_result, \
                     h.repair AS h_repair, h.message AS h_message FROM (\
                     SELECT i.id, i.parent_id, i.name, i.path, i.kind, i.size, i.meta_blob, \
                     i.nzb_blob, i.created_at, i.release_date, i.health_state, i.encrypted, \
                     i.last_health_check, i.next_health_check, i.name_folded ",
                    file_filter!(),
                    " ORDER BY CASE WHEN i.kind = 1 THEN 0 ELSE 1 END, ",
                    $order,
                    " LIMIT $14 OFFSET $15) i LEFT JOIN health_checks h ON h.id = ",
                    latest_check!("i.id"),
                    " ORDER BY CASE WHEN i.kind = 1 THEN 0 ELSE 1 END, ",
                    $order
                )
            };
        }
        let sql = match (q.sort, q.descending) {
            (FileSort::Name, false) => sql!("i.name_folded, i.id"),
            (FileSort::Name, true) => sql!("i.name_folded DESC, i.id DESC"),
            (FileSort::Size, false) => sql!("COALESCE(i.size, 0), i.id"),
            (FileSort::Size, true) => sql!("COALESCE(i.size, 0) DESC, i.id DESC"),
            (FileSort::Added, false) => sql!("i.created_at, i.id"),
            (FileSort::Added, true) => sql!("i.created_at DESC, i.id DESC"),
        };
        let search = q.search.map(|s| format!("%{}%", like_escape(&fold(s))));
        let category = q.category.map(|c| format!("/content/{}/%", like_escape(c)));
        let count_sql = concat!("SELECT COUNT(*) ", file_filter!());
        let (rows, total): (Vec<FileRowRaw>, i64) = on!(self, pool => {
            let rows = bind_file_filter!(sqlx::query_as(sql), q, search, category)
                .bind(q.limit)
                .bind(q.offset)
                .fetch_all(pool)
                .await?;
            let total = bind_file_filter!(sqlx::query_scalar(count_sql), q, search, category)
                .fetch_one(pool)
                .await?;
            (rows, total)
        });
        let rows = rows
            .into_iter()
            .map(FileRow::try_from)
            .collect::<Result<_, _>>()?;
        Ok((rows, total.cast_unsigned()))
    }

    /// The newest `limit` health checks of `item`, newest first.
    pub async fn item_checks(&self, item: ItemId, limit: i64) -> Result<Vec<HealthCheck>, Error> {
        type Row = (i64, String, i16, i16, Option<String>);
        let sql = "SELECT created_at, path, result, repair, message FROM health_checks \
                   WHERE item_id = $1 ORDER BY created_at DESC, id DESC LIMIT $2";
        let rows: Vec<Row> =
            on!(self, pool => sqlx::query_as(sql).bind(item.0).bind(limit).fetch_all(pool).await?);
        rows.into_iter()
            .map(|(created_at, path, result, repair, message)| {
                Ok(HealthCheck {
                    created_at,
                    item_id: item,
                    path,
                    result: health_result(result)?,
                    repair: repair_action(repair)?,
                    message,
                })
            })
            .collect()
    }

    /// What deleting `id` removes: its subtree's files, directories and file bytes.
    pub async fn subtree_stats(&self, id: ItemId) -> Result<SubtreeStats, Error> {
        let sql = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
            SELECT CAST(COALESCE(SUM(CASE WHEN kind = $2 THEN 0 ELSE 1 END), 0) AS BIGINT), \
                CAST(COALESCE(SUM(CASE WHEN kind = $2 THEN 1 ELSE 0 END), 0) AS BIGINT), \
                CAST(COALESCE(SUM(size), 0) AS BIGINT) \
            FROM items WHERE id IN (SELECT id FROM sub)";
        let (files, directories, bytes): (i64, i64, i64) = on!(self, pool => sqlx::query_as(sql)
            .bind(id.0)
            .bind(ItemKind::Directory as i16)
            .fetch_one(pool)
            .await?);
        Ok(SubtreeStats {
            files: files.cast_unsigned(),
            directories: directories.cast_unsigned(),
            bytes: bytes.cast_unsigned(),
        })
    }

    /// Files in the library: count, total and largest size, and how many were added since
    /// `added_since` (Unix milliseconds).
    pub async fn catalogue(&self, added_since: i64) -> Result<Catalogue, Error> {
        let sql = "SELECT CAST(COUNT(*) AS BIGINT), CAST(COALESCE(SUM(size), 0) AS BIGINT), \
                CAST(COALESCE(MAX(size), 0) AS BIGINT), \
                CAST(COALESCE(SUM(CASE WHEN created_at >= $2 THEN 1 ELSE 0 END), 0) AS BIGINT) \
            FROM items WHERE kind <> $1";
        let (files, bytes, largest, added): (i64, i64, i64, i64) = on!(self, pool => sqlx::query_as(sql)
            .bind(ItemKind::Directory as i16)
            .bind(added_since)
            .fetch_one(pool)
            .await?);
        Ok(Catalogue {
            files: files.cast_unsigned(),
            bytes: bytes.cast_unsigned(),
            largest: largest.cast_unsigned(),
            added: added.cast_unsigned(),
        })
    }
}

/// `s` matching itself literally inside a `LIKE … ESCAPE '\'` pattern.
fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FileSort {
    #[default]
    Name,
    Size,
    Added,
}

/// Filters, order and page for [`Db::files`]; `None` matches anything.
#[derive(Clone, Debug, Default)]
pub struct FileQuery<'a> {
    pub parent: Option<ItemId>,
    pub files_only: bool,
    pub kind: Option<ItemKind>,
    /// Case-insensitive substring of the path.
    pub search: Option<&'a str>,
    pub category: Option<&'a str>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Unix milliseconds, inclusive.
    pub added_after: Option<i64>,
    /// Unix milliseconds, exclusive.
    pub added_before: Option<i64>,
    /// Hidden items only match when asked for by state.
    pub state: Option<HealthState>,
    /// Matches the latest check.
    pub result: Option<HealthResult>,
    /// Matches the latest check.
    pub repair: Option<Repair>,
    pub encrypted: Option<bool>,
    pub sort: FileSort,
    pub descending: bool,
    pub limit: i64,
    pub offset: i64,
}

/// An item with its health schedule and latest check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    pub item: Item,
    pub last_health_check: Option<i64>,
    pub next_health_check: Option<i64>,
    pub health: Option<HealthCheck>,
}

#[derive(sqlx::FromRow)]
struct FileRowRaw {
    #[sqlx(flatten)]
    item: ItemRow,
    last_health_check: Option<i64>,
    next_health_check: Option<i64>,
    h_created_at: Option<i64>,
    h_result: Option<i16>,
    h_repair: Option<i16>,
    h_message: Option<String>,
}

impl TryFrom<FileRowRaw> for FileRow {
    type Error = Error;

    fn try_from(r: FileRowRaw) -> Result<Self, Error> {
        let item = Item::try_from(r.item)?;
        let health = match (r.h_created_at, r.h_result, r.h_repair) {
            (Some(created_at), Some(result), Some(repair)) => Some(HealthCheck {
                created_at,
                item_id: item.id,
                path: item.path.clone(),
                result: health_result(result)?,
                repair: repair_action(repair)?,
                message: r.h_message,
            }),
            _ => None,
        };
        Ok(Self {
            item,
            last_health_check: r.last_health_check,
            next_health_check: r.next_health_check,
            health,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubtreeStats {
    pub files: u64,
    pub directories: u64,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Catalogue {
    pub files: u64,
    pub bytes: u64,
    pub largest: u64,
    pub added: u64,
}

fn health_result(v: i16) -> Result<HealthResult, Error> {
    match v {
        0 => Ok(HealthResult::Healthy),
        1 => Ok(HealthResult::Missing),
        2 => Ok(HealthResult::Degraded),
        3 => Ok(HealthResult::Inconclusive),
        4 => Ok(HealthResult::Damaged),
        _ => Err(Error::Corrupt("unknown health result")),
    }
}

fn repair_action(v: i16) -> Result<Repair, Error> {
    match v {
        0 => Ok(Repair::None),
        1 => Ok(Repair::ReplacementRequested),
        2 => Ok(Repair::Replaced),
        3 => Ok(Repair::ActionNeeded),
        4 => Ok(Repair::Deleted),
        _ => Err(Error::Corrupt("unknown repair action")),
    }
}

/// A check's outcome. Stored as `SMALLINT`; values must never change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum HealthResult {
    Healthy = 0,
    /// Confirmed missing or corrupt beyond what playback tolerates.
    Missing = 1,
    Degraded = 2,
    /// A provider failed, so the check proved nothing.
    Inconclusive = 3,
    /// The articles are there but the container structure is broken.
    Damaged = 4,
}

/// What repair did. Stored as `SMALLINT`; values must never change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum Repair {
    None = 0,
    /// An Arr accepted a replacement request; the item is hidden meanwhile.
    ReplacementRequested = 1,
    /// The replacement arrived and the item was deleted.
    Replaced = 2,
    /// Nothing could repair it automatically.
    ActionNeeded = 3,
    /// Deleted without a replacement (no owner).
    Deleted = 4,
}

/// One health check outcome. Outlives the item it describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthCheck {
    pub created_at: i64,
    pub item_id: ItemId,
    pub path: String,
    pub result: HealthResult,
    pub repair: Repair,
    pub message: Option<String>,
}

/// A file's first health check, done by its import and stored with its output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstCheck {
    /// Its state, `last_check` (when the check ran) and `next_check`.
    pub status: HealthStatus,
    pub result: HealthResult,
    pub message: Option<String>,
    /// Container evidence that alone makes the file `suspect`.
    pub defect: Option<Defect>,
    /// Asks for a media analysis.
    pub analyze: bool,
}

/// A release we asked an Arr to replace; matching NZBs fail until `expires_at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedRelease {
    pub name: String,
    /// Unix milliseconds.
    pub rejected_at: i64,
    /// Unix milliseconds.
    pub expires_at: i64,
}

/// `accounts.kind` of the single admin login.
const ADMIN: i16 = 0;

/// What the latest media analysis of a file found. Stored as `SMALLINT`; values must
/// never change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum ProbeOutcome {
    /// Metadata was read.
    Discovered = 0,
    /// The container holds no audio or video stream.
    NoStreams = 1,
    /// The analyzer does not read this container.
    Unsupported = 2,
    /// The attempt proved nothing (provider failure, limit, timeout, unreadable output).
    Inconclusive = 3,
}

impl TryFrom<i16> for ProbeOutcome {
    type Error = Error;

    fn try_from(v: i16) -> Result<Self, Error> {
        [
            Self::Discovered,
            Self::NoStreams,
            Self::Unsupported,
            Self::Inconclusive,
        ]
        .into_iter()
        .find(|o| *o as i16 == v)
        .ok_or(Error::Corrupt("unknown probe outcome"))
    }
}

/// A container defect seen on verified bytes, awaiting or past its confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Defect {
    /// Where the broken box header starts.
    pub offset: u64,
    /// The size the header claims.
    pub size: u64,
    /// Unix milliseconds of the first sighting.
    pub seen_at: i64,
    /// Identity of the article layout and classifier that saw it.
    pub source: i64,
}

/// A file's media analysis state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaProbe {
    /// Unix milliseconds of the pending request.
    pub requested_at: Option<i64>,
    pub attempted_at: Option<i64>,
    pub outcome: Option<ProbeOutcome>,
    pub reason: Option<String>,
    /// Metadata JSON of the last successful attempt; carries its own schema version.
    pub info: Option<String>,
    pub info_at: Option<i64>,
    pub defect: Option<Defect>,
    /// The file is `suspect` only because of `defect`.
    pub structural_hold: bool,
}

/// One finished analysis attempt.
#[derive(Clone, Copy, Debug)]
pub struct ProbeAttempt<'a> {
    pub at: i64,
    pub outcome: ProbeOutcome,
    pub reason: Option<&'a str>,
    /// Replaces the stored metadata when set.
    pub info: Option<&'a str>,
}

#[derive(sqlx::FromRow)]
struct MediaProbeRow {
    requested_at: Option<i64>,
    attempted_at: Option<i64>,
    outcome: Option<i16>,
    reason: Option<String>,
    info: Option<String>,
    info_at: Option<i64>,
    defect_offset: Option<i64>,
    defect_size: Option<i64>,
    defect_seen_at: Option<i64>,
    defect_source: Option<i64>,
    structural_hold: i16,
}

impl TryFrom<MediaProbeRow> for MediaProbe {
    type Error = Error;

    fn try_from(r: MediaProbeRow) -> Result<Self, Error> {
        let defect = match (
            r.defect_offset,
            r.defect_size,
            r.defect_seen_at,
            r.defect_source,
        ) {
            (Some(offset), Some(size), Some(seen_at), Some(source)) => Some(Defect {
                offset: offset.cast_unsigned(),
                size: size.cast_unsigned(),
                seen_at,
                source,
            }),
            _ => None,
        };
        Ok(Self {
            requested_at: r.requested_at,
            attempted_at: r.attempted_at,
            outcome: r.outcome.map(ProbeOutcome::try_from).transpose()?,
            reason: r.reason,
            info: r.info,
            info_at: r.info_at,
            defect,
            structural_hold: r.structural_hold != 0,
        })
    }
}

impl Db {
    /// `id`'s media analysis state; default when never analyzed.
    pub async fn media_probe(&self, id: ItemId) -> Result<MediaProbe, Error> {
        let sql = "SELECT requested_at, attempted_at, outcome, reason, info, info_at, \
                   defect_offset, defect_size, defect_seen_at, defect_source, structural_hold \
                   FROM media_probes WHERE item_id = $1";
        let row: Option<MediaProbeRow> =
            on!(self, pool => sqlx::query_as(sql).bind(id.0).fetch_optional(pool).await?);
        Ok(row
            .map(MediaProbe::try_from)
            .transpose()?
            .unwrap_or_default())
    }

    /// Asks for an analysis of `id`; a pending request keeps its place. `false` if the
    /// item is gone.
    pub async fn request_media_probe(&self, id: ItemId, now: i64) -> Result<bool, Error> {
        let sql = "INSERT INTO media_probes (item_id, requested_at) \
                   SELECT $1, $2 WHERE EXISTS (SELECT 1 FROM items WHERE id = $1) \
                   ON CONFLICT (item_id) DO UPDATE \
                   SET requested_at = COALESCE(media_probes.requested_at, excluded.requested_at)";
        let result = on!(self, pool => sqlx::query(sql)
            .bind(id.0)
            .bind(now)
            .execute(pool)
            .await
            .map(|r| r.rows_affected()));
        let accepted = match result {
            Ok(rows) => rows > 0,
            Err(e) if probe_item_gone(&e) => false,
            Err(e) => return Err(e.into()),
        };
        if accepted {
            self.notify(Change::Health);
        }
        Ok(accepted)
    }

    /// The oldest pending analysis of a file that is not being repaired or replaced, with
    /// its request time.
    pub async fn next_media_probe(&self) -> Result<Option<(Item, i64)>, Error> {
        #[derive(sqlx::FromRow)]
        struct Row {
            #[sqlx(flatten)]
            item: ItemRow,
            requested_at: i64,
        }
        // 4 = repairing, 5 = hidden.
        let sql = concat!(
            "SELECT ",
            item_columns!(),
            ", requested_at FROM items JOIN media_probes ON item_id = id \
             WHERE requested_at IS NOT NULL AND health_state NOT IN (4, 5) \
             ORDER BY requested_at LIMIT 1"
        );
        let row: Option<Row> = on!(self, pool => sqlx::query_as(sql).fetch_optional(pool).await?);
        row.map(|r| Ok((Item::try_from(r.item)?, r.requested_at)))
            .transpose()
    }

    /// Stores an attempt on `id`. The pending request is cleared only while it is still
    /// the `consumed` one, so a newer request survives.
    pub async fn finish_media_probe(
        &self,
        id: ItemId,
        consumed: i64,
        attempt: &ProbeAttempt<'_>,
    ) -> Result<(), Error> {
        let sql = "UPDATE media_probes SET attempted_at = $2, outcome = $3, reason = $4, \
                   info = COALESCE($5, info), \
                   info_at = CASE WHEN $5 IS NULL THEN info_at ELSE $2 END, \
                   requested_at = CASE WHEN requested_at = $6 THEN NULL ELSE requested_at END \
                   WHERE item_id = $1";
        on!(self, pool => sqlx::query(sql)
            .bind(id.0)
            .bind(attempt.at)
            .bind(attempt.outcome as i16)
            .bind(attempt.reason)
            .bind(attempt.info)
            .bind(consumed)
            .execute(pool)
            .await?
            .rows_affected());
        self.notify(Change::Health);
        Ok(())
    }

    /// Stores `id`'s container evidence and whether it alone makes the file `suspect`.
    pub async fn set_structural(
        &self,
        id: ItemId,
        defect: Option<&Defect>,
        hold: bool,
    ) -> Result<(), Error> {
        let structural = Structural {
            defect: defect.copied(),
            hold,
        };
        let result = on!(self, pool => bind_structural!(sqlx::query(SET_STRUCTURAL), id, structural)
            .execute(pool)
            .await
            .map(|r| r.rows_affected()));
        match result {
            Err(e) if !probe_item_gone(&e) => Err(e.into()),
            _ => Ok(()),
        }
    }
}

/// PostgreSQL READ COMMITTED can pass the `EXISTS` guard while a concurrent delete of the
/// item commits; the FK check then fails, which means the item is gone.
fn probe_item_gone(e: &sqlx::Error) -> bool {
    let sqlx::Error::Database(e) = e else {
        return false;
    };
    e.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
        .is_some_and(|pg| {
            pg.code() == "23503" && pg.constraint() == Some("media_probes_item_id_fkey")
        })
}

/// Unix milliseconds now.
#[must_use]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn postgres_urls_with_unknown_parameters_are_refused_without_their_values() {
        for url in [
            "postgres://u:p@h/x",
            "postgresql://u@h/x?sslmode=require&password=p&options[search_path]=a",
            "postgres://u@h/x?&application_name=a+b#pasword=fragment",
            "postgres://u@h/x?pass%77ord=p",
            "sqlite:/config/x.sqlite?pasword=ignored",
        ] {
            assert!(check_postgres_url(url).is_ok(), "{url}");
        }
        for url in [
            "postgres://u@h/x?pasword=hunter2",
            "postgres://u@h/x?sslmode=require&pass+word=hunter2",
            "postgresql://u@h/x?options[oops=hunter2",
        ] {
            let error = check_postgres_url(url).expect_err(url);
            assert!(!error.to_string().contains("hunter2"), "{error}");
        }
    }

    /// Reads in a transaction while another connection writes, then writes.
    async fn read_then_write(
        pool: &sqlx::SqlitePool,
        begin: &'static str,
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin_with(begin).await?;
        sqlx::query("SELECT COUNT(*) FROM t")
            .execute(&mut *tx)
            .await?;
        let other = pool.clone();
        let mut writer = Some(tokio::spawn(async move {
            sqlx::query("INSERT INTO t VALUES (1)")
                .execute(&other)
                .await
        }));
        if begin == "BEGIN" {
            // A deferred read holds no write lock, so the other writer commits first.
            writer
                .take()
                .expect("spawned")
                .await
                .expect("writer task")?;
        } else {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let wrote = sqlx::query("INSERT INTO t VALUES (2)")
            .execute(&mut *tx)
            .await;
        if wrote.is_ok() {
            tx.commit().await?;
        }
        if let Some(writer) = writer {
            writer.await.expect("writer task")?;
        }
        wrote.map(drop)
    }

    #[tokio::test]
    async fn the_health_summary_reads_its_index() {
        let path = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .expect("connect");
        let Pool::Sqlite(pool) = &db.pool else {
            unreachable!("the test opens SQLite")
        };
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {HEALTH_SUMMARY}"
        )))
        .bind(ItemKind::Directory as i16)
        .fetch_all(pool)
        .await
        .expect("plan");
        let plan: Vec<_> = plan.into_iter().map(|row| row.3).collect();
        assert_eq!(plan, ["SCAN items USING INDEX items_health_summary"]);

        db.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[tokio::test]
    async fn a_read_then_write_survives_a_concurrent_sqlite_writer() {
        let path = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .expect("connect");
        let Pool::Sqlite(pool) = &db.pool else {
            unreachable!("the test opens SQLite")
        };
        sqlx::query("CREATE TABLE t (x INTEGER)")
            .execute(pool)
            .await
            .expect("create");

        let deferred = read_then_write(pool, "BEGIN")
            .await
            .expect_err("snapshot is stale");
        let code = deferred
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code);
        assert_eq!(code.as_deref(), Some("517"), "{deferred}");
        read_then_write(pool, db.begin_write())
            .await
            .expect("an immediate transaction waits for the other writer");

        db.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}
