//! Health bookkeeping of files: the state and schedule of each file, the results of
//! its checks, its container evidence, and the releases we asked an Arr to replace.

use infinidysk_core::{BlobId, ItemId, ItemKind, name::fold};
use uuid::Uuid;

use crate::files::latest_check;
use crate::{
    Change, Db, Defect, Error, Item, ItemRow, ListingChange, Ordering, Pool, health_result,
    item_columns, like_escape, now_ms, on, probe_item_gone, repair_action, replacements,
};

/// Message ids [`Db::rejection`] compares per query, plus one bind for `now`: far below the
/// bind limits of SQLite (32,766) and PostgreSQL (65,535).
const REJECTION_BATCH: usize = 500;

/// Files per health state; `items_health_summary` covers it.
const HEALTH_SUMMARY: &str = "SELECT health_state, CAST(COUNT(*) AS BIGINT) FROM items \
                              WHERE kind <> $1 AND meta_blob IS NOT NULL GROUP BY health_state";

/// `FROM … WHERE …` of the files in state `$1`, directories (`$2`) left out: the files
/// [`HEALTH_SUMMARY`] counts in that state, so `items_health_summary` covers it too.
macro_rules! files_in_state {
    () => {
        "FROM items WHERE health_state = $1 AND kind <> $2 AND meta_blob IS NOT NULL"
    };
}

const STATE_COUNT: &str = concat!("SELECT CAST(COUNT(*) AS BIGINT) ", files_in_state!());

/// The ids of every file in state `$1`, newest first, in the order of [`STATE_PAGE`].
const STATE_IDS: &str = concat!(
    "SELECT id ",
    files_in_state!(),
    " ORDER BY created_at DESC, id DESC"
);

/// One page of the files in state `$1` (`$3` rows from `$4`), newest first, each with its
/// newest check and the message of its newest check whose repair step is `$5`.
const STATE_PAGE: &str = concat!(
    "SELECT i.*, h.created_at AS h_created_at, h.result AS h_result, h.repair AS h_repair, \
     h.message AS h_message, (SELECT g.message FROM health_checks g \
     WHERE g.item_id = i.id AND g.repair = $5 ORDER BY g.created_at DESC, g.id DESC LIMIT 1) \
     AS reason FROM (SELECT ",
    item_columns!(),
    ", user_action, user_action_at ",
    files_in_state!(),
    " ORDER BY created_at DESC, id DESC LIMIT $3 OFFSET $4) i LEFT JOIN health_checks h ON h.id = ",
    latest_check!("i.id"),
    " ORDER BY i.created_at DESC, i.id DESC"
);

/// The files whose user request (re-check or replacement) is still running: requested
/// and in states `$1`–`$4` (unchecked, suspect, repairing, hidden).
const AWAITING_USER_ACTION: &str = "SELECT CAST(COUNT(*) AS BIGINT) FROM items \
                                    WHERE user_action IS NOT NULL \
                                    AND health_state IN ($1, $2, $3, $4)";

/// [`AWAITING_USER_ACTION`] with its states bound.
fn bind_awaiting<'q, DB, O>(
    query: sqlx::query::QueryScalar<'q, DB, O, <DB as sqlx::Database>::Arguments>,
) -> sqlx::query::QueryScalar<'q, DB, O, <DB as sqlx::Database>::Arguments>
where
    DB: sqlx::Database,
    i16: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
{
    query
        .bind(HealthState::Unchecked as i16)
        .bind(HealthState::Suspect as i16)
        .bind(HealthState::Repairing as i16)
        .bind(HealthState::Hidden as i16)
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

impl HealthState {
    /// A file that reaches this state is done with the user's request: it works, or it is
    /// not checked at all. A file that needs action again keeps the request on record.
    const fn ends_user_action(self) -> bool {
        matches!(self, Self::Healthy | Self::Degraded | Self::Ignored)
    }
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

/// What [`Db::finish_health_unless_playing`] did with a health step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepWrite {
    /// A newer observation or request superseded the step; nothing was written.
    Superseded,
    /// Playback superseded the repair, but its accepted Arr request committed. The file
    /// kept its state.
    Acknowledged,
    /// There is no such file.
    Gone,
    /// The file moved from state `before` to state `after` in one transaction. `after` is
    /// the step's state unless playback held a file back from hiding.
    Stored {
        before: HealthState,
        after: HealthState,
    },
}

impl StepWrite {
    /// Whether the step committed, as [`Db::finish_health`] reports it.
    #[must_use]
    pub const fn committed(self) -> bool {
        !matches!(self, Self::Superseded)
    }
}

/// What a write meant for files in one health state did to one file: the state is checked
/// in the write's own transaction, so a file that left it is never touched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guarded {
    Applied,
    /// There is no such item.
    NotFound,
    /// The file is in another state now.
    LeftState,
}

