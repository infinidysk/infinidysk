//! What the checks of hosted files and their cleanup ask: how each file is doing, which
//! one to look up next, and which one nothing needs any more.

use infinidysk_core::ItemId;
use uuid::Uuid;

use super::files::{FileRow, LISTED_BATCH, file_columns, files, select_files};
use super::{Presence, TorrentFile, stored};
use crate::{Db, Error, Item, ItemRow, Pool, on};

stored! {
    /// How a hosted file is doing, by the worst that is known about it. It leaves out the
    /// account: a file of one that serves nothing cannot be read, whatever this says.
    HostedState, "unknown state of a hosted file", {
        /// Nothing speaks against it.
        Available = 0,
        /// Lookups found it absent, far enough apart, or nobody could serve it for a day.
        Missing = 1,
        /// One lookup found it absent.
        Suspected = 2,
        /// Bytes a reader waited for did not come, and no verified read covered them since.
        ReadFailed = 3,
        /// The service says that it cannot serve the file now.
        Unavailable = 4,
        /// Found again after it was missing; a read has to prove it.
        Returned = 5,
        /// The last lookup proved nothing.
        Unknown = 6,
        /// Nothing is known yet.
        Unchecked = 7,
    }
}

/// [`HostedState`] of a row of `torrent_files`. [`TorrentFile::state`] is the same rule.
macro_rules! state {
    () => {
        "(CASE WHEN presence = 3 THEN 1 WHEN presence = 2 THEN 2 WHEN fault IS NOT NULL THEN 3 \
         WHEN unavailable_at IS NOT NULL THEN 4 WHEN presence = 4 THEN 5 \
         WHEN check_reason IS NOT NULL THEN 6 WHEN presence = 0 THEN 7 ELSE 0 END)"
    };
}

/// States 1 to 6 of [`HostedState`], in the words of the index `torrent_files_attention`.
macro_rules! attention {
    () => {
        "(fault IS NOT NULL OR presence > 1 OR check_reason IS NOT NULL)"
    };
}
pub(super) use {attention, state};

/// A hosted item with its record, for [`HostedRow`].
macro_rules! select_hosted {
    ($more:literal, $filter:expr) => {
        concat!(
            "SELECT i.id, i.parent_id, i.name, i.path, i.kind, i.size, i.meta_blob, i.nzb_blob, \
             i.created_at, i.release_date, i.health_state, i.encrypted, ",
            file_columns!(),
            $more,
            " FROM torrent_files f JOIN items i ON i.id = f.item_id ",
            $filter
        )
    };
}

#[derive(sqlx::FromRow)]
struct HostedRow {
    #[sqlx(flatten)]
    item: ItemRow,
    #[sqlx(flatten)]
    file: FileRow,
}

impl TryFrom<HostedRow> for (Item, TorrentFile) {
    type Error = Error;

    fn try_from(r: HostedRow) -> Result<Self, Error> {
        Ok((r.item.try_into()?, r.file.try_into()?))
    }
}

#[derive(sqlx::FromRow)]
struct SettledRow {
    #[sqlx(flatten)]
    hosted: HostedRow,
    unused_at: Option<i64>,
    unused_seen_at: Option<i64>,
}

impl TorrentFile {
    /// The worst that is known about the file.
    #[must_use]
    pub const fn state(&self) -> HostedState {
        match self.access.presence {
            Presence::Missing => HostedState::Missing,
            Presence::Suspected => HostedState::Suspected,
            _ if self.fault.is_some() => HostedState::ReadFailed,
            _ if self.access.unavailable_at.is_some() => HostedState::Unavailable,
            Presence::Returned => HostedState::Returned,
            _ if self.access.check_reason.is_some() => HostedState::Unknown,
            Presence::Unknown => HostedState::Unchecked,
            Presence::Present => HostedState::Available,
        }
    }
}

/// How many files of an account are in one state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostedCount {
    pub account: Uuid,
    pub state: HostedState,
    pub files: u64,
}

/// Which files [`Db::hosted_attention`] lists.
#[derive(Clone, Copy, Debug, Default)]
pub struct Attention {
    pub account: Option<Uuid>,
    /// One state; without it every state but [`HostedState::Available`] and
    /// [`HostedState::Unchecked`].
    pub state: Option<HostedState>,
    pub limit: i64,
    pub offset: i64,
}

/// A hosted file whose import is settled and that nothing in the database needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettledFile {
    pub item: Item,
    pub file: TorrentFile,
    /// When cleanup first and last found that nothing uses it.
    pub unused: Option<(i64, i64)>,
}

