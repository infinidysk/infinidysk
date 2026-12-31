//! Torrent jobs and the files a debrid account serves for them.
//!
//! Submodules hold the queries: `jobs` from submission to pruning, `publish` the folder
//! reservation and the two commits that publish a job, `files` the hosted items with what
//! is known about access to them, `health` what its checks and the cleanup ask about those,
//! `accounts` the debrid logins, and `clients` what the apps that submit torrents need beside
//! their jobs.
//!
//! A worker holds a [`TorrentStamp`] of the job it read. Every write it makes names that
//! stamp and changes nothing once the job moved on, so a late reply cannot undo a pause, a
//! removal or a newer attempt.

use infinidysk_core::{InfoHash, ItemId, JobId};
use uuid::Uuid;

use crate::Error;

mod accounts;
mod clients;
mod files;
mod health;
mod jobs;
mod publish;

pub use accounts::{AccountBinding, AccountFiles, AccountState, DebridAccount};
pub use clients::RefusedTorrents;
pub use files::{
    Access, AccessCheck, CheckResult, FailedRead, Fault, FaultKind, HOSTED_MISS_GAP_MS,
    HOSTED_RETRY_MS, HOSTED_UNAVAILABLE_MS, HandoffState, ListedMember, Presence, TorrentFile,
    VerifiedRead,
};
pub use health::{Attention, HostedCount, HostedState, SettledFile};
pub use jobs::{
    NewTorrentJob, TORRENT_LEASE_MS, TorrentChange, TorrentClaim, TorrentList, TorrentQuery,
    TorrentStep, TorrentSubmission, TorrentWork,
};
pub use publish::{PublishedFile, Reserved, TorrentOutput};

