//! Replacement holds: items an Arr let go, or is about to, that stay until what replaces
//! them is proved. No automatic delete takes a held item; see [`held`].

use std::collections::BTreeSet;

use infinidysk_core::{ItemId, JobId};
use uuid::Uuid;

use crate::torrents::{TorrentState, account_held, follow_owner};
use crate::{ArrOwner, Change, Db, Error, HealthState, Pool, on};

/// SQL that is true while item `$id` is held for a replacement.
macro_rules! held {
    ($id:expr) => {
        concat!(
            "EXISTS (SELECT 1 FROM replacement_holds rh WHERE rh.item_id = ",
            $id,
            ")"
        )
    };
}
pub(crate) use held;

/// A repair is about to ask the Arr for another file.
pub const HELD_BY_REPAIR: &str = "repair";
/// The Arr replaced the file.
pub const HELD_FOR_UPGRADE: &str = "upgrade";
/// The Arr no longer lists the file, and nobody said why.
pub const HELD_AS_MISSING: &str = "missing";

/// Why an item stays although no Arr uses it. See [`Db::hold_owner`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacementHold {
    pub id: Uuid,
    pub instance: Uuid,
    pub item: ItemId,
    /// The Arr's file as it was: its id, where it sent one, and its path.
    pub file_id: Option<i64>,
    pub path: String,
    /// The download the Arr knew it by.
    pub job: Option<JobId>,
    /// The kind of the media it served, as in replacement attempts, and their ids.
    pub kind: String,
    pub media: Vec<i64>,
    pub reason: String,
    pub created_at: i64,
}

/// What an Arr's file served and why its item is held, for [`Db::hold_owner`].
#[derive(Clone, Copy, Debug)]
pub struct Superseded<'a> {
    /// `episode` or `movie`, as in replacement attempts.
    pub kind: &'a str,
    pub media: &'a [i64],
    /// [`HELD_BY_REPAIR`], [`HELD_FOR_UPGRADE`] or [`HELD_AS_MISSING`].
    pub reason: &'a str,
    /// Unix milliseconds.
    pub at: i64,
}

/// What [`Db::end_hold`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldEnd {
    Ended,
    /// Nothing: a repair of the file runs.
    Repairing,
    /// There is no such hold.
    Unknown,
}

/// The stored form of media ids: ascending, each once.
fn stored_media(ids: impl IntoIterator<Item = i64>) -> String {
    let ids: BTreeSet<i64> = ids.into_iter().collect();
    let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
    ids.join(",")
}

/// On transaction `$tx`, takes `$items` (in ascending order) for this writer alone
/// (PostgreSQL), in the order every writer takes its rows; see `lock_owned`. Each later
/// statement sees what committed before it.
macro_rules! lock_items {
    ($db:expr, $tx:ident, $items:expr) => {
        if $db.is_postgres() {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                .execute(&mut *$tx)
                .await?;
            for sql in [
                "SELECT id FROM items WHERE id = $1 FOR UPDATE",
                "SELECT item_id FROM torrent_files WHERE item_id = $1 FOR UPDATE",
            ] {
                for item in $items {
                    sqlx::query(sql).bind(item).execute(&mut *$tx).await?;
                }
            }
        }
    };
}

#[derive(sqlx::FromRow)]
struct HoldRow {
    id: Uuid,
    instance_id: Uuid,
    item_id: Uuid,
    file_id: Option<i64>,
    path: String,
    job_id: Option<Uuid>,
    kind: String,
    media_ids: String,
    reason: String,
    created_at: i64,
}

impl TryFrom<HoldRow> for ReplacementHold {
    type Error = Error;

    fn try_from(r: HoldRow) -> Result<Self, Error> {
        let media = r
            .media_ids
            .split(',')
            .filter(|id| !id.is_empty())
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| Error::Corrupt("invalid media ids of a hold"))?;
        Ok(Self {
            id: r.id,
            instance: r.instance_id,
            item: ItemId(r.item_id),
            file_id: r.file_id,
            path: r.path,
            job: r.job_id.map(JobId),
            kind: r.kind,
            media,
            reason: r.reason,
            created_at: r.created_at,
        })
    }
}

