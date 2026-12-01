//! Automatic Arr replacements per piece of media: the replacement cap, and the link from
//! a replaced file to the file that replaced it (health policy §7.4).
//!
//! An attempt is recorded before the first destructive Arr call and is never given back
//! once the Arr may have acted on it. An attempt that did not finish (a timeout, a
//! restart) stays open, and the next repair of the same file through the same Arr uses it
//! again instead of starting a new one, so it counts once.

use std::collections::{BTreeMap, BTreeSet};

use infinidysk_core::ItemId;
use uuid::Uuid;

use crate::{Change, DAY_MS, Db, Error, HealthResult, Pool, Repair, on};

/// Automatic replacements one piece of media may have per [`REPLACEMENT_WINDOW_MS`].
pub const REPLACEMENT_LIMIT: usize = 3;
pub const REPLACEMENT_WINDOW_MS: i64 = 14 * DAY_MS;

/// Whether a repair may ask an Arr to replace a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Go ahead as `attempt`. `new` when this call started it, so it may be dropped with
    /// [`Db::discard_replacement`] if the Arr turns out to need nothing.
    Allowed { attempt: Uuid, new: bool },
    /// Some piece of media the file covers had [`REPLACEMENT_LIMIT`] attempts in the
    /// window; the earliest the next one is allowed (Unix ms).
    Capped { until: i64 },
}

/// A replaced file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replaced {
    pub attempt: Uuid,
    pub item: ItemId,
    pub path: String,
}

/// The newest open attempt of an item: unfinished, or a grant no repair used yet.
const OPEN: &str = "SELECT id, instance_id, kind FROM replacement_attempts \
                    WHERE item_id = $1 AND requested_at IS NULL AND created_at > $2 \
                    ORDER BY created_at DESC LIMIT 1";

/// Attempts in the window through `$1` for media `$3` of kind `$2`, newest first.
const COUNTED: &str = "SELECT a.created_at FROM replacement_attempts a \
                       JOIN replacement_media m ON m.attempt_id = a.id \
                       WHERE a.instance_id = $1 AND a.kind = $2 AND m.media_id = $3 \
                       AND a.created_at > $4 ORDER BY a.created_at DESC";

impl Db {
    /// Starts or resumes the attempt to have Arr `instance` replace `item` (at `path`),
    /// which covers media `ids` of `kind` (`episode`, `movie`, `album`, `book`).
    ///
    /// A grant from [`Self::grant_replacement`] is used without the limit. An unfinished
    /// attempt through the same Arr for the same kind is used again; only ids it did not
    /// cover yet need room. Otherwise every id needs room under the limit, and a new
    /// attempt is recorded for all of them or for none.
    pub async fn begin_replacement(
        &self,
        item: ItemId,
        path: &str,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        now: i64,
    ) -> Result<Admission, Error> {
        let ids: BTreeSet<i64> = ids.iter().copied().collect();
        let since = now.saturating_sub(REPLACEMENT_WINDOW_MS);
        let _serial = self.replacements.lock().await;
        let admission = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let open: Option<(Uuid, Option<Uuid>, Option<String>)> = sqlx::query_as(OPEN)
                .bind(item.0)
                .bind(since)
                .fetch_optional(&mut *tx)
                .await?;
            // A grant has no Arr yet; an unfinished attempt is reused only for its own.
            let (open, granted) = match open {
                Some((id, None, _)) => (Some(id), true),
                Some((id, Some(arr), Some(k))) if arr == instance && k == kind => (Some(id), false),
                _ => (None, false),
            };
            let covered: BTreeSet<i64> = match open {
                Some(attempt) => sqlx::query_scalar(
                    "SELECT media_id FROM replacement_media WHERE attempt_id = $1",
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
                for &id in ids.difference(&covered) {
                    let times: Vec<i64> = sqlx::query_scalar(COUNTED)
                        .bind(instance)
                        .bind(kind)
                        .bind(id)
                        .bind(since)
                        .fetch_all(&mut *tx)
                        .await?;
                    // A slot frees when the oldest attempt filling the limit leaves the window.
                    if let Some(&filled) = times.get(REPLACEMENT_LIMIT - 1) {
                        let frees = filled + REPLACEMENT_WINDOW_MS;
                        until = Some(until.map_or(frees, |u: i64| u.max(frees)));
                    }
                }
            }
            if let Some(until) = until {
                tx.commit().await?;
                Admission::Capped { until }
            } else {
                let (attempt, new) = if let Some(attempt) = open {
                    sqlx::query(
                        "UPDATE replacement_attempts SET instance_id = $2, kind = $3 \
                         WHERE id = $1 AND instance_id IS NULL",
                    )
                    .bind(attempt)
                    .bind(instance)
                    .bind(kind)
                    .execute(&mut *tx)
                    .await?;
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
                for &id in ids.difference(&covered) {
                    sqlx::query(
                        "INSERT INTO replacement_media (attempt_id, media_id) VALUES ($1, $2) \
                         ON CONFLICT DO NOTHING",
                    )
                    .bind(attempt)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                }
                tx.commit().await?;
                Admission::Allowed { attempt, new }
            }
        });
        Ok(admission)
    }

    /// Marks `attempt` finished: the Arr accepted the request. The next repair of the same
    /// file is a new attempt. [`Self::set_health_replaced`] does this together with the
    /// file's state; this alone is for callers without one.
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

