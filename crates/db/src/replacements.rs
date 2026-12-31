//! Automatic Arr replacements per piece of media: the replacement cap, and the link from
//! a replaced file to the file that replaced it (health policy §7.4).
//!
//! An attempt charges its media before the first destructive Arr call and is never given
//! back once the Arr may have acted on it. Each piece of media counts from when it was
//! charged, so media a later request adds has a window of its own. An attempt that did not
//! finish (a timeout, a restart) stays open, and the next repair of the same file through
//! the same Arr uses it again instead of starting a new one, so it counts once. An attempt
//! that only tracks a replacement the Arr queued by itself charges nothing. A request
//! the Arr accepts closes every other unfinished attempt of the file, so a repair the user
//! took over leaves no charge a later automatic repair could continue.

use std::collections::BTreeSet;

use infinidysk_core::{ItemId, JobId};
use uuid::Uuid;

use crate::{
    Change, DAY_MS, Db, Error, Guarded, HealthResult, HealthState, Pool, Repair, UserAction, on,
};

/// Automatic replacements one piece of media may have per [`REPLACEMENT_WINDOW_MS`].
pub const REPLACEMENT_LIMIT: usize = 3;
pub const REPLACEMENT_WINDOW_MS: i64 = 14 * DAY_MS;

/// One admission's slots across all media in a search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchReservation(Uuid);

/// Whether a repair may ask an Arr to replace a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Go ahead as `attempt`. `new` when this call started it; `granted` when the user's
    /// unused grant paid for it.
    Allowed {
        attempt: Uuid,
        new: bool,
        granted: bool,
        reservation: Option<SearchReservation>,
    },
    /// Some piece of media the file covers had [`REPLACEMENT_LIMIT`] attempts in the
    /// window; the earliest the next one is allowed (Unix ms).
    Capped { until: i64 },
    /// The replacement limit had room, but some piece of media had
    /// [`crate::SEARCH_LIMIT`] searches in the search window. Nothing was charged.
    SearchLimited,
    /// The file became busy before dispatch. The transaction spent nothing.
    Deferred { until: i64 },
}

/// The next Arr action. A fallback starts in its admission transaction so
/// a late playback hold can roll back its marker and both charges together.
#[derive(Clone, Copy)]
pub enum RepairStep {
    /// Blocklist and wait for the Arr's own grab.
    Wait,
    /// A new or continued destructive call.
    Replace(Option<Uuid>),
    /// Start a fallback after a failed download.
    Fallback(Option<Uuid>),
    /// The delete already reached the Arr. Only the search limit applies.
    Search(Uuid),
}

const START_FALLBACK: &str = "UPDATE replacement_attempts \
                   SET awaited = NULL, awaited_job = NULL, eligible_from = $2, \
                   fallback_pending = $2, \
                   grab_wait = NULL, deferred_request = NULL WHERE id = $1";

const END_WAIT: &str = "UPDATE replacement_attempts SET grab_wait = NULL, eligible_from = $2 \
                        WHERE id = $1 AND grab_wait IS NOT NULL";

/// The form a download id is stored and compared in. The Arr may report the id of one of
/// our jobs in any form a UUID has, and the import webhook names it hyphenated, so a UUID
/// is stored hyphenated and lowercase; other ids (another client's) are only lowercased.
fn download_key(download: &str) -> String {
    Uuid::try_parse(download).map_or_else(
        |_| download.to_ascii_lowercase(),
        |id| id.hyphenated().to_string(),
    )
}

/// A download as an Arr names it. The id of an NZB download is its job. The torrent jobs of
/// one torrent share theirs, the info hash, so `job` tells them apart where it is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Download<'a> {
    pub id: &'a str,
    pub job: Option<JobId>,
}

impl<'a> From<&'a str> for Download<'a> {
    fn from(id: &'a str) -> Self {
        Self { id, job: None }
    }
}

impl<'a> From<&'a String> for Download<'a> {
    fn from(id: &'a String) -> Self {
        id.as_str().into()
    }
}

/// The download an attempt waits for, when the Arr queued only one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Awaited<'a>(pub Option<Download<'a>>);

impl<'a> From<Option<&'a str>> for Awaited<'a> {
    fn from(id: Option<&'a str>) -> Self {
        Self(id.map(Download::from))
    }
}

impl Awaited<'_> {
    /// The stored form: the key and the job.
    fn stored(self) -> (Option<String>, Option<Uuid>) {
        let key = self.0.map(|d| d.id).filter(|id| !id.trim().is_empty());
        let job = self.0.and_then(|d| d.job).filter(|_| key.is_some());
        (key.map(download_key), job.map(|job| job.0))
    }
}

/// A replaced file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replaced {
    pub attempt: Uuid,
    pub item: ItemId,
    pub path: String,
}

/// The open attempt of an item that Arr `$3` may use for kind `$4`: a grant no repair
/// used yet first, else its own unfinished attempt; newest first. Another Arr's
/// unfinished attempt does not hide either. The window counts from the latest request's
/// start, a fallback search's included. An attempt with a successor is closed: the
/// successor vouches only for the media it covered when linked, so that set must not grow.
const OPEN: &str = "SELECT id, instance_id FROM replacement_attempts \
                    WHERE item_id = $1 AND requested_at IS NULL AND successor IS NULL \
                    AND COALESCE(eligible_from, created_at) > $2 \
                    AND (instance_id IS NULL OR (instance_id = $3 AND kind = $4)) \
                    ORDER BY CASE WHEN instance_id IS NULL THEN 0 ELSE 1 END, \
                    created_at DESC LIMIT 1";

/// A grant of an item that no repair used yet.
const GRANT: &str = "SELECT id FROM replacement_attempts \
                     WHERE item_id = $1 AND requested_at IS NULL AND instance_id IS NULL \
                     AND created_at > $2 LIMIT 1";

