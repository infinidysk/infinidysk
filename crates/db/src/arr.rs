//! What the database keeps per Arr instance: the library files it owns, the
//! refreshes it is owed and its stored webhook deliveries.

use std::sync::atomic::Ordering;

use infinidysk_core::{ItemId, JobId};
use uuid::Uuid;

use crate::torrents::{follow_owner, lock_owned};
use crate::{
    Change, DELETE_UNUSED_BLOB, Db, EMPTY_DIR, Error, ListingChange, Pool, RELEASE_NZB,
    SUBTREE_BLOBS, delete_subtree, kept_from_cleanup, lock_subtree, now_ms, on, release_nzb,
};

/// What [`Db::delete_unowned_exact`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnownedDelete {
    Removed,
    /// An Arr owns or links to the item or something below it.
    Owned,
    /// A torrent job or a pending replacement still needs the item or something below it.
    Protected,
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
            Some(3) => Self::Protected,
            Some(_) => Self::Owned,
        }
    }
}

/// Which of an Arr instance's library files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedFile {
    /// Matched by file id and path together. An Arr with a new or restored database numbers
    /// its files anew, and paths are used again, so either alone can be another file's.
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

/// Whether a client may not delete the `sub` items: one is held for a replacement, in a
/// folder a torrent job is writing or still offers, or a hosted file whose import is open.
/// A hosted file its Arr let go is the client's to delete, as an NZB file is.
macro_rules! kept_from_clients {
    () => {
        "(EXISTS (SELECT 1 FROM replacement_holds WHERE item_id IN (SELECT id FROM sub)) \
         OR EXISTS (SELECT 1 FROM torrent_jobs WHERE reserved_parent IN (SELECT id FROM sub)) \
         OR EXISTS (SELECT 1 FROM torrent_jobs WHERE download_dir IN (SELECT id FROM sub) \
             AND (client_visible OR state = 5)) \
         OR EXISTS (SELECT 1 FROM items i LEFT JOIN torrent_files f ON f.item_id = i.id \
             LEFT JOIN torrent_jobs t ON t.id = f.job_id \
             WHERE i.id IN (SELECT id FROM sub) AND i.kind = 4 \
             AND (t.id IS NULL OR f.handoff_state = 0 OR t.client_visible OR t.state = 5)))"
    };
}

/// Whether the tree at `$1` may go: `1` when an Arr owns or links to something in it, `3`
/// when `$kept` holds, whatever `$more` adds, `0` when nothing keeps it; no row when `$1`
/// does not exist.
macro_rules! check {
    ($kept:expr, $more:literal) => {
        concat!(
            "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id) \
            SELECT CASE \
                WHEN EXISTS (SELECT 1 FROM arr_owners WHERE item_id IN (SELECT id FROM sub)) \
                OR EXISTS (SELECT 1 FROM arr_link_holds WHERE item_id IN (SELECT id FROM sub)) \
                THEN 1 WHEN ",
            $kept,
            " THEN 3 ",
            $more,
            "ELSE 0 END FROM items WHERE id = $1"
        )
    };
}

pub(crate) const CHECK_AUTOMATIC: &str = check!(kept_from_cleanup!(), "");
/// The same for a client, whose rule on hosted files is narrower.
pub(crate) const CHECK_CLIENT: &str = check!(kept_from_clients!(), "");
/// The same for a client's `rmdir`: `2` when `$1` still has a direct child.
pub(crate) const CHECK_CLIENT_EXACT: &str = check!(
    kept_from_clients!(),
    "WHEN EXISTS (SELECT 1 FROM items WHERE parent_id = $1) THEN 2 "
);

fn under(folder: &str) -> String {
    format!("{}/", folder.trim_end_matches('/'))
}