/// What the user last asked for a file that needed action. Stored as `SMALLINT`; values
/// must never change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum UserAction {
    Recheck = 1,
    Replacement = 2,
}

impl TryFrom<i16> for UserAction {
    type Error = Error;

    fn try_from(v: i16) -> Result<Self, Error> {
        match v {
            1 => Ok(Self::Recheck),
            2 => Ok(Self::Replacement),
            _ => Err(Error::Corrupt("unknown user action")),
        }
    }
}

/// A user request and when it was made, Unix milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserRequest {
    pub action: UserAction,
    pub at: i64,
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
    /// A pending repair grant from the Health page or Explorer.
    /// Only skips startup grace. Active readers are always protected.
    pub manual_repair: bool,
    /// Deadline of an accepted Arr replacement, in Unix milliseconds. Playback
    /// can keep the file visible until a check confirms it still needs repair.
    pub hidden_until: Option<i64>,
    pub recheck: Recheck,
    /// Unix milliseconds of the first confirmed article miss; stored only while `suspect`.
    pub suspect_since: Option<i64>,
    /// Set while a repair waits for the Arr's grab after blocklisting the release. Read
    /// only: [`Db::set_blocklisted`] stores it, and [`Db::set_health`] keeps the stored one
    /// while the file stays `repairing` and clears it otherwise.
    pub blocklisted: Option<Blocklisted>,
    /// Revision of work that supersedes a running check. Playback reports, manual
    /// repair requests, action resets, patch resets, PAR2 wake-ups and late Arr
    /// acknowledgments advance it even when the holes, priority and due time are unchanged.
    pub repair_request: i64,
}

/// The exact file metadata a report or check read, and its new bytes if holes changed.
#[derive(Clone, Copy, Debug)]
pub struct HealthMetadata<'a> {
    pub id: BlobId,
    pub generation: i64,
    pub changed: Option<&'a [u8]>,
}

/// What [`Db::finish_health`] writes with a health step's status.
#[derive(Clone, Copy, Debug, Default)]
pub struct Finish<'a> {
    /// The step started in `repairing` and can finish across automatic patch resets.
    pub from_repair: bool,
    /// Check the observation even when a clean check leaves the blob unchanged.
    pub metadata: Option<HealthMetadata<'a>>,
    /// Queue media analysis with the passing verdict.
    pub analyze: bool,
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
    grant_at: Option<i64>,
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
            manual_repair: r.grant_at.is_some_and(|at| {
                at > now_ms().saturating_sub(replacements::REPLACEMENT_WINDOW_MS)
            }),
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

/// Filters for [`Db::health_checks`]; `None` matches anything.
#[derive(Clone, Copy, Debug, Default)]
pub struct HealthFilter<'a> {
    /// Case-insensitive substring of the checked path.
    pub search: Option<&'a str>,
    pub result: Option<HealthResult>,
}

macro_rules! select_health {
    ($filter:literal) => {
        concat!(
            "SELECT ",
            item_columns!(),
            ", last_health_check, next_health_check, repair_attempts, hidden_until, \
             CASE WHEN health_state = 4 THEN (\
                 SELECT MAX(a.created_at) FROM replacement_attempts a WHERE a.item_id = items.id \
                 AND a.instance_id IS NULL AND a.requested_at IS NULL) END AS grant_at, \
             recheck_requested, suspect_since, blocklist_arr, blocklist_since, repair_request \
             FROM items ",
            $filter
        )
    };
}

// 3 = suspect, 4 = repairing, 5 = hidden, 7 = ignored. A suspect file's
// confirming re-check is repair work, so it runs with routine checks off.
macro_rules! health_work_sql {
    ($candidates:literal) => {
        concat!(
            select_health!(
                "WHERE kind <> $1 AND meta_blob IS NOT NULL AND ( \
                    (recheck_requested > 0 AND health_state NOT IN (4, 5)) \
                    OR (COALESCE(next_health_check, 0) <= $2 \
                        AND (recheck_requested = -1 OR health_state IN (3, 4, 5) \
                            OR ($3 AND health_state <> 7))))"
            ),
            $candidates,
            " ORDER BY CASE WHEN COALESCE(next_health_check, 0) > $5 \
                    AND (recheck_requested <= 0 OR health_state IN (4, 5)) THEN 5 \
                WHEN recheck_requested = 2 THEN 0 \
                WHEN health_state IN (4, 5) \
                    OR (health_state = 3 AND COALESCE(next_health_check, 0) <= $5) THEN 1 \
                WHEN health_state = 0 THEN 2 WHEN recheck_requested = 1 THEN 3 ELSE 4 END, \
                COALESCE(next_health_check, 0), COALESCE(release_date, created_at) DESC \
             LIMIT $4"
        )
    };
}

