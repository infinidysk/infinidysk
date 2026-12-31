//! Replacement holds: items an Arr let go, or is about to, that stay until what replaces
//! them is proved. No automatic delete takes a held item; see [`held`].

use infinidysk_core::{ItemId, JobId};
use uuid::Uuid;

use crate::{Db, Error, Pool, on};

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

/// Why an item stays although no Arr uses it. See [`Db::hold_for_replacement`].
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
    /// Keeps `hold.item` from every automatic delete until [`Db::release_hold`]. `false`
    /// when the item is gone; a hold with the same id is kept as it is.
    pub async fn hold_for_replacement(&self, hold: &ReplacementHold) -> Result<bool, Error> {
        const HOLD: &str = "INSERT INTO replacement_holds (id, instance_id, item_id, file_id, path, \
             job_id, kind, media_ids, reason, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) ON CONFLICT (id) DO NOTHING";
        let media: Vec<String> = hold.media.iter().map(i64::to_string).collect();
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let sql = if self.is_postgres() {
                // Waits for a delete, an owner change or a close under way, and holds later
                // ones back until the commit.
                "SELECT 1 FROM items WHERE id = $1 FOR UPDATE"
            } else {
                "SELECT 1 FROM items WHERE id = $1"
            };
            let exists: Option<i32> =
                sqlx::query_scalar(sql).bind(hold.item.0).fetch_optional(&mut *tx).await?;
            if exists.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            sqlx::query(HOLD)
                .bind(hold.id)
                .bind(hold.instance)
                .bind(hold.item.0)
                .bind(hold.file_id)
                .bind(&hold.path)
                .bind(hold.job.map(|j| j.0))
                .bind(&hold.kind)
                .bind(media.join(","))
                .bind(&hold.reason)
                .bind(hold.created_at)
                .execute(&mut *tx)
                .await?;
            // Cleanup starts over once the hold ends.
            sqlx::query(
                "UPDATE torrent_files SET unused_at = NULL, unused_seen_at = NULL \
                 WHERE item_id = $1",
            )
            .bind(hold.item.0)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        Ok(true)
    }

    /// Ends hold `id`; `false` when there is none.
    pub async fn release_hold(&self, id: Uuid) -> Result<bool, Error> {
        Ok(
            on!(self, pool => sqlx::query("DELETE FROM replacement_holds WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await?
            .rows_affected())
                > 0,
        )
    }

    /// The holds on `item`, or every hold, oldest first.
    pub async fn replacement_holds(
        &self,
        item: Option<ItemId>,
    ) -> Result<Vec<ReplacementHold>, Error> {
        let sql = "SELECT id, instance_id, item_id, file_id, path, job_id, kind, media_ids, reason, \
                   created_at FROM replacement_holds WHERE ($1 IS NULL OR item_id = $1) \
                   ORDER BY created_at, id";
        let rows: Vec<HoldRow> = on!(self, pool => sqlx::query_as(sql)
            .bind(item.map(|i| i.0))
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
