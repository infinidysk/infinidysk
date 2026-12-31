//! Hosted items: which remote file each one serves, whether an Arr took it, and what is
//! known about access to its bytes.
//!
//! Two kinds of evidence are kept apart. Lookups of the account say whether the service
//! still has the file ([`Access`]); reads say whether its bytes arrive ([`Fault`]). Neither
//! clears the other.

use std::fmt::Write as _;
use std::sync::atomic::Ordering;

use infinidysk_core::{ByteRange, InfoHash, ItemId, JobId};
use uuid::Uuid;

use super::{account_held, info_hash, lock_owned, stored};
use crate::{
    Change, DELETE_UNUSED_BLOB, Db, EMPTY_DIR, Error, Item, ItemRow, ListingChange, Pool,
    RELEASE_NZB, SUBTREE_BLOBS, delete_subtree, item_columns, lock_subtree, now_ms, on,
    release_nzb, select_items,
};

/// Two lookups at least this far apart must find a file absent before it counts as missing.
pub const HOSTED_MISS_GAP_MS: i64 = 15 * 60 * 1000;
/// How long a lookup that proved nothing waits before the next one, at least.
pub const HOSTED_RETRY_MS: i64 = 30 * 60 * 1000;
/// How long every lookup must say that the service cannot serve a file before it counts as
/// missing: an outage says the same.
pub const HOSTED_UNAVAILABLE_MS: i64 = 24 * 60 * 60 * 1000;
/// A verified read is not written again within this time while it changes nothing else.
const READ_NOTE_MS: i64 = 60 * 60 * 1000;
/// Ranges a fault keeps apart; more are joined to the nearest one.
// ponytail: past this a check reads some bytes again that did not fail. Raise it if files
// with that many separate faults show up.
const MAX_RANGES: usize = 64;

stored! {
    /// Whether an Arr took a hosted file.
    HandoffState, "unknown handoff state", {
        /// No import is proved yet; its handoff and folder stay.
        Pending = 0,
        /// An Arr owns it.
        Imported = 1,
        /// Its last Arr let it go.
        Released = 2,
        /// Closed without an owner.
        Unowned = 3,
    }
}

stored! {
    /// What lookups of the account say about a file.
    Presence, "unknown file presence", {
        Unknown = 0,
        Present = 1,
        /// One lookup found it absent.
        Suspected = 2,
        /// Two lookups, far enough apart, found it absent, or none could serve it for a day.
        Missing = 3,
        /// Found again after it was missing; a read has to prove it.
        Returned = 4,
    }
}

stored! {
    /// How a read of a hosted file failed.
    FaultKind, "unknown fault", {
        /// The service or its file host did not deliver.
        Unavailable = 1,
        /// Other bytes than the file's, or no proof that they are the same.
        Changed = 2,
        /// The response was short or malformed.
        Invalid = 3,
    }
}

/// Account evidence of a hosted file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Access {
    pub presence: Presence,
    /// When the publication or the last lookup that proved something ended.
    pub presence_at: Option<i64>,
    /// When a listing last named the file. It does not end a suspected or confirmed absence.
    pub listed_at: Option<i64>,
    /// When the first lookup of the current absence ended.
    pub missed_at: Option<i64>,
    /// Since when every lookup has said that the service cannot serve the file now.
    pub unavailable_at: Option<i64>,
    /// When a lookup last ended, whatever it proved.
    pub checked_at: Option<i64>,
    /// Why the last lookup proved nothing.
    pub check_reason: Option<String>,
    /// When the next lookup is due. A confirmed loss and a file closed as unowned have none.
    pub next_check_at: Option<i64>,
    /// When verified bytes were last read, to the hour; `None` when they never were.
    pub read_ok_at: Option<i64>,
    /// What that read was proved by.
    pub proof: Option<String>,
}

/// Bytes a reader waited for and did not get, until a verified read covers them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault {
    /// Of the latest failure, as `reason`.
    pub kind: FaultKind,
    pub reason: String,
    /// When it was first and last seen.
    pub at: i64,
    pub seen_at: i64,
    /// What failed, ascending; empty when that is not known for a failure since `at`. Only
    /// [`Db::clear_torrent_fault`] ends a fault without ranges.
    pub found: Vec<ByteRange>,
    /// What no verified read under `proof` has covered since.
    pub left: Vec<ByteRange>,
    pub proof: Option<String>,
}