/// Up to `$3` files of account `$1` whose own lookup is due at `$2`.
pub(super) const ACCOUNT_DUE: &str = select_files!(
    "WHERE f.account_id = $1 AND f.next_check_at IS NOT NULL AND f.next_check_at <= $2 \
     AND f.handoff_state <> 3 ORDER BY f.next_check_at, f.item_id LIMIT $3"
);

/// The file of account `$1` that was looked up the longest ago, before `$2`. A confirmed loss
/// is asked about again only when a person wants to know.
pub(super) const STALEST: &str = select_files!(
    "WHERE f.account_id = $1 AND f.handoff_state <> 3 AND f.presence <> 3 \
     AND COALESCE(f.checked_at, f.presence_at, 0) < $2 \
     ORDER BY COALESCE(f.checked_at, f.presence_at, 0), f.item_id LIMIT 1"
);

/// Up to `$3` files after `$1` whose import is still open although their job ended and was
/// taken off its client's list before `$2`.
pub(super) const OPEN: &str = select_files!(
    "JOIN torrent_jobs j ON j.id = f.job_id WHERE f.handoff_state = 0 AND f.item_id > $1 \
     AND j.state >= 6 AND NOT j.client_visible AND j.updated_at < $2 \
     ORDER BY f.item_id LIMIT $3"
);

/// Up to `$2` files after `$1` that meet every condition the database knows of
/// [`Db::delete_settled_torrent_file`].
pub(super) const SETTLED: &str = select_hosted!(
    ", f.unused_at, f.unused_seen_at",
    "JOIN torrent_jobs j ON j.id = f.job_id \
     WHERE f.handoff_state IN (2, 3) AND f.item_id > $1 \
     AND j.state >= 6 AND NOT j.client_visible AND NOT j.history_visible \
     AND NOT EXISTS (SELECT 1 FROM arr_owners o WHERE o.item_id = f.item_id) \
     AND NOT EXISTS (SELECT 1 FROM arr_link_holds h WHERE h.item_id = f.item_id) \
     AND NOT EXISTS (SELECT 1 FROM replacement_holds h WHERE h.item_id = f.item_id) \
     ORDER BY f.item_id LIMIT $2"
);

/// Whether an unused file of a run at `$3` was already found so before: `$4` is the oldest
/// time that still counts.
const NOTE_UNUSED: &str = "UPDATE torrent_files SET \
     unused_at = CASE WHEN unused_at IS NOT NULL AND unused_seen_at >= $4 THEN unused_at \
         ELSE $3 END, \
     unused_seen_at = $3 \
     WHERE item_id = $1 AND generation = $2 AND handoff_state IN (2, 3)";

