//! The debrid logins: which provider user each is, whether it may be used, and how far a
//! listing of its content got.

use std::fmt;

use uuid::Uuid;

use super::stored;
use crate::{Change, Db, Error, Pool, on};

stored! {
    /// Whether work on an account may go on.
    AccountState, "unknown debrid account state", {
        Ready = 0,
        /// The service refused the token.
        Unauthorized = 1,
        /// The plan ended or does not cover this.
        Plan = 2,
        /// Out of quota or slots: no new downloads until `retry_at`; the rest goes on.
        Quota = 3,
        /// Switched off in the settings.
        Disabled = 4,
    }
}

#[derive(sqlx::FromRow)]
struct AccountRow {
    id: Uuid,
    service: String,
    identity: String,
    verified_at: i64,
    token_digest: Option<String>,
    state: i16,
    state_reason: Option<String>,
    state_at: i64,
    retry_at: Option<i64>,
    listed_at: Option<i64>,
    listing_started_at: Option<i64>,
    listing_cursor: Option<String>,
}

/// One debrid login. It outlives its settings entry, because its files name it.
#[derive(Clone, PartialEq, Eq)]
pub struct DebridAccount {
    pub id: Uuid,
    pub service: String,
    /// Hex SHA-256 of the service and its user id.
    pub identity: String,
    /// When the service last confirmed the user.
    pub verified_at: i64,
    /// Hex SHA-256 of the token it confirmed then. `state` says nothing about any other
    /// token, such as one the settings got since.
    pub token_digest: Option<String>,
    pub state: AccountState,
    pub state_reason: Option<String>,
    /// Since when it is in `state`.
    pub state_at: i64,
    /// When a quota returns, which ends that hold by itself. In any other state when the
    /// account is looked at next, which ends nothing.
    pub retry_at: Option<i64>,
    /// When the last complete listing ended.
    pub listed_at: Option<i64>,
    /// When the listing under way began, and where it continues.
    pub listing_started_at: Option<i64>,
    pub listing_cursor: Option<String>,
}

/// Without what the provider user or the token could be found by.
impl fmt::Debug for DebridAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DebridAccount")
            .field("id", &self.id)
            .field("service", &self.service)
            .field("verified_at", &self.verified_at)
            .field("state", &self.state)
            .field("state_reason", &self.state_reason)
            .field("state_at", &self.state_at)
            .field("retry_at", &self.retry_at)
            .field("listed_at", &self.listed_at)
            .field("listing_started_at", &self.listing_started_at)
            .field("listing_cursor", &self.listing_cursor)
            .finish_non_exhaustive()
    }
}

impl TryFrom<AccountRow> for DebridAccount {
    type Error = Error;

    fn try_from(r: AccountRow) -> Result<Self, Error> {
        Ok(Self {
            id: r.id,
            service: r.service,
            identity: r.identity,
            verified_at: r.verified_at,
            token_digest: r.token_digest,
            state: r.state.try_into()?,
            state_reason: r.state_reason,
            state_at: r.state_at,
            retry_at: r.retry_at,
            listed_at: r.listed_at,
            listing_started_at: r.listing_started_at,
            listing_cursor: r.listing_cursor,
        })
    }
}

/// What [`Db::verify_debrid_account`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountBinding {
    /// The account is this provider user, new or as before.
    Bound,
    /// This id belongs to another provider user. Nothing changed.
    OtherUser,
    /// The id is new, and the provider user is already account `0`; use that id. Nothing
    /// changed.
    Known(Uuid),
}

/// What an account serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct AccountFiles {
    pub account: Uuid,
    pub files: i64,
    /// The files a person can do something about: missing, returned, or a read of them
    /// failed. [`Db::hosted_attention`] also lists those that only wait for another lookup.
    pub troubled: i64,
}

macro_rules! select_accounts {
    ($filter:literal) => {
        concat!(
            "SELECT id, service, identity, verified_at, token_digest, state, state_reason, \
             state_at, retry_at, \
             listed_at, listing_started_at, listing_cursor FROM debrid_accounts ",
            $filter
        )
    };
}