/// The record of a hosted item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentFile {
    pub item: ItemId,
    pub job: JobId,
    pub manifest: Uuid,
    pub account: Uuid,
    pub info_hash: InfoHash,
    /// Its index in the torrent, when known.
    pub index: Option<u32>,
    /// Its full path in the torrent, `/`-separated.
    pub path: String,
    pub size: u64,
    pub remote_id: String,
    pub remote_file_id: String,
    /// The generation of the job that published this binding.
    pub generation: i64,
    pub handoff: HandoffState,
    pub access: Access,
    pub fault: Option<Fault>,
}

/// A lookup of one file at its account. It applies only to the binding it was made for and
/// when nothing newer is known.
#[derive(Clone, Copy, Debug)]
pub struct AccessCheck<'a> {
    pub generation: i64,
    pub started_at: i64,
    pub ended_at: i64,
    pub result: CheckResult<'a>,
}

#[derive(Clone, Copy, Debug)]
pub enum CheckResult<'a> {
    /// The account has this item with this file.
    Present,
    /// The account has it, but the service says that it cannot serve it now.
    Unavailable {
        reason: &'a str,
        /// When to look again, to spread the lookups over [`HOSTED_UNAVAILABLE_MS`].
        retry_at: Option<i64>,
    },
    /// The service answered that the account does not have it.
    Absent,
    /// Anything else, such as a timeout or a partial answer.
    Unclear {
        reason: &'a str,
        /// When the service allows another request.
        retry_at: Option<i64>,
    },
}

/// Bytes that arrived and were checked against the file.
#[derive(Clone, Copy, Debug)]
pub struct VerifiedRead<'a> {
    pub generation: i64,
    pub range: ByteRange,
    pub proof: &'a str,
    pub started_at: i64,
    pub at: i64,
}

/// A range a reader waited for that failed.
#[derive(Clone, Copy, Debug)]
pub struct FailedRead<'a> {
    pub generation: i64,
    /// Only what was asked for and not verified; `None` when the read never got that far. An
    /// empty range is no failure.
    pub range: Option<ByteRange>,
    /// The validator of the bytes read before it, if any.
    pub proof: Option<&'a str>,
    pub kind: FaultKind,
    pub reason: &'a str,
    pub at: i64,
}

/// One entry of an account listing.
#[derive(Clone, Copy, Debug)]
pub struct ListedMember<'a> {
    pub remote_id: &'a str,
    /// `None` when the listing vouches for every file of the item.
    pub remote_file_id: Option<&'a str>,
}

impl Access {
    /// The evidence after `check`; `None` when something newer is known already.
    fn after(&self, check: &AccessCheck<'_>) -> Option<Self> {
        // An inconclusive check counts as well: the two ran side by side.
        let known = self.presence_at.max(self.checked_at);
        if known.is_some_and(|at| check.started_at < at) {
            return None;
        }
        let mut next = Self {
            checked_at: Some(check.ended_at),
            check_reason: None,
            next_check_at: None,
            unavailable_at: None,
            ..self.clone()
        };
        let wait = |retry_at: Option<i64>| {
            let least = check.ended_at.saturating_add(HOSTED_RETRY_MS);
            Some(retry_at.map_or(least, |at| at.max(least)))
        };
        match check.result {
            CheckResult::Present => {
                next.presence = match self.presence {
                    Presence::Missing | Presence::Returned => Presence::Returned,
                    Presence::Unknown | Presence::Present | Presence::Suspected => {
                        Presence::Present
                    }
                };
                next.presence_at = Some(check.ended_at);
                next.missed_at = None;
            }
            CheckResult::Absent => {
                next.presence_at = Some(check.ended_at);
                match (self.presence, self.missed_at) {
                    (Presence::Missing, _) => {}
                    (Presence::Suspected, Some(first))
                        if check.started_at >= first.saturating_add(HOSTED_MISS_GAP_MS) =>
                    {
                        next.presence = Presence::Missing;
                    }
                    (Presence::Suspected, Some(first)) => {
                        next.next_check_at = Some(first.saturating_add(HOSTED_MISS_GAP_MS));
                    }
                    _ => {
                        next.presence = Presence::Suspected;
                        next.missed_at = Some(check.ended_at);
                        next.next_check_at =
                            Some(check.ended_at.saturating_add(HOSTED_MISS_GAP_MS));
                    }
                }
            }
            CheckResult::Unavailable { reason, retry_at } => {
                let since = self.unavailable_at.unwrap_or(check.ended_at);
                next.unavailable_at = Some(since);
                next.check_reason = Some(reason.to_owned());
                if check.started_at >= since.saturating_add(HOSTED_UNAVAILABLE_MS) {
                    next.presence = Presence::Missing;
                    next.presence_at = Some(check.ended_at);
                    next.missed_at = next.missed_at.or(Some(since));
                } else if self.presence != Presence::Missing {
                    next.next_check_at = wait(retry_at);
                }
            }
            CheckResult::Unclear { reason, retry_at } => {
                next.check_reason = Some(reason.to_owned());
                if self.presence != Presence::Missing {
                    next.next_check_at = wait(retry_at);
                }
            }
        }
        Some(next)
    }
}