impl Db {
    /// Deletes `id` like [`Db::delete_item`] if it exists and no Arr owns or links to it or anything
    /// below it, checked in the same transaction. A hosted file, one held for a replacement
    /// and a folder a torrent job publishes stay too. Returns whether it went.
    pub async fn delete_unowned(&self, id: ItemId) -> Result<bool, Error> {
        Ok(self.unowned_delete(id, true, true, None).await? == UnownedDelete::Removed)
    }

    /// Deletes `id` (and its subtree when `recursive` is true) like [`Db::delete_unowned`],
    /// but never the folders above it, even when it leaves them empty: a client deleting a
    /// folder file by file still finds the folder for its last call. With `recursive = false`,
    /// a folder that still holds entries answers [`UnownedDelete::NotEmpty`] and nothing goes.
    /// For a client's own delete: a hosted file goes once its import is settled and its job
    /// is neither offered nor publishing.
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
        // Only the automatic delete climbs, and it always takes the whole tree.
        let check = match (climb, recursive) {
            (true, _) => CHECK_AUTOMATIC,
            (false, true) => CHECK_CLIENT,
            (false, false) => CHECK_CLIENT_EXACT,
        };
        let (outcome, forgot_history, took_hosted) = on!(self, pool => {
            let code: Option<i32> = sqlx::query_scalar(check)
                .bind(id.0)
                .fetch_optional(pool)
                .await?;
            if code != Some(0) {
                return Ok(UnownedDelete::from_code(code));
            }
            // SQLite has one writer; on PostgreSQL the subtree lock holds owner and child
            // inserts out, and the check below sees one that committed while the lock waited.
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_subtree!(self, tx, id.0);
            let code: Option<i32> = sqlx::query_scalar(check)
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await?;
            let (mut forgot_history, mut took_hosted) = (false, false);
            if code == Some(0) {
                (_, took_hosted) = delete_subtree!(self, tx, id.0, climb = climb);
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
            (UnownedDelete::from_code(code), forgot_history, took_hosted)
        });
        if outcome == UnownedDelete::Removed {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
            if forgot_history {
                self.listing_changed(|| ListingChange::Completed);
            }
            self.notify(Change::History);
        }
        if took_hosted {
            self.notify(Change::Torrents);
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
    /// As every change of an owner here, a hosted item's handoff follows in the same
    /// transaction.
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
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_owned!(self, tx, &[item.0]);
            sqlx::query(sql)
                .bind(instance)
                .bind(item.0)
                .bind(file_id)
                .bind(path)
                .bind(job.map(|j| j.0))
                .execute(&mut *tx)
                .await?;
            follow_owner!(tx, item.0);
            tx.commit().await?;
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
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_owned!(self, tx, &[item.0]);
            let inserted = sqlx::query(sql)
                .bind(instance)
                .bind(item.0)
                .bind(file_id)
                .bind(path)
                .bind(job.map(|j| j.0))
                .execute(&mut *tx)
                .await?
                .rows_affected();
            follow_owner!(tx, item.0);
            tx.commit().await?;
            inserted
        });
        Ok(inserted > 0)
    }

    /// Records that library file `file_id` of Arr `instance` at `path` is `item`, as its link
    /// leads there, whatever was recorded before. Another owner that had the id stays without
    /// one. `false`, changing nothing, while a conversion waits to restore one of them.
    pub async fn link_owner(
        &self,
        instance: Uuid,
        item: ItemId,
        file_id: i64,
        path: &str,
        job: Option<JobId>,
    ) -> Result<bool, Error> {
        const HOLDERS: &str =
            "SELECT item_id FROM arr_owners WHERE instance_id = $1 AND file_id = $2";
        const PENDING: &str = "SELECT 1 FROM arr_owners WHERE instance_id = $1 AND remap_pending \
             AND (file_id = $2 OR item_id = $3 OR path = $4) LIMIT 1";
        const CLEAR: &str = "UPDATE arr_owners SET file_id = NULL \
             WHERE instance_id = $1 AND file_id = $2 AND item_id <> $3";
        const LINK: &str = "INSERT INTO arr_owners (instance_id, item_id, file_id, path, job_id) \
             VALUES ($1, $3, $2, $4, $5) ON CONFLICT (instance_id, item_id) DO UPDATE \
             SET file_id = excluded.file_id, path = excluded.path, \
             job_id = COALESCE(excluded.job_id, arr_owners.job_id)";
        Ok(on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let holders: Vec<Uuid> = sqlx::query_scalar(HOLDERS)
                .bind(instance)
                .bind(file_id)
                .fetch_all(&mut *tx)
                .await?;
            let mut items: std::collections::BTreeSet<Uuid> = holders.into_iter().collect();
            items.insert(item.0);
            lock_owned!(self, tx, &items);
            let pending: Option<i32> = sqlx::query_scalar(PENDING)
                .bind(instance)
                .bind(file_id)
                .bind(item.0)
                .bind(path)
                .fetch_optional(&mut *tx)
                .await?;
            if pending.is_some() {
                tx.rollback().await?;
                return Ok(false);
            }
            sqlx::query(CLEAR)
                .bind(instance)
                .bind(file_id)
                .bind(item.0)
                .execute(&mut *tx)
                .await?;
            sqlx::query(LINK)
                .bind(instance)
                .bind(file_id)
                .bind(item.0)
                .bind(path)
                .bind(job.map(|j| j.0))
                .execute(&mut *tx)
                .await?;
            follow_owner!(tx, item.0);
            tx.commit().await?;
            true
        }))
    }

    /// Forgets what Arr instances that are none of `known` still own of the torrent files
    /// Arr `instance` owns: nothing else would ever end that, and the cleanup of such a file
    /// waits for every owner. Returns how many it forgot.
    pub async fn forget_gone_owners(
        &self,
        instance: Uuid,
        known: &std::collections::HashSet<Uuid>,
    ) -> Result<usize, Error> {
        const OTHERS: &str = "SELECT o.item_id, o.instance_id FROM arr_owners o \
             JOIN torrent_files f ON f.item_id = o.item_id \
             JOIN arr_owners m ON m.item_id = o.item_id AND m.instance_id = $1 \
             WHERE o.instance_id <> $1 ORDER BY o.item_id";
        const FORGET: &str = "DELETE FROM arr_owners WHERE item_id = $1 AND instance_id = $2 \
             AND EXISTS (SELECT 1 FROM arr_owners m WHERE m.item_id = $1 AND m.instance_id = $3)";
        let mut gone: Vec<(Uuid, Uuid)> =
            on!(self, pool => sqlx::query_as(OTHERS).bind(instance).fetch_all(pool).await?);
        gone.retain(|(_, other)| !known.contains(other));
        if gone.is_empty() {
            return Ok(0);
        }
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let items: std::collections::BTreeSet<Uuid> = gone.iter().map(|(item, _)| *item).collect();
            lock_owned!(self, tx, &items);
            for (item, other) in &gone {
                sqlx::query(FORGET)
                    .bind(item)
                    .bind(other)
                    .bind(instance)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        });
        Ok(gone.len())
    }

    /// Record a library pointer and retire only the previous claim at that path.
    /// A webhook must name the job stamped on the target's download folder.
    /// A repeated delivery without a file id keeps the id learned from inventory.
    /// A verified link blocked by another instance protects the file from deletion
    /// without granting ownership or reporting a successful adoption.
    pub async fn record_link_owner(
        &self,
        instance: Uuid,
        item: &crate::Item,
        file_id: Option<i64>,
        path: &str,
        expected: Option<JobId>,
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
                     path = excluded.path, job_id = COALESCE(excluded.job_id, arr_owners.job_id)";
        let recorded = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // The item, and the files this path is taken from. Locking the item alone
            // serializes validation and publication with other claims on it and with the
            // subtree lock in unowned_delete.
            let mut touched: std::collections::BTreeSet<Uuid> = sqlx::query_scalar(
                "SELECT item_id FROM arr_owners WHERE instance_id = $1 AND path = $2")
                .bind(instance).bind(path).fetch_all(&mut *tx).await?.into_iter().collect();
            touched.insert(item.id.0);
            lock_owned!(self, tx, &touched, alone = item.id.0);
            let verified: Option<(Option<Uuid>, bool)> = sqlx::query_as(verify)
                .bind(instance).bind(dir.trim_end_matches('/')).bind(item.id.0)
                .bind(&item.path).bind(expected.map(|j| j.0))
                .fetch_optional(&mut *tx).await?;
            let Some((job, claimed)) = verified else {
                tx.rollback().await?;
                return Ok(false);
            };
            if claimed {
                sqlx::query(hold).bind(instance).bind(path).bind(item.id.0)
                    .execute(&mut *tx).await?;
                tx.commit().await?;
                return Ok(false);
            }
            let done = sqlx::query(sql)
                .bind(instance).bind(item.id.0).bind(file_id).bind(path).bind(job)
                .execute(&mut *tx).await?;
            if done.rows_affected() > 0 {
                sqlx::query("DELETE FROM arr_link_holds WHERE instance_id = $1 AND path = $2")
                    .bind(instance).bind(path).execute(&mut *tx).await?;
                // An owner that took the path since the read above came later, and stays.
                for other in touched.iter().filter(|other| **other != item.id.0) {
                    sqlx::query("DELETE FROM arr_owners \
                        WHERE instance_id = $1 AND path = $2 AND item_id = $3")
                        .bind(instance).bind(path).bind(other).execute(&mut *tx).await?;
                }
                for item in touched {
                    follow_owner!(tx, item);
                }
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
        // The owners `which` names, for a statement that starts with a condition on `$1`, an
        // item id.
        macro_rules! named {
            ($tx:ident, $start:literal, $item:expr, $end:literal) => {
                match which {
                    OwnedFile::File { id, path } => sqlx::query_scalar(concat!(
                        $start,
                        " AND instance_id = $2 AND file_id = $3 AND path = $4",
                        $end
                    ))
                    .bind($item)
                    .bind(instance)
                    .bind(*id)
                    .bind(path.as_str()),
                    OwnedFile::Path(p) => sqlx::query_scalar(concat!(
                        $start,
                        " AND instance_id = $2 AND path = $3",
                        $end
                    ))
                    .bind($item)
                    .bind(instance)
                    .bind(p.as_str()),
                    OwnedFile::Under(p) => sqlx::query_scalar(concat!(
                        $start,
                        " AND instance_id = $2 AND substr(path, 1, length($3)) = $3",
                        $end
                    ))
                    .bind($item)
                    .bind(instance)
                    .bind(under(p)),
                }
                .fetch_all(&mut *$tx)
                .await?
            };
        }
        let unowned = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            // The items lock before their owners go, so they are read first: all of them, as
            // nothing owns the nil id, the root. An owner that appears since came later, and
            // stays.
            let mut items: Vec<Uuid> = named!(
                tx, "SELECT item_id FROM arr_owners WHERE item_id <> $1", Uuid::nil(), ""
            );
            items.sort_unstable();
            lock_owned!(self, tx, &items);
            let mut unowned = Vec::new();
            for item in items {
                let gone: Vec<Uuid> = named!(
                    tx, "DELETE FROM arr_owners WHERE item_id = $1", item, " RETURNING item_id"
                );
                if gone.is_empty() {
                    continue;
                }
                let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM arr_owners WHERE item_id = $1")
                    .bind(item)
                    .fetch_one(&mut *tx)
                    .await?;
                if left == 0 {
                    unowned.push(ItemId(item));
                }
                follow_owner!(tx, item);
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

    /// Moves the file of Arr `instance` from `previous` to `path`: the owner with `file_id`, or
    /// else one at `previous` whose file id was cleared. That owner keeps no file id: only a
    /// lookup that checks the Arr's import history may give it the new one, since another
    /// download may have imported the file now at its path. An owner with another file name
    /// has the id from an earlier numbering. Only its folder may differ: no event tells when a
    /// title's folder moves.
    pub async fn rename_owner(
        &self,
        instance: Uuid,
        file_id: Option<i64>,
        previous: &str,
        path: &str,
    ) -> Result<(), Error> {
        // One statement, so the cleared owner moves only while no owner holds the id.
        const BY_FILE: &str = "UPDATE arr_owners SET path = $4, remap_pending = FALSE \
                               WHERE path <> $4 AND instance_id = $1 AND ((file_id = $2 \
                               AND substr(path, length(path) - length($5) + 1) = $5) \
                               OR (file_id IS NULL AND path = $3 \
                               AND NOT EXISTS (SELECT 1 FROM arr_owners o \
                               WHERE o.instance_id = $1 AND o.file_id = $2)))";
        const BY_PATH: &str = "UPDATE arr_owners SET path = $3, remap_pending = FALSE \
                               WHERE path <> $3 AND instance_id = $1 AND path = $2";
        // With its separator, so a longer name that ends in this one does not count.
        let name = &previous[previous.rfind(['/', '\\']).unwrap_or(0)..];
        on!(self, pool => {
            match file_id {
                Some(id) => sqlx::query(BY_FILE)
                    .bind(instance)
                    .bind(id)
                    .bind(previous)
                    .bind(path)
                    .bind(name),
                None => sqlx::query(BY_PATH).bind(instance).bind(previous).bind(path),
            }
            .execute(pool)
            .await?;
        });
        Ok(())
    }

    /// Gives exactly `owner` of Arr `instance` another file id and path; `false` when it
    /// changed since it was read.
    pub async fn rewrite_owner(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
        file_id: Option<i64>,
        path: &str,
    ) -> Result<bool, Error> {
        let sql = "UPDATE arr_owners SET file_id = $5, path = $6, remap_pending = FALSE \
                   WHERE instance_id = $1 AND item_id = $2 \
                   AND file_id IS NOT DISTINCT FROM $3 AND path = $4";
        let changed = on!(self, pool => {
            sqlx::query(sql)
                .bind(instance)
                .bind(owner.item.0)
                .bind(owner.file_id)
                .bind(&owner.path)
                .bind(file_id)
                .bind(path)
                .execute(pool)
                .await?
                .rows_affected()
        });
        Ok(changed > 0)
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

    /// The files of Arr `instance` that `which` names, with the download each came from. For a
    /// [`OwnedFile::File`] also those that only its id fits, and at its path one without an id:
    /// the caller has to tell which of them it is.
    pub async fn owners_named(
        &self,
        instance: Uuid,
        which: &OwnedFile,
    ) -> Result<Vec<(ArrOwner, Option<JobId>)>, Error> {
        macro_rules! named {
            ($filter:literal) => {
                concat!(
                    "SELECT item_id, file_id, path, remap_pending, job_id FROM arr_owners \
                     WHERE instance_id = $1 AND ",
                    $filter
                )
            };
        }
        type Row = (Uuid, Option<i64>, String, bool, Option<Uuid>);
        let rows: Vec<Row> = on!(self, pool => match which {
            OwnedFile::File { id, path } => {
                sqlx::query_as(named!("(file_id = $2 OR (file_id IS NULL AND path = $3))"))
                    .bind(instance)
                    .bind(*id)
                    .bind(path.as_str())
            }
            OwnedFile::Path(path) => sqlx::query_as(named!("path = $2"))
                .bind(instance)
                .bind(path.as_str()),
            OwnedFile::Under(folder) => {
                sqlx::query_as(named!("substr(path, 1, length($2)) = $2"))
                    .bind(instance)
                    .bind(under(folder))
            }
        }
        .fetch_all(pool)
        .await?);
        Ok(rows
            .into_iter()
            .map(|(item, file_id, path, remap_pending, job)| {
                let owner = ArrOwner {
                    item: ItemId(item),
                    file_id,
                    path,
                    remap_pending,
                };
                (owner, job.map(JobId))
            })
            .collect())
    }

    /// Forgets exactly `owner` of Arr `instance`, unless it changed since it was read or began
    /// to await a rescan. Returns its item when no Arr owns it anymore.
    pub async fn forget_owner(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
    ) -> Result<Option<ItemId>, Error> {
        let sql = "DELETE FROM arr_owners WHERE instance_id = $1 AND item_id = $2 \
                   AND file_id IS NOT DISTINCT FROM $3 AND path = $4 AND remap_pending = $5";
        let unowned = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            lock_owned!(self, tx, &[owner.item.0]);
            let gone = sqlx::query(sql)
                .bind(instance)
                .bind(owner.item.0)
                .bind(owner.file_id)
                .bind(&owner.path)
                .bind(owner.remap_pending)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM arr_owners WHERE item_id = $1")
                .bind(owner.item.0)
                .fetch_one(&mut *tx)
                .await?;
            follow_owner!(tx, owner.item.0);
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

    /// Gives `owner` of Arr `instance` the library file `file_id` at `path`, whose link leads
    /// to its item, unless it changed since it was read or a library conversion still waits
    /// for it or for `path`. Another owner can hold the id from an earlier numbering. One
    /// recorded for this very file loses it, so that no event takes both. Returns whether
    /// `owner` took the file.
    pub async fn refit_owner(
        &self,
        instance: Uuid,
        owner: &ArrOwner,
        file_id: i64,
        path: &str,
    ) -> Result<bool, Error> {
        const TAKE: &str = "UPDATE arr_owners SET file_id = $5, path = $6 \
                            WHERE instance_id = $1 AND item_id = $2 AND file_id IS NOT DISTINCT \
                            FROM $3 AND path = $4 AND remap_pending = FALSE \
                            AND NOT EXISTS (SELECT 1 FROM arr_owners \
                              WHERE instance_id = $1 AND remap_pending AND path = $6)";
        const CLEAR: &str = "UPDATE arr_owners SET file_id = NULL WHERE instance_id = $1 \
                             AND item_id <> $2 AND file_id = $3 AND path = $4";
        let taken = on!(self, pool => {
            let mut tx = pool.begin().await?;
            let taken = sqlx::query(TAKE)
                .bind(instance)
                .bind(owner.item.0)
                .bind(owner.file_id)
                .bind(&owner.path)
                .bind(file_id)
                .bind(path)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                > 0;
            if taken {
                sqlx::query(CLEAR)
                    .bind(instance)
                    .bind(owner.item.0)
                    .bind(file_id)
                    .bind(path)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            taken
        });
        Ok(taken)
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

    /// Every Arr link hold on `item`, as `(instance_id, path)`.
    pub async fn item_link_holds(&self, item: ItemId) -> Result<Vec<(Uuid, String)>, Error> {
        const SQL: &str = "SELECT instance_id, path FROM arr_link_holds WHERE item_id = $1";
        Ok(on!(self, pool => sqlx::query_as(SQL).bind(item.0).fetch_all(pool).await?))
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

    /// The Arr instances with stored deliveries.
    pub async fn arr_event_instances(&self) -> Result<Vec<Uuid>, Error> {
        let sql = "SELECT DISTINCT instance_id FROM arr_events";
        Ok(on!(self, pool => sqlx::query_scalar(sql).fetch_all(pool).await?))
    }

    /// The oldest stored delivery of Arr `instance` as `(id, body)`.
    pub async fn next_arr_event(&self, instance: Uuid) -> Result<Option<(Uuid, Vec<u8>)>, Error> {
        let sql = "SELECT id, body FROM arr_events WHERE instance_id = $1 ORDER BY id LIMIT 1";
        Ok(on!(self, pool => sqlx::query_as(sql).bind(instance).fetch_optional(pool).await?))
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
