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

use infinidysk_core::{BlobId, ItemId, ItemKind, name::fold};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqliteOpenHandles, SqlitePool, SqlitePoolOptions,
    SqliteSynchronous,
};
use tokio::sync::{Mutex, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, broadcast};
use uuid::Uuid;

mod arr;
mod backup;
mod connect;
mod files;
mod fold;
mod handoffs;
mod health;
mod history;
mod holds;
mod import;
pub use import::{ImportedTorrent, ImportedTorrentFile, LegacyPathItem};
mod items;
mod pins;
pub use pins::CachePin;
pub mod legacy_repairs;
mod library;
mod maintenance;
mod media_probe;
pub mod metrics;
mod queue;
pub mod repair;
pub mod repair_bucket;
pub mod repair_jobs;
pub mod replacements;
pub mod torrents;
pub mod transfer;

pub use arr::{ArrOwner, OwnedFile, UnownedDelete};
pub use backup::{FileCheck, check_file, latest_postgres_schema, latest_sqlite_schema};
pub use connect::ConnectFailure;
pub use files::{Catalogue, FileQuery, FileRow, FileSort, SubtreeStats};
pub use handoffs::Handoff;
pub use health::{
    ActionNeeded, ActionNeededList, Blocklisted, CheckVerdict, Finish, FirstCheck, Guarded,
    HealthCheck, HealthFilter, HealthMetadata, HealthResult, HealthState, HealthStatus, Recheck,
    RejectedRelease, Rejection, Repair, StepWrite, Structural, UserAction, UserRequest,
};
pub use history::{HistoryEntry, HistoryQuery, JobStatus};
pub use holds::{
    HELD_AS_MISSING, HELD_BY_REPAIR, HELD_FOR_UPGRADE, HoldEnd, ReplacementHold, Superseded,
};
pub use library::{Conversion, ConversionOwner};
pub use maintenance::{UnlinkedRecord, UnreadMember, UnreadRoot};
pub use media_probe::{Defect, MediaProbe, ProbeAttempt, ProbeOutcome};
pub use metrics::latest_metrics_schema;
pub use queue::QueueEntry;

/// The SQLite migrations; [`check_file`] compares a backup's history with them.
static SQLITE_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/sqlite");

static POSTGRES_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/postgres");