impl Fault {
    /// The fault of a file that had none.
    fn first(failed: &FailedRead<'_>) -> Self {
        let found: Vec<ByteRange> = failed.range.into_iter().collect();
        Self {
            kind: failed.kind,
            reason: failed.reason.to_owned(),
            at: failed.at,
            seen_at: failed.at,
            left: found.clone(),
            found,
            proof: failed.proof.map(str::to_owned),
        }
    }

    /// The fault after another failure. Bytes read since no longer count once the file is
    /// served under another validator. A failure reported late only adds its range.
    fn with(mut self, failed: &FailedRead<'_>) -> Self {
        self.at = self.at.min(failed.at);
        if failed.at >= self.seen_at {
            let other = failed.proof.is_some() && self.proof.as_deref() != failed.proof;
            if other || failed.kind == FaultKind::Changed {
                self.left.clone_from(&self.found);
                self.proof = failed.proof.map(str::to_owned);
            }
            self.kind = failed.kind;
            failed.reason.clone_into(&mut self.reason);
            self.seen_at = failed.at;
        }
        match failed.range {
            // Without ranges already, one more says nothing about the rest.
            Some(_) if self.found.is_empty() => {}
            Some(range) => {
                add_range(&mut self.found, range);
                add_range(&mut self.left, range);
            }
            None => {
                self.found.clear();
                self.left.clear();
            }
        }
        self
    }

    /// The fault after verified bytes; `None` once they cover all of it.
    fn without(mut self, read: &VerifiedRead<'_>) -> Option<Self> {
        if self.found.is_empty() {
            return Some(self);
        }
        if self.proof.as_deref() != Some(read.proof) {
            self.left.clone_from(&self.found);
            self.proof = Some(read.proof.to_owned());
        }
        subtract_range(&mut self.left, read.range);
        (!self.left.is_empty()).then_some(self)
    }
}

/// Adds `range` to ascending, disjoint `ranges`.
fn add_range(ranges: &mut Vec<ByteRange>, range: ByteRange) {
    ranges.push(range);
    ranges.sort_unstable_by_key(|r| r.start);
    let mut joined: Vec<ByteRange> = Vec::with_capacity(ranges.len());
    for next in ranges.drain(..) {
        match joined.last_mut() {
            Some(last) if next.start <= last.end => last.end = last.end.max(next.end),
            _ => joined.push(next),
        }
    }
    while joined.len() > MAX_RANGES {
        let nearest = (1..joined.len())
            .min_by_key(|&i| joined[i].start - joined[i - 1].end)
            .unwrap_or(1);
        joined[nearest - 1].end = joined[nearest].end;
        joined.remove(nearest);
    }
    *ranges = joined;
}

/// Takes `range` out of ascending, disjoint `ranges`.
fn subtract_range(ranges: &mut Vec<ByteRange>, range: ByteRange) {
    let parts = std::mem::take(ranges);
    for part in parts {
        let before = ByteRange {
            start: part.start,
            end: part.end.min(range.start),
        };
        let after = ByteRange {
            start: part.start.max(range.end),
            end: part.end,
        };
        ranges.extend([before, after].into_iter().filter(|r| !r.is_empty()));
    }
}

/// `start-end` pairs with an exclusive end, comma-separated.
fn stored_ranges(ranges: &[ByteRange]) -> String {
    let mut out = String::new();
    for r in ranges {
        let comma = if out.is_empty() { "" } else { "," };
        // Writing to a `String` cannot fail.
        let _ = write!(out, "{comma}{}-{}", r.start, r.end);
    }
    out
}

fn ranges(stored: Option<String>) -> Result<Vec<ByteRange>, Error> {
    let stored = stored.unwrap_or_default();
    stored
        .split(',')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (start, end) = part.split_once('-')?;
            Some(ByteRange {
                start: start.parse().ok()?,
                end: end.parse().ok()?,
            })
        })
        .collect::<Option<_>>()
        .ok_or(Error::Corrupt("invalid fault ranges"))
}