/// When media `$3` of kind `$2` was charged through `$1` in the window, newest first.
const COUNTED: &str = "SELECT m.charged_at FROM replacement_attempts a \
                       JOIN replacement_media m ON m.attempt_id = a.id \
                       WHERE a.instance_id = $1 AND a.kind = $2 AND m.media_id = $3 \
                       AND m.charged_at > $4 ORDER BY m.charged_at DESC";

/// Charges media `$2` to attempt `$1` at `$3`, unless it is charged already.
const CHARGE: &str = "INSERT INTO replacement_media (attempt_id, media_id, charged_at) \
                      VALUES ($1, $2, $3) ON CONFLICT (attempt_id, media_id) \
                      DO UPDATE SET charged_at = excluded.charged_at \
                      WHERE replacement_media.charged_at IS NULL";

/// Keeps `$2` as the first conclusive health check result of item `$1`, checked at `$3`,
/// if none is kept yet. The file's age does not matter: a link made later reports the
/// first check, whenever it ran.
pub(crate) const KEEP_RESULT: &str = "INSERT INTO replacement_results (item_id, result, checked_at) \
                                      SELECT id, $2, $3 FROM items WHERE id = $1 \
                                      ON CONFLICT (item_id) DO NOTHING";

/// Pairs of an attempt and a recorded import of a file that replaces it
/// ([`Db::link_replacement`]), earliest import first. The join starts from the media the
/// two share, so attempts for other media are never read; the import must then cover
/// every piece of media the attempt covers. A download matches by its job where either side
/// names one, else by its id. An attempt whose repair waits for the Arr's
/// grab ([`Db::begin_waiting_replacement`]) is not linked until the wait ends. `$1` is the
/// window; `$2` is what `$filter` names.
macro_rules! imported {
    ($filter:literal) => {
        concat!(
            "SELECT DISTINCT a.id, a.item_id, a.path, i.successor, i.imported_at \
             FROM replacement_imports i \
             JOIN replacement_media m ON m.media_id = i.media_id \
             JOIN replacement_attempts a ON a.id = m.attempt_id \
             AND a.instance_id = i.instance_id AND a.kind = i.kind \
             WHERE ",
            $filter,
            " AND a.successor IS NULL AND a.grab_wait IS NULL AND a.item_id <> i.successor \
             AND COALESCE(a.eligible_from, a.created_at) > i.imported_at - $1 \
             AND (CASE WHEN a.awaited_job IS NULL AND i.job_id IS NULL THEN a.awaited = i.download \
             ELSE a.awaited_job = i.job_id END OR (a.awaited IS NULL \
             AND COALESCE(a.eligible_from, a.created_at) < i.imported_at)) \
             AND NOT EXISTS (SELECT 1 FROM replacement_media n WHERE n.attempt_id = a.id \
             AND NOT EXISTS (SELECT 1 FROM replacement_imports j \
             WHERE j.successor = i.successor AND j.instance_id = a.instance_id \
             AND j.kind = a.kind AND j.media_id = n.media_id)) \
             ORDER BY i.imported_at, i.successor, a.id"
        )
    };
}

/// [`imported!`] for attempt `$2`.
const IMPORTED_FOR: &str = imported!("a.id = $2");
/// [`imported!`] for the import of successor `$2`.
const IMPORTED_OF: &str = imported!("i.successor = $2");

/// Links, on transaction `$tx`, the attempts query `$sql` ([`IMPORTED_FOR`] or
/// [`IMPORTED_OF`]) finds for `$key` to the recorded import that replaces them, as
/// [`Db::link_replacement`] describes; evaluates to the files it linked. The earliest
/// import wins when several qualify.
macro_rules! link_imports {
    ($tx:expr, $sql:expr, $key:expr) => {{
        let rows: Vec<(Uuid, Uuid, String, Uuid, i64)> = sqlx::query_as($sql)
            .bind(REPLACEMENT_WINDOW_MS)
            .bind($key)
            .fetch_all(&mut *$tx)
            .await?;
        let mut linked = Vec::new();
        for (attempt, item, path, successor, _) in rows {
            let set = sqlx::query(
                "UPDATE replacement_attempts SET successor = $2 \
                 WHERE id = $1 AND successor IS NULL",
            )
            .bind(attempt)
            .bind(successor)
            .execute(&mut *$tx)
            .await?;
            if set.rows_affected() == 1 {
                linked.push(Replaced {
                    attempt,
                    item: ItemId(item),
                    path,
                });
            }
        }
        linked
    }};
}

/// Reports, on transaction `$tx`, the first conclusive result kept for successor
/// `$successor` (or `$result` when none is kept) to the history of each file it replaced
/// that has no reported outcome yet, as [`Db::report_replacement`] describes; `$message`
/// formats the row's message from the reported result. Evaluates to how many rows it wrote.
macro_rules! report_in {
    ($tx:expr, $successor:expr, $result:expr, $message:expr, $now:expr) => {{
        let successor: Uuid = $successor;
        let now: i64 = $now;
        let first: Option<i16> =
            sqlx::query_scalar("SELECT result FROM replacement_results WHERE item_id = $1")
                .bind(successor)
                .fetch_optional(&mut *$tx)
                .await?;
        let result = first
            .map(crate::health_result)
            .transpose()?
            .unwrap_or($result);
        let message = ($message)(result);
        let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            "SELECT id, item_id, path FROM replacement_attempts \
             WHERE successor = $1 AND reported_at IS NULL ORDER BY created_at",
        )
        .bind(successor)
        .fetch_all(&mut *$tx)
        .await?;
        let mut written = 0usize;
        for (attempt, item, path) in rows {
            let claimed = sqlx::query(
                "UPDATE replacement_attempts SET reported_at = $2 \
                 WHERE id = $1 AND reported_at IS NULL",
            )
            .bind(attempt)
            .bind(now)
            .execute(&mut *$tx)
            .await?
            .rows_affected();
            if claimed == 0 {
                continue;
            }
            // Waits for a concurrent report of the same pair, then conflicts with it.
            let first_of_pair = sqlx::query(
                "INSERT INTO replacement_reports (item_id, successor, reported_at) \
                 VALUES ($1, $2, $3) ON CONFLICT (item_id, successor) DO NOTHING",
            )
            .bind(item)
            .bind(successor)
            .bind(now)
            .execute(&mut *$tx)
            .await?
            .rows_affected();
            if first_of_pair == 1 {
                sqlx::query(
                    "INSERT INTO health_checks \
                     (id, created_at, item_id, path, result, repair, message, path_folded) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                )
                .bind(Uuid::now_v7())
                .bind(now)
                .bind(item)
                .bind(&path)
                .bind(result as i16)
                .bind(Repair::Replaced as i16)
                .bind(&message)
                .bind(crate::fold(&path))
                .execute(&mut *$tx)
                .await?;
                written += 1;
            }
        }
        written
    }};
}

