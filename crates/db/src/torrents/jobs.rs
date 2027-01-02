//! Torrent jobs from submission to pruning: the steps a worker takes, what a person or a
//! client changes, and the lists.

use std::collections::HashMap;

use infinidysk_core::{InfoHash, ItemId, JobId, name::fold};
use uuid::Uuid;

use super::clients::FORGET_REFUSED;
use super::{
    JobRow, TorrentIntent, TorrentJob, TorrentOrigin, TorrentStamp, TorrentState, account_held,
    account_out_of_quota, info_hash, job_columns, select_jobs, stamped, stored_selection,
};
use crate::{Change, Db, Error, ListingChange, Pool, like_escape, on};

/// How long a change that was just sent keeps its job from being due again: the call that
/// sent it still waits for the answer. A worker that stopped meanwhile looks after it.
pub const TORRENT_LEASE_MS: i64 = 60 * 1000;

/// A torrent to store. Its text never reaches a log: `source` can name trackers.
pub struct NewTorrentJob<'a> {
    pub id: JobId,
    /// Unix milliseconds.
    pub created_at: i64,
    pub origin: TorrentOrigin,
    pub client: Option<Uuid>,
    pub arr_instance: Option<Uuid>,
    pub info_hash: InfoHash,
    pub account: Uuid,
    pub downloads: bool,
    pub category: &'a str,
    pub name: &'a str,
    /// Wanted file indexes; `None` leaves it to the rules.
    pub selection: Option<&'a [u32]>,
    pub total_bytes: u64,
    /// The submitted magnet and sanitized torrent, as the caller's versioned blob.
    pub source: &'a [u8],
}

/// A change to the account that is about to be sent.
#[derive(Clone, Copy, Debug)]
pub enum TorrentChange<'a> {
    Add {
        /// Ids of the items with this torrent the account has already, so one that appears
        /// later is told apart from the user's own.
        known: &'a [&'a str],
    },
    /// Selecting files, which can start a download.
    Select,
}

impl TorrentChange<'_> {
    const fn intent(self) -> TorrentIntent {
        match self {
            Self::Add { .. } => TorrentIntent::Add,
            Self::Select => TorrentIntent::Select,
        }
    }

    /// The state a job is in until the change is answered.
    const fn state(self) -> TorrentState {
        match self {
            Self::Add { .. } => TorrentState::Adding,
            Self::Select => TorrentState::Resolving,
        }
    }

    /// The stored form of the known ids, one per line.
    fn known(self) -> Result<Option<String>, Error> {
        match self {
            Self::Add { known } if known.iter().any(|id| id.contains(['\n', '\r'])) => {
                Err(Error::Corrupt("a remote id has a line break"))
            }
            Self::Add { known } => Ok((!known.is_empty()).then(|| known.join("\n"))),
            Self::Select => Ok(None),
        }
    }
}

/// What [`Db::submit_torrent`] found or stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TorrentSubmission {
    Created(TorrentJob),
    /// The client already has this torrent with the same selection.
    Existing(TorrentJob),
    /// The client already has this torrent with another selection, or a hand-added one is
    /// on another account.
    Conflict(TorrentJob),
}

/// What [`Db::begin_torrent_change`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TorrentClaim {
    /// Recorded: send the change, and use this stamp for its reply.
    Taken(TorrentStamp),
    /// This job is changing the same torrent on the same account. Send nothing.
    Held(JobId),
    /// The job moved on, or it is paused. Send nothing.
    Stale,
}

/// The states a worker moves a job to once a remote change was answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TorrentWork {
    Resolving,
    Downloading,
    Verifying,
}

impl From<TorrentWork> for TorrentState {
    fn from(work: TorrentWork) -> Self {
        match work {
            TorrentWork::Resolving => Self::Resolving,
            TorrentWork::Downloading => Self::Downloading,
            TorrentWork::Verifying => Self::Verifying,
        }
    }
}

/// One step of a job, with what it learned; `None` keeps what is stored.
#[derive(Clone, Copy, Debug)]
pub struct TorrentStep<'a> {
    pub to: TorrentWork,
    pub remote_id: Option<&'a str>,
    pub name: Option<&'a str>,
    pub total_bytes: Option<u64>,
    pub done_bytes: Option<u64>,
    /// The file layout, as the caller's versioned blob.
    pub manifest: Option<&'a [u8]>,
}