#[derive(sqlx::FromRow)]
pub(super) struct FileRow {
    item_id: Uuid,
    job_id: Uuid,
    manifest_id: Uuid,
    account_id: Uuid,
    info_hash: String,
    file_index: Option<i32>,
    torrent_path: String,
    torrent_size: i64,
    remote_id: String,
    remote_file_id: String,
    generation: i64,
    handoff_state: i16,
    presence: i16,
    presence_at: Option<i64>,
    listed_at: Option<i64>,
    missed_at: Option<i64>,
    unavailable_at: Option<i64>,
    checked_at: Option<i64>,
    check_reason: Option<String>,
    next_check_at: Option<i64>,
    read_ok_at: Option<i64>,
    proof: Option<String>,
    fault: Option<i16>,
    fault_reason: Option<String>,
    fault_at: Option<i64>,
    fault_seen_at: Option<i64>,
    fault_found: Option<String>,
    fault_ranges: Option<String>,
    fault_proof: Option<String>,
}

impl TryFrom<FileRow> for TorrentFile {
    type Error = Error;

    fn try_from(r: FileRow) -> Result<Self, Error> {
        let fault = match (r.fault, r.fault_at) {
            (Some(kind), Some(at)) => Some(Fault {
                kind: kind.try_into()?,
                reason: r.fault_reason.unwrap_or_default(),
                at,
                seen_at: r.fault_seen_at.unwrap_or(at),
                found: ranges(r.fault_found)?,
                left: ranges(r.fault_ranges)?,
                proof: r.fault_proof,
            }),
            _ => None,
        };
        Ok(Self {
            item: ItemId(r.item_id),
            job: JobId(r.job_id),
            manifest: r.manifest_id,
            account: r.account_id,
            info_hash: info_hash(&r.info_hash)?,
            index: r.file_index.and_then(|i| u32::try_from(i).ok()),
            path: r.torrent_path,
            size: r.torrent_size.cast_unsigned(),
            remote_id: r.remote_id,
            remote_file_id: r.remote_file_id,
            generation: r.generation,
            handoff: r.handoff_state.try_into()?,
            access: Access {
                presence: r.presence.try_into()?,
                presence_at: r.presence_at,
                listed_at: r.listed_at,
                missed_at: r.missed_at,
                unavailable_at: r.unavailable_at,
                checked_at: r.checked_at,
                check_reason: r.check_reason,
                next_check_at: r.next_check_at,
                read_ok_at: r.read_ok_at,
                proof: r.proof,
            },
            fault,
        })
    }
}

macro_rules! select_files {
    ($filter:expr) => {
        concat!(
            "SELECT f.item_id, f.job_id, f.manifest_id, f.account_id, f.info_hash, f.file_index, \
             f.path AS torrent_path, f.size AS torrent_size, f.remote_id, f.remote_file_id, \
             f.generation, f.handoff_state, f.presence, f.presence_at, f.listed_at, f.missed_at, f.unavailable_at, \
             f.checked_at, f.check_reason, f.next_check_at, f.read_ok_at, f.proof, f.fault, \
             f.fault_reason, f.fault_at, f.fault_seen_at, f.fault_found, f.fault_ranges, \
             f.fault_proof FROM torrent_files f ",
            $filter
        )
    };
}
pub(super) use select_files;

const FILE: &str = select_files!("WHERE f.item_id = $1");
/// [`FILE`], keeping other writers of it out until the transaction ends (PostgreSQL).
const FILE_LOCKED: &str = select_files!("WHERE f.item_id = $1 FOR UPDATE");

/// Up to `$4` files of account `$1` after remote item `$2` and id `$3`.
pub(super) const OF_ACCOUNT: &str = select_files!(
    "WHERE f.account_id = $1 AND (f.remote_id, f.item_id) > ($2, $3) \
     ORDER BY f.remote_id, f.item_id LIMIT $4"
);

/// Up to `$2` files whose own lookup is due at `$1`.
pub(super) const DUE: &str = select_files!(concat!(
    "WHERE f.next_check_at IS NOT NULL AND f.next_check_at <= $1 AND f.handoff_state <> 3 \
     AND NOT ",
    account_held!("f.account_id"),
    " ORDER BY f.next_check_at, f.item_id LIMIT $2"
));

const SET_ACCESS: &str = "UPDATE torrent_files SET presence = $2, presence_at = $3, \
     missed_at = $4, checked_at = $5, check_reason = $6, next_check_at = $7, unavailable_at = $8 \
     WHERE item_id = $1";

