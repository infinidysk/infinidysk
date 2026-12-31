//! What the database keeps per Arr instance: the library files it owns, the
//! refreshes it is owed and its stored webhook deliveries.

use std::sync::atomic::Ordering;

use infinidysk_core::{ItemId, JobId};
use uuid::Uuid;

use crate::{
    Change, DELETE_UNUSED_BLOB, Db, EMPTY_DIR, Error, LOCK_SUBTREE, ListingChange, Pool,
    RELEASE_NZB, SUBTREE_BLOBS, delete_subtree, now_ms, on, release_nzb,
};

/// Snapshot of a claim or link hold. A changed path, file, job or pending
/// rescan invalidates a prior decision to retire the claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrClaim {
    pub instance: Uuid,
    pub path: String,
    pub hold: bool,
    pub pending: bool,
    file: Option<i64>,
    job: Option<Uuid>,
}

pub(crate) type ClaimRow = (Uuid, Uuid, String, bool, bool, Option<i64>, Option<Uuid>);
impl From<ClaimRow> for ArrClaim {
    fn from((_, instance, path, hold, pending, file, job): ClaimRow) -> Self {
        Self {
            instance,
            path,
            hold,
            pending,
            file,
            job,
        }
    }
}

macro_rules! claims {
    ($where:literal) => {
        concat!(
            "WITH owned AS (SELECT * FROM arr_owners ", $where,
            "), held AS (SELECT * FROM arr_link_holds ", $where,
            ") SELECT item_id, instance_id, path, FALSE, remap_pending, file_id, job_id FROM owned",
            " UNION ALL SELECT item_id, instance_id, path, TRUE, FALSE, NULL, NULL FROM held ORDER BY 2,4,3"
        )
    };
}
const ITEM_CLAIMS: &str = claims!("WHERE item_id = $1");

impl Db {
    /// The parent lock excludes inserts. Lock existing claims too, since a
    /// rename can update them without touching the parent row.
    pub(crate) fn locked_claims(&self) -> &'static str {
        match self.pool {
            Pool::Postgres(_) => claims!("WHERE item_id = $1 FOR UPDATE"),
            Pool::Sqlite(_) => ITEM_CLAIMS,
        }
    }

    pub async fn item_claims(&self, id: ItemId) -> Result<Vec<ArrClaim>, Error> {
        let rows: Vec<ClaimRow> =
            on!(self,pool => sqlx::query_as(ITEM_CLAIMS).bind(id.0).fetch_all(pool).await?);
        Ok(rows.into_iter().map(ArrClaim::from).collect())
    }

    /// Include holds when checking the coverage of a library mapping.
    pub async fn claim_paths(&self, instance: Uuid) -> Result<Vec<String>, Error> {
        const PATHS: &str = "SELECT path FROM arr_owners WHERE instance_id = $1 \
            UNION ALL SELECT path FROM arr_link_holds WHERE instance_id = $1";
        Ok(on!(self, pool => sqlx::query_scalar(PATHS).bind(instance).fetch_all(pool).await?))
    }

    pub async fn library_claims(
        &self,
    ) -> Result<std::collections::HashMap<ItemId, Vec<ArrClaim>>, Error> {
        let rows: Vec<ClaimRow> =
            on!(self,pool => sqlx::query_as(claims!("")).fetch_all(pool).await?);
        let mut claims = std::collections::HashMap::new();
        for row in rows {
            claims
                .entry(ItemId(row.0))
                .or_insert_with(Vec::new)
                .push(ArrClaim::from(row));
        }
        Ok(claims)
    }

    /// A positive scan also invalidates sightings for otherwise unchanged rows.
    pub async fn confirm_link(&self, id: ItemId) -> Result<(), Error> {
        on!(self,pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if matches!(self.pool, Pool::Postgres(_)) {
                sqlx::query("SELECT id FROM items WHERE id = $1 FOR UPDATE").bind(id.0).execute(&mut *tx).await?;
            }
            sqlx::query("DELETE FROM unlinked_files WHERE item_id = $1").bind(id.0).execute(&mut *tx).await?;
            tx.commit().await?;
        });
        Ok(())
    }
}

/// What [`Db::delete_unowned_exact`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnownedDelete {
    Removed,
    /// An Arr owns or links to the item or something below it.
    Owned,
    /// A non-recursive delete (`rmdir`) targeted a folder that still holds entries.
    NotEmpty,
    NotFound,
}