impl TorrentStep<'_> {
    #[must_use]
    pub const fn to(to: TorrentWork) -> Self {
        Self {
            to,
            remote_id: None,
            name: None,
            total_bytes: None,
            done_bytes: None,
            manifest: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TorrentList {
    /// Jobs a worker still has something to do for, oldest first, also those that were taken
    /// off every list while they were published.
    #[default]
    Unfinished,
    /// The unfinished jobs people are shown, oldest first.
    Active,
    /// Ended jobs in history, newest first.
    Finished,
}

/// Filters and page for [`Db::torrent_page`]; `None` matches anything.
#[derive(Clone, Copy, Debug, Default)]
pub struct TorrentQuery<'a> {
    pub list: TorrentList,
    pub state: Option<TorrentState>,
    /// Jobs whose submission was refused, or all but them; see [`TorrentJob::is_refused`].
    pub refused: Option<bool>,
    pub client: Option<Uuid>,
    pub account: Option<Uuid>,
    pub category: Option<&'a str>,
    /// Case-insensitive substring of the name.
    pub search: Option<&'a str>,
    pub limit: i64,
    pub offset: i64,
}

/// The offered job of client `$1` (null when added by hand) with info hash `$2`.
pub(super) const OFFERED: &str =
    select_jobs!("WHERE client_id IS NOT DISTINCT FROM $1 AND info_hash = $2 AND client_visible");

/// The jobs client `$1` is offered.
pub(super) const CLIENT: &str =
    select_jobs!("WHERE client_id = $1 AND client_visible ORDER BY created_at, id");

/// Up to `$2` jobs to work on at `$1`.
pub(super) const DUE: &str = select_jobs!(concat!(
    "WHERE state < 6 AND NOT paused AND (retry_at IS NULL OR retry_at <= $1) AND NOT ",
    account_held!("account_id"),
    " AND NOT (state < 2 AND ",
    account_out_of_quota!("account_id", "$1"),
    ") ORDER BY COALESCE(retry_at, created_at), id LIMIT $2"
));

/// Ended jobs to settle at `$1`. Each half reads its own small index; an `OR` of the two
/// would read every job.
pub(super) const UNSETTLED: &str = select_jobs!(concat!(
    "WHERE id IN (SELECT id FROM torrent_jobs \
         WHERE intent IS NOT NULL AND state >= 6 AND NOT ",
    account_held!("account_id"),
    " UNION ALL SELECT id FROM torrent_jobs WHERE reserved_parent IS NOT NULL AND (state = 8 \
         OR (state = 7 AND NOT client_visible AND NOT history_visible))) \
     AND (retry_at IS NULL OR retry_at <= $1) ORDER BY id"
));

/// Whether a job used remote item `$2` of account `$1`.
pub(super) const OURS: &str =
    "SELECT EXISTS (SELECT 1 FROM torrent_jobs WHERE account_id = $1 AND remote_id = $2)";

/// The job other than `$3` whose unanswered change holds torrent `$2` on account `$1`.
const CLAIMED_BY: &str = "SELECT id FROM torrent_jobs \
     WHERE account_id = $1 AND info_hash = $2 AND intent IS NOT NULL AND id <> $3";

/// The next generation of a row at `$now`. It follows the clock, so a generation does not
/// come back after its job was pruned.
macro_rules! next_generation {
    ($now:literal) => {
        concat!(
            "CASE WHEN generation >= ",
            $now,
            " THEN generation + 1 ELSE ",
            $now,
            " END"
        )
    };
}

/// Cancels a job at `$2` that has no committed folder and still works, or failed with
/// outputs reserved that someone has to clean. Any other job keeps its state: a published
/// one is only read back once more. The call of an unanswered change may still run, so the
/// search for what became of it keeps waiting.
macro_rules! cancel_unpublished {
    () => {
        concat!(
            "generation = CASE WHEN ",
            cancel_unpublished!(when),
            " THEN ",
            next_generation!("$2"),
            " ELSE generation END, finished_at = CASE WHEN ",
            cancel_unpublished!(when),
            " THEN $2 ELSE finished_at END, retry_at = CASE WHEN intent IS NULL AND ",
            cancel_unpublished!(when),
            " THEN NULL ELSE retry_at END, state = CASE WHEN ",
            cancel_unpublished!(when),
            " THEN 8 ELSE state END"
        )
    };
    (when) => {
        "download_dir IS NULL AND (state < 6 OR (state = 7 AND reserved_parent IS NOT NULL))"
    };
}

/// Lets a job with a committed folder go on when it is taken off a list: a pause nobody can
/// end anymore would keep it publishing, and its folder from every delete, forever.
macro_rules! resume_published {
    () => {
        "paused = CASE WHEN state = 5 AND download_dir IS NOT NULL THEN FALSE ELSE paused END, "
    };
}

/// Whether a job is one whose submission was refused; see [`TorrentJob::is_refused`].
macro_rules! refused {
    () => {
        "(state = 7 AND NOT client_visible AND download_dir IS NULL AND finished_at = updated_at)"
    };
}

/// Whether PostgreSQL refused a write because another job took the claim meanwhile.
fn claim_taken(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(e) if e.constraint() == Some("torrent_jobs_claim"))
}

/// The folder of `job` as its client names it, without a slash at the end.
fn folder_of(job: &TorrentJob) -> Option<&str> {
    let folder = job.storage.as_deref()?.trim_end_matches('/');
    (!folder.is_empty()).then_some(folder)
}

fn jobs(rows: Vec<JobRow>) -> Result<Vec<TorrentJob>, Error> {
    rows.into_iter().map(TorrentJob::try_from).collect()
}