/// Buffered change notices per subscriber before it lags.
const CHANGES: usize = 256;
/// Buffered listing changes per subscriber before it lags.
const LISTING_EVENTS: usize = 32;
/// Items one [`ListingChange::Items`] names; more become [`ListingChange::Tree`].
const LISTING_ITEMS: usize = 64;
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

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Shows what the driver reported (e.g. `(code: 517) database is locked`,
    /// `pool timed out …`); a fixed text hid the cause from logs and run reports.
    /// `From<sqlx::Error>` never puts a configuration error here (see [`Error::Settings`]).
    /// Build this variant directly only for SQLite, whose settings hold no password.
    #[error(transparent)]
    Sqlx(sqlx::Error),
    /// The driver refused its settings. Its text stays out: the driver builds it from
    /// the settings, which hold the password.
    #[error("the database driver refused its settings")]
    Settings,
    /// A COMMIT failed and could not be shown to have rolled back. Holds its error.
    #[error("the database may have saved this, but did not confirm it: {0}")]
    CommitUnconfirmed(Box<Self>),
    /// A PostgreSQL connection failed. Holds no driver text; see [`ConnectFailure`].
    #[error("{0}")]
    PostgresConnect(ConnectFailure),
    /// `From<MigrateError>` never puts a configuration error here.
    #[error("database migration failed")]
    Migrate(#[source] sqlx::migrate::MigrateError),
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
    #[error("repair bucket reference has an invalid {0}")]
    BucketReference(&'static str),
    /// What a torrent job wants to publish is inconsistent; nothing was written.
    #[error("the torrent cannot be published: {0}")]
    TorrentOutput(&'static str),
    /// Nothing was deleted: a torrent job is writing the folder or reading it back.
    #[error("a torrent is being published here; try again when it is done")]
    Publishing,
    /// Nothing changed: the client, or the person who adds by hand, has this torrent already.
    #[error("This torrent is in the list already.")]
    TorrentListed,
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        match error {
            // A pool can open a connection at any query, so a login refused by SASLprep
            // can surface here too.
            sqlx::Error::Configuration(e) => match ConnectFailure::configuration(&e.to_string()) {
                ConnectFailure::NotSaslprep => Self::PostgresConnect(ConnectFailure::NotSaslprep),
                _ => Self::Settings,
            },
            error => Self::Sqlx(error),
        }
    }
}

impl From<sqlx::migrate::MigrateError> for Error {
    fn from(error: sqlx::migrate::MigrateError) -> Self {
        use sqlx::migrate::MigrateError;
        match error {
            // A configuration error keeps its text out, as in `From<sqlx::Error>`.
            MigrateError::Execute(e @ sqlx::Error::Configuration(_))
            | MigrateError::ExecuteMigration(e @ sqlx::Error::Configuration(_), _) => e.into(),
            error => Self::Migrate(error),
        }
    }
}

impl Error {
    /// A failed PostgreSQL connection attempt, as a fixed text.
    fn postgres_connect(error: &sqlx::Error) -> Self {
        Self::PostgresConnect(ConnectFailure::from(error))
    }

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

/// Opens a SQLite pool whose connections count their handles in the returned counter.
async fn sqlite_pool(
    pool: SqlitePoolOptions,
    options: SqliteConnectOptions,
) -> Result<(SqlitePool, SqliteOpenHandles), sqlx::Error> {
    let handles = SqliteOpenHandles::new();
    let pool = pool.connect_lazy_with(options.open_handles(&handles));
    // As `connect_with` does: one connection proves the database opens.
    if let Err(error) = pool.acquire().await {
        close_sqlite(&pool, &handles).await;
        return Err(error);
    }
    Ok((pool, handles))
}

/// Closes a SQLite pool and waits until no connection holds the database files open.
///
/// `close` alone can return while a connection still closes its handle on its own
/// thread: one whose connect was abandoned (its query's task stopped, or the acquire
/// timed out), or one dropped without `close`. Whoever moves the files next would take
/// the WAL file along.
async fn close_sqlite(pool: &SqlitePool, handles: &SqliteOpenHandles) {
    pool.close().await;
    handles.closed().await;
}

/// Applies migrations and backfills; returns whether a repair patch exists.
async fn prepared(pool: &Pool) -> Result<bool, Error> {
    migrated(match pool {
        Pool::Sqlite(pool) => SQLITE_MIGRATOR.run(pool).await,
        Pool::Postgres(pool) => POSTGRES_MIGRATOR.run(pool).await,
    })?;
    fold::backfill(pool).await?;
    let repair_query = "SELECT EXISTS (SELECT 1 FROM repair_patches)";
    Ok(match pool {
        Pool::Sqlite(pool) => sqlx::query_scalar(repair_query).fetch_one(pool).await?,
        Pool::Postgres(pool) => sqlx::query_scalar(repair_query).fetch_one(pool).await?,
    })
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
    /// The SQLite pool's open handles; [`Db::close`] waits for them. Stays empty on
    /// PostgreSQL.
    sqlite_handles: SqliteOpenHandles,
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
    /// See [`Db::legacy_epoch`].
    legacy_epoch: Arc<AtomicU64>,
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
    /// Torrent jobs, their files or their accounts. A download's progress is not announced.
    Torrents,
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
    ($tx:expr, $instance:expr, $kind:expr, $ids:expr, $now:expr, $reservation:expr) => {{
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
                    "INSERT INTO search_reservations (instance_id, kind, media_id, at_ms, reservation_id) \
                     VALUES ($1, $2, $3, $4, $5)",
                )
                .bind($instance)
                .bind($kind)
                .bind(id)
                .bind($now)
                .bind($reservation)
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
pub(crate) use insert_rows;

macro_rules! item_columns {
    () => {
        "id, parent_id, name, path, kind, size, meta_blob, nzb_blob, created_at, release_date, \
         health_state, encrypted"
    };
}
pub(crate) use item_columns;

macro_rules! select_items {
    ($filter:literal) => {
        concat!("SELECT ", item_columns!(), " FROM items ", $filter)
    };
}
pub(crate) use select_items;

/// Blob ids and kinds in the subtree rooted at `$1`.
const SUBTREE_BLOBS: &str = "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE id = $1 \
        UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
    SELECT meta_blob, nzb_blob, kind FROM items WHERE id IN (SELECT id FROM sub)";

/// Locks item `$1` and its subtree (PostgreSQL). A child insert's foreign-key check
/// share-locks its parent row, so this holds new files and owners out. Rows lock in id
/// order, so two overlapping deletes cannot deadlock on each other.
const LOCK_SUBTREE: &str = "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE id = $1 \
        UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
    SELECT id FROM items WHERE id IN (SELECT id FROM sub) ORDER BY id FOR UPDATE";

/// Locks the hosted files in the subtree of item `$1`, after [`LOCK_SUBTREE`].
const LOCK_HOSTED: &str = "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE id = $1 \
        UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
    SELECT item_id FROM torrent_files WHERE item_id IN (SELECT id FROM sub) \
    ORDER BY item_id FOR UPDATE";

/// Starts transaction `$tx`, which may delete `$id`, on PostgreSQL: each statement sees what
/// committed before it, and nobody else changes the subtree. Takes the rows in the order
/// every writer does, see `lock_owned`; the cascade alone would take the files in any.
///
/// The items lock twice. The first pass can wait for a publication, and what that added is
/// not in its snapshot. Without the second pass the hosted files it added would lock before
/// their items.
macro_rules! lock_subtree {
    ($db:expr, $tx:ident, $id:expr) => {
        if $db.is_postgres() {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                .execute(&mut *$tx)
                .await?;
            for sql in [
                $crate::LOCK_SUBTREE,
                $crate::LOCK_SUBTREE,
                $crate::LOCK_HOSTED,
            ] {
                sqlx::query(sql).bind($id).execute(&mut *$tx).await?;
            }
        }
    };
}
pub(crate) use lock_subtree;

/// `(parent, nzb, whether a torrent job published it)` of folder `$1` when nothing but `$2`
/// is left in it.
const EMPTY_DIR: &str = "SELECT parent_id, nzb_blob, \
        EXISTS (SELECT 1 FROM torrent_jobs t WHERE t.download_dir = d.id) \
    FROM items d WHERE id = $1 AND kind = 1 \
    AND NOT EXISTS (SELECT 1 FROM items c WHERE c.parent_id = d.id AND c.id <> $2)";

/// Whether `$1` or anything below it is kept from every automatic delete: a hosted file, a
/// folder a torrent job published or is writing to, or an item held for a replacement.
/// Needs the recursive `sub (id)` of the tree at `$1`, and asks for its ids with `IN`: for a
/// join SQLite would read the whole other table.
macro_rules! kept_from_cleanup {
    () => {
        "(EXISTS (SELECT 1 FROM items i WHERE i.id IN (SELECT id FROM sub) AND i.kind = 4) \
         OR EXISTS (SELECT 1 FROM torrent_jobs WHERE download_dir IN (SELECT id FROM sub)) \
         OR EXISTS (SELECT 1 FROM torrent_jobs WHERE reserved_parent IN (SELECT id FROM sub)) \
         OR EXISTS (SELECT 1 FROM replacement_holds WHERE item_id IN (SELECT id FROM sub)))"
    };
}
pub(crate) use kept_from_cleanup;

/// [`kept_from_cleanup`] as a query.
const KEPT_FROM_CLEANUP: &str = concat!(
    "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE id = $1 \
        UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) SELECT ",
    kept_from_cleanup!()
);

/// How long health leaves a file alone that it would delete but may not.
const KEPT_RETRY_MS: i64 = 60 * 60 * 1000;

/// Whether deleting `$1` would take a folder away that a torrent job is writing or reading
/// back: a published folder at, above or below it, or the category of a reserved one.
const PUBLISHING: &str = "SELECT EXISTS (SELECT 1 FROM torrent_jobs t \
        JOIN items f ON f.id = t.download_dir JOIN items d ON d.id = $1 \
        WHERE t.state < 6 AND t.state = 5 AND (f.id = d.id \
            OR substr(f.path, 1, length(d.path) + 1) = d.path || '/' \
            OR substr(d.path, 1, length(f.path) + 1) = f.path || '/')) \
    OR EXISTS (SELECT 1 FROM torrent_jobs t \
        JOIN items f ON f.id = t.reserved_parent JOIN items d ON d.id = $1 \
        WHERE t.reserved_parent IS NOT NULL AND (f.id = d.id \
            OR substr(f.path, 1, length(d.path) + 1) = d.path || '/'))";

/// Ends transaction `$tx` with [`Error::Publishing`] when a torrent job needs `$id`.
macro_rules! refuse_publishing {
    ($tx:ident, $id:expr) => {
        let publishing: bool = sqlx::query_scalar(PUBLISHING)
            .bind($id)
            .fetch_one(&mut *$tx)
            .await?;
        if publishing {
            $tx.rollback().await?;
            return Err(Error::Publishing);
        }
    };
}
pub(crate) use refuse_publishing;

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
/// folders above it went, and whether hosted files went with them. With `climb = false`,
/// folders above `$id` stay, even empty.
///
/// `$tx` must be started with [`Db::begin_write`]: this macro reads before deleting, so a
/// deferred SQLite transaction can fail with `SQLITE_BUSY_SNAPSHOT` (517) when another
/// writer commits in between.
macro_rules! delete_subtree {
    ($db:expr, $tx:ident, $id:expr) => {
        delete_subtree!($db, $tx, $id, climb = true)
    };
    ($db:expr, $tx:ident, $id:expr, climb = $climb:expr) => {{
        let id: Uuid = $id;
        let climb: bool = $climb;
        let refs: Vec<(Option<Uuid>, Option<Uuid>, i16)> = sqlx::query_as(SUBTREE_BLOBS)
            .bind(id)
            .fetch_all(&mut *$tx)
            .await?;
        #[cfg(test)]
        $crate::pause_after_subtree_read().await;
        let mut parent: Option<Uuid> = if climb {
            sqlx::query_scalar("SELECT parent_id FROM items WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *$tx)
                .await?
                .flatten()
        } else {
            None
        };
        let mut removed = sqlx::query("DELETE FROM items WHERE id = $1")
            .bind(id)
            .execute(&mut *$tx)
            .await?
            .rows_affected();
        let (mut meta, mut nzbs): (Vec<Uuid>, Vec<Uuid>) = (Vec::new(), Vec::new());
        let mut took_hosted = false;
        for (m, n, kind) in refs {
            meta.extend(m);
            nzbs.extend(n);
            took_hosted |= kind == infinidysk_core::ItemKind::TorrentFile as i16;
        }
        // Climb empty folders to the job folder (the one carrying the NZB, or published by a
        // torrent job) and delete it with them; an empty chain that ends anywhere else (a
        // category) stays.
        let mut below = id;
        let mut climbed = 0;
        while let Some(dir) = parent {
            let empty: Option<(Option<Uuid>, Option<Uuid>, bool)> = sqlx::query_as(EMPTY_DIR)
                .bind(dir)
                .bind(below)
                .fetch_optional(&mut *$tx)
                .await?;
            let Some((up, nzb, hosted)) = empty else {
                break;
            };
            climbed += 1;
            if nzb.is_some() || hosted {
                sqlx::query("DELETE FROM items WHERE id = $1")
                    .bind(dir)
                    .execute(&mut *$tx)
                    .await?;
                nzbs.extend(nzb);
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
        (removed, took_hosted)
    }};
}
pub(crate) use delete_subtree;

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
        let mut sqlite_handles = SqliteOpenHandles::new();
        let pool = if url.starts_with("sqlite:") {
            // A SQLite URL holds no password, so its driver text stays.
            let options = SqliteConnectOptions::from_str(url)
                .map_err(Error::Sqlx)?
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Normal)
                .busy_timeout(BUSY_TIMEOUT)
                .foreign_keys(true);
            // No server can drop an idle in-process connection, so skip the checkout
            // ping: it nearly doubled single-lookup latency in measurements.
            let (pool, handles) =
                sqlite_pool(SqlitePoolOptions::new().test_before_acquire(false), options).await?;
            sqlite_handles = handles;
            Pool::Sqlite(pool)
        } else if url.starts_with("postgres:") || url.starts_with("postgresql:") {
            let options = PgConnectOptions::from_str(url)
                .map_err(|_| Error::PostgresConnect(ConnectFailure::InvalidUrl))?;
            // The pool returns connect errors without logging them. With `min_connections`
            // set, sqlx's maintenance task would log raw connect errors (at debug), which
            // can hold a character of the password.
            Pool::Postgres(
                PgPoolOptions::new()
                    .connect_with(options)
                    .await
                    .map_err(|e| Error::postgres_connect(&e))?,
            )
        } else {
            return Err(Error::UnsupportedUrl);
        };
        let repair_present = match prepared(&pool).await {
            Ok(present) => present,
            Err(error) => {
                // Closed before the caller moves the files: a dropped pool closes its
                // connections later, on their own threads.
                match &pool {
                    Pool::Sqlite(pool) => close_sqlite(pool, &sqlite_handles).await,
                    Pool::Postgres(pool) => pool.close().await,
                }
                return Err(error);
            }
        };
        Ok(Self {
            pool,
            sqlite_handles,
            changes: broadcast::channel(CHANGES).0,
            listings: broadcast::channel(LISTING_EVENTS).0,
            searches: Arc::default(),
            replacements: Arc::default(),
            nzb_retention_ms: Arc::new(AtomicI64::new(30 * DAY_MS)),
            writes: Arc::default(),
            announcing: Arc::default(),
            blob_epoch: Arc::default(),
            repair_epoch: Arc::default(),
            legacy_epoch: Arc::default(),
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

    /// Marks `legacy_paths` as changed after a committed import or item deletion.
    pub(crate) fn legacy_paths_changed(&self) {
        self.legacy_epoch.fetch_add(1, Ordering::Release);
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

    /// Closes the pool. On SQLite, returns once no connection holds the files open.
    pub async fn close(&self) {
        match &self.pool {
            Pool::Sqlite(pool) => close_sqlite(pool, &self.sqlite_handles).await,
            Pool::Postgres(pool) => pool.close().await,
        }
    }

    /// Starts a transaction whose reads all see one snapshot. A deferred SQLite one takes
    /// it at the first read; Postgres needs repeatable read for it.
    const fn begin_read(&self) -> &'static str {
        match self.pool {
            Pool::Sqlite(_) => "BEGIN",
            Pool::Postgres(_) => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
        }
    }

    /// Starts a transaction that reads, then writes. A deferred SQLite one fails with
    /// `SQLITE_BUSY_SNAPSHOT` (517) when another writer commits between the two.
    const fn begin_write(&self) -> &'static str {
        match self.pool {
            Pool::Sqlite(_) => "BEGIN IMMEDIATE",
            Pool::Postgres(_) => "BEGIN",
        }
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
             OR EXISTS (SELECT 1 FROM config) OR EXISTS (SELECT 1 FROM accounts) \
             OR EXISTS (SELECT 1 FROM torrent_jobs) OR EXISTS (SELECT 1 FROM debrid_accounts)",
        )
        .bind(ItemId::ROOT.0)
        .bind(ItemId::CONTENT.0)
        .fetch_optional(pool)
        .await?);
        Ok(used.is_none())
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

    /// Changes after blob updates or repair publication in this process. Cached metadata
    /// and health observations must be refreshed when their epoch changes.
    pub fn blob_epoch(&self) -> u64 {
        self.blob_epoch.load(Ordering::Acquire)
    }

    /// Changes after repair patches are published or evicted in this process.
    pub fn repair_epoch(&self) -> u64 {
        self.repair_epoch.load(Ordering::Acquire)
    }

    /// Changes after `legacy_paths` rows are imported or items are deleted in this process.
    pub fn legacy_epoch(&self) -> u64 {
        self.legacy_epoch.load(Ordering::Acquire)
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

    /// Reads and updates `key` in `config` inside one write transaction (`BEGIN IMMEDIATE`
    /// on SQLite, `FOR UPDATE` on PostgreSQL) when the row still exists. Returns `false`
    /// without inserting when `key` is absent or `update` declines to write.
    pub async fn update_config_entry(
        &self,
        key: &str,
        update: impl FnOnce(&str) -> Option<String>,
    ) -> Result<bool, Error> {
        let sql = if self.is_postgres() {
            "SELECT value FROM config WHERE key = $1 FOR UPDATE"
        } else {
            "SELECT value FROM config WHERE key = $1"
        };
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let current: Option<String> = sqlx::query_scalar(sql)
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
            let Some(current) = current else {
                tx.rollback().await?;
                return Ok(false);
            };
            let Some(next) = update(&current) else {
                tx.rollback().await?;
                return Ok(false);
            };
            sqlx::query("UPDATE config SET value = $2 WHERE key = $1")
                .bind(key)
                .bind(&next)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(true)
        })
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
            let reserved = reserve_in!(tx, instance, kind, &ids, now, None::<Uuid>);
            tx.commit().await?;
            reserved
        });
        Ok(reserved)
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

/// `accounts.kind` of the single admin login.
const ADMIN: i16 = 0;

/// Replaces the password hash of the existing admin, returning false if there is none.
/// The caller holds the config lock. Open the installed database without creating a
/// file, running migrations or doing any of the backfills in `Db::connect`.
pub async fn reset_admin_password(url: &str, password_hash: &str) -> Result<bool, Error> {
    use sqlx::{ConnectOptions as _, Connection as _};

    const UPDATE: &str = "UPDATE accounts SET password_hash = $2 WHERE kind = $1";

    check_postgres_url(url)?;
    let rows = if url.starts_with("sqlite:") {
        let mut conn = SqliteConnectOptions::from_str(url)
            .map_err(Error::Sqlx)?
            .create_if_missing(false)
            .busy_timeout(BUSY_TIMEOUT)
            .connect()
            .await?;
        let result = sqlx::query(UPDATE)
            .bind(ADMIN)
            .bind(password_hash)
            .execute(&mut conn)
            .await;
        // Wait for the SQLite worker even on error. Keep the result of the update.
        let _ = conn.close().await;
        result?.rows_affected()
    } else if url.starts_with("postgres:") || url.starts_with("postgresql:") {
        let mut conn = PgConnectOptions::from_str(url)
            .map_err(|_| Error::PostgresConnect(ConnectFailure::InvalidUrl))?
            .connect()
            .await
            .map_err(|e| Error::postgres_connect(&e))?;
        let mut tx = conn.begin().await?;
        // Limit lock waits without changing the startup options sent to a pooler.
        sqlx::query("SET LOCAL lock_timeout = '10s'")
            .execute(&mut *tx)
            .await?;
        let result = sqlx::query(UPDATE)
            .bind(ADMIN)
            .bind(password_hash)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        result.rows_affected()
    } else {
        return Err(Error::UnsupportedUrl);
    };
    Ok(rows == 1)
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
tokio::task_local! {
    static AFTER_SUBTREE_READ: Arc<tokio::sync::Barrier>;
}

#[cfg(test)]
async fn pause_after_subtree_read() {
    if let Ok(barrier) = AFTER_SUBTREE_READ.try_with(Arc::clone) {
        // Let the other writer start, then wait for its write to finish.
        barrier.wait().await;
        barrier.wait().await;
    }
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

    #[tokio::test]
    async fn update_config_entry_releases_write_lock_before_returning_false() {
        let db = Db::connect("sqlite::memory:").await.expect("connect");
        db.write_config(&[("present", "1")], &[])
            .await
            .expect("seed");
        // Hold a second connection with `busy_timeout = 0` so an un-awaited rollback on the
        // first connection immediately surfaces as a lock error instead of waiting or reusing
        // the same connection.
        let Pool::Sqlite(pool) = &db.pool else {
            unreachable!("the test opens SQLite");
        };
        let mut other = pool.acquire().await.expect("second connection");
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&mut *other)
            .await
            .expect("disable busy timeout");

        for _ in 0..200 {
            assert!(
                !db.update_config_entry("missing", |_| Some("v".into()))
                    .await
                    .expect("missing entry")
            );
            sqlx::query("BEGIN IMMEDIATE; ROLLBACK;")
                .execute(&mut *other)
                .await
                .expect("write after missing entry");
            assert!(
                !db.update_config_entry("present", |_| None)
                    .await
                    .expect("declined update")
            );
            sqlx::query("BEGIN IMMEDIATE; ROLLBACK;")
                .execute(&mut *other)
                .await
                .expect("write after declined update");
        }
        drop(other);
        db.close().await;
    }
}