impl Db {
    /// Takes the file `owner` away from Arr `instance` and holds its item in the same
    /// transaction, so a crash can lose neither the item nor the reason it stays. An item has
    /// one hold for each Arr: another event about it adds its media to that one. `None`,
    /// changing nothing, when the owner changed since it was read.
    pub async fn hold_owner(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
        job: Option<JobId>,
        why: &Superseded<'_>,
    ) -> Result<Option<ReplacementHold>, Error> {
        self.hold(instance, owner, job, why, true).await
    }

    /// Holds the item of `owner` before something that can make Arr `instance` let it go. The
    /// owner stays. `None` when the item is gone.
    pub async fn hold_before(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
        job: Option<JobId>,
        why: &Superseded<'_>,
    ) -> Result<Option<ReplacementHold>, Error> {
        self.hold(instance, owner, job, why, false).await
    }

    /// See [`Db::hold_owner`] and, without `take`, [`Db::hold_before`].
    async fn hold(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
        job: Option<JobId>,
        why: &Superseded<'_>,
        take: bool,
    ) -> Result<Option<ReplacementHold>, Error> {
        const TAKE: &str = "DELETE FROM arr_owners WHERE instance_id = $1 AND item_id = $2 \
             AND file_id IS NOT DISTINCT FROM $3 AND path = $4 AND remap_pending = $5 RETURNING 1";
        const KNOWN: &str = "SELECT id, instance_id, item_id, file_id, path, job_id, kind, \
             media_ids, reason, created_at FROM replacement_holds \
             WHERE instance_id = $1 AND item_id = $2 ORDER BY created_at, id LIMIT 1";
        const JOIN: &str = "UPDATE replacement_holds SET media_ids = $2, reason = $3 WHERE id = $1";
        const HOLD: &str = "INSERT INTO replacement_holds (id, instance_id, item_id, file_id, \
             path, job_id, kind, media_ids, reason, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)";
        let item = owner.item.0;
        let hold = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_items!(self, tx, &[item]);
            let there: Option<i32> = if take {
                sqlx::query_scalar(TAKE)
                    .bind(instance)
                    .bind(item)
                    .bind(owner.file_id)
                    .bind(&owner.path)
                    .bind(owner.remap_pending)
            } else {
                sqlx::query_scalar("SELECT 1 FROM items WHERE id = $1").bind(item)
            }
            .fetch_optional(&mut *tx)
            .await?;
            if there.is_none() {
                tx.rollback().await?;
                return Ok(None);
            }
            let known: Option<HoldRow> = sqlx::query_as(KNOWN)
                .bind(instance)
                .bind(item)
                .fetch_optional(&mut *tx)
                .await?;
            let hold = if let Some(mut hold) =
                known.map(ReplacementHold::try_from).transpose()?
            {
                let media: BTreeSet<i64> = hold.media.iter().chain(why.media).copied().collect();
                hold.media = media.into_iter().collect();
                // The Arr has another file now, so a repair has nothing left to ask it for.
                if hold.reason == HELD_BY_REPAIR && why.reason == HELD_FOR_UPGRADE {
                    why.reason.clone_into(&mut hold.reason);
                }
                sqlx::query(JOIN)
                    .bind(hold.id)
                    .bind(stored_media(hold.media.iter().copied()))
                    .bind(&hold.reason)
                    .execute(&mut *tx)
                    .await?;
                hold
            } else {
                let media: BTreeSet<i64> = why.media.iter().copied().collect();
                let hold = ReplacementHold {
                    id: Uuid::now_v7(),
                    instance,
                    item: owner.item,
                    file_id: owner.file_id,
                    path: owner.path.clone(),
                    job,
                    kind: why.kind.to_owned(),
                    media: media.into_iter().collect(),
                    reason: why.reason.to_owned(),
                    created_at: why.at,
                };
                sqlx::query(HOLD)
                    .bind(hold.id)
                    .bind(hold.instance)
                    .bind(item)
                    .bind(hold.file_id)
                    .bind(&hold.path)
                    .bind(hold.job.map(|j| j.0))
                    .bind(&hold.kind)
                    .bind(stored_media(hold.media.iter().copied()))
                    .bind(&hold.reason)
                    .bind(hold.created_at)
                    .execute(&mut *tx)
                    .await?;
                // Cleanup starts over once the hold ends.
                sqlx::query(
                    "UPDATE torrent_files SET unused_at = NULL, unused_seen_at = NULL \
                     WHERE item_id = $1",
                )
                .bind(item)
                .execute(&mut *tx)
                .await?;
                hold
            };
            if take {
                follow_owner!(tx, item);
            }
            tx.commit().await?;
            hold
        });
        self.notify(Change::Torrents);
        Ok(Some(hold))
    }

    /// Ends `hold` because Arr `hold.instance` holds other files for all it served: `covers`
    /// are those that are ours, by item and Arr file id. Takes the Arr's old reference with
    /// it, if one is left. `false`, changing nothing, when the hold changed since it was
    /// read, a cover is no longer the Arr's, or a hosted one has an open fault or absence, is
    /// refused by its service now, was not read back yet by its job, or its account is held.
    pub async fn release_covered(
        &self,
        hold: &ReplacementHold,
        covers: &[(ItemId, i64)],
    ) -> Result<bool, Error> {
        const UNCHANGED: &str = "SELECT 1 FROM replacement_holds WHERE id = $1 AND media_ids = $2";
        const COVERS: &str = concat!(
            "SELECT 1 FROM arr_owners o JOIN items i ON i.id = o.item_id \
             WHERE o.instance_id = $1 AND o.item_id = $2 AND o.file_id = $3 \
             AND NOT EXISTS (SELECT 1 FROM torrent_files f JOIN torrent_jobs t ON t.id = f.job_id \
                 WHERE f.item_id = o.item_id \
                 AND (f.fault IS NOT NULL OR f.presence IN (2, 3, 4) \
                     OR f.unavailable_at IS NOT NULL OR t.state <> $4 OR ",
            account_held!("f.account_id"),
            "))"
        );
        const FORGET: &str = "DELETE FROM arr_owners WHERE instance_id = $1 AND item_id = $2 \
             AND file_id IS NOT DISTINCT FROM $3 AND path = $4";
        let mut items: BTreeSet<Uuid> = covers.iter().map(|(item, _)| item.0).collect();
        if !items.insert(hold.item.0) {
            return Ok(false);
        }
        let released = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_items!(self, tx, &items);
            let mut proved = sqlx::query_scalar::<_, i32>(UNCHANGED)
                .bind(hold.id)
                .bind(stored_media(hold.media.iter().copied()))
                .fetch_optional(&mut *tx)
                .await?
                .is_some();
            for (item, file) in covers {
                proved = proved && sqlx::query_scalar::<_, i32>(COVERS)
                    .bind(hold.instance)
                    .bind(item.0)
                    .bind(file)
                    .bind(TorrentState::Completed as i16)
                    .fetch_optional(&mut *tx)
                    .await?
                    .is_some();
            }
            if !proved {
                tx.rollback().await?;
                return Ok(false);
            }
            sqlx::query(FORGET)
                .bind(hold.instance)
                .bind(hold.item.0)
                .bind(hold.file_id)
                .bind(&hold.path)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM replacement_holds WHERE id = $1")
                .bind(hold.id)
                .execute(&mut *tx)
                .await?;
            follow_owner!(tx, hold.item.0);
            tx.commit().await?;
            true
        });
        if released {
            self.notify(Change::Torrents);
        }
        Ok(released)
    }

    /// The media Arr `instance` covered with `item` when it imported it, as far as recent
    /// imports are kept.
    pub async fn imported_media(
        &self,
        instance: Uuid,
        item: ItemId,
        kind: &str,
    ) -> Result<Vec<i64>, Error> {
        Ok(on!(self, pool => sqlx::query_scalar(
            "SELECT DISTINCT media_id FROM replacement_imports \
             WHERE successor = $1 AND instance_id = $2 AND kind = $3 ORDER BY media_id",
        )
        .bind(item.0)
        .bind(instance)
        .bind(kind)
        .fetch_all(pool)
        .await?))
    }

    /// Ends `hold` because the Arr has the held file itself: it still owns the item, and no
    /// repair is under way that could take it. `false`, changing nothing, otherwise.
    pub async fn end_idle_hold(&self, hold: &ReplacementHold) -> Result<bool, Error> {
        const END: &str = "DELETE FROM replacement_holds WHERE id = $1 AND media_ids = $2 \
             AND EXISTS (SELECT 1 FROM arr_owners o \
                 WHERE o.instance_id = $3 AND o.item_id = $4) \
             AND NOT EXISTS (SELECT 1 FROM items i \
                 WHERE i.id = $4 AND i.health_state IN ($5, $6))";
        let ended = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // A repair that is about to begin takes the item first as well, see `hold`.
            lock_items!(self, tx, &[hold.item.0]);
            let ended = sqlx::query(END)
                .bind(hold.id)
                .bind(stored_media(hold.media.iter().copied()))
                .bind(hold.instance)
                .bind(hold.item.0)
                .bind(HealthState::Repairing as i16)
                .bind(HealthState::Hidden as i16)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            tx.commit().await?;
            ended > 0
        });
        if ended {
            self.notify(Change::Torrents);
        }
        Ok(ended)
    }

    /// Ends hold `id`, also when nothing proves a replacement: a person gave up on it, or its
    /// Arr deleted everything. The rules for owners decide about the file then, as for any
    /// file an Arr let go: a Usenet file that no Arr owns or holds any more is deleted, a
    /// hosted one is left to its own cleanup. Only `in_repair` also while a repair of the item
    /// runs, as nothing but the hold protects the file then.
    pub async fn end_hold(&self, id: Uuid, in_repair: bool) -> Result<HoldEnd, Error> {
        const HELD: &str = "SELECT item_id FROM replacement_holds WHERE id = $1";
        const REPAIR: &str = "SELECT 1 FROM items WHERE id = $1 AND health_state IN ($2, $3)";
        let item: Option<Uuid> =
            on!(self, pool => sqlx::query_scalar(HELD).bind(id).fetch_optional(pool).await?);
        let Some(item) = item else {
            return Ok(HoldEnd::Unknown);
        };
        let ended = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // A repair that is about to begin takes the item first as well, see `hold`.
            lock_items!(self, tx, &[item]);
            let repair: Option<i32> = sqlx::query_scalar(REPAIR)
                .bind(item)
                .bind(HealthState::Repairing as i16)
                .bind(HealthState::Hidden as i16)
                .fetch_optional(&mut *tx)
                .await?;
            if repair.is_some() && !in_repair {
                tx.rollback().await?;
                return Ok(HoldEnd::Repairing);
            }
            let ended = sqlx::query("DELETE FROM replacement_holds WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            tx.commit().await?;
            ended > 0
        });
        if !ended {
            return Ok(HoldEnd::Unknown);
        }
        self.notify(Change::Torrents);
        self.delete_unowned(ItemId(item)).await?;
        Ok(HoldEnd::Ended)
    }

    /// The holds on `item` and of Arr `instance`, oldest first; `None` matches any.
    pub async fn replacement_holds(
        &self,
        item: Option<ItemId>,
        instance: Option<Uuid>,
    ) -> Result<Vec<ReplacementHold>, Error> {
        let sql = "SELECT id, instance_id, item_id, file_id, path, job_id, kind, media_ids, reason, \
                   created_at FROM replacement_holds WHERE ($1 IS NULL OR item_id = $1) \
                   AND ($2 IS NULL OR instance_id = $2) ORDER BY created_at, id";
        let rows: Vec<HoldRow> = on!(self, pool => sqlx::query_as(sql)
            .bind(item.map(|i| i.0))
            .bind(instance)
            .fetch_all(pool)
            .await?);
        rows.into_iter().map(ReplacementHold::try_from).collect()
    }

    /// Whether item `id` is held for a replacement.
    pub async fn is_held(&self, id: ItemId) -> Result<bool, Error> {
        Ok(
            on!(self, pool => sqlx::query_scalar(concat!("SELECT ", held!("$1"))).bind(id.0).fetch_one(pool).await?),
        )
    }
}