/// Files and files in trouble per account. Two counts over two indexes, so that no row of a
/// healthy file is read. Without `MATERIALIZED`, SQLite groups the troubled files over the
/// index of all files.
pub(super) const ACCOUNT_FILES: &str = concat!(
    "WITH troubled AS MATERIALIZED (SELECT account_id FROM torrent_files WHERE ",
    super::health::attention!(),
    // 1 is `Missing`, 3 is `ReadFailed`, 5 is `Returned`.
    " AND ",
    super::health::state!(),
    " IN (1, 3, 5)) SELECT f.account_id AS account, f.files, \
         (SELECT COUNT(*) FROM troubled t WHERE t.account_id = f.account_id) AS troubled \
     FROM (SELECT account_id, COUNT(*) AS files FROM torrent_files GROUP BY account_id) f \
     ORDER BY f.account_id"
);

/// Starts the clocks of the resolving and downloading jobs of account `$1` again at `$2`. With
/// `account_id = $1`, SQLite would read every job the account ever had, not the active ones.
pub(super) const RESUME: &str = "UPDATE torrent_jobs SET progress_at = $2 \
     WHERE state < 6 AND state IN (2, 3) AND NOT account_id <> $1";

/// Ends the jobs of account `$1`, which serves no more reads, that read back and are on no
/// list, as if they were removed now: nobody else can, and until then their folders cannot be
/// deleted. One without a folder was cancelled when it left the lists. The account is compared
/// as in [`RESUME`].
pub(super) const END_HIDDEN: &str = "UPDATE torrent_jobs \
     SET state = 7, finished_at = $2, updated_at = $2 \
     WHERE state < 6 AND state = 5 AND NOT account_id <> $1 \
     AND NOT client_visible AND NOT history_visible";

/// Files of account `$1` that need a lookup after its complete listing begun at `$2`: it did
/// not name them, or their last lookup left a doubt and none is set, as after an import of a
/// file that was closed. One closed as unowned (`handoff_state` 3) is not looked after, and a
/// confirmed loss (`presence` 3) needs a person.
macro_rules! unanswered {
    () => {
        "account_id = $1 AND next_check_at IS NULL AND presence <> 3 AND handoff_state <> 3 \
         AND (presence = 2 OR unavailable_at IS NOT NULL \
             OR (COALESCE(listed_at, 0) < $2 AND COALESCE(presence_at, 0) < $2 \
                 AND COALESCE(checked_at, 0) < $2))"
    };
}