pub(crate) use report_in;

impl Db {
    /// Starts or resumes the attempt to have Arr `instance` replace `item` (at `path`),
    /// which covers media `ids` of `kind` (`episode`, `movie`, `album`, `book`).
    ///
    /// A grant from [`Self::grant_replacement`] is used without the limit. An unfinished
    /// attempt through the same Arr for the same kind is used again; only ids it did not
    /// charge yet need room. Otherwise every id needs room under the limit, and a new
    /// attempt is recorded for all of them or for none. A grant counts from the time a
    /// repair takes it, the moment before its first destructive call.
    ///
    /// With `search`, the call also makes the Arr search, so every id also needs a search
    /// under [`crate::SEARCH_LIMIT`]: the charge and the searches are reserved together, or
    /// neither is ([`Admission::SearchLimited`]).
    #[allow(clippy::too_many_arguments)] // One admission; the arguments name what it covers.
    pub async fn begin_replacement(
        &self,
        item: ItemId,
        path: &str,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        search: bool,
        now: i64,
    ) -> Result<Admission, Error> {
        self.admit(
            item,
            path,
            instance,
            kind,
            ids,
            search,
            now,
            RepairStep::Replace(None),
            || None,
        )
        .await
    }

    /// [`Self::begin_replacement`] for a repair whose first call is a blocklist, which
    /// makes the Arr search by itself (so a search is reserved): the attempt it admits
    /// waits for that search's grab from `now`. Until the wait ends
    /// ([`Self::await_download`], [`Self::found_no_grab`]), no import links the attempt,
    /// so a file from another download that arrives meanwhile cannot claim it. The wait
    /// starts in the transaction that admits the attempt: no import can see the attempt
    /// before it waits.
    pub async fn begin_waiting_replacement(
        &self,
        item: ItemId,
        path: &str,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        now: i64,
    ) -> Result<Admission, Error> {
        self.admit(
            item,
            path,
            instance,
            kind,
            ids,
            true,
            now,
            RepairStep::Wait,
            || None,
        )
        .await
    }

    /// Continues `attempt`, which asked for or tracked `item`'s replacement, for another
    /// destructive call that covers media `ids`: the ids it did not charge yet need room
    /// under the limit, as with [`Self::begin_replacement`]. An unused grant of `item` is
    /// the user's request for this repair, so it pays instead, room or not: the ids are
    /// charged to `attempt` past the limit and the grant is used up. `attempt` keeps the
    /// charge, so a retry after an unclear Arr call continues it without paying again. An
    /// attempt pruned meanwhile, or one that has its successor, is not continued: the
    /// call is admitted as a new request, and the returned attempt is the one to use.
    /// `search` is as for [`Self::begin_replacement`].
    #[allow(clippy::too_many_arguments)] // One admission; the arguments name what it covers.
    pub async fn charge_replacement(
        &self,
        attempt: Uuid,
        item: ItemId,
        path: &str,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        search: bool,
        now: i64,
    ) -> Result<Admission, Error> {
        self.admit(
            item,
            path,
            instance,
            kind,
            ids,
            search,
            now,
            RepairStep::Replace(Some(attempt)),
            || None,
        )
        .await
    }

    /// Health's admission for a call that triggers a search. Check playback
    /// after waiting for both limits, before committing either charge.
    pub async fn admit_repair(
        &self,
        item: &crate::Item,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        step: RepairStep,
        defer: impl Fn() -> Option<i64>,
    ) -> Result<Admission, Error> {
        self.admit(
            item.id,
            &item.path,
            instance,
            kind,
            ids,
            true,
            crate::now_ms(),
            step,
            defer,
        )
        .await
    }