// Within a (HealthState, Recheck) pair, a later check cannot become eligible
// first or outrank an earlier one. Only the first file can win a one-row query.
// Keep both VALUES lists in sync with the stored enum values.
const NEXT_HEALTH_WORK: &str = health_work_sql!(
    " AND id IN ( \
        WITH states(state) AS (VALUES (0), (1), (2), (3), (4), (5), (6), (7)), \
             reasons(reason) AS (VALUES (-1), (0), (1), (2)) \
        SELECT (SELECT w.id FROM items w \
                WHERE w.kind <> 1 AND w.meta_blob IS NOT NULL \
                  AND w.health_state = states.state AND w.recheck_requested = reasons.reason \
                ORDER BY COALESCE(w.next_health_check, 0), \
                         COALESCE(w.release_date, w.created_at) DESC LIMIT 1) \
        FROM states CROSS JOIN reasons)"
);

/// Adds a [`HealthCheck`] to the history; [`bind_health_check!`] binds it.
pub(crate) const INSERT_HEALTH_CHECK: &str = "INSERT INTO health_checks \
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

pub(crate) use bind_health_check;

/// The caller has locked the item. Lock its blob second, as in repair publication.
/// A stale observation rolls back the whole step, including any pending recheck change,
/// and returns `$stale`.
macro_rules! health_metadata {
    ($db:expr, $tx:ident, $item:expr, $metadata:expr, $stale:expr) => {
        if let Some(meta) = $metadata {
            let current = if let Some(bytes) = meta.changed {
                sqlx::query("UPDATE blobs SET data = $3, generation = generation + 1 \
                    WHERE id = $1 AND generation = $2 AND id = (SELECT meta_blob FROM items WHERE id = $4)")
                    .bind(meta.id.0).bind(meta.generation).bind(bytes).bind($item.0)
                    .execute(&mut *$tx).await?.rows_affected() == 1
            } else {
                let sql = match $db.pool {
                    Pool::Sqlite(_) => "SELECT 1 FROM blobs WHERE id = $1 AND generation = $2 AND id = (SELECT meta_blob FROM items WHERE id = $3)",
                    Pool::Postgres(_) => "SELECT 1 FROM blobs WHERE id = $1 AND generation = $2 AND id = (SELECT meta_blob FROM items WHERE id = $3) FOR SHARE",
                };
                sqlx::query(sql).bind(meta.id.0).bind(meta.generation).bind($item.0)
                    .fetch_optional(&mut *$tx).await?.is_some()
            };
            if !current {
                $tx.rollback().await?;
                return Ok($stale);
            }
        }
    };
}

impl Db {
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

    async fn health_work(
        &self,
        until: i64,
        now: i64,
        routine: bool,
        limit: i64,
    ) -> Result<Vec<(Item, HealthStatus)>, Error> {
        let sql = if limit == 1 {
            NEXT_HEALTH_WORK
        } else {
            health_work_sql!("")
        };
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

    /// Record the first article miss and its recheck with the holes. A structural
    /// hold is not a prior article miss. A changed layout only needs a fresh check.
    /// Return false if the caller must merge against newer metadata.
    pub async fn report_playback(
        &self,
        id: ItemId,
        metadata: Option<HealthMetadata<'_>>,
    ) -> Result<bool, Error> {
        // Action needed (6) still runs checks. Invalidate an old result without
        // changing its schedule. Leave repairs, replacements and ignored files alone.
        // A reset saves the nonnegative revision of the interrupted repair.
        // Playback keeps only its right to acknowledge an Arr reply. Store the
        // bitwise complement (negative even for revision zero) once so another
        // report cannot restore the right to hide the file.
        let sql = "UPDATE items SET repair_request = repair_request + 1, \
                   reset_repair_request = CASE WHEN reset_repair_request >= 0 \
                       THEN ~reset_repair_request ELSE reset_repair_request END, \
                   recheck_requested = CASE WHEN health_state = 6 THEN recheck_requested ELSE 2 END, \
                   health_state = CASE WHEN $3 AND health_state <> 6 THEN 3 ELSE health_state END, \
                   suspect_since = CASE WHEN $3 AND health_state <> 6 AND \
                       (health_state <> 3 OR EXISTS (SELECT 1 FROM media_probes \
                       WHERE item_id = $1 AND structural_hold <> 0)) THEN $2 ELSE suspect_since END \
                   WHERE id = $1 AND kind <> 4 AND health_state IN (0, 1, 2, 3, 6) \
                   RETURNING health_state";
        let updated = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if matches!(self.pool, Pool::Postgres(_)) {
                sqlx::query("SELECT id FROM items WHERE id = $1 FOR UPDATE")
                    .bind(id.0).execute(&mut *tx).await?;
            }
            health_metadata!(self, tx, id, metadata, false);
            let state: Option<i16> = sqlx::query_scalar(sql).bind(id.0).bind(now_ms())
                .bind(metadata.is_some()).fetch_optional(&mut *tx).await?;
            if metadata.is_some() && state == Some(HealthState::Suspect as i16) {
                sqlx::query("UPDATE media_probes SET structural_hold = 0 WHERE item_id = $1 AND structural_hold <> 0")
                    .bind(id.0).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            state.is_some()
        });
        if metadata.is_some_and(|m| m.changed.is_some()) {
            self.blob_epoch.fetch_add(1, Ordering::Release);
        }
        if updated {
            self.notify(Change::Health);
        }
        Ok(true)
    }