impl Db {
    /// Stores a job with what was submitted, unless its client is still offered this
    /// torrent. Submitting a stored id again answers with that job, as after a lost reply.
    pub async fn submit_torrent(
        &self,
        new: &NewTorrentJob<'_>,
    ) -> Result<TorrentSubmission, Error> {
        const INSERT: &str = concat!(
            "INSERT INTO torrent_jobs (id, created_at, updated_at, origin, client_id, \
             arr_instance, info_hash, generation, account_id, downloads, category, \
             submitted_category, name, name_folded, selection, state, total_bytes, \
             client_visible, history_visible) \
             VALUES ($1, $2, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10, $11, $12, $13, 0, $14, \
             TRUE, TRUE) ON CONFLICT DO NOTHING RETURNING ",
            job_columns!()
        );
        /// Each round but the last lost to a submission that committed meanwhile.
        const ROUNDS: u32 = 8;
        const LAST_GENERATION: &str = "SELECT MAX(generation) FROM torrent_jobs \
             WHERE info_hash = $1 AND client_id IS NOT DISTINCT FROM $2";
        let hash = new.info_hash.to_string();
        let selection = new.selection.map(stored_selection);
        let postgres = self.is_postgres();
        let submission = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                // A second round below must see what the first one waited for.
                sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                    .execute(&mut *tx).await?;
            }
            let stored: Option<JobRow> = sqlx::query_as(select_jobs!("WHERE id = $1"))
                .bind(new.id.0)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(row) = stored {
                tx.rollback().await?;
                return Ok(TorrentSubmission::Existing(row.try_into()?));
            }
            let mut rounds = 0;
            loop {
                rounds += 1;
                if rounds > ROUNDS {
                    return Err(Error::Corrupt("a torrent job conflicts with none that is stored"));
                }
                let offered: Option<JobRow> = sqlx::query_as(OFFERED)
                    .bind(new.client)
                    .bind(&hash)
                    .fetch_optional(&mut *tx)
                    .await?;
                if let Some(row) = offered {
                    tx.rollback().await?;
                    let same = row.selection == selection
                        && (new.client.is_some() || row.account_id == new.account);
                    let job = row.try_into()?;
                    return Ok(if same {
                        TorrentSubmission::Existing(job)
                    } else {
                        TorrentSubmission::Conflict(job)
                    });
                }
                let last: Option<i64> = sqlx::query_scalar(LAST_GENERATION)
                    .bind(&hash)
                    .bind(new.client)
                    .fetch_one(&mut *tx)
                    .await?;
                let stored: Option<JobRow> = sqlx::query_as(INSERT)
                    .bind(new.id.0)
                    .bind(new.created_at)
                    .bind(new.origin as i16)
                    .bind(new.client)
                    .bind(new.arr_instance)
                    .bind(&hash)
                    .bind(last.unwrap_or(0).saturating_add(1).max(new.created_at))
                    .bind(new.account)
                    .bind(new.downloads)
                    .bind(new.category)
                    .bind(new.name)
                    .bind(fold(new.name))
                    .bind(&selection)
                    .bind(new.total_bytes.cast_signed())
                    .fetch_optional(&mut *tx)
                    .await?;
                // Nothing stored: a submission that committed meanwhile holds the torrent, and
                // the next round reads it.
                let Some(row) = stored else { continue };
                sqlx::query("INSERT INTO torrent_sources (job_id, data) VALUES ($1, $2)")
                    .bind(new.id.0)
                    .bind(new.source)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                break TorrentSubmission::Created(row.try_into()?);
            }
        });
        self.notify(Change::Torrents);
        Ok(submission)
    }

    /// Records a remote change before it is sent and claims the torrent on its account.
    /// Starts a new generation, so replies to an earlier change are refused. The job is not
    /// due again for [`TORRENT_LEASE_MS`], unless an answer or a delay is stored before.
    pub async fn begin_torrent_change(
        &self,
        stamp: &TorrentStamp,
        change: TorrentChange<'_>,
        now: i64,
    ) -> Result<TorrentClaim, Error> {
        const BEGIN: &str = concat!(
            "UPDATE torrent_jobs SET state = $4, intent = $5, intent_at = $6, updated_at = $6, \
             intent_known = $7, retry_at = $8, generation = ",
            next_generation!("$6"),
            " WHERE ",
            stamped!(),
            " AND state < 5 AND NOT paused RETURNING generation"
        );
        let (state, known) = (change.state(), change.known()?);
        let generation = on!(self, pool => loop {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let torrent: Option<(Uuid, String)> = sqlx::query_as(
                "SELECT account_id, info_hash FROM torrent_jobs WHERE id = $1",
            )
            .bind(stamp.id.0)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((account, hash)) = torrent else {
                tx.rollback().await?;
                return Ok(TorrentClaim::Stale);
            };
            let holder: Option<Uuid> = sqlx::query_scalar(CLAIMED_BY)
                .bind(account)
                .bind(&hash)
                .bind(stamp.id.0)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(holder) = holder {
                tx.rollback().await?;
                return Ok(TorrentClaim::Held(JobId(holder)));
            }
            let begun: Result<Option<i64>, sqlx::Error> = sqlx::query_scalar(BEGIN)
                .bind(stamp.id.0)
                .bind(stamp.state as i16)
                .bind(stamp.generation)
                .bind(state as i16)
                .bind(change.intent() as i16)
                .bind(now)
                .bind(&known)
                .bind(now.saturating_add(TORRENT_LEASE_MS))
                .fetch_optional(&mut *tx)
                .await;
            match begun {
                Ok(generation) => {
                    tx.commit().await?;
                    break generation;
                }
                // Another job committed its claim since the check; the next round names it.
                Err(error) if claim_taken(&error) => tx.rollback().await?,
                Err(error) => return Err(error.into()),
            }
        });
        let Some(generation) = generation else {
            return Ok(TorrentClaim::Stale);
        };
        self.notify(Change::Torrents);
        Ok(TorrentClaim::Taken(TorrentStamp {
            id: stamp.id,
            state,
            generation,
        }))
    }

    /// Moves a job on once its remote change was answered: ends the claim and the wait, and
    /// stores what `step` learned. `None`, changing nothing, when the job moved on.
    pub async fn advance_torrent(
        &self,
        stamp: &TorrentStamp,
        step: &TorrentStep<'_>,
        now: i64,
    ) -> Result<Option<TorrentStamp>, Error> {
        const ADVANCE: &str = concat!(
            "UPDATE torrent_jobs SET state = $4, updated_at = $5, intent = NULL, intent_at = NULL, \
             intent_known = NULL, retry_at = NULL, attempts = 0, last_error = NULL, \
             remote_id = COALESCE($6, remote_id), name = COALESCE($7, name), \
             name_folded = COALESCE($8, name_folded), total_bytes = COALESCE($9, total_bytes), \
             done_bytes = COALESCE($10, done_bytes), \
             progress_at = CASE WHEN state <> $4 OR $10 > done_bytes OR $6 <> remote_id \
                 THEN $5 ELSE progress_at END \
             WHERE ",
            stamped!(),
            " AND state < 5 RETURNING info_hash"
        );
        let state = TorrentState::from(step.to);
        let advanced = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let hash: Option<String> = sqlx::query_scalar(ADVANCE)
                .bind(stamp.id.0)
                .bind(stamp.state as i16)
                .bind(stamp.generation)
                .bind(state as i16)
                .bind(now)
                .bind(step.remote_id)
                .bind(step.name)
                .bind(step.name.map(fold))
                .bind(step.total_bytes.map(u64::cast_signed))
                .bind(step.done_bytes.map(u64::cast_signed))
                .fetch_optional(&mut *tx)
                .await?;
            if let (Some(hash), Some(data)) = (&hash, step.manifest) {
                // Jobs of the same torrent share a layout.
                let known: Option<Uuid> = sqlx::query_scalar(
                    "SELECT id FROM torrent_manifests WHERE info_hash = $1 AND data = $2 LIMIT 1",
                )
                .bind(hash)
                .bind(data)
                .fetch_optional(&mut *tx)
                .await?;
                let id = known.unwrap_or_else(Uuid::now_v7);
                if known.is_none() {
                    sqlx::query(
                        "INSERT INTO torrent_manifests (id, info_hash, data) VALUES ($1, $2, $3)",
                    )
                    .bind(id)
                    .bind(hash)
                    .bind(data)
                    .execute(&mut *tx)
                    .await?;
                }
                sqlx::query("UPDATE torrent_jobs SET manifest_id = $2 WHERE id = $1")
                    .bind(stamp.id.0)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            hash.is_some()
        });
        if !advanced {
            return Ok(None);
        }
        self.notify(Change::Torrents);
        Ok(Some(TorrentStamp { state, ..*stamp }))
    }

    /// Stores how far a remote download got. The service answered, so earlier failures no
    /// longer count and their reason goes. `false`, changing nothing, when the job moved on.
    /// Sends no change notice: a download reports every few seconds.
    pub async fn note_torrent_progress(
        &self,
        stamp: &TorrentStamp,
        done_bytes: u64,
        total_bytes: u64,
        now: i64,
    ) -> Result<bool, Error> {
        const PROGRESS: &str = concat!(
            "UPDATE torrent_jobs SET done_bytes = $4, total_bytes = $5, updated_at = $6, \
             retry_at = NULL, attempts = 0, last_error = NULL, \
             progress_at = CASE WHEN $4 > done_bytes THEN $6 ELSE progress_at END WHERE ",
            stamped!(),
            " AND state IN (2, 3)"
        );
        let changed = on!(self, pool => sqlx::query(PROGRESS)
            .bind(stamp.id.0)
            .bind(stamp.state as i16)
            .bind(stamp.generation)
            .bind(done_bytes.cast_signed())
            .bind(total_bytes.cast_signed())
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(changed > 0)
    }

    /// Counts an attempt that failed and holds the job until `until`. An unanswered remote
    /// change stays recorded. A job that ended takes it while [`Db::unsettled_torrents`] can
    /// return it, and keeps the reason it ended for. `false`, changing nothing, when the job
    /// moved on.
    pub async fn delay_torrent(
        &self,
        stamp: &TorrentStamp,
        until: i64,
        reason: &str,
        now: i64,
    ) -> Result<bool, Error> {
        self.postpone_torrent(stamp, until, reason, 1, now).await
    }

    /// As [`Db::delay_torrent`] for a job that only waits: no attempt failed, so none is
    /// counted.
    pub async fn wait_torrent(
        &self,
        stamp: &TorrentStamp,
        until: i64,
        reason: &str,
        now: i64,
    ) -> Result<bool, Error> {
        self.postpone_torrent(stamp, until, reason, 0, now).await
    }

    async fn postpone_torrent(
        &self,
        stamp: &TorrentStamp,
        until: i64,
        reason: &str,
        failed: i32,
        now: i64,
    ) -> Result<bool, Error> {
        const DELAY: &str = concat!(
            "UPDATE torrent_jobs SET retry_at = $4, updated_at = $6, \
             last_error = CASE WHEN state < 6 THEN $5 ELSE last_error END, \
             attempts = CASE WHEN attempts < 2147483647 THEN attempts + $7 ELSE attempts END WHERE ",
            stamped!(),
            " AND (state < 6 OR intent IS NOT NULL OR reserved_parent IS NOT NULL)"
        );
        let changed = on!(self, pool => sqlx::query(DELAY)
            .bind(stamp.id.0)
            .bind(stamp.state as i16)
            .bind(stamp.generation)
            .bind(until)
            .bind(reason)
            .bind(now)
            .bind(failed)
            .execute(pool)
            .await?
            .rows_affected());
        if changed > 0 {
            self.notify(Change::Torrents);
        }
        Ok(changed > 0)
    }

    /// Ends a job as failed. With `refused`, its client no longer sees it: only the call that
    /// submitted it may ask for that, as it answers with the refusal, which then takes the
    /// place of earlier ones, see [`FORGET_REFUSED`]. A reservation and an unanswered change
    /// stay for whoever settles them. `false`, changing nothing, when the job moved on.
    pub async fn fail_torrent(
        &self,
        stamp: &TorrentStamp,
        reason: &str,
        refused: bool,
        now: i64,
    ) -> Result<bool, Error> {
        const FAIL: &str = concat!(
            "UPDATE torrent_jobs SET state = 7, finished_at = $4, updated_at = $4, \
             last_error = $5, retry_at = NULL, client_visible = client_visible AND NOT $6 WHERE ",
            stamped!(),
            " AND state < 6 RETURNING download_dir IS NOT NULL"
        );
        let published: Option<bool> = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let published = sqlx::query_scalar(FAIL)
                .bind(stamp.id.0)
                .bind(stamp.state as i16)
                .bind(stamp.generation)
                .bind(now)
                .bind(reason)
                .bind(refused)
                .fetch_optional(&mut *tx)
                .await?;
            if refused && published.is_some() {
                sqlx::query(FORGET_REFUSED).bind(stamp.id.0).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            published
        });
        if published == Some(true) {
            // Its folder is listed only while it publishes or once it completed.
            self.listing_changed(|| ListingChange::Completed);
        }
        if published.is_some() {
            self.notify(Change::Torrents);
        }
        Ok(published.is_some())
    }

    /// Forgets the unanswered change of a job and ends its claim, once it is known what the
    /// service made of it or the search for that ended. The job stays in its state, also one
    /// that ended; the lease of the change ends, a later delay stays. `false` when the job
    /// moved on.
    pub async fn settle_torrent_change(&self, stamp: &TorrentStamp) -> Result<bool, Error> {
        const SETTLE: &str = concat!(
            "UPDATE torrent_jobs SET intent = NULL, intent_at = NULL, intent_known = NULL, \
             retry_at = CASE WHEN retry_at = intent_at + $4 THEN NULL ELSE retry_at END WHERE ",
            stamped!()
        );
        let changed = on!(self, pool => sqlx::query(SETTLE)
            .bind(stamp.id.0)
            .bind(stamp.state as i16)
            .bind(stamp.generation)
            .bind(TORRENT_LEASE_MS)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(changed > 0)
    }

    /// Ends a job as failed because the account lost its remote item for good, and forgets
    /// that item, so a retry asks for the torrent anew. An unanswered change stays recorded.
    /// `false`, changing nothing, when the job moved on or has reserved a folder.
    pub async fn lose_torrent(
        &self,
        stamp: &TorrentStamp,
        reason: &str,
        now: i64,
    ) -> Result<bool, Error> {
        const LOSE: &str = concat!(
            "UPDATE torrent_jobs SET state = 7, finished_at = $4, updated_at = $4, \
             last_error = $5, retry_at = NULL, remote_id = NULL WHERE ",
            stamped!(),
            " AND state < 5"
        );
        let changed = on!(self, pool => sqlx::query(LOSE)
            .bind(stamp.id.0)
            .bind(stamp.state as i16)
            .bind(stamp.generation)
            .bind(now)
            .bind(reason)
            .execute(pool)
            .await?
            .rows_affected());
        if changed > 0 {
            self.notify(Change::Torrents);
        }
        Ok(changed > 0)
    }

    /// Ends the waits of an account's unfinished jobs once it serves again; returns how many
    /// waited. A change that was just sent keeps its [`TORRENT_LEASE_MS`], or it could be
    /// sent twice.
    pub async fn wake_account_torrents(&self, account: Uuid) -> Result<u64, Error> {
        let woken = on!(self, pool => sqlx::query(
            "UPDATE torrent_jobs SET retry_at = NULL \
             WHERE account_id = $1 AND state < 6 AND retry_at IS NOT NULL \
             AND (intent IS NULL OR retry_at <> intent_at + $2)",
        )
        .bind(account)
        .bind(TORRENT_LEASE_MS)
        .execute(pool)
        .await?
        .rows_affected());
        if woken > 0 {
            self.notify(Change::Torrents);
        }
        Ok(woken)
    }

    /// Settles the change job `id` sent at `sent_at` after the job ended: what a late reply
    /// or a search found, with the remote item an add made. Recording that item lets a later
    /// job of the same torrent use it. `false` when the job goes on, or that change was
    /// settled already.
    pub async fn settle_ended_torrent(
        &self,
        id: JobId,
        sent_at: i64,
        remote_id: Option<&str>,
    ) -> Result<bool, Error> {
        let changed = on!(self, pool => sqlx::query(
            "UPDATE torrent_jobs SET intent = NULL, intent_at = NULL, intent_known = NULL, \
             retry_at = NULL, remote_id = COALESCE($3, remote_id) \
             WHERE id = $1 AND intent_at = $2 AND state >= 6",
        )
        .bind(id.0)
        .bind(sent_at)
        .bind(remote_id)
        .execute(pool)
        .await?
        .rows_affected());
        Ok(changed > 0)
    }

    /// Starts the clocks of all remote work anew, after all torrent work was held: that time
    /// does not count as a torrent that stands still.
    pub async fn restart_torrent_clocks(&self, now: i64) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query(
                "UPDATE torrent_jobs SET progress_at = $1 \
                 WHERE state < 6 AND state IN (2, 3) AND NOT paused",
            )
                .bind(now)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Starts a failed job again from the furthest point it can resume at: its committed
    /// folder, its reservation or its remote item. Keeps the account, selection and
    /// permission, and starts a new generation unless its folder is committed: its files
    /// carry the old one. One that was added by hand and refused is offered again, or it could
    /// be added a second time. `None` when it did not fail or was removed,
    /// [`Error::TorrentListed`] when the same torrent was added again since.
    pub async fn retry_torrent(&self, id: JobId, now: i64) -> Result<Option<TorrentJob>, Error> {
        const RETRY: &str = concat!(
            "UPDATE torrent_jobs SET state = CASE \
                 WHEN reserved_parent IS NOT NULL OR download_dir IS NOT NULL THEN 5 \
                 WHEN remote_id IS NOT NULL THEN 2 WHEN intent IS NOT NULL THEN 1 ELSE 0 END, \
             generation = CASE WHEN download_dir IS NOT NULL THEN generation ELSE ",
            next_generation!("$2"),
            " END, finished_at = NULL, updated_at = $2, retry_at = NULL, attempts = 0, \
             last_error = NULL, paused = FALSE, \
             client_visible = client_visible OR client_id IS NULL, \
             progress_at = CASE WHEN progress_at IS NULL THEN NULL ELSE $2 END \
             WHERE id = $1 AND state = 7 AND history_visible RETURNING ",
            job_columns!()
        );
        let row: Option<JobRow> = on!(self, pool => sqlx::query_as(RETRY)
            .bind(id.0)
            .bind(now)
            .fetch_optional(pool)
            .await
            // The offer is the only unique thing it changes.
            .map_err(|error| match error {
                sqlx::Error::Database(e) if e.is_unique_violation() => Error::TorrentListed,
                error => error.into(),
            })?);
        if let Some(row) = &row {
            if row.download_dir.is_some() {
                self.listing_changed(|| ListingChange::Completed);
            }
            self.notify(Change::Torrents);
        }
        row.map(TorrentJob::try_from).transpose()
    }

    /// Holds or releases local work on unfinished jobs; returns how many it found. One that
    /// was removed while it is published finishes without a list to resume it from.
    pub async fn pause_torrents(
        &self,
        ids: &[JobId],
        paused: bool,
        now: i64,
    ) -> Result<u64, Error> {
        // The time spent paused does not count as a torrent that stands still.
        const PAUSE: &str = "UPDATE torrent_jobs SET updated_at = $3, \
             progress_at = CASE WHEN paused AND NOT $2 AND state IN (2, 3) THEN $3 \
                 ELSE progress_at END, \
             paused = $2 WHERE id = $1 AND state < 6 AND history_visible";
        let mut changed = 0;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            for id in in_order(ids) {
                changed += sqlx::query(PAUSE)
                    .bind(id)
                    .bind(paused)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            }
            tx.commit().await?;
        });
        if changed > 0 {
            self.notify(Change::Torrents);
        }
        Ok(changed)
    }

    /// Moves jobs to another category. Ownership, folder and items stay. Returns how many
    /// it found.
    pub async fn set_torrent_category(
        &self,
        ids: &[JobId],
        category: &str,
        now: i64,
    ) -> Result<u64, Error> {
        let mut changed = 0;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            for id in in_order(ids) {
                changed += sqlx::query(
                    "UPDATE torrent_jobs SET category = $2, updated_at = $3 WHERE id = $1",
                )
                .bind(id)
                .bind(category)
                .bind(now)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            }
            tx.commit().await?;
        });
        if changed > 0 {
            self.notify(Change::Torrents);
        }
        Ok(changed)
    }

    /// Records the Arr proved to use client `client` on its jobs that name none; returns
    /// how many changed.
    pub async fn set_torrent_arr(&self, client: Uuid, instance: Uuid) -> Result<u64, Error> {
        Ok(on!(self, pool => sqlx::query(
            "UPDATE torrent_jobs SET arr_instance = $2 WHERE client_id = $1 AND arr_instance IS NULL",
        )
        .bind(client)
        .bind(instance)
        .execute(pool)
        .await?
        .rows_affected()))
    }

    /// Ends the offer of client `client`'s jobs among `ids`, as the client asked; jobs of
    /// another client are left alone. One without a committed folder is cancelled, which
    /// starts a new generation; one with a folder still finishes, also if it was paused.
    /// Files, owners, history and handoffs stay. Returns the jobs it changed, as they are
    /// now; again for the same ids, none.
    pub async fn detach_torrents(
        &self,
        client: Uuid,
        ids: &[JobId],
        now: i64,
    ) -> Result<Vec<TorrentJob>, Error> {
        const DETACH: &str = concat!(
            "UPDATE torrent_jobs SET client_visible = FALSE, updated_at = $2, ",
            resume_published!(),
            cancel_unpublished!(),
            " WHERE id = $1 AND client_id = $3 AND client_visible RETURNING ",
            job_columns!()
        );
        let mut rows: Vec<JobRow> = Vec::new();
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            for id in in_order(ids) {
                rows.extend(
                    sqlx::query_as(DETACH)
                        .bind(id)
                        .bind(now)
                        .bind(client)
                        .fetch_optional(&mut *tx)
                        .await?,
                );
            }
            tx.commit().await?;
        });
        self.torrents_withdrawn(!rows.is_empty());
        jobs(rows)
    }

    /// Takes jobs off every list, as the admin asked: a client no longer sees them and
    /// history forgets them. One without a committed folder is cancelled. One with a folder
    /// that was not read back yet still finishes, or ends as failed when its account cannot
    /// be read from. Files, owners and handoffs stay. Returns the jobs it found, as they are
    /// now.
    pub async fn remove_torrents(&self, ids: &[JobId], now: i64) -> Result<Vec<TorrentJob>, Error> {
        // The states in which an account serves reads; it may also be gone.
        const END_UNREADABLE: &str = "UPDATE torrent_jobs SET state = 7, finished_at = $2 \
             WHERE id = $1 AND state = 5 AND download_dir IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM debrid_accounts a \
                 WHERE a.id = account_id AND a.state IN (0, 3))";
        const REMOVE: &str = concat!(
            "UPDATE torrent_jobs SET client_visible = FALSE, history_visible = FALSE, \
             updated_at = $2, ",
            resume_published!(),
            cancel_unpublished!(),
            " WHERE id = $1 RETURNING ",
            job_columns!()
        );
        let mut rows: Vec<JobRow> = Vec::new();
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            for id in in_order(ids) {
                sqlx::query(END_UNREADABLE)
                    .bind(id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                rows.extend(
                    sqlx::query_as(REMOVE)
                        .bind(id)
                        .bind(now)
                        .fetch_optional(&mut *tx)
                        .await?,
                );
            }
            tx.commit().await?;
        });
        self.torrents_withdrawn(!rows.is_empty());
        jobs(rows)
    }

    /// Ends the offer of jobs that ended and whose login is not among `logins`: nobody else
    /// is left to do that. Returns how many it changed.
    pub async fn withdraw_torrents_without_login(
        &self,
        logins: &[Uuid],
        now: i64,
    ) -> Result<u64, Error> {
        const OWNERS: &str = "SELECT DISTINCT client_id FROM torrent_jobs \
             WHERE state >= 6 AND client_visible AND client_id IS NOT NULL";
        // The later time tells a failure from a refusal, see [`TorrentJob::is_refused`].
        const WITHDRAW: &str = "UPDATE torrent_jobs \
             SET client_visible = FALSE, updated_at = $2 \
             WHERE client_id = $1 AND state >= 6 AND client_visible";
        let mut withdrawn = 0;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let owners: Vec<Uuid> = sqlx::query_scalar(OWNERS).fetch_all(&mut *tx).await?;
            for owner in owners.iter().filter(|owner| !logins.contains(owner)) {
                withdrawn += sqlx::query(WITHDRAW)
                    .bind(owner)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            }
            tx.commit().await?;
        });
        self.torrents_withdrawn(withdrawn > 0);
        Ok(withdrawn)
    }

    /// Takes jobs that ended before their state's cutoff (Unix milliseconds) out of
    /// history; a null cutoff never matches. One that a login is still offered stays: the
    /// history is where a person can end that.
    /// Then deletes the jobs nothing shows that have no file, no handoff, no reserved output
    /// and no unanswered change left, and the layouts nothing uses. Returns how many left
    /// history.
    pub async fn prune_torrents(
        &self,
        completed_before: Option<i64>,
        failed_before: i64,
    ) -> Result<u64, Error> {
        // Nobody else can end the offer of a job added by hand.
        const HIDE: &str = "UPDATE torrent_jobs SET history_visible = FALSE, \
             client_visible = FALSE \
             WHERE history_visible AND (client_id IS NULL OR NOT client_visible) \
             AND ((state = 6 AND finished_at < $1) \
                 OR (state IN (7, 8) AND finished_at < $2))";
        const FORGET: &str = "DELETE FROM torrent_jobs \
             WHERE state >= 6 AND NOT client_visible AND NOT history_visible \
             AND reserved_parent IS NULL AND intent IS NULL \
             AND NOT EXISTS (SELECT 1 FROM torrent_files f WHERE f.job_id = torrent_jobs.id) \
             AND NOT EXISTS (SELECT 1 FROM handoff_files h WHERE h.job_id = torrent_jobs.id)";
        const UNUSED: &str = "DELETE FROM torrent_manifests \
             WHERE NOT EXISTS (SELECT 1 FROM torrent_jobs j \
                 WHERE j.manifest_id = torrent_manifests.id) \
             AND NOT EXISTS (SELECT 1 FROM torrent_files f \
                 WHERE f.manifest_id = torrent_manifests.id)";
        let (hidden, forgotten) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let hidden = sqlx::query(HIDE)
                .bind(completed_before)
                .bind(failed_before)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            let forgotten = sqlx::query(FORGET).execute(&mut *tx).await?.rows_affected();
            sqlx::query(UNUSED).execute(&mut *tx).await?;
            tx.commit().await?;
            (hidden, forgotten)
        });
        self.torrents_withdrawn(hidden > 0 || forgotten > 0);
        Ok(hidden)
    }

    /// Announces that jobs were taken off a list, which can end what their folders offer.
    fn torrents_withdrawn(&self, changed: bool) {
        if changed {
            self.listing_changed(|| ListingChange::Completed);
            self.notify(Change::Torrents);
        }
    }

    /// The paths of the job folders among `ids` that exist, for a list of jobs.
    pub async fn torrent_folders(&self, ids: &[ItemId]) -> Result<HashMap<ItemId, String>, Error> {
        // Bounded `IN` lists, as in `legacy_external_ids`.
        const BATCH: usize = 500;
        let mut paths = HashMap::with_capacity(ids.len());
        for batch in ids.chunks(BATCH) {
            let rows: Vec<(Uuid, String)> = on!(self, pool => {
                let mut sql = sqlx::QueryBuilder::new("SELECT id, path FROM items WHERE id IN (");
                let mut list = sql.separated(", ");
                for id in batch {
                    list.push_bind(id.0);
                }
                sql.push(")");
                sql.build_query_as().persistent(false).fetch_all(pool).await?
            });
            paths.extend(rows.into_iter().map(|(id, path)| (ItemId(id), path)));
        }
        Ok(paths)
    }

    pub async fn torrent_job(&self, id: JobId) -> Result<Option<TorrentJob>, Error> {
        let row: Option<JobRow> = on!(self, pool => sqlx::query_as(select_jobs!("WHERE id = $1"))
            .bind(id.0)
            .fetch_optional(pool)
            .await?);
        row.map(TorrentJob::try_from).transpose()
    }

    /// What was submitted for `id`, as [`NewTorrentJob::source`] stored it.
    pub async fn torrent_source(&self, id: JobId) -> Result<Option<Vec<u8>>, Error> {
        Ok(on!(self, pool => sqlx::query_scalar(
            "SELECT data FROM torrent_sources WHERE job_id = $1",
        )
        .bind(id.0)
        .fetch_optional(pool)
        .await?))
    }

    /// A stored file layout with its torrent.
    pub async fn torrent_manifest(&self, id: Uuid) -> Result<Option<(InfoHash, Vec<u8>)>, Error> {
        let row: Option<(String, Vec<u8>)> = on!(self, pool => sqlx::query_as(
            "SELECT info_hash, data FROM torrent_manifests WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?);
        row.map(|(hash, data)| Ok((info_hash(&hash)?, data)))
            .transpose()
    }

    /// The job `client` is offered for torrent `hash`; `None` as the client means the jobs
    /// added by hand.
    pub async fn offered_torrent(
        &self,
        client: Option<Uuid>,
        hash: InfoHash,
    ) -> Result<Option<TorrentJob>, Error> {
        let row: Option<JobRow> = on!(self, pool => sqlx::query_as(OFFERED)
            .bind(client)
            .bind(hash.to_string())
            .fetch_optional(pool)
            .await?);
        row.map(TorrentJob::try_from).transpose()
    }

    /// The job an event of Arr `instance` about torrent `hash` means. The Arr names no
    /// generation, so `path`, where it took the file from, decides between them: the job that
    /// handed that path off, then the one whose folder holds it, then the only one with a
    /// folder. An Arr that sees our files somewhere else names the same category and folder
    /// below another root. `None` when that leaves no single job; never act on a guess.
    pub async fn torrent_for_arr(
        &self,
        instance: Uuid,
        hash: InfoHash,
        path: Option<&str>,
    ) -> Result<Option<TorrentJob>, Error> {
        let sql =
            select_jobs!("WHERE info_hash = $1 AND arr_instance = $2 ORDER BY generation, id");
        let mut found = jobs(on!(self, pool => sqlx::query_as(sql)
            .bind(hash.to_string())
            .bind(instance)
            .fetch_all(pool)
            .await?))?;
        if let Some(path) = path {
            let handed: Option<Option<Uuid>> = on!(self, pool => sqlx::query_scalar(
                "SELECT job_id FROM handoff_files WHERE path = $1",
            )
            .bind(path)
            .fetch_optional(pool)
            .await?);
            if let Some(job) = handed.flatten() {
                return Ok(found.into_iter().find(|j| j.id.0 == job));
            }
            let path = format!("{}/", path.replace('\\', "/").trim_end_matches('/'));
            let exact = |j: &TorrentJob| {
                folder_of(j).is_some_and(|folder| path.starts_with(&format!("{folder}/")))
            };
            let mapped = |j: &TorrentJob| {
                folder_of(j)
                    .and_then(|folder| {
                        let (at, _) = folder.rmatch_indices('/').nth(1)?;
                        Some(format!("{}/", &folder[at..]))
                    })
                    .is_some_and(|end| path.contains(&end))
            };
            if found.iter().any(exact) {
                found.retain(exact);
            } else if found.iter().any(mapped) {
                found.retain(mapped);
            }
        }
        if found.len() > 1 {
            found.retain(TorrentJob::is_published);
        }
        Ok(if found.len() == 1 { found.pop() } else { None })
    }

    /// Whether one of our jobs ever used item `remote_id` of account `account`.
    pub async fn remote_is_ours(&self, account: Uuid, remote_id: &str) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query_scalar(OURS)
        .bind(account)
        .bind(remote_id)
        .fetch_one(pool)
        .await?))
    }

    /// The jobs client `client` is offered, oldest first.
    pub async fn client_torrents(&self, client: Uuid) -> Result<Vec<TorrentJob>, Error> {
        jobs(on!(self, pool => sqlx::query_as(CLIENT).bind(client).fetch_all(pool).await?))
    }

    /// Up to `limit` unfinished jobs to work on at `now`: neither paused nor waiting, and
    /// their account is not held. An account out of quota still finishes what it has. A
    /// change that was just sent is a wait, see [`TORRENT_LEASE_MS`].
    pub async fn due_torrents(&self, now: i64, limit: i64) -> Result<Vec<TorrentJob>, Error> {
        jobs(on!(self, pool => sqlx::query_as(DUE)
            .bind(now)
            .bind(limit)
            .fetch_all(pool)
            .await?))
    }

    /// Ended jobs a worker has to settle at `now`: an unanswered change whose claim keeps
    /// other jobs away from the torrent, or the reserved outputs of a publication that was
    /// cancelled, or failed and is on no list anymore. A search for a change waits with the
    /// account; outputs do not need it.
    pub async fn unsettled_torrents(&self, now: i64) -> Result<Vec<TorrentJob>, Error> {
        jobs(on!(self, pool => sqlx::query_as(UNSETTLED).bind(now).fetch_all(pool).await?))
    }

    /// One page of jobs matching `q`, and how many match in total.
    pub async fn torrent_page(
        &self,
        q: &TorrentQuery<'_>,
    ) -> Result<(Vec<TorrentJob>, u64), Error> {
        macro_rules! filter {
            ($list:literal) => {
                concat!(
                    "WHERE ",
                    $list,
                    " AND ($1 IS NULL OR state = $1) AND ($2 IS NULL OR client_id = $2) \
                     AND ($3 IS NULL OR account_id = $3) AND ($4 IS NULL OR category = $4) \
                     AND ($5 IS NULL OR name_folded LIKE $5 ESCAPE '\\') \
                     AND ($6 IS NULL OR ",
                    refused!(),
                    " = $6)"
                )
            };
        }
        macro_rules! page {
            ($list:literal, $order:literal) => {
                (
                    select_jobs!(concat!(filter!($list), $order, " LIMIT $7 OFFSET $8")),
                    concat!("SELECT COUNT(*) FROM torrent_jobs ", filter!($list)),
                )
            };
        }
        let (page, count) = match q.list {
            TorrentList::Unfinished => page!("state < 6", " ORDER BY created_at, id"),
            TorrentList::Active => {
                page!("history_visible AND state < 6", " ORDER BY created_at, id")
            }
            TorrentList::Finished => page!(
                "history_visible AND state >= 6",
                " ORDER BY finished_at DESC, id"
            ),
        };
        let search = q.search.map(|s| format!("%{}%", like_escape(&fold(s))));
        let state = q.state.map(|s| s as i16);
        let (rows, total): (Vec<JobRow>, i64) = on!(self, pool => {
            let rows = sqlx::query_as(page)
                .bind(state)
                .bind(q.client)
                .bind(q.account)
                .bind(q.category)
                .bind(search.as_deref())
                .bind(q.refused)
                .bind(q.limit)
                .bind(q.offset)
                .fetch_all(pool)
                .await?;
            let total = sqlx::query_scalar(count)
                .bind(state)
                .bind(q.client)
                .bind(q.account)
                .bind(q.category)
                .bind(search.as_deref())
                .bind(q.refused)
                .fetch_one(pool)
                .await?;
            (rows, total)
        });
        Ok((jobs(rows)?, total.cast_unsigned()))
    }

    /// How many jobs people are shown as unfinished or failed, by state, without refused ones.
    pub async fn torrent_counts(&self) -> Result<Vec<(TorrentState, u64)>, Error> {
        const SQL: &str = concat!(
            "SELECT state, COUNT(*) FROM torrent_jobs WHERE history_visible \
             AND (state < 6 OR (state = 7 AND NOT ",
            refused!(),
            ")) GROUP BY state ORDER BY state"
        );
        let rows: Vec<(i16, i64)> = on!(self, pool => sqlx::query_as(SQL).fetch_all(pool).await?);
        rows.into_iter()
            .map(|(state, jobs)| Ok((state.try_into()?, jobs.cast_unsigned())))
            .collect()
    }

    /// Whether `job` is a torrent whose handoff is still offered: what keeps a completed
    /// link that its app deleted hidden, as a history row does for an NZB job.
    pub async fn torrent_offered(&self, job: JobId) -> Result<bool, Error> {
        let found: Option<i32> = on!(self, pool => sqlx::query_scalar(
            "SELECT 1 FROM torrent_jobs WHERE id = $1 AND client_visible",
        )
        .bind(job.0)
        .fetch_optional(pool)
        .await?);
        Ok(found.is_some())
    }
}

/// `ids` in one order, so two batches cannot deadlock on each other's rows.
fn in_order(ids: &[JobId]) -> std::collections::BTreeSet<Uuid> {
    ids.iter().map(|id| id.0).collect()
}
