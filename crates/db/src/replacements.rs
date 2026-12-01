//! Automatic Arr replacements per piece of media: the replacement cap, and the link from
//! a replaced file to the file that replaced it (health policy §7.4).
//!
//! An attempt is recorded before the first destructive Arr call and is never given back.
//! An attempt that did not finish (a timeout, a restart) stays open, and the next repair
//! of the same file uses it again instead of starting a new one, so it counts once.

use std::collections::BTreeSet;

use infinidysk_core::ItemId;
use uuid::Uuid;

use crate::{DAY_MS, Db, Error, Pool, on};

/// Automatic replacements one piece of media may have per [`REPLACEMENT_WINDOW_MS`].
pub const REPLACEMENT_LIMIT: usize = 3;
pub const REPLACEMENT_WINDOW_MS: i64 = 14 * DAY_MS;

/// Whether a repair may ask an Arr to replace a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Go ahead as this attempt; pass it to [`Db::requested_replacement`] once the Arr
    /// accepted.
    Allowed(Uuid),
    /// Some piece of media the file covers had [`REPLACEMENT_LIMIT`] attempts in the
    /// window; the earliest the next one is allowed (Unix ms).
    Capped { until: i64 },
}

/// A replaced file whose successor's health is not reported yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replaced {
    pub attempt: Uuid,
    pub item: ItemId,
    pub path: String,
}

const OPEN: &str = "SELECT id FROM replacement_attempts \
                    WHERE item_id = $1 AND requested_at IS NULL AND created_at > $2 \
                    ORDER BY created_at DESC LIMIT 1";

impl Db {
    /// Starts or resumes the attempt to have Arr `instance` replace `item` (at `path`),
    /// which covers media `ids` of `kind` (`episode`, `movie`, `album`, `book`). An open
    /// attempt for the item (an unfinished one, or a grant from [`Self::grant_replacement`])
    /// is used again and is not held to the limit. Otherwise every id needs room under the
    /// limit, and a new attempt is recorded for all of them or for none.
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
            let open: Option<Uuid> = sqlx::query_scalar(OPEN)
                .bind(item.0)
                .bind(since)
                .fetch_optional(&mut *tx)
                .await?;
            let mut until = None;
            if open.is_none() {
                for &id in &ids {
                    let times: Vec<i64> = sqlx::query_scalar(
                        "SELECT a.created_at FROM replacement_attempts a \
                         JOIN replacement_media m ON m.attempt_id = a.id \
                         WHERE a.instance_id = $1 AND a.kind = $2 AND m.media_id = $3 \
                         AND a.created_at > $4 ORDER BY a.created_at DESC",
                    )
                    .bind(instance)
                    .bind(kind)
                    .bind(id)
                    .bind(since)
                    .fetch_all(&mut *tx)
                    .await?;
                    // A slot frees when the oldest attempt that fills the limit leaves the window.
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
                let attempt = if let Some(attempt) = open {
                        sqlx::query(
                            "UPDATE replacement_attempts SET instance_id = $2, kind = $3 \
                             WHERE id = $1 AND instance_id IS NULL",
                        )
                        .bind(attempt)
                        .bind(instance)
                        .bind(kind)
                        .execute(&mut *tx)
                        .await?;
                        attempt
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
                        attempt
                };
                for &id in &ids {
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
                Admission::Allowed(attempt)
            }
        });
        Ok(admission)
    }

    /// Marks `attempt` finished: the Arr accepted the request. The next repair of the same
    /// file is a new attempt.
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

    /// Lets the next repair of `item` (at `path`) ask for a replacement past the limit,
    /// as the user asked. `false` when the item already has an open attempt, which the
    /// next repair uses anyway.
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
            let open: Option<Uuid> = sqlx::query_scalar(OPEN)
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
            tx.commit().await?;
            open.is_none()
        });
        Ok(granted)
    }

    /// Records `successor` as the file that replaced the files of recent attempts through
    /// Arr `instance` for media `ids` of `kind`, where none was recorded yet; returns
    /// those files.
    pub async fn link_replacement(
        &self,
        instance: Uuid,
        kind: &str,
        ids: &[i64],
        successor: ItemId,
        now: i64,
    ) -> Result<Vec<Replaced>, Error> {
        let since = now.saturating_sub(REPLACEMENT_WINDOW_MS);
        let sql = "UPDATE replacement_attempts SET successor = $1 \
                   WHERE successor IS NULL AND item_id <> $1 AND instance_id = $2 \
                   AND kind = $3 AND created_at > $4 AND created_at <= $5 \
                   AND id IN (SELECT attempt_id FROM replacement_media WHERE media_id = $6) \
                   RETURNING id, item_id, path";
        let mut linked = Vec::new();
        for &id in ids.iter().collect::<BTreeSet<_>>() {
            let rows: Vec<(Uuid, Uuid, String)> = on!(self, pool => sqlx::query_as(sql)
                .bind(successor.0)
                .bind(instance)
                .bind(kind)
                .bind(since)
                .bind(now)
                .bind(id)
                .fetch_all(pool)
                .await?);
            linked.extend(rows.into_iter().map(|(attempt, item, path)| Replaced {
                attempt,
                item: ItemId(item),
                path,
            }));
        }
        Ok(linked)
    }

    /// The files `successor` replaced whose replacement outcome is not reported yet.
    pub async fn replaced_by(&self, successor: ItemId) -> Result<Vec<Replaced>, Error> {
        let sql = "SELECT id, item_id, path FROM replacement_attempts \
                   WHERE successor = $1 AND reported_at IS NULL ORDER BY created_at";
        let rows: Vec<(Uuid, Uuid, String)> =
            on!(self, pool => sqlx::query_as(sql).bind(successor.0).fetch_all(pool).await?);
        Ok(rows
            .into_iter()
            .map(|(attempt, item, path)| Replaced {
                attempt,
                item: ItemId(item),
                path,
            })
            .collect())
    }

    /// Whether some attempt to replace `item` has a recorded successor.
    pub async fn replacement_linked(&self, item: ItemId) -> Result<bool, Error> {
        let sql = "SELECT EXISTS (SELECT 1 FROM replacement_attempts \
                   WHERE item_id = $1 AND successor IS NOT NULL)";
        Ok(on!(self, pool => sqlx::query_scalar(sql).bind(item.0).fetch_one(pool).await?))
    }

    /// Marks the outcome of `attempt`'s successor reported.
    pub async fn reported_replacement(&self, attempt: Uuid, now: i64) -> Result<(), Error> {
        let sql = "UPDATE replacement_attempts SET reported_at = $2 WHERE id = $1";
        on!(self, pool => sqlx::query(sql)
            .bind(attempt)
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected());
        Ok(())
    }

    /// Forgets attempts started before `before`.
    pub async fn prune_replacements(&self, before: i64) -> Result<(), Error> {
        let sql = "DELETE FROM replacement_attempts WHERE created_at < $1";
        on!(self, pool => sqlx::query(sql).bind(before).execute(pool).await?.rows_affected());
        Ok(())
    }
}