impl UnownedDelete {
    const fn from_code(code: Option<i32>) -> Self {
        match code {
            None => Self::NotFound,
            Some(0) => Self::Removed,
            Some(2) => Self::NotEmpty,
            Some(_) => Self::Owned,
        }
    }
}

/// Which of an Arr instance's library files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedFile {
    /// Matched by file id, falling back to `path` only when the owner's file id was
    /// cleared (such as after an in-place `manualOverride`).
    File {
        id: i64,
        path: String,
    },
    Path(String),
    /// Every file under this folder.
    Under(String),
}

/// An Arr library file that is one of our items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArrOwner {
    pub item: ItemId,
    /// Absent where the Arr sends none or after an in-place file override.
    pub file_id: Option<i64>,
    pub path: String,
    /// A conversion still has to restore this file after its Arr rescan.
    pub remap_pending: bool,
}

fn under(folder: &str) -> String {
    format!("{}/", folder.trim_end_matches('/'))
}

impl Db {
    /// Deletes `id` like [`Db::delete_item`] if it exists and no Arr owns or links to it or anything
    /// below it, checked in the same transaction. Returns whether it went.
    pub async fn delete_unowned(&self, id: ItemId) -> Result<bool, Error> {
        Ok(self.unowned_delete(id, true, true, None).await? == UnownedDelete::Removed)
    }

    /// Deletes `id` (and its subtree when `recursive` is true) like [`Db::delete_unowned`],
    /// but never the folders above it, even when it leaves them empty: a client deleting a
    /// folder file by file still finds the folder for its last call. With `recursive = false`,
    /// a folder that still holds entries answers [`UnownedDelete::NotEmpty`] and nothing goes.
    /// When `forget_history` is set, removes that history row in the same transaction so the
    /// folder and its history go together.
    pub async fn delete_unowned_exact(
        &self,
        id: ItemId,
        recursive: bool,
        forget_history: Option<JobId>,
    ) -> Result<UnownedDelete, Error> {
        self.unowned_delete(id, false, recursive, forget_history)
            .await
    }

    async fn unowned_delete(
        &self,
        id: ItemId,
        climb: bool,
        recursive: bool,
        forget_history: Option<JobId>,
    ) -> Result<UnownedDelete, Error> {
        // READ COMMITTED lets the check below see an owner or child committed while the lock waited.
        const ISOLATION: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
        // `1` when an Arr owns or links to `$1` or anything below it, `0` when none does; no row when
        // `$1` does not exist.
        const CHECK_RECURSIVE: &str = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
            SELECT CASE WHEN EXISTS (SELECT 1 FROM arr_owners o JOIN sub ON o.item_id = sub.id) \
                OR EXISTS (SELECT 1 FROM arr_link_holds h JOIN sub ON h.item_id = sub.id) \
                THEN 1 ELSE 0 END FROM items WHERE id = $1";
        // Same as `CHECK_RECURSIVE`, plus `2` when `$1` still has a direct child (`rmdir`).
        const CHECK_EXACT: &str = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
            SELECT CASE \
                WHEN EXISTS (SELECT 1 FROM arr_owners o JOIN sub ON o.item_id = sub.id) THEN 1 \
                WHEN EXISTS (SELECT 1 FROM arr_link_holds h JOIN sub ON h.item_id = sub.id) THEN 1 \
                WHEN EXISTS (SELECT 1 FROM items WHERE parent_id = $1) THEN 2 \
                ELSE 0 \
            END FROM items WHERE id = $1";
        let check = if recursive {
            CHECK_RECURSIVE
        } else {
            CHECK_EXACT
        };
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let (outcome, forgot_history) = on!(self, pool => {
            let code: Option<i32> = sqlx::query_scalar(check)
                .bind(id.0)
                .fetch_optional(pool)
                .await?;
            if code != Some(0) {
                return Ok(UnownedDelete::from_code(code));
            }
            // SQLite has one writer; on PostgreSQL the subtree lock holds owner and child inserts out.
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(ISOLATION).execute(&mut *tx).await?;
                sqlx::query(LOCK_SUBTREE).bind(id.0).execute(&mut *tx).await?;
            }
            let code: Option<i32> = sqlx::query_scalar(check)
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            let mut forgot_history = false;
            if code == Some(0) {
                delete_subtree!(self, tx, id.0, climb = climb);
                if let Some(job) = forget_history {
                    let blob: Option<Option<Uuid>> = sqlx::query_scalar(
                        "DELETE FROM history WHERE id = $1 RETURNING nzb_blob",
                    )
                    .bind(job.0)
                    .fetch_optional(&mut *tx)
                    .await?;
                    if let Some(blob) = blob {
                        forgot_history = true;
                        if let Some(blob) = blob {
                            release_nzb!(self, tx, blob);
                        }
                    }
                }
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            (UnownedDelete::from_code(code), forgot_history)
        });
        if outcome == UnownedDelete::Removed {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
            if forgot_history {
                self.listing_changed(|| ListingChange::Completed);
            }
            self.notify(Change::History);
        }
        Ok(outcome)
    }