impl Db {
    /// Records that the service just confirmed account `id` as the user behind `identity`,
    /// for the token with hex SHA-256 `token_digest`, which is stored with every
    /// [`AccountBinding::Bound`] and never otherwise. A new account starts ready; an
    /// existing one keeps its state, which the caller ends with
    /// [`Db::set_debrid_account_state`]. A token of another user changes nothing.
    pub async fn verify_debrid_account(
        &self,
        id: Uuid,
        service: &str,
        identity: &str,
        token_digest: &str,
        now: i64,
    ) -> Result<AccountBinding, Error> {
        const ADD: &str = "INSERT INTO debrid_accounts \
                 (id, service, identity, token_digest, verified_at, state, state_at) \
             VALUES ($1, $2, $3, $4, $5, 0, $5) ON CONFLICT DO NOTHING";
        let postgres = self.is_postgres();
        let binding = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                // The reads below must see a row the insert waited for.
                sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                    .execute(&mut *tx).await?;
            }
            let added = sqlx::query(ADD)
                .bind(id)
                .bind(service)
                .bind(identity)
                .bind(token_digest)
                .bind(now)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if added == 0 {
                // Whose id this is comes first: the token may be of another known user.
                let user: Option<String> =
                    sqlx::query_scalar("SELECT identity FROM debrid_accounts WHERE id = $1")
                        .bind(id)
                        .fetch_optional(&mut *tx)
                        .await?;
                if let Some(user) = &user {
                    if user != identity {
                        tx.rollback().await?;
                        return Ok(AccountBinding::OtherUser);
                    }
                } else {
                    let known: Uuid =
                        sqlx::query_scalar("SELECT id FROM debrid_accounts WHERE identity = $1")
                            .bind(identity)
                            .fetch_one(&mut *tx)
                            .await?;
                    tx.rollback().await?;
                    return Ok(AccountBinding::Known(known));
                }
                sqlx::query(
                    "UPDATE debrid_accounts SET verified_at = $2, token_digest = $3 WHERE id = $1",
                )
                    .bind(id)
                    .bind(now)
                    .bind(token_digest)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            AccountBinding::Bound
        });
        Ok(binding)
    }

    /// Moves account `id` to `state`, whatever it is in now; its jobs wait while it is held,
    /// see [`Db::due_torrents`]. For the one place that decides about accounts. A worker that
    /// runs out of quota uses [`Db::hold_account_for_quota`], which cannot end another hold.
    /// Returns whether the state changed, so one outage is reported once.
    pub async fn set_debrid_account_state(
        &self,
        id: Uuid,
        state: AccountState,
        reason: Option<&str>,
        retry_at: Option<i64>,
        now: i64,
    ) -> Result<bool, Error> {
        let held = !matches!(state, AccountState::Ready | AccountState::Quota);
        // The time an account was held does not count as a torrent that stands still.
        let changed = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let changed = sqlx::query(
                "UPDATE debrid_accounts SET state = $2, state_at = $3 WHERE id = $1 AND state <> $2",
            )
            .bind(id)
            .bind(state as i16)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected() > 0;
            sqlx::query(
                "UPDATE debrid_accounts SET state_reason = $2, retry_at = $3 WHERE id = $1",
            )
            .bind(id)
            .bind(reason)
            .bind(retry_at)
            .execute(&mut *tx)
            .await?;
            if changed && state == AccountState::Ready {
                sqlx::query(RESUME).bind(id).bind(now).execute(&mut *tx).await?;
            } else if held {
                sqlx::query(END_HIDDEN).bind(id).bind(now).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            changed
        });
        if changed {
            self.notify(Change::Torrents);
        }
        Ok(changed)
    }

    /// Notes that account `id` is out of quota or slots until `until`, if it is ready or
    /// already held for that. An account that is disabled, refused or without a plan stays
    /// so: only [`Db::set_debrid_account_state`] moves it out of those states. Returns whether
    /// the state changed.
    pub async fn hold_account_for_quota(
        &self,
        id: Uuid,
        reason: &str,
        until: Option<i64>,
        now: i64,
    ) -> Result<bool, Error> {
        // States 0 and 3 are ready and out of quota. Only a change sets `state_at`.
        const HOLD: &str = "UPDATE debrid_accounts SET \
             state_at = CASE WHEN state = 3 THEN state_at ELSE $4 END, state = 3, \
             state_reason = $2, retry_at = $3 \
             WHERE id = $1 AND state IN (0, 3) RETURNING state_at = $4";
        let changed: Option<bool> = on!(self, pool => sqlx::query_scalar(HOLD)
            .bind(id)
            .bind(reason)
            .bind(until)
            .bind(now)
            .fetch_optional(pool)
            .await?);
        let changed = changed.unwrap_or(false);
        if changed {
            self.notify(Change::Torrents);
        }
        Ok(changed)
    }

    /// Every account a job or file ever used, also those no longer in the settings.
    pub async fn debrid_accounts(&self) -> Result<Vec<DebridAccount>, Error> {
        let rows: Vec<AccountRow> = on!(self, pool => sqlx::query_as(select_accounts!("ORDER BY id"))
            .fetch_all(pool)
            .await?);
        rows.into_iter().map(DebridAccount::try_from).collect()
    }

    pub async fn debrid_account(&self, id: Uuid) -> Result<Option<DebridAccount>, Error> {
        let row: Option<AccountRow> = on!(self, pool => sqlx::query_as(select_accounts!("WHERE id = $1"))
            .bind(id)
            .fetch_optional(pool)
            .await?);
        row.map(DebridAccount::try_from).transpose()
    }

    /// How many files each account serves, and how many of them are in trouble.
    pub async fn debrid_account_files(&self) -> Result<Vec<AccountFiles>, Error> {
        Ok(on!(self, pool => sqlx::query_as(ACCOUNT_FILES)
        .fetch_all(pool)
        .await?))
    }

    /// Starts a listing of account `id` at `now`; its pages carry that time. A listing still
    /// under way ends here: its later pages are refused.
    pub async fn begin_account_listing(&self, id: Uuid, now: i64) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query(
            "UPDATE debrid_accounts SET listing_started_at = $2, listing_cursor = NULL WHERE id = $1",
        )
        .bind(id)
        .bind(now)
        .execute(pool)
        .await?
        .rows_affected())
            > 0)
    }

    /// Saves where the listing begun at `started` continues. `false` when another listing
    /// replaced it.
    pub async fn save_account_listing(
        &self,
        id: Uuid,
        started: i64,
        cursor: &str,
    ) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query(
            "UPDATE debrid_accounts SET listing_cursor = $3 \
             WHERE id = $1 AND listing_started_at = $2",
        )
        .bind(id)
        .bind(started)
        .bind(cursor)
        .execute(pool)
        .await?
        .rows_affected())
            > 0)
    }

    /// Ends the complete listing begun at `started`. Files it did not name, and nothing else
    /// looked at since, are due for a lookup of their own: a gap in a listing proves
    /// nothing. A lookup that is set for later stays there. Returns how many it asks for, or
    /// `None` when another listing replaced this one.
    ///
    /// Sets the lookups in batches, so a large account does not keep other writers waiting,
    /// and ends the listing last: one that stopped in between is still under way, and asks
    /// for the rest when it is run again.
    pub async fn finish_account_listing(
        &self,
        id: Uuid,
        started: i64,
        now: i64,
    ) -> Result<Option<u64>, Error> {
        const BATCH: usize = 500;
        const UNLISTED: &str = concat!(
            "SELECT item_id FROM torrent_files WHERE ",
            unanswered!(),
            " ORDER BY item_id"
        );
        const DUE: &str = concat!(
            "UPDATE torrent_files SET next_check_at = $3 WHERE item_id = $4 AND ",
            unanswered!()
        );
        // Nobody starts another listing during a batch.
        let current = if self.is_postgres() {
            "SELECT 1 FROM debrid_accounts WHERE id = $1 AND listing_started_at = $2 FOR SHARE"
        } else {
            "SELECT 1 FROM debrid_accounts WHERE id = $1 AND listing_started_at = $2"
        };
        let mut unlisted = 0;
        on!(self, pool => {
            let items: Vec<Uuid> = sqlx::query_scalar(UNLISTED)
                .bind(id)
                .bind(started)
                .fetch_all(pool)
                .await?;
            for batch in items.chunks(BATCH) {
                let mut tx = pool.begin_with(self.begin_write()).await?;
                let current: Option<i32> = sqlx::query_scalar(current)
                    .bind(id)
                    .bind(started)
                    .fetch_optional(&mut *tx)
                    .await?;
                if current.is_none() {
                    tx.rollback().await?;
                    return Ok(None);
                }
                // One by one in id order, as every writer of several files, and only while
                // the file still asks for it.
                for item in batch {
                    unlisted += sqlx::query(DUE)
                        .bind(id)
                        .bind(started)
                        .bind(now)
                        .bind(item)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected();
                }
                tx.commit().await?;
            }
            let ended = sqlx::query(
                "UPDATE debrid_accounts SET listed_at = $3, listing_started_at = NULL, \
                 listing_cursor = NULL WHERE id = $1 AND listing_started_at = $2",
            )
            .bind(id)
            .bind(started)
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected();
            if ended == 0 {
                return Ok(None);
            }
        });
        Ok(Some(unlisted))
    }
}