    /// Playback stopped the repair before either a blocklist or a search
    /// could reach the Arr. Keep the attempt for the next step.
    pub async fn release_unsent_search(&self, reservation: SearchReservation) -> Result<(), Error> {
        let _serial = self.searches.lock().await;
        on!(self, pool => sqlx::query("DELETE FROM search_reservations WHERE reservation_id = $1")
            .bind(reservation.0)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // See `charge_replacement`.
    async fn admit(
        &self,
        item: ItemId,
        path: &str,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        search: bool,
        now: i64,
        step: RepairStep,
        defer: impl Fn() -> Option<i64>,
    ) -> Result<Admission, Error> {
        let ids: BTreeSet<i64> = ids.iter().copied().collect();
        let since = now.saturating_sub(REPLACEMENT_WINDOW_MS);
        let _serial = self.replacements.lock().await;
        // Always taken after `replacements`, never before it.
        let reservation = search.then(Uuid::now_v7);
        let _searches = if search {
            Some(self.searches.lock().await)
        } else {
            None
        };
        let admission = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if let Some(until) = defer() {
                tx.rollback().await?;
                return Ok(Admission::Deferred { until });
            }
            let continued = match step {
                RepairStep::Wait => None,
                RepairStep::Replace(prior) | RepairStep::Fallback(prior) => prior,
                RepairStep::Search(attempt) => {
                    if !crate::reserve_in!(tx, instance, kind, &ids, now, reservation) {
                        tx.rollback().await?;
                        return Ok(Admission::SearchLimited);
                    }
                    if let Some(until) = defer() {
                        tx.rollback().await?;
                        return Ok(Admission::Deferred { until });
                    }
                    tx.commit().await?;
                    return Ok(Admission::Allowed { attempt, new: false, granted: false, reservation: reservation.map(SearchReservation) });
                }
            };
            // The continued attempt is the Arr's own, never a grant. One pruned meanwhile
            // is started again as a new request: the item's grant or unfinished attempt
            // is taken, as when nothing is continued. So is one that has its successor:
            // that file vouches only for the media the attempt covered when linked, so
            // the set must not grow, and another delete is another replacement.
            let continued: Option<Uuid> = match continued {
                Some(attempt) => {
                    sqlx::query_scalar(
                        "SELECT id FROM replacement_attempts \
                         WHERE id = $1 AND successor IS NULL",
                    )
                        .bind(attempt)
                        .fetch_optional(&mut *tx)
                        .await?
                }
                None => None,
            };
            let open: Option<(Uuid, Option<Uuid>)> = match continued {
                Some(attempt) => Some((attempt, Some(instance))),
                None => sqlx::query_as(OPEN)
                    .bind(item.0)
                    .bind(since)
                    .bind(instance)
                    .bind(kind)
                    .fetch_optional(&mut *tx)
                    .await?,
            };
            // A grant has no Arr yet; an unfinished attempt is the Arr's own.
            let granted = matches!(open, Some((_, None)));
            let open = open.map(|(id, _)| id);
            let charged: BTreeSet<i64> = match open {
                Some(attempt) => sqlx::query_scalar(
                    "SELECT media_id FROM replacement_media \
                     WHERE attempt_id = $1 AND charged_at IS NOT NULL",
                )
                .bind(attempt)
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect(),
                None => BTreeSet::new(),
            };
            let mut until = None;
            if !granted {
                for &id in ids.difference(&charged) {
                    let times: Vec<i64> = sqlx::query_scalar(COUNTED)
                        .bind(instance)
                        .bind(kind)
                        .bind(id)
                        .bind(since)
                        .fetch_all(&mut *tx)
                        .await?;
                    // A slot frees when the oldest charge filling the limit leaves the window.
                    if let Some(&filled) = times.get(REPLACEMENT_LIMIT - 1) {
                        let frees = filled + REPLACEMENT_WINDOW_MS;
                        until = Some(until.map_or(frees, |u: i64| u.max(frees)));
                    }
                }
            }
            // The user's grant pays for a continued attempt's call, so it is used up here.
            let mut granted = granted;
            if let Some(continued) = open.filter(|_| continued.is_some()) {
                let grant: Option<Uuid> = sqlx::query_scalar(GRANT)
                    .bind(item.0)
                    .bind(since)
                    .fetch_optional(&mut *tx)
                    .await?;
                if let Some(grant) = grant {
                    sqlx::query("DELETE FROM replacement_attempts WHERE id = $1")
                        .bind(grant)
                        .execute(&mut *tx)
                        .await?;
                    granted = true;
                    until = None;
                    debug_assert_ne!(grant, continued);
                }
            }
            if let Some(until) = until {
                tx.commit().await?;
                Admission::Capped { until }
            } else if search && !crate::reserve_in!(tx, instance, kind, &ids, now, reservation) {
                // The grant taken above stays unused.
                tx.rollback().await?;
                Admission::SearchLimited
            } else {
                let (attempt, new) = if let Some(attempt) = open {
                    if granted && continued.is_none() {
                        sqlx::query(
                            "UPDATE replacement_attempts \
                             SET instance_id = $2, kind = $3, created_at = $4 \
                             WHERE id = $1 AND instance_id IS NULL",
                        )
                        .bind(attempt)
                        .bind(instance)
                        .bind(kind)
                        .bind(now)
                        .execute(&mut *tx)
                        .await?;
                    }
                    (attempt, false)
                } else {
                    let attempt = Uuid::now_v7();
                    sqlx::query(
                        "INSERT INTO replacement_attempts \
                         (id, item_id, path, instance_id, kind, created_at) \
                         VALUES ($1, $2, $3, $4, $5, $6)",
                    )
                    .bind(attempt)
                    .bind(item.0)
                    .bind(path)
                    .bind(instance)
                    .bind(kind)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                    (attempt, true)
                };
                // A grant taken here starts with nothing charged.
                for &id in ids.difference(&charged) {
                    sqlx::query(CHARGE)
                        .bind(attempt)
                        .bind(id)
                        .bind(now)
                        .execute(&mut *tx)
                        .await?;
                }
                let marker = match step {
                    RepairStep::Wait => Some("UPDATE replacement_attempts SET grab_wait = $2 WHERE id = $1"),
                    // The grab can leave history while playback holds the repair.
                    RepairStep::Replace(_) if search => Some(END_WAIT),
                    RepairStep::Fallback(_) => Some(START_FALLBACK),
                    _ => None,
                };
                if let Some(marker) = marker {
                    sqlx::query(marker)
                        .bind(attempt)
                        .bind(now)
                        .execute(&mut *tx)
                        .await?;
                }
                if let Some(until) = defer() {
                    tx.rollback().await?;
                    Admission::Deferred { until }
                } else {
                    tx.commit().await?;
                    Admission::Allowed { attempt, new, granted, reservation: reservation.map(SearchReservation) }
                }
            }
        });
        Ok(admission)
    }