    /// Lowercased categories with finished jobs their Arrs have not been told about, with
    /// the generation to pass to [`Self::refreshed`].
    pub async fn pending_refreshes(&self) -> Result<Vec<(String, i64)>, Error> {
        let sql = "SELECT category, generation FROM arr_refresh ORDER BY category";
        Ok(on!(self, pool => sqlx::query_as(sql).fetch_all(pool).await?))
    }

    /// [`Self::pending_refreshes`], read when every job they cover has sent its listing
    /// changes to [`Self::subscribe_listings`].
    pub async fn announced_refreshes(&self) -> Result<Vec<(String, i64)>, Error> {
        let _settled = self.announcing.write().await;
        self.pending_refreshes().await
    }

    /// Marks `category` told, unless a job finished in it since `generation` was read.
    pub async fn refreshed(&self, category: &str, generation: i64) -> Result<(), Error> {
        let sql = "DELETE FROM arr_refresh WHERE category = $1 AND generation = $2";
        on!(self, pool => {
            sqlx::query(sql).bind(category).bind(generation).execute(pool).await?;
        });
        Ok(())
    }

    /// Records that Arr `instance` imported `item` as its library file `file_id` at `path`.
    pub async fn record_owner(
        &self,
        instance: Uuid,
        item: ItemId,
        file_id: Option<i64>,
        path: &str,
        job: Option<JobId>,
    ) -> Result<(), Error> {
        let sql = "INSERT INTO arr_owners (instance_id, item_id, file_id, path, job_id) \
                   VALUES ($1, $2, $3, $4, $5) ON CONFLICT (instance_id, item_id) DO UPDATE \
                   SET file_id = excluded.file_id, path = excluded.path, job_id = excluded.job_id, \
                   remap_pending = arr_owners.remap_pending AND arr_owners.path = excluded.path \
                   AND arr_owners.file_id IS NOT DISTINCT FROM excluded.file_id";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(item.0)
                .bind(file_id)
                .bind(path)
                .bind(job.map(|j| j.0))
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Backfill an owner from inventory. Unlike an import notification, an
    /// earlier listing cannot replace an owner or take a pending rescan's id.
    pub async fn adopt_owner(
        &self,
        instance: Uuid,
        item: ItemId,
        file_id: i64,
        path: &str,
        job: Option<JobId>,
    ) -> Result<bool, Error> {
        let sql = "INSERT INTO arr_owners (instance_id, item_id, file_id, path, job_id) \
                   SELECT $1, $2, $3, $4, $5 \
                   WHERE NOT EXISTS (SELECT 1 FROM arr_owners \
                     WHERE instance_id = $1 AND file_id = $3) \
                   AND NOT EXISTS (SELECT 1 FROM arr_owners \
                     WHERE instance_id = $1 AND remap_pending AND path = $4) \
                   ON CONFLICT (instance_id, item_id) DO NOTHING";
        let inserted = on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(item.0)
                .bind(file_id)
                .bind(path)
                .bind(job.map(|j| j.0))
                .execute(pool)
                .await?
                .rows_affected()
        });
        Ok(inserted > 0)
    }

    /// Record a library pointer and retire only the previous claim at that path.
    /// A webhook must name the job stamped on the target's download folder.
    /// A repeated delivery without a file id keeps the id learned from inventory.
    /// Set `confirmed` only after checking the current id and path with the Arr.
    /// This settles a pending move after migration in the same transaction.
    /// A verified link blocked by another instance protects the file from deletion
    /// without granting ownership or reporting a successful adoption.
    pub async fn record_link_owner(
        &self,
        instance: Uuid,
        item: &crate::Item,
        file_id: Option<i64>,
        path: &str,
        expected: Option<JobId>,
        confirmed: bool,
    ) -> Result<bool, Error> {
        if item.kind == infinidysk_core::ItemKind::Directory || !item.path.starts_with("/content/")
        {
            return Ok(false);
        }
        let dir: String = item.path.split_inclusive('/').take(4).collect();
        let verify = "SELECT d.job_id, EXISTS (SELECT 1 FROM arr_owners WHERE item_id = i.id
                          AND instance_id <> $1 AND job_id IS NOT NULL)
                      FROM items i LEFT JOIN items d ON d.path = $2
                      WHERE i.id = $3 AND i.path = $4 AND (d.job_id = $5 OR $5 IS NULL)";
        let hold = "INSERT INTO arr_link_holds (instance_id, path, item_id) VALUES ($1, $2, $3)
                    ON CONFLICT (instance_id, path) DO UPDATE SET item_id = excluded.item_id
                    WHERE arr_link_holds.item_id <> excluded.item_id";
        let sql = "INSERT INTO arr_owners (instance_id, item_id, file_id, path, job_id)
                   VALUES ($1, $2, $3, $4, $5)
                   ON CONFLICT (instance_id, item_id) DO UPDATE SET
                     file_id = CASE WHEN arr_owners.path = excluded.path
                                    THEN COALESCE(excluded.file_id, arr_owners.file_id)
                                    ELSE excluded.file_id END,
                     path = excluded.path, job_id = COALESCE(excluded.job_id, arr_owners.job_id),
                     remap_pending = arr_owners.remap_pending AND NOT $6";
        let recorded = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // Serialize validation and publication with the subtree lock in unowned_delete.
            if matches!(self.pool, Pool::Postgres(_)) {
                sqlx::query("SELECT id FROM items WHERE id = $1 FOR UPDATE")
                    .bind(item.id.0).execute(&mut *tx).await?;
            }
            let verified: Option<(Option<Uuid>, bool)> = sqlx::query_as(verify)
                .bind(instance).bind(dir.trim_end_matches('/')).bind(item.id.0)
                .bind(&item.path).bind(expected.map(|j| j.0))
                .fetch_optional(&mut *tx).await?;
            let Some((job, claimed)) = verified else {
                tx.rollback().await?;
                return Ok(false);
            };
            sqlx::query("DELETE FROM unlinked_files WHERE item_id = $1")
                .bind(item.id.0).execute(&mut *tx).await?;
            if claimed {
                sqlx::query(hold).bind(instance).bind(path).bind(item.id.0)
                    .execute(&mut *tx).await?;
                // A migrated Arr may assign a new file id. Confirm only this
                // pending path and leave both jobs and any competing id alone.
                if confirmed && let Some(file) = file_id {
                    sqlx::query("UPDATE arr_owners SET file_id = $3, remap_pending = FALSE
                                 WHERE instance_id = $1 AND item_id = $2 AND path = $4
                                   AND remap_pending AND NOT EXISTS (
                                     SELECT 1 FROM arr_owners
                                     WHERE instance_id = $1 AND file_id = $3 AND item_id <> $2)")
                        .bind(instance).bind(item.id.0).bind(file).bind(path)
                        .execute(&mut *tx).await?;
                }
                tx.commit().await?;
                return Ok(false);
            }
            let done = sqlx::query(sql)
                .bind(instance).bind(item.id.0).bind(file_id).bind(path).bind(job)
                .bind(confirmed && file_id.is_some())
                .execute(&mut *tx).await?;
            if done.rows_affected() > 0 {
                sqlx::query("DELETE FROM arr_link_holds WHERE instance_id = $1 AND path = $2")
                    .bind(instance).bind(path).execute(&mut *tx).await?;
                sqlx::query("DELETE FROM arr_owners WHERE instance_id = $1 AND path = $2 AND item_id <> $3")
                    .bind(instance).bind(path).bind(item.id.0).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            done.rows_affected() > 0
        });
        Ok(recorded)
    }

    /// Forgets the files of Arr `instance` matching `which`; returns their items no Arr
    /// owns anymore.
    pub async fn forget_owners(
        &self,
        instance: Uuid,
        which: &OwnedFile,
    ) -> Result<Vec<ItemId>, Error> {
        const BY_FILE: &str = "DELETE FROM arr_owners WHERE instance_id = $1 \
                               AND (file_id = $2 OR (file_id IS NULL AND path = $3)) \
                               RETURNING item_id";
        const BY_PATH: &str = "DELETE FROM arr_owners WHERE instance_id = $1 AND path = $2 \
                               RETURNING item_id";
        const BY_UNDER: &str = "DELETE FROM arr_owners WHERE instance_id = $1 \
                                AND substr(path, 1, length($2)) = $2 RETURNING item_id";
        let unowned = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let items: Vec<Uuid> = match which {
                OwnedFile::File { id, path } => sqlx::query_scalar(BY_FILE)
                    .bind(instance)
                    .bind(*id)
                    .bind(path.as_str())
                    .fetch_all(&mut *tx)
                    .await?,
                OwnedFile::Path(p) => sqlx::query_scalar(BY_PATH)
                    .bind(instance)
                    .bind(p.as_str())
                    .fetch_all(&mut *tx)
                    .await?,
                OwnedFile::Under(p) => sqlx::query_scalar(BY_UNDER)
                    .bind(instance)
                    .bind(under(p))
                    .fetch_all(&mut *tx)
                    .await?,
            };
            let mut unowned = Vec::new();
            for item in items {
                let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM arr_owners WHERE item_id = $1")
                    .bind(item)
                    .fetch_one(&mut *tx)
                    .await?;
                if left == 0 {
                    unowned.push(ItemId(item));
                }
            }
            tx.commit().await?;
            unowned
        });
        Ok(unowned)
    }

    /// Clears the Arr file id on `file_id` while keeping its ownership and path, after an
    /// in-place override replaced the id without removing the file on disk; returns whether
    /// an owner held it.
    pub async fn clear_owner_file(&self, instance: Uuid, file_id: i64) -> Result<bool, Error> {
        let sql = "UPDATE arr_owners SET file_id = NULL, remap_pending = FALSE \
                   WHERE instance_id = $1 AND file_id = $2";
        let cleared = on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(file_id)
                .execute(pool)
                .await?
                .rows_affected()
        });
        Ok(cleared > 0)
    }

    /// Moves the file of Arr `instance` from `previous` to `path`. A `file_id` matches its
    /// owner, or else an owner at `previous` whose file id was cleared. That owner keeps no
    /// file id: only a lookup that checks the Arr's import history may give it the new one,
    /// since another download may have imported the file now at its path.
    pub async fn rename_owner(
        &self,
        instance: Uuid,
        file_id: Option<i64>,
        previous: &str,
        path: &str,
    ) -> Result<(), Error> {
        // One statement, so the cleared owner moves only while no owner holds the id.
        const BY_FILE: &str = "UPDATE arr_owners SET path = $4, remap_pending = FALSE \
                               WHERE path <> $4 AND instance_id = $1 AND (file_id = $2 OR (file_id IS NULL \
                               AND path = $3 AND NOT EXISTS (SELECT 1 FROM arr_owners o \
                               WHERE o.instance_id = $1 AND o.file_id = $2)))";
        const BY_PATH: &str = "UPDATE arr_owners SET path = $3, remap_pending = FALSE \
                               WHERE path <> $3 AND instance_id = $1 AND path = $2";
        on!(self, pool => {
            match file_id {
                Some(id) => sqlx::query(BY_FILE).bind(instance).bind(id).bind(previous).bind(path),
                None => sqlx::query(BY_PATH).bind(instance).bind(previous).bind(path),
            }
            .execute(pool)
            .await?;
        });
        Ok(())
    }

    /// The Arr instances that own `item`.
    pub async fn owner_instances(&self, item: ItemId) -> Result<Vec<Uuid>, Error> {
        let sql = "SELECT instance_id FROM arr_owners WHERE item_id = $1";
        Ok(on!(self, pool => sqlx::query_scalar(sql).bind(item.0).fetch_all(pool).await?))
    }

    /// The download each Arr instance recorded for `item`, where it sent one.
    pub async fn owner_jobs(&self, item: ItemId) -> Result<Vec<(Uuid, JobId)>, Error> {
        let sql = "SELECT instance_id, job_id FROM arr_owners \
                   WHERE item_id = $1 AND job_id IS NOT NULL";
        let rows: Vec<(Uuid, Uuid)> =
            on!(self, pool => sqlx::query_as(sql).bind(item.0).fetch_all(pool).await?);
        Ok(rows.into_iter().map(|(i, j)| (i, JobId(j))).collect())
    }

    /// The id of Arr `instance`'s file that is `item`, where it sent one.
    pub async fn owner_file(&self, instance: Uuid, item: ItemId) -> Result<Option<i64>, Error> {
        let sql = "SELECT file_id FROM arr_owners WHERE instance_id = $1 AND item_id = $2";
        let id: Option<Option<i64>> = on!(self, pool => sqlx::query_scalar(sql)
            .bind(instance)
            .bind(item.0)
            .fetch_optional(pool)
            .await?);
        Ok(id.flatten())
    }

    /// Every file Arr `instance` owns.
    pub async fn owners(&self, instance: Uuid) -> Result<Vec<ArrOwner>, Error> {
        let sql =
            "SELECT item_id, file_id, path, remap_pending FROM arr_owners WHERE instance_id = $1";
        let rows: Vec<(Uuid, Option<i64>, String, bool)> =
            on!(self, pool => sqlx::query_as(sql).bind(instance).fetch_all(pool).await?);
        Ok(rows
            .into_iter()
            .map(|(item, file_id, path, remap_pending)| ArrOwner {
                item: ItemId(item),
                file_id,
                path,
                remap_pending,
            })
            .collect())
    }

    /// Forgets exactly `owner` of Arr `instance`, unless it changed or awaits a rescan.
    /// Returns its item when no Arr owns it anymore.
    pub async fn forget_owner(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
    ) -> Result<Option<ItemId>, Error> {
        let sql = "DELETE FROM arr_owners WHERE instance_id = $1 AND item_id = $2 \
                   AND file_id IS NOT DISTINCT FROM $3 AND path = $4 AND remap_pending = FALSE";
        let unowned = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let gone = sqlx::query(sql)
                .bind(instance)
                .bind(owner.item.0)
                .bind(owner.file_id)
                .bind(&owner.path)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM arr_owners WHERE item_id = $1")
                .bind(owner.item.0)
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            gone > 0 && left == 0
        });
        Ok(unowned.then_some(owner.item))
    }

    /// Gives `owner` of Arr `instance` library file id `file_id`, unless it changed since
    /// it was read or a library conversion still waits to restore it. Returns whether the
    /// owner took the id.
    pub async fn refile_owner(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
        file_id: i64,
    ) -> Result<bool, Error> {
        // A conversion can claim the destination after reconciliation reads
        // the owners and before it receives the new file id from the Arr.
        let sql = "UPDATE arr_owners SET file_id = $5 \
                   WHERE instance_id = $1 AND item_id = $2 AND file_id IS DISTINCT FROM $5 \
                   AND file_id IS NOT DISTINCT FROM $3 AND path = $4 AND remap_pending = FALSE \
                   AND NOT EXISTS (SELECT 1 FROM arr_owners \
                     WHERE instance_id = $1 AND file_id = $5) \
                   AND NOT EXISTS (SELECT 1 FROM arr_owners \
                     WHERE instance_id = $1 AND remap_pending AND path = $4)";
        let updated = on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(owner.item.0)
                .bind(owner.file_id)
                .bind(&owner.path)
                .bind(file_id)
                .execute(pool)
                .await?
                .rows_affected()
        });
        Ok(updated > 0)
    }

    /// Every Arr file that is `item`, with its instance.
    pub async fn item_owners(&self, item: ItemId) -> Result<Vec<(Uuid, ArrOwner)>, Error> {
        let sql =
            "SELECT instance_id, file_id, path, remap_pending FROM arr_owners WHERE item_id = $1";
        let rows: Vec<(Uuid, Option<i64>, String, bool)> =
            on!(self, pool => sqlx::query_as(sql).bind(item.0).fetch_all(pool).await?);
        Ok(rows
            .into_iter()
            .map(|(instance, file_id, path, remap_pending)| {
                (
                    instance,
                    ArrOwner {
                        item,
                        file_id,
                        path,
                        remap_pending,
                    },
                )
            })
            .collect())
    }

    /// Moves Arr `instance`'s file that is `item` from `from` to `to`, waiting for a new
    /// file id when `pending`. A later import may have reused the same path.
    pub async fn move_owner(
        &self,
        instance: Uuid,
        item: ItemId,
        file_id: Option<i64>,
        from: &str,
        to: &str,
        pending: bool,
    ) -> Result<(), Error> {
        let sql = "UPDATE arr_owners SET path = $4, remap_pending = $5 \
                   WHERE instance_id = $1 AND item_id = $2 AND path = $3 \
                   AND file_id IS NOT DISTINCT FROM $6";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(item.0)
                .bind(from)
                .bind(to)
                .bind(pending)
                .bind(file_id)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// Apply the rescan only if the recorded owner is still at the destination and no
    /// other owner of Arr `instance` holds `file_id`. Otherwise the owner keeps waiting.
    pub async fn settle_owner(
        &self,
        instance: Uuid,
        item: ItemId,
        previous: Option<i64>,
        path: &str,
        file_id: i64,
    ) -> Result<bool, Error> {
        // Reconciliation can give a stale owner the same id first. Two owners
        // with one id would both go when the Arr deletes that file.
        let sql = "UPDATE arr_owners SET file_id = $3, remap_pending = FALSE \
                   WHERE instance_id = $1 AND item_id = $2 AND path = $4 \
                   AND file_id IS NOT DISTINCT FROM $5 \
                   AND NOT EXISTS (SELECT 1 FROM arr_owners \
                     WHERE instance_id = $1 AND file_id = $3 \
                     AND NOT (item_id = $2 AND path = $4))";
        let updated = on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(item.0)
                .bind(file_id)
                .bind(path)
                .bind(previous)
                .execute(pool)
                .await?
                .rows_affected()
        });
        Ok(updated > 0)
    }

    /// How many Arr files wait for a new file id.
    pub async fn remap_pending(&self) -> Result<u64, Error> {
        let sql = "SELECT COUNT(*) FROM arr_owners WHERE remap_pending";
        let n: i64 = on!(self, pool => sqlx::query_scalar(sql).fetch_one(pool).await?);
        Ok(n.cast_unsigned())
    }

    /// Whether an Arr file that is `item` waits for a new file id.
    pub async fn item_remap_pending(&self, item: ItemId) -> Result<bool, Error> {
        let sql = "SELECT 1 FROM arr_owners WHERE item_id = $1 AND remap_pending LIMIT 1";
        let found: Option<i32> =
            on!(self, pool => sqlx::query_scalar(sql).bind(item.0).fetch_optional(pool).await?);
        Ok(found.is_some())
    }

    /// Stores a webhook delivery from Arr `instance` until it is applied.
    pub async fn push_arr_event(&self, instance: Uuid, body: &[u8]) -> Result<(), Error> {
        let sql = "INSERT INTO arr_events (id, instance_id, body) VALUES ($1, $2, $3)";
        on!(self, pool => {
            sqlx::query(sql)
                .bind(Uuid::now_v7())
                .bind(instance)
                .bind(body)
                .execute(pool)
                .await?;
        });
        Ok(())
    }

    /// The oldest stored delivery as `(id, instance, body)`.
    pub async fn next_arr_event(&self) -> Result<Option<(Uuid, Uuid, Vec<u8>)>, Error> {
        self.next_ready_event(&[]).await
    }

    /// Leave paused deliveries intact without blocking a different instance.
    pub async fn next_ready_event(
        &self,
        paused: &[Uuid],
    ) -> Result<Option<(Uuid, Uuid, Vec<u8>)>, Error> {
        Ok(on!(self, pool => {
            let mut query = sqlx::QueryBuilder::new("SELECT id, instance_id, body FROM arr_events WHERE TRUE");
            for id in paused { query.push(" AND instance_id <> ").push_bind(*id); }
            query.push(" ORDER BY id LIMIT 1");
            query.build_query_as().fetch_optional(pool).await?
        }))
    }

    pub async fn drop_arr_event(&self, id: Uuid) -> Result<(), Error> {
        on!(self, pool => {
            sqlx::query("DELETE FROM arr_events WHERE id = $1")
                .bind(id)
                .execute(pool)
                .await?;
        });
        Ok(())
    }
}