    /// The attempt through Arr `instance` that asked for `item`'s replacement at or after
    /// `since` (Unix ms), if one did.
    pub async fn charged_replacement(
        &self,
        item: ItemId,
        instance: Uuid,
        since: i64,
    ) -> Result<Option<Uuid>, Error> {
        let sql = "SELECT id FROM replacement_attempts \
                   WHERE item_id = $1 AND instance_id = $2 AND requested_at >= $3 \
                   ORDER BY requested_at DESC LIMIT 1";
        Ok(on!(self, pool => sqlx::query_scalar(sql)
            .bind(item.0)
            .bind(instance)
            .bind(since)
            .fetch_optional(pool)
            .await?))
    }

    /// Drops unfinished `attempt`, which asked the Arr for nothing.
    pub async fn discard_replacement(&self, attempt: Uuid) -> Result<(), Error> {
        let sql = "DELETE FROM replacement_attempts WHERE id = $1 AND requested_at IS NULL";
        on!(self, pool => sqlx::query(sql).bind(attempt).execute(pool).await?.rows_affected());
        Ok(())
    }

    /// Lets the next repair of `item` (at `path`) ask for a replacement past the limit,
    /// as the user asked. `false` when the item already has an open attempt, which the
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
            let mut tx = pool.begin().await?;
            let open: Option<(Uuid, Option<Uuid>, Option<String>)> = sqlx::query_as(OPEN)
                .bind(item.0)
                .bind(since)
                .fetch_optional(&mut *tx)
                .await?;
            let grant = !matches!(open, Some((_, None, _)));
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
    pub async fn link_replacement(
        &self,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        successor: ItemId,
        now: i64,
    ) -> Result<Vec<Replaced>, Error> {
        let ids: BTreeSet<i64> = ids.iter().copied().collect();
        let since = now.saturating_sub(REPLACEMENT_WINDOW_MS);
        let candidates = "SELECT a.id, a.item_id, a.path, m.media_id \
                          FROM replacement_attempts a \
                          JOIN replacement_media m ON m.attempt_id = a.id \
                          WHERE a.successor IS NULL AND a.item_id <> $1 \
                          AND a.instance_id = $2 AND a.kind = $3 \
                          AND a.created_at > $4 AND a.created_at <= $5";
        let link = "UPDATE replacement_attempts SET successor = $2 \
                    WHERE id = $1 AND successor IS NULL";
        let linked = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let rows: Vec<(Uuid, Uuid, String, i64)> = sqlx::query_as(candidates)
                .bind(successor.0)
                .bind(instance)
                .bind(kind)
                .bind(since)
                .bind(now)
                .fetch_all(&mut *tx)
                .await?;
            let mut attempts: BTreeMap<Uuid, (Replaced, bool)> = BTreeMap::new();
            for (attempt, item, path, media) in rows {
                let entry = attempts.entry(attempt).or_insert_with(|| {
                    let replaced = Replaced { attempt, item: ItemId(item), path };
                    (replaced, true)
                });
                entry.1 &= ids.contains(&media);
            }
            let mut linked = Vec::new();
            for (replaced, covered) in attempts.into_values() {
                if covered
                    && sqlx::query(link)
                        .bind(replaced.attempt)
                        .bind(successor.0)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected()
                        == 1
                {
                    linked.push(replaced);
                }
            }
            tx.commit().await?;
            linked
        });
        Ok(linked)
    }

    /// Adds `result` of `successor`'s health check (at `path`) to the history of each file
    /// it replaced that has no reported outcome yet, as a `replaced` row with `message`.
    /// Claiming an outcome and writing its row commit together, so a retry or a
    /// concurrent report writes each row once. Returns how many rows were written.
    pub async fn report_replacement(
        &self,
        successor: ItemId,
        result: HealthResult,
        message: &str,
        now: i64,
    ) -> Result<usize, Error> {
        let pending = "SELECT id, item_id, path FROM replacement_attempts \
                       WHERE successor = $1 AND reported_at IS NULL ORDER BY created_at";
        let claim = "UPDATE replacement_attempts SET reported_at = $2 \
                     WHERE id = $1 AND reported_at IS NULL";
        let history = "INSERT INTO health_checks \
                       (id, created_at, item_id, path, result, repair, message) \
                       VALUES ($1, $2, $3, $4, $5, $6, $7)";
        let written = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(pending)
                .bind(successor.0)
                .fetch_all(&mut *tx)
                .await?;
            let mut written = 0;
            for (attempt, item, path) in rows {
                let claimed = sqlx::query(claim)
                    .bind(attempt)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                if claimed == 1 {
                    sqlx::query(history)
                        .bind(Uuid::now_v7())
                        .bind(now)
                        .bind(item)
                        .bind(&path)
                        .bind(result as i16)
                        .bind(Repair::Replaced as i16)
                        .bind(message)
                        .execute(&mut *tx)
                        .await?;
                    written += 1;
                }
            }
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

    /// Forgets attempts started before `before`.
    pub async fn prune_replacements(&self, before: i64) -> Result<(), Error> {
        let sql = "DELETE FROM replacement_attempts WHERE created_at < $1";
        on!(self, pool => sqlx::query(sql).bind(before).execute(pool).await?.rows_affected());
        Ok(())
    }
}
