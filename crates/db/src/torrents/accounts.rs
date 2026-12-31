//! The debrid logins: which provider user each is, whether it may be used, and how far a
//! listing of its content got.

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
    state: i16,
    state_reason: Option<String>,
    state_at: i64,
    retry_at: Option<i64>,
    listed_at: Option<i64>,
    listing_started_at: Option<i64>,
    listing_cursor: Option<String>,
}

/// One debrid login. It outlives its settings entry, because its files name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebridAccount {
    pub id: Uuid,
    pub service: String,
    /// Hex SHA-256 of the service and its user id.
    pub identity: String,
    /// When the service last confirmed the user.
    pub verified_at: i64,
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

impl TryFrom<AccountRow> for DebridAccount {
    type Error = Error;

    fn try_from(r: AccountRow) -> Result<Self, Error> {
        Ok(Self {
            id: r.id,
            service: r.service,
            identity: r.identity,
            verified_at: r.verified_at,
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
    /// The provider user is already account `0`; use that id. Nothing changed.
    Known(Uuid),
}

/// What an account serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct AccountFiles {
    pub account: Uuid,
    pub files: i64,
    /// Files with a fault, or an absence that is suspected, confirmed or not yet disproved
    /// by a read.
    pub troubled: i64,
}

macro_rules! select_accounts {
    ($filter:literal) => {
        concat!(
            "SELECT id, service, identity, verified_at, state, state_reason, state_at, retry_at, \
             listed_at, listing_started_at, listing_cursor FROM debrid_accounts ",
            $filter
        )
    };
}

impl Db {
    /// Records that the service just confirmed account `id` as the user behind `identity`.
    /// A new account starts ready; an existing one keeps its state, which the caller ends
    /// with [`Db::set_debrid_account_state`]. A token of another user changes nothing.
    pub async fn verify_debrid_account(
        &self,
        id: Uuid,
        service: &str,
        identity: &str,
        now: i64,
    ) -> Result<AccountBinding, Error> {
        const ADD: &str = "INSERT INTO debrid_accounts \
                 (id, service, identity, verified_at, state, state_at) \
             VALUES ($1, $2, $3, $4, 0, $4) ON CONFLICT DO NOTHING";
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
                .bind(now)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if added == 0 {
                let known: Option<Uuid> =
                    sqlx::query_scalar("SELECT id FROM debrid_accounts WHERE identity = $1")
                        .bind(identity)
                        .fetch_optional(&mut *tx)
                        .await?;
                if known != Some(id) {
                    tx.rollback().await?;
                    return Ok(known.map_or(AccountBinding::OtherUser, AccountBinding::Known));
                }
                sqlx::query("UPDATE debrid_accounts SET verified_at = $2 WHERE id = $1")
                    .bind(id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            AccountBinding::Bound
        });
        Ok(binding)
    }

    /// Moves account `id` to `state`; its jobs wait while it is held, see
    /// [`Db::due_torrents`]. Returns whether the state changed, so one outage is reported
    /// once.
    pub async fn set_debrid_account_state(
        &self,
        id: Uuid,
        state: AccountState,
        reason: Option<&str>,
        retry_at: Option<i64>,
        now: i64,
    ) -> Result<bool, Error> {
        // The time an account was held does not count as a download that stands still.
        const RESUME: &str = "UPDATE torrent_jobs SET progress_at = $2 \
             WHERE account_id = $1 AND state = 3";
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
            }
            tx.commit().await?;
            changed
        });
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
        Ok(on!(self, pool => sqlx::query_as(
            "SELECT account_id AS account, CAST(COUNT(*) AS BIGINT) AS files, \
             CAST(SUM(CASE WHEN fault IS NOT NULL OR presence > 1 THEN 1 ELSE 0 END) AS BIGINT) \
                 AS troubled \
             FROM torrent_files GROUP BY account_id ORDER BY account_id",
        )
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
    /// confirmed since, are due for a lookup of their own: a gap in a listing proves
    /// nothing. Returns how many, or `None` when another listing replaced this one.
    pub async fn finish_account_listing(
        &self,
        id: Uuid,
        started: i64,
        now: i64,
    ) -> Result<Option<u64>, Error> {
        // A file closed as unowned is not looked after; a confirmed loss needs a person.
        const UNLISTED: &str = "SELECT item_id FROM torrent_files \
             WHERE account_id = $1 AND COALESCE(listed_at, 0) < $2 \
             AND COALESCE(presence_at, 0) < $2 AND presence <> 3 AND handoff_state <> 3 \
             AND (next_check_at IS NULL OR next_check_at > $3) ORDER BY item_id";
        const DUE: &str = "UPDATE torrent_files SET next_check_at = $2 WHERE item_id = $1";
        let unlisted = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let ended = sqlx::query(
                "UPDATE debrid_accounts SET listed_at = $3, listing_started_at = NULL, \
                 listing_cursor = NULL WHERE id = $1 AND listing_started_at = $2",
            )
            .bind(id)
            .bind(started)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if ended == 0 {
                tx.rollback().await?;
                return Ok(None);
            }
            // One by one in id order, as every writer of several files.
            let items: Vec<Uuid> = sqlx::query_scalar(UNLISTED)
                .bind(id)
                .bind(started)
                .bind(now)
                .fetch_all(&mut *tx)
                .await?;
            let mut unlisted = 0;
            for item in items {
                unlisted += sqlx::query(DUE)
                    .bind(item)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            }
            tx.commit().await?;
            unlisted
        });
        Ok(Some(unlisted))
    }
}