impl Db {
    /// Whether there is any hosted file.
    pub async fn has_hosted_files(&self) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM torrent_files)",
        )
        .fetch_one(pool)
        .await?))
    }

    /// How many files of account `account` get routine lookups. A confirmed loss and a file
    /// closed without an owner do not.
    pub async fn watched_torrent_files(&self, account: Uuid) -> Result<u64, Error> {
        let files: i64 = on!(self, pool => sqlx::query_scalar(
            "SELECT COUNT(*) FROM torrent_files \
             WHERE account_id = $1 AND handoff_state <> 3 AND presence <> 3",
        )
        .bind(account)
        .fetch_one(pool)
        .await?);
        Ok(files.cast_unsigned())
    }

    /// Whether account `account` has a file to look after, also one that is lost and may
    /// come back.
    pub async fn has_files_at(&self, account: Uuid) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM torrent_files \
             WHERE account_id = $1 AND handoff_state <> 3)",
        )
        .bind(account)
        .fetch_one(pool)
        .await?))
    }

    /// Every hosted item, with its path.
    pub async fn hosted_paths(&self) -> Result<Vec<(ItemId, String)>, Error> {
        let rows: Vec<(Uuid, String)> = on!(self, pool => sqlx::query_as(
            "SELECT i.id, i.path FROM torrent_files f JOIN items i ON i.id = f.item_id",
        )
        .fetch_all(pool)
        .await?);
        Ok(rows
            .into_iter()
            .map(|(id, path)| (ItemId(id), path))
            .collect())
    }

    /// Up to `limit` files of `account` whose own lookup is due at `now`, longest due first.
    pub async fn due_account_checks(
        &self,
        account: Uuid,
        now: i64,
        limit: i64,
    ) -> Result<Vec<TorrentFile>, Error> {
        files(on!(self, pool => sqlx::query_as(ACCOUNT_DUE)
            .bind(account)
            .bind(now)
            .bind(limit)
            .fetch_all(pool)
            .await?))
    }

    /// The file of `account` nobody has looked up for the longest time, if that was before
    /// `before`.
    pub async fn stalest_torrent_file(
        &self,
        account: Uuid,
        before: i64,
    ) -> Result<Option<TorrentFile>, Error> {
        let row: Option<FileRow> = on!(self, pool => sqlx::query_as(STALEST)
            .bind(account)
            .bind(before)
            .fetch_optional(pool)
            .await?);
        row.map(TorrentFile::try_from).transpose()
    }

    /// The files `account` serves from any of the remote items `remotes`, in no order.
    pub async fn remote_torrent_files(
        &self,
        account: Uuid,
        remotes: &[&str],
    ) -> Result<Vec<TorrentFile>, Error> {
        // Bounded `IN` lists, as in `torrent_files_of`.
        const BATCH: usize = 500;
        let mut found = Vec::new();
        for batch in remotes.chunks(BATCH) {
            let rows: Vec<FileRow> = on!(self, pool => {
                let mut sql = sqlx::QueryBuilder::new(select_files!("WHERE f.account_id = "));
                sql.push_bind(account).push(" AND f.remote_id IN (");
                let mut list = sql.separated(", ");
                for &remote in batch {
                    list.push_bind(remote);
                }
                sql.push(")");
                sql.build_query_as().persistent(false).fetch_all(pool).await?
            });
            found.extend(files(rows)?);
        }
        Ok(found)
    }

    /// Records that a page of `account`'s listing begun at `started` named the remote items
    /// `remotes`, where that proves nothing about their files: the files need no lookup of
    /// their own for being left out, and nothing else changes. Returns how many files those
    /// are; none once another listing replaced it.
    pub async fn note_remotes_listed(
        &self,
        account: Uuid,
        started: i64,
        remotes: &[&str],
        now: i64,
    ) -> Result<u64, Error> {
        const LISTED: &str = "UPDATE torrent_files SET listed_at = $4 \
             WHERE item_id = $1 AND account_id = $2 \
             AND EXISTS (SELECT 1 FROM debrid_accounts a \
                 WHERE a.id = $2 AND a.listing_started_at = $3)";
        // Bounded `IN` lists, as in `remote_torrent_files`.
        const REMOTES: usize = 500;
        // In id order, as every writer of several files.
        let mut items = std::collections::BTreeSet::new();
        for batch in remotes.chunks(REMOTES) {
            let found: Vec<Uuid> = on!(self, pool => {
                let mut sql =
                    sqlx::QueryBuilder::new("SELECT item_id FROM torrent_files WHERE account_id = ");
                sql.push_bind(account).push(" AND remote_id IN (");
                let mut list = sql.separated(", ");
                for &remote in batch {
                    list.push_bind(remote);
                }
                sql.push(")");
                sql.build_query_scalar().persistent(false).fetch_all(pool).await?
            });
            items.extend(found);
        }
        let items: Vec<Uuid> = items.into_iter().collect();
        let mut listed = 0;
        on!(self, pool => for batch in items.chunks(LISTED_BATCH) {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            for item in batch {
                listed += sqlx::query(LISTED)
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
        Ok(listed)
    }

    /// How many files of each account are in each state; states without files are left out.
    pub async fn hosted_counts(&self) -> Result<Vec<HostedCount>, Error> {
        const SQL: &str = concat!(
            "SELECT account_id, CAST(",
            state!(),
            " AS SMALLINT) AS state, COUNT(*) FROM torrent_files \
             GROUP BY account_id, state ORDER BY account_id, state"
        );
        let rows: Vec<(Uuid, i16, i64)> =
            on!(self, pool => sqlx::query_as(SQL).fetch_all(pool).await?);
        rows.into_iter()
            .map(|(account, state, files)| {
                Ok(HostedCount {
                    account,
                    state: state.try_into()?,
                    files: files.cast_unsigned(),
                })
            })
            .collect()
    }

    /// How many watched files of `account` nobody has looked at since `before`. A listing
    /// counts as a look only when `listing` says that it proves something there.
    pub async fn overdue_torrent_files(
        &self,
        account: Uuid,
        before: i64,
        listing: bool,
    ) -> Result<u64, Error> {
        const SQL: &str = "SELECT COUNT(*) FROM torrent_files \
             WHERE account_id = $1 AND handoff_state <> 3 AND presence <> 3 \
             AND COALESCE(checked_at, presence_at, 0) < $2 AND COALESCE(presence_at, 0) < $2 \
             AND NOT ($3 AND COALESCE(listed_at, 0) >= $2)";
        let files: i64 = on!(self, pool => sqlx::query_scalar(SQL)
            .bind(account)
            .bind(before)
            .bind(listing)
            .fetch_one(pool)
            .await?);
        Ok(files.cast_unsigned())
    }

    /// One page of the hosted files with something to tell a person, the worst state first,
    /// and how many there are.
    pub async fn hosted_attention(
        &self,
        query: &Attention,
    ) -> Result<(Vec<(Item, TorrentFile)>, u64), Error> {
        const PAGE: &str = select_hosted!(
            "",
            concat!(
                "WHERE ",
                attention!(),
                " AND ($1 IS NULL OR account_id = $1) AND ($2 IS NULL OR ",
                state!(),
                " = $2) ORDER BY ",
                state!(),
                ", item_id LIMIT $3 OFFSET $4"
            )
        );
        const COUNT: &str = concat!(
            "SELECT COUNT(*) FROM torrent_files WHERE ",
            attention!(),
            " AND ($1 IS NULL OR account_id = $1) AND ($2 IS NULL OR ",
            state!(),
            " = $2)"
        );
        let state = query.state.map(|s| s as i16);
        // One snapshot, so a file that recovers meanwhile leaves both.
        let (rows, total): (Vec<HostedRow>, i64) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_read()).await?;
            let rows = sqlx::query_as(PAGE)
                .bind(query.account)
                .bind(state)
                .bind(query.limit)
                .bind(query.offset)
                .fetch_all(&mut *tx)
                .await?;
            let total = sqlx::query_scalar(COUNT)
                .bind(query.account)
                .bind(state)
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            (rows, total)
        });
        let rows = rows.into_iter().map(TryInto::try_into);
        Ok((rows.collect::<Result<_, Error>>()?, total.cast_unsigned()))
    }

    /// Up to `limit` files after `after`, by id, whose import is still open although their
    /// job ended and no client was offered it since `before`. Close them with
    /// [`Db::close_torrent_handoffs`] once no Arr can import them.
    pub async fn open_torrent_handoffs(
        &self,
        after: ItemId,
        before: i64,
        limit: i64,
    ) -> Result<Vec<TorrentFile>, Error> {
        files(on!(self, pool => sqlx::query_as(OPEN)
            .bind(after.0)
            .bind(before)
            .bind(limit)
            .fetch_all(pool)
            .await?))
    }

    /// Up to `limit` files after `after`, by id, that nothing in the database needs. A
    /// library pointer or a reader still can.
    pub async fn settled_torrent_files(
        &self,
        after: ItemId,
        limit: i64,
    ) -> Result<Vec<SettledFile>, Error> {
        let rows: Vec<SettledRow> = on!(self, pool => sqlx::query_as(SETTLED)
            .bind(after.0)
            .bind(limit)
            .fetch_all(pool)
            .await?);
        rows.into_iter()
            .map(|r| {
                let (item, file) = r.hosted.try_into()?;
                Ok(SettledFile {
                    item,
                    file,
                    unused: r.unused_at.zip(r.unused_seen_at),
                })
            })
            .collect()
    }

    /// Records what a cleanup run at `now` found: nothing uses `unused` (each with its
    /// generation), and what is not among them starts over the next time it is found so. A
    /// finding older than `stale_before` starts over as well. It writes in batches, so that a
    /// large library does not keep other writers waiting; what a run that stopped in between
    /// noted stays true.
    pub async fn note_unused_torrent_files(
        &self,
        unused: &[(ItemId, i64)],
        now: i64,
        stale_before: i64,
    ) -> Result<(), Error> {
        const BATCH: usize = 500;
        const NOTED: &str = "SELECT item_id FROM torrent_files \
             WHERE unused_at IS NOT NULL ORDER BY item_id";
        const FORGET: &str = "UPDATE torrent_files SET unused_at = NULL, unused_seen_at = NULL \
             WHERE item_id = $1";
        // In id order, as every writer of several files.
        let unused: std::collections::BTreeMap<Uuid, i64> = unused
            .iter()
            .map(|(id, generation)| (id.0, *generation))
            .collect();
        on!(self, pool => {
            let noted: Vec<Uuid> = sqlx::query_scalar(NOTED).fetch_all(pool).await?;
            let all: std::collections::BTreeSet<Uuid> =
                noted.into_iter().chain(unused.keys().copied()).collect();
            let all: Vec<Uuid> = all.into_iter().collect();
            for batch in all.chunks(BATCH) {
                let mut tx = pool.begin_with(self.begin_write()).await?;
                for id in batch {
                    if let Some(generation) = unused.get(id) {
                        sqlx::query(NOTE_UNUSED)
                            .bind(id)
                            .bind(generation)
                            .bind(now)
                            .bind(stale_before)
                            .execute(&mut *tx)
                            .await?;
                    } else {
                        sqlx::query(FORGET).bind(id).execute(&mut *tx).await?;
                    }
                }
                tx.commit().await?;
            }
        });
        Ok(())
    }
}