    /// Stores `status` only if [`HealthStatus::repair_request`] is unchanged.
    /// A newer playback report or manual request keeps its state and due time.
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
    /// `finish` names. Patch resets keep the interrupted repair's revision until
    /// a step finishes or a newer request supersedes it. Only [`Finish::from_repair`]
    /// can use that revision. Checks always need the current revision.
    /// If playback superseded the repair, an accepted Arr request still commits
    /// its attempt, budget charge and history once. This returns true for that
    /// acknowledgment while leaving the file visible and its playback recheck due.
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
        self.finish_health_unless_playing(id, status, handled, pending, finish, || None)
            .await
            .map(StepWrite::committed)
    }

    /// Check playback after taking the item lock. An accepted Arr request
    /// still commits once, but the file stays visible until the hold ends. The result
    /// names the state the write replaced, read under the same lock.
    pub async fn finish_health_unless_playing(
        &self,
        id: ItemId,
        status: &HealthStatus,
        handled: Recheck,
        pending: Recheck,
        finish: Finish<'_>,
        defer_hide: impl Fn() -> Option<i64>,
    ) -> Result<StepWrite, Error> {
        const STORED: &str = "SELECT path, health_state, repair_request, reset_repair_request \
                              FROM items WHERE id = $1";
        const STORED_LOCKED: &str = "SELECT path, health_state, repair_request, reset_repair_request \
                                     FROM items WHERE id = $1 FOR UPDATE";
        // An interrupted repair consumes its saved revision once. Supersede
        // any check that read the reset file before this response arrived.
        let sql = "UPDATE items SET health_state = $2, last_health_check = $3, \
                   repair_request = repair_request + CASE WHEN reset_repair_request = $12 THEN 1 ELSE 0 END, \
                   reset_repair_request = NULL, \
                   next_health_check = $4, repair_attempts = $5, hidden_until = $6, \
                   recheck_requested = CASE WHEN recheck_requested = $7 THEN $9 \
                   ELSE recheck_requested END, suspect_since = $8, \
                   blocklist_arr = CASE WHEN $10 THEN blocklist_arr END, \
                   blocklist_since = CASE WHEN $10 THEN blocklist_since END, \
                   user_action = CASE WHEN $11 THEN NULL ELSE user_action END, \
                   user_action_at = CASE WHEN $11 THEN NULL ELSE user_action_at END \
                   WHERE id = $1";
        let grants = "DELETE FROM replacement_attempts \
                      WHERE item_id = $1 AND instance_id IS NULL AND requested_at IS NULL";
        let attempts = "UPDATE replacement_attempts SET requested_at = $2 \
                        WHERE item_id = $1 AND instance_id IS NOT NULL AND requested_at IS NULL";
        let fallbacks = "UPDATE replacement_attempts SET fallback_pending = NULL \
                         WHERE item_id = $1 AND fallback_pending IS NOT NULL";
        let superseded = "UPDATE replacement_attempts \
                          SET requested_at = COALESCE(eligible_from, created_at), grab_wait = NULL \
                          WHERE item_id = $1 AND instance_id IS NOT NULL AND requested_at IS NULL";
        // The item lock protects the interrupted revision. Only the accepted
        // attempt or its pending fallback can spend a unit of repair budget.
        let acknowledge = "UPDATE replacement_attempts \
                           SET requested_at = $2, fallback_pending = NULL, grab_wait = NULL \
                           WHERE id = $1 AND item_id = $3 AND instance_id IS NOT NULL \
                           AND (requested_at IS NULL OR fallback_pending IS NOT NULL)";
        let suspect_since = status
            .suspect_since
            .filter(|_| status.state == HealthState::Suspect);
        let stored = if matches!(self.pool, Pool::Postgres(_)) {
            STORED_LOCKED
        } else {
            STORED
        };
        let Finish {
            from_repair,
            metadata,
            analyze,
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
        let (changed_path, written) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let before: Option<(String, i16, i64, Option<i64>)> = sqlx::query_as(stored)
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some((_, _, request, interrupted)) = &before
                && *request != status.repair_request
                && !(from_repair && *interrupted == Some(status.repair_request))
            {
                // Only the repair displaced by report_playback may acknowledge.
                // A later manual repair can carry the same playback priority.
                if from_repair
                    && *interrupted == Some(!status.repair_request)
                    && let (Some((attempt, at)), Some(row)) = (replaced, check)
                    && row.item_id == id
                    && row.repair == Repair::ReplacementRequested
                    && sqlx::query(acknowledge)
                        .bind(attempt)
                        .bind(at)
                        .bind(id.0)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected() == 1
                {
                    // Retain the original wait for reconciliation if the recheck
                    // confirms the damage. A check with the old budget starts over.
                    sqlx::query("UPDATE items SET reset_repair_request = NULL, hidden_until = $2, \
                                 repair_request = repair_request + 1, \
                                 repair_attempts = repair_attempts + 1 WHERE id = $1")
                        .bind(id.0)
                        .bind(status.hidden_until)
                        .execute(&mut *tx)
                        .await?;
                    sqlx::query(superseded).bind(id.0).execute(&mut *tx).await?;
                    bind_health_check!(sqlx::query(INSERT_HEALTH_CHECK), row)
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;
                    self.notify(Change::Health);
                    return Ok(StepWrite::Acknowledged);
                }
                tx.rollback().await?;
                return Ok(StepWrite::Superseded);
            }
            // Read before any write, so an unknown stored state fails the whole step.
            let before_state = before
                .as_ref()
                .map(|(_, state, ..)| HealthState::try_from(*state))
                .transpose()?;
            health_metadata!(self, tx, id, metadata, StepWrite::Superseded);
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
                .bind(status.state.ends_user_action())
                .bind(status.repair_request)
                .execute(&mut *tx)
                .await?;
            if let Some((attempt, now)) = replaced {
                // Its search reached the Arr, so a fallback it started is no longer pending.
                sqlx::query(
                    "UPDATE replacement_attempts SET requested_at = $2, fallback_pending = NULL, deferred_request = NULL \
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
            if analyze {
                sqlx::query(crate::media_probe::REQUEST).bind(id.0).bind(now)
                    .execute(&mut *tx).await?;
            }
            if let Some(verdict) = verdict
                && let Some((path, ..)) = &before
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
            // The Arr acknowledgement and its charge stand even when a reader
            // returned during the writes. Keep the accepted deadline to resume it.
            let mut hidden = status.state == HealthState::Hidden;
            if from_repair && hidden && let Some(until) = defer_hide() {
                if let Some((attempt, _)) = replaced {
                    // Only this uninterrupted repair can learn the download
                    // of an accepted search that had none when it was sent.
                    sqlx::query("UPDATE replacement_attempts SET deferred_request = \
                                 (SELECT repair_request FROM items WHERE id = $2) WHERE id = $1 AND awaited IS NULL")
                        .bind(attempt)
                        .bind(id.0)
                        .execute(&mut *tx).await?;
                }
                sqlx::query("UPDATE items SET health_state = $2, next_health_check = $3 WHERE id = $1")
                    .bind(id.0)
                    .bind(HealthState::Repairing as i16)
                    .bind(until)
                    .execute(&mut *tx).await?;
                hidden = false;
            }
            tx.commit().await?;
            let after = if hidden || status.state != HealthState::Hidden {
                status.state
            } else {
                HealthState::Repairing
            };
            let changed = before.and_then(|(path, state, ..)| {
                ((state == HealthState::Hidden as i16) != hidden)
                    .then_some(path)
            });
            let written = before_state
                .map_or(StepWrite::Gone, |before| StepWrite::Stored { before, after });
            (changed, written)
        });
        if metadata.is_some_and(|m| m.changed.is_some()) {
            self.blob_epoch.fetch_add(1, Ordering::Release);
        }
        // Listings filter hidden files, so a change of visibility changes them.
        if let Some(path) = changed_path {
            self.listing_changed(|| ListingChange::Items(vec![(path, Some(id))].into()));
        }
        self.notify(Change::Health);
        Ok(written)
    }

    /// Postpone a failed step without losing a playback, manual or follow-up recheck:
    /// each stays as a deferred retry, also with routine checks off. A newer report or
    /// repair request stays due immediately.
    pub async fn postpone_health(
        &self,
        id: ItemId,
        next_check: i64,
        repair_request: i64,
    ) -> Result<(), Error> {
        let sql = "UPDATE items SET next_health_check = $2, \
                   recheck_requested = CASE WHEN recheck_requested <> 0 THEN -1 ELSE 0 END \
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

    /// Replaces the retry date a committed step left on `id` with `next_check`, and its
    /// deferred retry with `pending`. Only the schedule is written, and only while the
    /// file still holds `committed`: its state, its retry date and its request revision.
    /// A newer report, eviction or wake-up keeps its state and due time. Returns false
    /// without writing when one came in.
    ///
    /// A slow enqueue can outlast its retry date. A PAR2 wake advances the revision
    /// even when it sets that exact date, so no clock comparison is needed.
    pub async fn reschedule_health(
        &self,
        id: ItemId,
        committed: &HealthStatus,
        next_check: Option<i64>,
        pending: Recheck,
    ) -> Result<bool, Error> {
        // A file without a retry date was not left one by the step, so it is not written.
        let sql = "UPDATE items SET next_health_check = $2, \
                   recheck_requested = CASE WHEN recheck_requested = $6 THEN $7 \
                   ELSE recheck_requested END \
                   WHERE id = $1 AND repair_request = $3 AND health_state = $4 \
                   AND next_health_check = $5";
        let changed = on!(self, pool => sqlx::query(sql)
            .bind(id.0)
            .bind(next_check)
            .bind(committed.repair_request)
            .bind(committed.state as i16)
            .bind(committed.next_check)
            .bind(Recheck::Deferred as i16)
            .bind(pending as i16)
            .execute(pool)
            .await?
            .rows_affected());
        if changed == 0 {
            return Ok(false);
        }
        self.notify(Change::Health);
        Ok(true)
    }

    /// Asks for a check of `id` ahead of its schedule; a more urgent pending reason wins. A
    /// hosted file has no articles to check and is left alone.
    pub async fn request_recheck(&self, id: ItemId, reason: Recheck) -> Result<(), Error> {
        let sql = "UPDATE items SET recheck_requested = $2 \
                   WHERE id = $1 AND kind <> 4 AND recheck_requested < $2";
        on!(self, pool => sqlx::query(sql)
            .bind(id.0)
            .bind(reason as i16)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(())
    }

    /// Starts the health work of `id` over, as the user asked for a file that needs action:
    /// unchecked, its repair budget reset and a check due soon, only while it still needs
    /// action. The rest of its bookkeeping is kept, as [`Self::set_health`] keeps it.
    ///
    /// It raises [`HealthStatus::repair_request`], so a routine check of the file that is
    /// already running cannot write its older state over the reset. The file's user action
    /// becomes `request`; `None` clears an earlier one.
    pub async fn restart_action_needed(
        &self,
        id: ItemId,
        request: Option<UserAction>,
    ) -> Result<Guarded, Error> {
        // A `repairing` file is never written here, so the blocklist marker clears.
        let sql = "UPDATE items SET health_state = $2, repair_attempts = 0, suspect_since = NULL, \
                   blocklist_arr = NULL, blocklist_since = NULL, repair_request = repair_request + 1, \
                   recheck_requested = CASE WHEN recheck_requested < $3 THEN $3 \
                   ELSE recheck_requested END, user_action = $5, user_action_at = $6 \
                   WHERE id = $1 AND health_state = $4";
        let changed = on!(self, pool => sqlx::query(sql)
            .bind(id.0)
            .bind(HealthState::Unchecked as i16)
            .bind(Recheck::User as i16)
            .bind(HealthState::ActionNeeded as i16)
            .bind(request.map(|r| r as i16))
            .bind(request.map(|_| now_ms()))
            .execute(pool)
            .await?
            .rows_affected());
        if changed == 0 {
            return self.why_unchanged(id).await;
        }
        self.notify(Change::Health);
        Ok(Guarded::Applied)
    }

    /// Why a guarded write left `id` alone.
    pub(crate) async fn why_unchanged(&self, id: ItemId) -> Result<Guarded, Error> {
        let exists: Option<i32> = on!(self, pool => sqlx::query_scalar(
            "SELECT 1 FROM items WHERE id = $1",
        )
        .bind(id.0)
        .fetch_optional(pool)
        .await?);
        Ok(if exists.is_some() {
            Guarded::LeftState
        } else {
            Guarded::NotFound
        })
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

    /// One page of the files that need action (`limit` rows from `offset`), newest first,
    /// with how many there are and how many wait for what the user requested, all read
    /// from one snapshot: a file is never both listed and waiting. The total is the one
    /// [`Self::health_summary`] gives; the waiting count is [`Self::awaiting_user_action`].
    pub async fn action_needed(&self, limit: i64, offset: i64) -> Result<ActionNeededList, Error> {
        let state = HealthState::ActionNeeded as i16;
        let directory = ItemKind::Directory as i16;
        let (rows, total, in_progress): (Vec<ActionNeededRow>, i64, i64) = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_read()).await?;
            let rows = sqlx::query_as(STATE_PAGE)
                .bind(state)
                .bind(directory)
                .bind(limit)
                .bind(offset)
                .bind(Repair::ActionNeeded as i16)
                .fetch_all(&mut *tx)
                .await?;
            let total = sqlx::query_scalar(STATE_COUNT)
                .bind(state)
                .bind(directory)
                .fetch_one(&mut *tx)
                .await?;
            let in_progress = bind_awaiting(sqlx::query_scalar(AWAITING_USER_ACTION))
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            (rows, total, in_progress)
        });
        let files = rows
            .into_iter()
            .map(ActionNeeded::try_from)
            .collect::<Result<_, _>>()?;
        Ok(ActionNeededList {
            files,
            total: total.cast_unsigned(),
            in_progress: in_progress.cast_unsigned(),
        })
    }

    /// How many files still wait for a re-check or a replacement the user requested.
    pub async fn awaiting_user_action(&self) -> Result<u64, Error> {
        let count: i64 = on!(self, pool => bind_awaiting(sqlx::query_scalar(AWAITING_USER_ACTION))
            .fetch_one(pool)
            .await?);
        Ok(count.cast_unsigned())
    }

    /// The ids of every file that needs action, newest first. One query reads them all, so
    /// a file that leaves the state while they are read cannot move another out of view,
    /// as it can between pages.
    pub async fn action_needed_ids(&self) -> Result<Vec<ItemId>, Error> {
        let ids: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(STATE_IDS)
            .bind(HealthState::ActionNeeded as i16)
            .bind(ItemKind::Directory as i16)
            .fetch_all(pool)
            .await?);
        Ok(ids.into_iter().map(ItemId).collect())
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

    /// How an NZB named `name` matches a release rejected and not expired at `now`, where
    /// `message_ids` are the ids to compare (the queue passes each file's first article id).
    /// One remembered id among them is an article match, which wins over a name match. The
    /// search stops at the first matching batch.
    pub async fn rejection(
        &self,
        name: &str,
        message_ids: &[&str],
        now: i64,
    ) -> Result<Rejection, Error> {
        for batch in message_ids.chunks(REJECTION_BATCH) {
            let hit: Option<i32> = on!(self, pool => {
                let mut sql = sqlx::QueryBuilder::new(
                    "SELECT 1 FROM rejected_articles a JOIN rejected_releases r \
                     ON r.id = a.release_id WHERE r.expires_at > ",
                );
                sql.push_bind(now).push(" AND a.message_id IN (");
                let mut ids = sql.separated(", ");
                for id in batch {
                    ids.push_bind(*id);
                }
                sql.push(") LIMIT 1");
                sql.build_query_scalar().fetch_optional(pool).await?
            });
            if hit.is_some() {
                return Ok(Rejection::Articles);
            }
        }
        let by_name: Option<i32> = on!(self, pool => sqlx::query_scalar(
            "SELECT 1 FROM rejected_releases WHERE name = $1 AND expires_at > $2 LIMIT 1",
        )
        .bind(name)
        .bind(now)
        .fetch_optional(pool)
        .await?);
        Ok(if by_name.is_some() {
            Rejection::Name
        } else {
            Rejection::None
        })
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
    /// An Arr accepted a replacement request.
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

/// One page of [`Db::action_needed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionNeededList {
    /// Newest first.
    pub files: Vec<ActionNeeded>,
    /// Files that need action, across all pages.
    pub total: u64,
    /// Files that wait for a re-check or a replacement the user requested.
    pub in_progress: u64,
}

/// A file that needs action, as [`Db::action_needed`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionNeeded {
    pub item: Item,
    /// The message of the newest check that gave up on the file: why it needs action.
    /// `None` once that check was pruned.
    pub reason: Option<String>,
    pub latest: Option<HealthCheck>,
    /// What the user last requested for the file, when it came back after that request.
    pub requested: Option<UserRequest>,
}