const SET_READ: &str = "UPDATE torrent_files SET presence = $2, read_ok_at = $3, proof = $4 \
     WHERE item_id = $1";

const SET_FAULT: &str = "UPDATE torrent_files SET fault = $2, fault_reason = $3, fault_at = $4, \
     fault_seen_at = $5, fault_found = $6, fault_ranges = $7, fault_proof = $8 WHERE item_id = $1";

/// Binds fault `$fault` (an `Option<Fault>`) of item `$item` to [`SET_FAULT`].
macro_rules! bind_fault {
    ($item:expr, $fault:expr) => {{
        let fault: Option<&Fault> = $fault;
        sqlx::query(SET_FAULT)
            .bind($item.0)
            .bind(fault.map(|f| f.kind as i16))
            .bind(fault.map(|f| f.reason.clone()))
            .bind(fault.map(|f| f.at))
            .bind(fault.map(|f| f.seen_at))
            .bind(fault.map(|f| stored_ranges(&f.found)))
            .bind(fault.map(|f| stored_ranges(&f.left)))
            .bind(fault.and_then(|f| f.proof.clone()))
    }};
}

pub(super) fn files(rows: Vec<FileRow>) -> Result<Vec<TorrentFile>, Error> {
    rows.into_iter().map(TorrentFile::try_from).collect()
}