/// An enum stored as `SMALLINT`; its values must never change.
macro_rules! stored {
    ($(#[$doc:meta])* $name:ident, $unknown:literal,
        { $($(#[$variant_doc:meta])* $variant:ident = $value:literal,)+ }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(i16)]
        pub enum $name {
            $($(#[$variant_doc])* $variant = $value,)+
        }

        impl TryFrom<i16> for $name {
            type Error = $crate::Error;

            fn try_from(v: i16) -> Result<Self, $crate::Error> {
                match v {
                    $($value => Ok(Self::$variant),)+
                    _ => Err($crate::Error::Corrupt($unknown)),
                }
            }
        }
    };
}
pub(crate) use stored;

stored! {
    /// Who submitted a job.
    TorrentOrigin, "unknown torrent origin", {
        Manual = 0,
        /// An Arr, through its client login.
        Client = 1,
        /// Carried over with an existing library.
        Library = 2,
    }
}

stored! {
    /// How far a job got.
    TorrentState, "unknown torrent state", {
        /// Stored; nothing was sent to the service.
        Submitted = 0,
        /// The add was sent. Its result may be unknown.
        Adding = 1,
        /// The service has the torrent; its files are not known or not selected.
        Resolving = 2,
        /// The service is fetching it.
        Downloading = 3,
        /// Every member maps to one remote file and is being read.
        Verifying = 4,
        /// Its folder is reserved; the outputs are written, committed, then read back.
        Publishing = 5,
        /// A read through the committed path worked.
        Completed = 6,
        /// Needs a person or a retry.
        Failed = 7,
        /// Stopped before it was published.
        Cancelled = 8,
    }
}

impl TorrentState {
    /// Whether a worker still has something to do for the job.
    #[must_use]
    pub const fn is_active(self) -> bool {
        (self as i16) < Self::Completed as i16
    }
}

stored! {
    /// A change to the account that was sent and not yet answered.
    TorrentIntent, "unknown torrent intent", {
        Add = 1,
        /// Selecting files, which can start a download.
        Select = 2,
    }
}

/// The version of a job a write was decided on. The write applies only while the job is
/// still in `state` and at `generation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TorrentStamp {
    pub id: JobId,
    pub state: TorrentState,
    pub generation: i64,
}

/// A torrent job, without what was submitted ([`crate::Db::torrent_source`]) and what it
/// reserved ([`crate::Db::torrent_reservation`]).
#[allow(clippy::struct_excessive_bools)] // Independent facts of one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentJob {
    pub id: JobId,
    pub created_at: i64,
    pub updated_at: i64,
    /// When it completed, failed or was cancelled.
    pub finished_at: Option<i64>,
    pub origin: TorrentOrigin,
    /// The client login it came through; `None` when added by hand.
    pub client: Option<Uuid>,
    /// The Arr it was submitted by, once that is proved.
    pub arr_instance: Option<Uuid>,
    pub info_hash: InfoHash,
    /// Grows with every remote change, retry and cancel, also across the jobs of one client
    /// and hash.
    pub generation: i64,
    /// The debrid account's id in the settings.
    pub account: Uuid,
    /// Whether the service may download what it does not hold.
    pub downloads: bool,
    pub category: String,
    pub submitted_category: String,
    pub name: String,
    /// Wanted file indexes, ascending; `None` leaves it to the rules.
    pub selection: Option<Vec<u32>>,
    pub state: TorrentState,
    /// Held until resumed; separate from `retry_at`.
    pub paused: bool,
    /// The unanswered remote change and when it was sent.
    pub intent: Option<(TorrentIntent, i64)>,
    /// The remote ids that had this torrent before the unanswered add.
    pub known_remotes: Vec<String>,
    pub remote_id: Option<String>,
    pub manifest: Option<Uuid>,
    pub total_bytes: u64,
    pub done_bytes: u64,
    /// When the job got to its state, when `done_bytes` last grew, or when a pause or
    /// account hold ended.
    pub progress_at: Option<i64>,
    /// Unix milliseconds before which the job is not tried again: a wait for `last_error`,
    /// or the lease of a change that was just sent.
    pub retry_at: Option<i64>,
    /// Attempts since the job last got further.
    pub attempts: u32,
    /// Why it waits or failed.
    pub last_error: Option<String>,
    /// Whether outputs of a publication may be on disk that no commit covers.
    pub reserved: bool,
    /// Its folder under `/content`, once committed and while it exists.
    pub download_dir: Option<ItemId>,
    /// The path the client reports, fixed when it was committed.
    pub storage: Option<String>,
    /// Whether its handoff is still offered.
    pub client_visible: bool,
    pub history_visible: bool,
}

impl TorrentJob {
    #[must_use]
    pub const fn stamp(&self) -> TorrentStamp {
        TorrentStamp {
            id: self.id,
            state: self.state,
            generation: self.generation,
        }
    }

    /// Whether its submission was refused: the write that ended it also ended its offer. A
    /// client that lets go of a failed job does so in a later write, and a job that
    /// published its files was accepted.
    #[must_use]
    pub fn is_refused(&self) -> bool {
        self.state == TorrentState::Failed
            && !self.client_visible
            && self.download_dir.is_none()
            && self.finished_at == Some(self.updated_at)
    }

    /// Whether its folder, items and handoffs are committed.
    #[must_use]
    pub const fn is_published(&self) -> bool {
        self.download_dir.is_some()
    }
}

/// The columns of [`JobRow`], for `FROM torrent_jobs` without an alias.
macro_rules! job_columns {
    () => {
        "id, created_at, updated_at, finished_at, origin, client_id, arr_instance, info_hash, \
         generation, account_id, downloads, category, submitted_category, name, selection, \
         state, paused, intent, intent_at, intent_known, remote_id, manifest_id, total_bytes, done_bytes, \
         progress_at, retry_at, attempts, last_error, reserved_parent, download_dir, storage, \
         client_visible, history_visible"
    };
}
pub(crate) use job_columns;

macro_rules! select_jobs {
    ($filter:expr) => {
        concat!(
            "SELECT ",
            $crate::torrents::job_columns!(),
            " FROM torrent_jobs ",
            $filter
        )
    };
}
pub(crate) use select_jobs;

/// `WHERE` terms of a write that names a [`TorrentStamp`] as `$1`-`$3`.
macro_rules! stamped {
    () => {
        "id = $1 AND state = $2 AND generation = $3"
    };
}
pub(crate) use stamped;

/// SQL that is true while account `$account` may not be used until someone says so: it is
/// neither ready (0) nor only out of quota (3), see [`AccountState`]. Its `retry_at` says
/// when somebody looks again, not that it may be used then.
macro_rules! account_held {
    ($account:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM debrid_accounts a WHERE a.id = ",
            $account,
            " AND a.state NOT IN (0, 3))"
        )
    };
}
pub(crate) use account_held;

/// SQL that is true while account `$account` starts no download: it is out of quota (3),
/// at `$now` with no end known or one still to come.
macro_rules! account_out_of_quota {
    ($account:literal, $now:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM debrid_accounts a WHERE a.id = ",
            $account,
            " AND a.state = 3 AND (a.retry_at IS NULL OR a.retry_at > ",
            $now,
            "))"
        )
    };
}
pub(crate) use account_out_of_quota;

/// Jobs whose committed folder `/completed-symlinks` lists, after `WHERE`. A job stays
/// listed until its client removes it, not until its history is pruned.
macro_rules! listed_torrents {
    () => {
        "client_visible AND state IN (5, 6) AND download_dir IS NOT NULL"
    };
}
pub(crate) use listed_torrents;

/// On transaction `$tx`, before the owners of `$items` (ids in ascending order) change:
/// keeps deletes of them and other owner changes out until the commit (PostgreSQL).
///
/// Every writer takes its rows in one order, so two cannot deadlock: `items`, then
/// `torrent_files`, then `arr_owners`, and several rows of a table by id. A delete does the
/// same: it locks its items first, and the cascade follows. The lock on an item is the one
/// the foreign key of `arr_owners` takes anyway, but for `$alone`: that one it takes for
/// itself.
macro_rules! lock_owned {
    ($db:expr, $tx:ident, $items:expr) => {
        lock_owned!($db, $tx, $items, alone = Uuid::nil())
    };
    ($db:expr, $tx:ident, $items:expr, alone = $alone:expr) => {
        if $db.is_postgres() {
            for item in $items {
                let sql = if *item == $alone {
                    "SELECT id FROM items WHERE id = $1 FOR UPDATE"
                } else {
                    "SELECT id FROM items WHERE id = $1 FOR KEY SHARE"
                };
                sqlx::query(sql).bind(item).execute(&mut *$tx).await?;
            }
            for item in $items {
                sqlx::query("SELECT item_id FROM torrent_files WHERE item_id = $1 FOR UPDATE")
                    .bind(item)
                    .execute(&mut *$tx)
                    .await?;
            }
        }
    };
}
pub(crate) use lock_owned;

/// On transaction `$tx`, after the owners of item `$item` changed: a hosted file with an
/// owner is imported, one whose last owner went is released.
macro_rules! follow_owner {
    ($tx:ident, $item:expr) => {
        sqlx::query($crate::torrents::FOLLOW_OWNER)
            .bind($item)
            .execute(&mut *$tx)
            .await?;
    };
}
pub(crate) use follow_owner;

/// See [`follow_owner`]. States 1 and 2 are [`HandoffState::Imported`] and
/// [`HandoffState::Released`]. What cleanup found before says nothing about a file that an
/// Arr had since.
pub(crate) const FOLLOW_OWNER: &str = "UPDATE torrent_files SET unused_at = NULL, \
     unused_seen_at = NULL, handoff_state = \
     CASE WHEN EXISTS (SELECT 1 FROM arr_owners o WHERE o.item_id = $1) THEN 1 ELSE 2 END \
     WHERE item_id = $1 AND (handoff_state = 1 \
         OR EXISTS (SELECT 1 FROM arr_owners o WHERE o.item_id = $1))";

#[allow(clippy::struct_excessive_bools)] // As `TorrentJob`.
#[derive(sqlx::FromRow)]
struct JobRow {
    id: Uuid,
    created_at: i64,
    updated_at: i64,
    finished_at: Option<i64>,
    origin: i16,
    client_id: Option<Uuid>,
    arr_instance: Option<Uuid>,
    info_hash: String,
    generation: i64,
    account_id: Uuid,
    downloads: bool,
    category: String,
    submitted_category: String,
    name: String,
    selection: Option<String>,
    state: i16,
    paused: bool,
    intent: Option<i16>,
    intent_at: Option<i64>,
    intent_known: Option<String>,
    remote_id: Option<String>,
    manifest_id: Option<Uuid>,
    total_bytes: i64,
    done_bytes: i64,
    progress_at: Option<i64>,
    retry_at: Option<i64>,
    attempts: i32,
    last_error: Option<String>,
    reserved_parent: Option<Uuid>,
    download_dir: Option<Uuid>,
    storage: Option<String>,
    client_visible: bool,
    history_visible: bool,
}

impl TryFrom<JobRow> for TorrentJob {
    type Error = Error;

    fn try_from(r: JobRow) -> Result<Self, Error> {
        Ok(Self {
            id: JobId(r.id),
            created_at: r.created_at,
            updated_at: r.updated_at,
            finished_at: r.finished_at,
            origin: r.origin.try_into()?,
            client: r.client_id,
            arr_instance: r.arr_instance,
            info_hash: info_hash(&r.info_hash)?,
            generation: r.generation,
            account: r.account_id,
            downloads: r.downloads,
            category: r.category,
            submitted_category: r.submitted_category,
            name: r.name,
            selection: r.selection.as_deref().map(selection).transpose()?,
            state: r.state.try_into()?,
            paused: r.paused,
            intent: match (r.intent, r.intent_at) {
                (Some(intent), Some(at)) => Some((intent.try_into()?, at)),
                _ => None,
            },
            known_remotes: r
                .intent_known
                .as_deref()
                .map_or_else(Vec::new, |ids| ids.lines().map(str::to_owned).collect()),
            remote_id: r.remote_id,
            manifest: r.manifest_id,
            total_bytes: r.total_bytes.cast_unsigned(),
            done_bytes: r.done_bytes.cast_unsigned(),
            progress_at: r.progress_at,
            retry_at: r.retry_at,
            attempts: r.attempts.try_into().unwrap_or(0),
            last_error: r.last_error,
            reserved: r.reserved_parent.is_some(),
            download_dir: r.download_dir.map(ItemId),
            storage: r.storage,
            client_visible: r.client_visible,
            history_visible: r.history_visible,
        })
    }
}

fn info_hash(stored: &str) -> Result<InfoHash, Error> {
    stored
        .parse()
        .map_err(|_| Error::Corrupt("invalid info hash"))
}

/// Reads stored file indexes; an empty text is an empty selection.
fn selection(stored: &str) -> Result<Vec<u32>, Error> {
    stored
        .split(',')
        .filter(|index| !index.is_empty())
        .map(|index| {
            index
                .parse()
                .map_err(|_| Error::Corrupt("invalid torrent selection"))
        })
        .collect()
}

/// The stored form of file indexes: ascending, each once.
fn stored_selection(indexes: &[u32]) -> String {
    let sorted: std::collections::BTreeSet<u32> = indexes.iter().copied().collect();
    let sorted: Vec<String> = sorted.iter().map(u32::to_string).collect();
    sorted.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Db, Pool};

    /// Lists an Arr or a player asks for again and again stay on an index, however many
    /// jobs ended.
    #[tokio::test]
    async fn frequent_queries_do_not_scan_every_job() {
        let path = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .expect("connect");
        let Pool::Sqlite(pool) = &db.pool else {
            unreachable!("the test opens SQLite")
        };
        for (sql, index) in [
            (jobs::CLIENT, "torrent_jobs_client (client_id=?)"),
            (
                jobs::OFFERED,
                "torrent_jobs_hash (info_hash=? AND client_id=?)",
            ),
            (jobs::DUE, "torrent_jobs_active"),
            (accounts::RESUME, "torrent_jobs_active"),
            (accounts::ACCOUNT_FILES, "INDEX torrent_files_attention"),
            (
                accounts::ACCOUNT_FILES,
                "COVERING INDEX torrent_files_remote",
            ),
            (
                files::OF_ACCOUNT,
                "torrent_files_remote (account_id=? AND (remote_id,item_id)>(?,?))",
            ),
            (
                jobs::OURS,
                "torrent_jobs_remote (account_id=? AND remote_id=?)",
            ),
            (
                crate::items::COMPLETED_DIR,
                "torrent_jobs_download_dir (download_dir=?)",
            ),
            (
                health::ACCOUNT_DUE,
                "torrent_files_account_due (account_id=? AND next_check_at>? AND next_check_at<?)",
            ),
            (
                health::STALEST,
                "torrent_files_stalest (account_id=? AND <expr><?)",
            ),
            (health::OPEN, "torrent_files_open (item_id>?)"),
            (health::SETTLED, "torrent_files_settled (item_id>?)"),
            // Reference checks when an item goes.
            (
                "SELECT 1 FROM torrent_jobs WHERE reserved_parent = $1",
                "torrent_jobs_reserved (reserved_parent=?)",
            ),
        ] {
            let explain = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}"));
            let plan: Vec<(i64, i64, i64, String)> =
                sqlx::query_as(explain).fetch_all(pool).await.expect("plan");
            assert!(
                plan.iter().any(|step| step.3.contains(index)),
                "{index}: {plan:?}"
            );
        }
        // Every delete asks these, and the worker asks for unsettled jobs all the time. Only
        // the subtree and the two small indexes may be read from end to end.
        for sql in [
            crate::arr::CHECK_AUTOMATIC,
            crate::arr::CHECK_CLIENT,
            crate::arr::CHECK_CLIENT_EXACT,
            crate::KEPT_FROM_CLEANUP,
            jobs::UNSETTLED,
        ] {
            let explain = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}"));
            let plan: Vec<(i64, i64, i64, String)> =
                sqlx::query_as(explain).fetch_all(pool).await.expect("plan");
            let small = [
                "SCAN sub",
                "torrent_jobs_claim",
                "torrent_jobs_reserved",
                "CONSTANT ROW",
            ];
            for (.., step) in &plan {
                assert!(
                    !step.starts_with("SCAN") || small.iter().any(|s| step.contains(s)),
                    "{step}: {plan:?}"
                );
            }
        }
        db.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn an_empty_selection_is_not_the_absence_of_one() {
        assert_eq!(selection("").expect("valid"), [] as [u32; 0]);
        assert!(selection("1,x").is_err());
    }
}