#[derive(sqlx::FromRow)]
struct ActionNeededRow {
    #[sqlx(flatten)]
    item: ItemRow,
    user_action: Option<i16>,
    user_action_at: Option<i64>,
    h_created_at: Option<i64>,
    h_result: Option<i16>,
    h_repair: Option<i16>,
    h_message: Option<String>,
    reason: Option<String>,
}

impl TryFrom<ActionNeededRow> for ActionNeeded {
    type Error = Error;

    fn try_from(r: ActionNeededRow) -> Result<Self, Error> {
        let item = Item::try_from(r.item)?;
        let latest = match (r.h_created_at, r.h_result, r.h_repair) {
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
        let requested = match (r.user_action, r.user_action_at) {
            (Some(action), Some(at)) => Some(UserRequest {
                action: UserAction::try_from(action)?,
                at,
            }),
            _ => None,
        };
        Ok(Self {
            item,
            reason: r.reason,
            latest,
            requested,
        })
    }
}

/// How an NZB matches the releases health rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// No rejected release matches.
    None,
    /// Only the name of a rejected release matches; the articles may differ. The queue
    /// imports it with a full availability check.
    Name,
    /// One compared id (a file's first article id, as the queue calls it) is remembered for
    /// a rejected release. Ids at other positions are not compared.
    Articles,
}