impl Db {
    const fn file_for_update(&self) -> &'static str {
        if self.is_postgres() {
            FILE_LOCKED
        } else {
            FILE
        }
    }

    /// The record of hosted item `id`; `None` for any other item.
    pub async fn torrent_file(&self, id: ItemId) -> Result<Option<TorrentFile>, Error> {
        let row: Option<FileRow> =
            on!(self, pool => sqlx::query_as(FILE).bind(id.0).fetch_optional(pool).await?);
        row.map(TorrentFile::try_from).transpose()
    }

    /// The records of the hosted items among `ids`, in no order.
    pub async fn torrent_files_of(&self, ids: &[ItemId]) -> Result<Vec<TorrentFile>, Error> {
        // Bounded `IN` lists, as in `legacy_external_ids`.
        const BATCH: usize = 500;
        let mut found = Vec::new();
        for batch in ids.chunks(BATCH) {
            let rows: Vec<FileRow> = on!(self, pool => {
                let mut sql = sqlx::QueryBuilder::new(select_files!("WHERE f.item_id IN ("));
                let mut list = sql.separated(", ");
                for id in batch {
                    list.push_bind(id.0);
                }
                sql.push(")");
                sql.build_query_as().persistent(false).fetch_all(pool).await?
            });
            found.extend(files(rows)?);
        }
        Ok(found)
    }

    /// The hosted items job `job` published that still exist, by path.
    pub async fn torrent_job_files(&self, job: JobId) -> Result<Vec<TorrentFile>, Error> {
        let sql = select_files!("WHERE f.job_id = $1 ORDER BY f.path");
        files(on!(self, pool => sqlx::query_as(sql).bind(job.0).fetch_all(pool).await?))
    }

    /// Up to `limit` hosted items of account `account` after `after`, the remote item and id
    /// of the last one before. The files of one remote item come together.
    pub async fn account_torrent_files(
        &self,
        account: Uuid,
        after: Option<(&str, ItemId)>,
        limit: i64,
    ) -> Result<Vec<TorrentFile>, Error> {
        // Every stored pair sorts after the empty text and the nil id.
        let (remote_id, item) = after.unwrap_or(("", ItemId::ROOT));
        files(on!(self, pool => sqlx::query_as(OF_ACCOUNT)
            .bind(account)
            .bind(remote_id)
            .bind(item.0)
            .bind(limit)
            .fetch_all(pool)
            .await?))
    }

    /// One page of the hosted items in trouble, by id, and how many there are: a fault, or
    /// an absence that is suspected, confirmed or not yet disproved by a read.
    pub async fn troubled_torrent_files(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<(Item, TorrentFile)>, u64), Error> {
        let sql = select_files!(
            "WHERE (f.fault IS NOT NULL OR f.presence > 1) ORDER BY f.item_id LIMIT $1 OFFSET $2"
        );
        let count = "SELECT COUNT(*) FROM torrent_files WHERE fault IS NOT NULL OR presence > 1";
        // One snapshot, so a file that recovers meanwhile leaves both.
        let (rows, total): (Vec<(FileRow, ItemRow)>, i64) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_read()).await?;
            let found: Vec<FileRow> = sqlx::query_as(sql)
                .bind(limit)
                .bind(offset)
                .fetch_all(&mut *tx)
                .await?;
            let mut rows = Vec::with_capacity(found.len());
            for row in found {
                let item: ItemRow = sqlx::query_as(select_items!("WHERE id = $1"))
                    .bind(row.item_id)
                    .fetch_one(&mut *tx)
                    .await?;
                rows.push((row, item));
            }
            let total = sqlx::query_scalar(count).fetch_one(&mut *tx).await?;
            tx.commit().await?;
            (rows, total)
        });
        let rows = rows
            .into_iter()
            .map(|(file, item)| Ok((item.try_into()?, file.try_into()?)))
            .collect::<Result<_, Error>>()?;
        Ok((rows, total.cast_unsigned()))
    }

    /// Up to `limit` files whose own lookup is due at `now`, longest due first. Files of an
    /// account that is held wait with it.
    pub async fn due_torrent_checks(
        &self,
        now: i64,
        limit: i64,
    ) -> Result<Vec<TorrentFile>, Error> {
        files(on!(self, pool => sqlx::query_as(DUE)
            .bind(now)
            .bind(limit)
            .fetch_all(pool)
            .await?))
    }

    /// Records what a page of account `account`'s listing begun at `started` named. It shows
    /// a file present that nothing was known about, as of `started`, so a lookup that ran
    /// meanwhile still counts; it never ends an absence. Returns how many files it named;
    /// none once another listing replaced it.
    pub async fn note_torrents_listed(
        &self,
        account: Uuid,
        started: i64,
        members: &[ListedMember<'_>],
        now: i64,
    ) -> Result<u64, Error> {
        const NAMED: &str = "SELECT item_id FROM torrent_files \
             WHERE account_id = $1 AND remote_id = $2 AND ($3 IS NULL OR remote_file_id = $3)";
        const LISTED: &str = "UPDATE torrent_files SET listed_at = $4, \
             presence_at = CASE WHEN presence = 0 THEN $3 ELSE presence_at END, \
             presence = CASE WHEN presence = 0 THEN 1 ELSE presence END \
             WHERE item_id = $1 AND account_id = $2 \
             AND EXISTS (SELECT 1 FROM debrid_accounts a \
                 WHERE a.id = $2 AND a.listing_started_at = $3)";
        let mut named = 0;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // In id order, as every writer of several files.
            let mut items = std::collections::BTreeSet::new();
            for member in members {
                let found: Vec<Uuid> = sqlx::query_scalar(NAMED)
                    .bind(account)
                    .bind(member.remote_id)
                    .bind(member.remote_file_id)
                    .fetch_all(&mut *tx)
                    .await?;
                items.extend(found);
            }
            for item in items {
                named += sqlx::query(LISTED)
                    .bind(item)
                    .bind(account)
                    .bind(started)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            }
            tx.commit().await?;
        });
        Ok(named)
    }

    /// Makes the lookup of hosted item `id` due at `at`, unless it is due before. `false`
    /// when there is no such file, or it is closed as unowned.
    pub async fn request_torrent_check(&self, id: ItemId, at: i64) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query(
            "UPDATE torrent_files SET next_check_at = CASE WHEN next_check_at < $2 \
             THEN next_check_at ELSE $2 END WHERE item_id = $1 AND handoff_state <> 3",
        )
        .bind(id.0)
        .bind(at)
        .execute(pool)
        .await?
        .rows_affected())
            > 0)
    }

    /// Applies a lookup of hosted item `id` and returns what is known now. `None`, changing
    /// nothing, when the file is gone or bound anew, or something newer is known.
    pub async fn record_torrent_check(
        &self,
        id: ItemId,
        check: &AccessCheck<'_>,
    ) -> Result<Option<Access>, Error> {
        let next = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let row: Option<FileRow> = sqlx::query_as(self.file_for_update())
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            let file = row.map(TorrentFile::try_from).transpose()?;
            let file = file.filter(|f| f.generation == check.generation);
            let closed = file.as_ref().is_some_and(|f| f.handoff == HandoffState::Unowned);
            let Some(mut next) = file.and_then(|f| f.access.after(check)) else {
                tx.rollback().await?;
                return Ok(None);
            };
            if closed {
                // Nobody asks again until it is imported, and that time counts for nothing.
                next.next_check_at = None;
                next.unavailable_at = None;
            }
            sqlx::query(SET_ACCESS)
                .bind(id.0)
                .bind(next.presence as i16)
                .bind(next.presence_at)
                .bind(next.missed_at)
                .bind(next.checked_at)
                .bind(&next.check_reason)
                .bind(next.next_check_at)
                .bind(next.unavailable_at)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            next
        });
        self.notify(Change::Torrents);
        Ok(Some(next))
    }

    /// Applies verified bytes of hosted item `id`: ends the part of a fault they cover, and
    /// proves a file that returned after a loss if the read began after it was found again.
    /// It never ends a suspected or confirmed absence, as an old link can outlive the file.
    /// A read older than the last one proves its bytes and nothing about the file now.
    /// Returns whether anything a person sees changed.
    pub async fn record_torrent_read(
        &self,
        id: ItemId,
        read: &VerifiedRead<'_>,
    ) -> Result<bool, Error> {
        let proves = |f: &TorrentFile| {
            f.access.presence == Presence::Returned
                && f.access.presence_at.is_none_or(|at| read.started_at >= at)
        };
        // Playback reports every range, and most change nothing.
        let Some(known) = self.torrent_file(id).await? else {
            return Ok(false);
        };
        let noted = known
            .access
            .read_ok_at
            .is_some_and(|at| read.at < at.saturating_add(READ_NOTE_MS))
            && known.access.proof.as_deref() == Some(read.proof);
        if known.generation != read.generation
            || (noted && known.fault.is_none() && !proves(&known))
        {
            return Ok(false);
        }
        let changed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let row: Option<FileRow> = sqlx::query_as(self.file_for_update())
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            let file = row.map(TorrentFile::try_from).transpose()?;
            let Some(file) = file.filter(|f| f.generation == read.generation) else {
                tx.rollback().await?;
                return Ok(false);
            };
            let presence = if proves(&file) { Presence::Present } else { file.access.presence };
            let newest = file.access.read_ok_at.is_none_or(|at| read.at >= at);
            // A failure seen after this read began is newer evidence, and so is a newer read
            // of another version.
            let fault = match &file.fault {
                Some(fault)
                    if fault.seen_at <= read.started_at
                        && (newest || fault.proof.as_deref() == Some(read.proof)) =>
                {
                    fault.clone().without(read)
                }
                fault => fault.clone(),
            };
            let (read_ok_at, proof) = if newest {
                (Some(read.at), Some(read.proof))
            } else {
                (file.access.read_ok_at, file.access.proof.as_deref())
            };
            sqlx::query(SET_READ)
                .bind(id.0)
                .bind(presence as i16)
                .bind(read_ok_at)
                .bind(proof)
                .execute(&mut *tx)
                .await?;
            if fault != file.fault {
                bind_fault!(id, fault.as_ref()).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            presence != file.access.presence || fault != file.fault
        });
        if changed {
            self.notify(Change::Torrents);
        }
        Ok(changed)
    }

    /// Records a range of hosted item `id` that a reader waited for and did not get. One
    /// without a range makes the whole fault one without ranges. `false`, changing nothing, when the file is gone or bound anew, or the
    /// range is empty.
    pub async fn record_torrent_fault(
        &self,
        id: ItemId,
        failed: &FailedRead<'_>,
    ) -> Result<bool, Error> {
        if failed.range.is_some_and(ByteRange::is_empty) {
            return Ok(false);
        }
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let row: Option<FileRow> = sqlx::query_as(self.file_for_update())
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            let file = row.map(TorrentFile::try_from).transpose()?;
            let Some(file) = file.filter(|f| f.generation == failed.generation) else {
                tx.rollback().await?;
                return Ok(false);
            };
            let fault = match file.fault {
                Some(fault) => fault.with(failed),
                None => Fault::first(failed),
            };
            bind_fault!(id, Some(&fault)).execute(&mut *tx).await?;
            tx.commit().await?;
        });
        self.notify(Change::Torrents);
        Ok(true)
    }

    /// Ends the fault of hosted item `id` that has no known range, after the head, middle
    /// and tail were read and verified from `started_at` on. `false` when there is none
    /// such, or it was seen again since.
    pub async fn clear_torrent_fault(
        &self,
        id: ItemId,
        generation: i64,
        started_at: i64,
    ) -> Result<bool, Error> {
        const CLEAR: &str = "UPDATE torrent_files SET fault = NULL, fault_reason = NULL, \
             fault_at = NULL, fault_seen_at = NULL, fault_found = NULL, fault_ranges = NULL, \
             fault_proof = NULL WHERE item_id = $1 AND generation = $2 AND fault IS NOT NULL \
             AND COALESCE(fault_found, '') = '' AND fault_seen_at <= $3";
        let cleared = on!(self, pool => sqlx::query(CLEAR)
            .bind(id.0)
            .bind(generation)
            .bind(started_at)
            .execute(pool)
            .await?
            .rows_affected())
            > 0;
        if cleared {
            self.notify(Change::Torrents);
        }
        Ok(cleared)
    }

    /// Closes hosted items no Arr will take as unowned: those still pending without an
    /// owner, a link hold or a replacement hold, whose job ended and is no longer offered.
    /// Their lookups stop; after a later proved import the next listing resumes them.
    /// Returns how many it closed.
    pub async fn close_torrent_handoffs(&self, ids: &[ItemId]) -> Result<u64, Error> {
        const CLOSE: &str = "UPDATE torrent_files SET handoff_state = 3, next_check_at = NULL, \
             unavailable_at = NULL \
             WHERE item_id = $1 AND handoff_state = 0 \
             AND EXISTS (SELECT 1 FROM torrent_jobs j WHERE j.id = torrent_files.job_id \
                 AND j.state >= 6 AND NOT j.client_visible) \
             AND NOT EXISTS (SELECT 1 FROM arr_owners o WHERE o.item_id = $1) \
             AND NOT EXISTS (SELECT 1 FROM arr_link_holds h WHERE h.item_id = $1) \
             AND NOT EXISTS (SELECT 1 FROM replacement_holds h WHERE h.item_id = $1)";
        let mut closed = 0;
        let ids: std::collections::BTreeSet<Uuid> = ids.iter().map(|id| id.0).collect();
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_owned!(self, tx, &ids);
            for id in ids {
                closed += sqlx::query(CLOSE).bind(id).execute(&mut *tx).await?.rows_affected();
            }
            tx.commit().await?;
        });
        if closed > 0 {
            self.notify(Change::Torrents);
        }
        Ok(closed)
    }

    /// Deletes hosted item `id`, and its job folder with the last file, if nothing in the
    /// database needs it anymore, checked in the same transaction: its binding is still
    /// `generation`, its import is settled, no Arr owns, links to or holds it, and its job
    /// ended and is on no list. `in_use` says whether a reader has it open; the caller has
    /// checked that no library pointer leads to it.
    pub async fn delete_settled_torrent_file(
        &self,
        id: ItemId,
        generation: i64,
        in_use: impl Fn() -> bool,
    ) -> Result<bool, Error> {
        const FREE: &str = "SELECT EXISTS (SELECT 1 FROM torrent_files f \
             JOIN torrent_jobs j ON j.id = f.job_id \
             WHERE f.item_id = $1 AND f.generation = $2 AND f.handoff_state IN (2, 3) \
             AND j.state >= 6 AND NOT j.client_visible AND NOT j.history_visible \
             AND NOT EXISTS (SELECT 1 FROM arr_owners o WHERE o.item_id = $1) \
             AND NOT EXISTS (SELECT 1 FROM arr_link_holds h WHERE h.item_id = $1) \
             AND NOT EXISTS (SELECT 1 FROM replacement_holds h WHERE h.item_id = $1))";
        let deleted = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_subtree!(self, tx, id.0);
            let free: bool = sqlx::query_scalar(FREE)
                .bind(id.0)
                .bind(generation)
                .fetch_one(&mut *tx)
                .await?;
            let mut deleted = false;
            if free && !in_use() {
                delete_subtree!(self, tx, id.0);
                // A reader that opened it during the delete keeps it.
                deleted = !in_use();
            }
            if deleted {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            deleted
        });
        if deleted {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::Torrents);
        }
        Ok(deleted)
    }

    /// Ids of the hosted items in the tree.
    pub async fn hosted_items(&self) -> Result<Vec<ItemId>, Error> {
        let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT id FROM items WHERE kind = 4",
        )
        .fetch_all(pool)
        .await?);
        Ok(ids.into_iter().map(ItemId).collect())
    }

    /// Ids of hosted items that are gone. A library pointer to one is left for a person: it
    /// is not a dead Usenet link.
    pub async fn retired_hosted_items(&self) -> Result<Vec<ItemId>, Error> {
        let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(
            "SELECT item_id FROM retired_hosted_items",
        )
        .fetch_all(pool)
        .await?);
        Ok(ids.into_iter().map(ItemId).collect())
    }
}