    /// Records that Arr `instance` is already bringing a replacement for `item` (at
    /// `path`, covering media `ids` of `kind`) that nobody asked for, so the file it brings
    /// can report to `item`. Charges nothing. `awaited` is the download it queued, when it
    /// is the only one; a file from it replaces `item` even if it arrived first. Repeated
    /// for the same wait (the same `awaited`), it uses the record it made. It never uses an
    /// attempt that charged something: that charge paid for another request, and must
    /// not admit a delete after this download fails. A file whose import was recorded
    /// before this replaces `item` as if it arrived after; see
    /// [`Self::replacement_successor`].
    #[allow(clippy::too_many_arguments)] // The arguments name what the record covers.
    pub async fn track_replacement(
        &self,
        item: ItemId,
        path: &str,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        awaited: impl Into<Awaited<'_>>,
        now: i64,
    ) -> Result<Uuid, Error> {
        let since = now.saturating_sub(REPLACEMENT_WINDOW_MS);
        let (awaited, job) = awaited.into().stored();
        let _serial = self.replacements.lock().await;
        let attempt = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let existing: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM replacement_attempts \
                 WHERE item_id = $1 AND instance_id = $2 AND kind = $3 \
                 AND requested_at IS NOT NULL AND successor IS NULL AND created_at > $4 \
                 AND awaited IS NOT DISTINCT FROM $5 AND awaited_job IS NOT DISTINCT FROM $6 \
                 AND NOT EXISTS (SELECT 1 FROM replacement_media m \
                 WHERE m.attempt_id = replacement_attempts.id AND m.charged_at IS NOT NULL) \
                 ORDER BY created_at DESC LIMIT 1",
            )
            .bind(item.0)
            .bind(instance)
            .bind(kind)
            .bind(since)
            .bind(awaited.as_deref())
            .bind(job)
            .fetch_optional(&mut *tx)
            .await?;
            let attempt = if let Some(attempt) = existing {
                attempt
            } else {
                let attempt = Uuid::now_v7();
                sqlx::query(
                    "INSERT INTO replacement_attempts \
                     (id, item_id, path, instance_id, kind, created_at, requested_at, awaited, \
                     awaited_job) VALUES ($1, $2, $3, $4, $5, $6, $6, $7, $8)",
                )
                .bind(attempt)
                .bind(item.0)
                .bind(path)
                .bind(instance)
                .bind(kind)
                .bind(now)
                .bind(awaited.as_deref())
                .bind(job)
                .execute(&mut *tx)
                .await?;
                attempt
            };
            for &id in ids {
                sqlx::query(
                    "INSERT INTO replacement_media (attempt_id, media_id) VALUES ($1, $2) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(attempt)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            // Its successor's import may have been recorded first.
            link_imports!(tx, IMPORTED_FOR, attempt);
            tx.commit().await?;
            attempt
        });
        Ok(attempt)
    }

    /// Marks `attempt` finished: the Arr accepted the request. The next repair of the same
    /// file is a new attempt. [`crate::Finish::replaced`] does this together with the
    /// file's state, and closes the file's other unfinished attempts; this alone is for
    /// callers without one.
    pub async fn requested_replacement(&self, attempt: Uuid, now: i64) -> Result<(), Error> {
        let sql = "UPDATE replacement_attempts SET requested_at = $2 WHERE id = $1";
        on!(self, pool => sqlx::query(sql)
            .bind(attempt)
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(())
    }

    /// Resume the accepted wait. A search that playback kept visible may
    /// learn its download on this look. After a reset and recheck only a
    /// previously known, matching download can use the attempt's charges.
    pub async fn queued_replacement(
        &self,
        item: ItemId,
        instance: Uuid,
        kind: &str,
        requested: i64,
        download: impl Into<Awaited<'_>>,
    ) -> Result<Option<Uuid>, Error> {
        let (download, job) = download.into().stored();
        let sql = "UPDATE replacement_attempts \
                   SET awaited = CASE WHEN successor IS NULL THEN $5 ELSE awaited END, \
                   awaited_job = CASE WHEN successor IS NULL THEN $6 ELSE awaited_job END \
                   WHERE item_id = $1 AND instance_id = $2 AND kind = $3 AND requested_at = $4 \
                   AND ((awaited = $5 AND awaited_job IS NOT DISTINCT FROM $6) \
                       OR (awaited IS NULL AND deferred_request = \
                       (SELECT repair_request FROM items WHERE id = $1))) RETURNING id";
        let _serial = self.replacements.lock().await;
        let attempt = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let attempt: Option<Uuid> = sqlx::query_scalar(sql)
                .bind(item.0)
                .bind(instance)
                .bind(kind)
                .bind(requested)
                .bind(download.as_deref())
                .bind(job)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(id) = attempt {
                link_imports!(tx, IMPORTED_FOR, id);
            }
            tx.commit().await?;
            attempt
        });
        Ok(attempt)
    }

    /// The attempt through Arr `instance` that asked for or tracked `item`'s replacement at
    /// or after `since` (Unix ms), if one did. Attempts the request closed with it keep
    /// their own earlier time; of several at one time, the newest started.
    pub async fn hiding_replacement(
        &self,
        item: ItemId,
        instance: Uuid,
        since: i64,
    ) -> Result<Option<Uuid>, Error> {
        let sql = "SELECT id FROM replacement_attempts \
                   WHERE item_id = $1 AND instance_id = $2 AND requested_at >= $3 \
                   ORDER BY requested_at DESC, created_at DESC LIMIT 1";
        Ok(on!(self, pool => sqlx::query_scalar(sql)
            .bind(item.0)
            .bind(instance)
            .bind(since)
            .fetch_optional(pool)
            .await?))
    }

    /// The torrent job `attempt` waits for, when that is known.
    pub async fn awaited_torrent(&self, attempt: Uuid) -> Result<Option<JobId>, Error> {
        let sql = "SELECT awaited_job FROM replacement_attempts WHERE id = $1";
        let job: Option<Option<Uuid>> =
            on!(self, pool => sqlx::query_scalar(sql).bind(attempt).fetch_optional(pool).await?);
        Ok(job.flatten().map(JobId))
    }

    /// Whether a request to replace `item` through Arr `instance` ever waited for torrent job
    /// `job`. The same job cannot hide the file again.
    pub async fn waited_for_torrent(
        &self,
        item: ItemId,
        instance: Uuid,
        job: JobId,
    ) -> Result<bool, Error> {
        let sql = "SELECT EXISTS (SELECT 1 FROM replacement_attempts WHERE item_id = $1 \
                   AND instance_id = $2 AND awaited_job = $3 AND requested_at IS NOT NULL)";
        Ok(on!(self, pool => sqlx::query_scalar(sql)
            .bind(item.0)
            .bind(instance)
            .bind(job.0)
            .fetch_one(pool)
            .await?))
    }

    /// Starts the fallback delete and search of `attempt` at `now`, after both limits
    /// admitted it and before its first call: the download it awaited failed, so it awaits
    /// none, and its successor is a file created after `now`. Stored before the call, so
    /// an import webhook that arrives while the call is still in flight links it. The
    /// fallback stays pending ([`Self::pending_fallback`]) until
    /// [`crate::Finish::replaced`] records that its search reached the Arr.
    pub async fn start_fallback(&self, attempt: Uuid, now: i64) -> Result<(), Error> {
        let sql = START_FALLBACK;
        let _serial = self.replacements.lock().await;
        on!(self, pool => sqlx::query(sql)
            .bind(attempt)
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(())
    }

    /// The attempt through Arr `instance` whose fallback for `item` started
    /// ([`Self::start_fallback`]) and is not known to have searched: its delete may have
    /// happened, so the next repair finishes it on this attempt.
    pub async fn pending_fallback(
        &self,
        item: ItemId,
        instance: Uuid,
    ) -> Result<Option<Uuid>, Error> {
        let sql = "SELECT id FROM replacement_attempts \
                   WHERE item_id = $1 AND instance_id = $2 AND fallback_pending IS NOT NULL \
                   ORDER BY fallback_pending DESC LIMIT 1";
        Ok(on!(self, pool => sqlx::query_scalar(sql)
            .bind(item.0)
            .bind(instance)
            .fetch_optional(pool)
            .await?))
    }

    /// The attempt to replace `item` through Arr `instance` that still waits for the Arr's
    /// grab ([`Self::begin_waiting_replacement`]), if one does: its repair stopped before
    /// the wait ended (a search that outlasted it, a restart), so no import links it yet.
    pub async fn waiting_replacement(
        &self,
        item: ItemId,
        instance: Uuid,
    ) -> Result<Option<Uuid>, Error> {
        let sql = "SELECT id FROM replacement_attempts \
                   WHERE item_id = $1 AND instance_id = $2 AND grab_wait IS NOT NULL \
                   AND successor IS NULL ORDER BY created_at DESC LIMIT 1";
        Ok(on!(self, pool => sqlx::query_scalar(sql)
            .bind(item.0)
            .bind(instance)
            .fetch_optional(pool)
            .await?))
    }

    /// Ends the grab wait of `attempt` ([`Self::begin_waiting_replacement`]) with the
    /// replacement the Arr grabbed: `download`, when it is the only one, and then only a
    /// file from it replaces the attempt's file; without one, any file the Arr imports
    /// after the attempt's request started. Links a file whose import was recorded
    /// before, as [`Self::resume_replacement`] does.
    pub async fn await_download(
        &self,
        attempt: Uuid,
        download: impl Into<Awaited<'_>>,
    ) -> Result<(), Error> {
        let (download, job) = download.into().stored();
        let _serial = self.replacements.lock().await;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            sqlx::query(
                "UPDATE replacement_attempts \
                 SET awaited = COALESCE($2, awaited), \
                 awaited_job = CASE WHEN $2 IS NULL THEN awaited_job ELSE $3 END, \
                 grab_wait = NULL WHERE id = $1",
            )
            .bind(attempt)
            .bind(download.as_deref())
            .bind(job)
            .execute(&mut *tx)
            .await?;
            link_imports!(tx, IMPORTED_FOR, attempt);
            tx.commit().await?;
        });
        Ok(())
    }

    /// Ends the grab wait of `attempt` ([`Self::begin_waiting_replacement`]) that found no
    /// grab, at `now`, before the delete and search that follow: a file imported during
    /// the wait came from no search of this request, so the successor is a file created
    /// after `now`. Links a file whose import was recorded since, as
    /// [`Self::resume_replacement`] does. An attempt that was not waiting is only linked.
    pub async fn found_no_grab(&self, attempt: Uuid, now: i64) -> Result<(), Error> {
        let _serial = self.replacements.lock().await;
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            sqlx::query(END_WAIT)
            .bind(attempt)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            link_imports!(tx, IMPORTED_FOR, attempt);
            tx.commit().await?;
        });
        Ok(())
    }

    /// The unfinished attempt of `item` through Arr `instance` for `kind`, as the repair
    /// finds it when the Arr turns out to have a replacement queued. Its request may have
    /// reached the Arr even when the reply was lost, so the caller finishes it. Media `ids` it does not cover yet is
    /// added uncharged: no destructive call covered it. Records `awaited`, the download
    /// the Arr has queued, when known, and links a file whose import was recorded before,
    /// as [`Self::track_replacement`] does; a grab wait of the attempt
    /// ([`Self::begin_waiting_replacement`]) ends, as the Arr has its replacement. `None`
    /// when there is no such attempt.
    #[allow(clippy::too_many_arguments)] // The arguments name what the attempt covers.
    pub async fn resume_replacement(
        &self,
        item: ItemId,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        awaited: impl Into<Awaited<'_>>,
        now: i64,
    ) -> Result<Option<Uuid>, Error> {
        let since = now.saturating_sub(REPLACEMENT_WINDOW_MS);
        let (awaited, job) = awaited.into().stored();
        let _serial = self.replacements.lock().await;
        let attempt = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let attempt: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM replacement_attempts \
                 WHERE item_id = $1 AND instance_id = $2 AND kind = $3 \
                 AND requested_at IS NULL AND successor IS NULL \
                 AND COALESCE(eligible_from, created_at) > $4 \
                 ORDER BY created_at DESC LIMIT 1",
            )
            .bind(item.0)
            .bind(instance)
            .bind(kind)
            .bind(since)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(attempt) = attempt {
                sqlx::query(
                    "UPDATE replacement_attempts \
                     SET awaited = COALESCE($2, awaited), \
                     awaited_job = CASE WHEN $2 IS NULL THEN awaited_job ELSE $3 END, \
                     grab_wait = NULL WHERE id = $1",
                )
                .bind(attempt)
                .bind(awaited.as_deref())
                .bind(job)
                .execute(&mut *tx)
                .await?;
                for &id in ids {
                    sqlx::query(
                        "INSERT INTO replacement_media (attempt_id, media_id) VALUES ($1, $2) \
                         ON CONFLICT DO NOTHING",
                    )
                    .bind(attempt)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                }
                // Its successor's import may have been recorded first.
                link_imports!(tx, IMPORTED_FOR, attempt);
            }
            tx.commit().await?;
            attempt
        });
        Ok(attempt)
    }

    /// The user's request to repair `item` now: in one transaction, it grants one
    /// replacement past the limit as [`Self::grant_replacement`] does, moves the file to
    /// `repairing`, due at `now`, and raises its [`crate::HealthStatus::repair_request`],
    /// so a health step that read the file before cannot undo the request with its older
    /// result ([`Self::finish_health`]). A `hidden` file already waits for its replacement
    /// and is left alone. `false` if there is no such file, or it is hosted.
    pub async fn request_repair(&self, item: ItemId, now: i64) -> Result<bool, Error> {
        let done = self.request_repair_from(item, now, None).await?;
        Ok(done != Guarded::NotFound)
    }

    /// [`Self::request_repair`] only while `item` is in state `expected`, checked in the
    /// same transaction, so a file that left it is not repaired.
    pub async fn request_repair_in_state(
        &self,
        item: ItemId,
        now: i64,
        expected: HealthState,
    ) -> Result<Guarded, Error> {
        self.request_repair_from(item, now, Some(expected)).await
    }

    async fn request_repair_from(
        &self,
        item: ItemId,
        now: i64,
        expected: Option<HealthState>,
    ) -> Result<Guarded, Error> {
        let since = now.saturating_sub(REPLACEMENT_WINDOW_MS);
        let state = "SELECT path, health_state FROM items WHERE id = $1 AND kind <> 4";
        let locked = "SELECT path, health_state FROM items WHERE id = $1 AND kind <> 4 FOR UPDATE";
        let stored = if matches!(self.pool, Pool::Postgres(_)) {
            locked
        } else {
            state
        };
        // A `repairing` file keeps its blocklist marker; see `Db::set_health`.
        let request = "UPDATE items SET health_state = $2, next_health_check = $3, \
                       suspect_since = NULL, repair_request = repair_request + 1, \
                       reset_repair_request = NULL, \
                       blocklist_arr = CASE WHEN health_state = $2 THEN blocklist_arr END, \
                       blocklist_since = CASE WHEN health_state = $2 THEN blocklist_since END, \
                       user_action = CASE WHEN health_state = $4 THEN $5 ELSE user_action END, \
                       user_action_at = CASE WHEN health_state = $4 THEN $6 \
                       ELSE user_action_at END \
                       WHERE id = $1";
        let _serial = self.replacements.lock().await;
        let found = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let row: Option<(String, i16)> = sqlx::query_as(stored)
                .bind(item.0)
                .fetch_optional(&mut *tx)
                .await?;
            let Some((path, state)) = row else {
                tx.rollback().await?;
                return Ok(Guarded::NotFound);
            };
            if expected.is_some_and(|expected| state != expected as i16) {
                tx.rollback().await?;
                return Ok(Guarded::LeftState);
            }
            if state != HealthState::Hidden as i16 {
                let open: Option<Uuid> = sqlx::query_scalar(GRANT)
                    .bind(item.0)
                    .bind(since)
                    .fetch_optional(&mut *tx)
                    .await?;
                if open.is_none() {
                    sqlx::query(
                        "INSERT INTO replacement_attempts (id, item_id, path, created_at) \
                         VALUES ($1, $2, $3, $4)",
                    )
                    .bind(Uuid::now_v7())
                    .bind(item.0)
                    .bind(path)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                }
                sqlx::query(request)
                    .bind(item.0)
                    .bind(HealthState::Repairing as i16)
                    .bind(now)
                    // Only the Health page asks with an expected state; it records the
                    // request. Explorer clears an earlier one of a file that needs action.
                    .bind(HealthState::ActionNeeded as i16)
                    .bind(expected.map(|_| UserAction::Replacement as i16))
                    .bind(expected.map(|_| now))
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            state != HealthState::Hidden as i16
        });
        if found {
            self.notify(Change::Health);
        }
        Ok(Guarded::Applied)
    }

    /// Lets the next repair of `item` (at `path`) ask for a replacement past the limit,
    /// as the user asked. `false` when the item already has an unused grant, which the
    /// next repair uses.
    pub async fn grant_replacement(
        &self,
        item: ItemId,
        path: &str,
        now: i64,
    ) -> Result<bool, Error> {
        let since = now.saturating_sub(REPLACEMENT_WINDOW_MS);
        let _serial = self.replacements.lock().await;
        let granted = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let open: Option<Uuid> = sqlx::query_scalar(GRANT)
                .bind(item.0)
                .bind(since)
                .fetch_optional(&mut *tx)
                .await?;
            let grant = open.is_none();
            if grant {
                // An unfinished attempt stays counted; the grant is a new one past the limit.
                sqlx::query(
                    "INSERT INTO replacement_attempts (id, item_id, path, created_at) \
                     VALUES ($1, $2, $3, $4)",
                )
                .bind(Uuid::now_v7())
                .bind(item.0)
                .bind(path)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            grant
        });
        Ok(granted)
    }

    /// Records `successor` as the file that replaced the files of recent attempts through
    /// Arr `instance` whose media of `kind` it covers entirely (`ids`), where none was
    /// recorded yet; returns those files. An attempt for media the successor covers only
    /// in part is left unlinked: one file of several cannot vouch for the rest.
    ///
    /// `imported_at` is when `successor` was created (Unix ms). Only attempts whose latest
    /// request started in the window before it, and strictly before it, count: the
    /// attempt's start, or its fallback search's ([`Self::start_fallback`]). An attempt whose request started later cannot
    /// have brought it, even when its import is delivered again long after. An attempt that
    /// awaits a known download is linked only by a file from that download (`download` is
    /// the one `successor` came from), and then even if the file arrived first: the Arr
    /// had queued it already.
    ///
    /// The import itself is recorded too, so an attempt that [`Self::track_replacement`]
    /// or [`Self::resume_replacement`] records after it is linked by the same rule.
    #[allow(clippy::too_many_arguments)] // The arguments name what the import covers.
    pub async fn link_replacement(
        &self,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        successor: ItemId,
        imported_at: i64,
        download: impl Into<Download<'_>>,
    ) -> Result<Vec<Replaced>, Error> {
        let ids: BTreeSet<i64> = ids.iter().copied().collect();
        let download: Download<'_> = download.into();
        let job = download.job.map(|job| job.0);
        let download = download_key(download.id);
        let record = "INSERT INTO replacement_imports \
                      (id, successor, instance_id, kind, media_id, download, imported_at, job_id) \
                      VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
                      ON CONFLICT (successor, instance_id, kind, media_id) DO NOTHING";
        // The media an attempt covers changes only under this lock; the link must see one set.
        let _serial = self.replacements.lock().await;
        let linked = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            for &id in &ids {
                sqlx::query(record)
                    .bind(Uuid::now_v7())
                    .bind(successor.0)
                    .bind(instance)
                    .bind(kind)
                    .bind(id)
                    .bind(&download)
                    .bind(imported_at)
                    .bind(job)
                    .execute(&mut *tx)
                    .await?;
            }
            let linked = link_imports!(tx, IMPORTED_OF, successor.0);
            tx.commit().await?;
            linked
        });
        Ok(linked)
    }

    /// The files linked as successors of attempts to replace `item` whose outcome `item`
    /// has not got yet ([`Self::report_replacement`]).
    pub async fn unreported_successors(&self, item: ItemId) -> Result<Vec<ItemId>, Error> {
        let sql = "SELECT DISTINCT successor FROM replacement_attempts \
                   WHERE item_id = $1 AND successor IS NOT NULL AND reported_at IS NULL";
        let successors: Vec<Uuid> =
            on!(self, pool => sqlx::query_scalar(sql).bind(item.0).fetch_all(pool).await?);
        Ok(successors.into_iter().map(ItemId).collect())
    }

    /// The file recorded as `attempt`'s successor, if any.
    pub async fn replacement_successor(&self, attempt: Uuid) -> Result<Option<ItemId>, Error> {
        let sql = "SELECT successor FROM replacement_attempts WHERE id = $1";
        let successor: Option<Option<Uuid>> =
            on!(self, pool => sqlx::query_scalar(sql).bind(attempt).fetch_optional(pool).await?);
        Ok(successor.flatten().map(ItemId))
    }

    /// Adds the outcome of `successor`'s health check to the history of each file it
    /// replaced that has no reported outcome yet, as a `replaced` row with `message` of
    /// the outcome. A file gets one row per successor, even when several of its attempts
    /// are linked to it, or one is linked after another was reported: each pair is claimed
    /// once in `replacement_reports`, in the transaction that writes its row, so a retry
    /// or a concurrent report writes it once. Returns how many rows were written.
    ///
    /// The first conclusive result of a file is kept, for an import that links it later;
    /// see [`Self::replacement_result`]. The outcome reported is that kept first result,
    /// read in the same transaction, and `result` only when none is kept: a later check
    /// never rewrites what the first one found.
    pub async fn report_replacement(
        &self,
        successor: ItemId,
        result: HealthResult,
        message: impl Fn(HealthResult) -> String + Send + Sync,
        now: i64,
    ) -> Result<usize, Error> {
        let written = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            sqlx::query(KEEP_RESULT)
                .bind(successor.0)
                .bind(result as i16)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            let written = report_in!(tx, successor.0, result, message, now);
            tx.commit().await?;
            written
        });
        if written > 0 {
            self.notify(Change::Health);
        }
        Ok(written)
    }

    /// Whether some attempt to replace `item` has a recorded successor.
    pub async fn replacement_linked(&self, item: ItemId) -> Result<bool, Error> {
        let sql = "SELECT EXISTS (SELECT 1 FROM replacement_attempts \
                   WHERE item_id = $1 AND successor IS NOT NULL)";
        Ok(on!(self, pool => sqlx::query_scalar(sql).bind(item.0).fetch_one(pool).await?))
    }

    /// The first conclusive health check result of `item`, kept by
    /// [`Self::report_replacement`] and [`Db::finish_health`].
    pub async fn replacement_result(&self, item: ItemId) -> Result<Option<HealthResult>, Error> {
        let sql = "SELECT result FROM replacement_results WHERE item_id = $1";
        let result: Option<i16> =
            on!(self, pool => sqlx::query_scalar(sql).bind(item.0).fetch_optional(pool).await?);
        result.map(crate::health_result).transpose()
    }

    /// Forgets attempts started before `before` whose latest request also started before
    /// it and that charged nothing since, results checked and imports made before it, and
    /// reports made before it whose attempts are gone.
    pub async fn prune_replacements(&self, before: i64) -> Result<(), Error> {
        let attempts = "DELETE FROM replacement_attempts \
                        WHERE COALESCE(eligible_from, created_at) < $1 \
                        AND NOT EXISTS (SELECT 1 FROM replacement_media m \
                        WHERE m.attempt_id = replacement_attempts.id AND m.charged_at >= $1)";
        let results = "DELETE FROM replacement_results WHERE checked_at < $1";
        let imports = "DELETE FROM replacement_imports WHERE imported_at < $1";
        let reports = "DELETE FROM replacement_reports WHERE reported_at < $1 \
                       AND NOT EXISTS (SELECT 1 FROM replacement_attempts a \
                       WHERE a.item_id = replacement_reports.item_id \
                       AND a.successor = replacement_reports.successor)";
        on!(self, pool => {
            sqlx::query(attempts).bind(before).execute(pool).await?;
            sqlx::query(results).bind(before).execute(pool).await?;
            sqlx::query(imports).bind(before).execute(pool).await?;
            sqlx::query(reports).bind(before).execute(pool).await?;
        });
        Ok(())
    }
}