/// A release we asked an Arr to replace. Until `expires_at`, an NZB in which a single
/// file's first article id matches one of its remembered ids fails; an NZB matching only
/// its name imports with a full availability check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedRelease {
    pub name: String,
    /// Unix milliseconds.
    pub rejected_at: i64,
    /// Unix milliseconds.
    pub expires_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The query plan of `sql` on a new SQLite database, one row per step.
    async fn plan(sql: &str, binds: &[i64]) -> Vec<String> {
        let path = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .expect("connect");
        let Pool::Sqlite(pool) = &db.pool else {
            unreachable!("the test opens SQLite")
        };
        let explain = format!("EXPLAIN QUERY PLAN {sql}");
        let mut query = sqlx::query_as(sqlx::AssertSqlSafe(explain));
        for bind in binds {
            query = query.bind(*bind);
        }
        let plan: Vec<(i64, i64, i64, String)> = query.fetch_all(pool).await.expect("plan");
        db.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        plan.into_iter().map(|row| row.3).collect()
    }

    #[tokio::test]
    async fn next_health_work_reads_one_index_entry_per_state_and_reason() {
        let steps = plan(
            NEXT_HEALTH_WORK,
            &[ItemKind::Directory as i64, 10, 1, 1, 10],
        )
        .await;
        let keys = "INDEX items_health_work (health_state=? AND recheck_requested=?)";
        assert!(
            steps
                .iter()
                .any(|step| step.starts_with("SEARCH w ") && step.ends_with(keys)),
            "{steps:?}"
        );
        assert!(
            steps
                .iter()
                .any(|step| step.starts_with("SEARCH items ") && step.ends_with("(id=?)")),
            "{steps:?}"
        );
        // Only the final sort across the 32 candidates may need a temporary tree.
        let sorts = steps.iter().filter(|step| step.contains("TEMP B-TREE"));
        assert!(sorts.count() <= 1, "{steps:?}");
    }

    #[tokio::test]
    async fn the_health_summary_reads_its_index() {
        let plan = plan(HEALTH_SUMMARY, &[ItemKind::Directory as i64]).await;
        assert_eq!(plan, ["SCAN items USING INDEX items_health_summary"]);
    }

    /// The Health page refreshes this list on every health event, so it must not scan the
    /// library.
    #[tokio::test]
    async fn the_files_in_one_state_are_read_through_the_summary_index() {
        let search = "SEARCH items USING INDEX items_health_summary (health_state=?)";
        let state = HealthState::ActionNeeded as i64;
        let directory = ItemKind::Directory as i64;
        assert_eq!(plan(STATE_COUNT, &[state, directory]).await, [search]);
        let ids = plan(STATE_IDS, &[state, directory]).await;
        assert_eq!(ids[0], search, "{ids:?}");
        let page = plan(STATE_PAGE, &[state, directory, 50, 0, 3]).await;
        assert!(page.iter().any(|step| step == search), "{page:?}");
        assert!(!page.iter().any(|step| step == "SCAN items"), "{page:?}");
    }

    #[tokio::test]
    async fn the_files_awaiting_a_user_request_are_read_through_their_index() {
        let plan = plan(AWAITING_USER_ACTION, &[0, 3, 4, 5]).await;
        assert_eq!(
            plan,
            ["SEARCH items USING INDEX items_user_action (health_state=?)"]
        );
    }
}
