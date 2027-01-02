//! What the maintenance jobs work on: unlinked files, empty folders and unread
//! downloads, with the read stamps that decide what is unread. Each delete checks its
//! condition again in the transaction that deletes.
//!
//! These jobs are for Usenet downloads. They never pick a hosted file (kind 4), a folder a
//! torrent job published or reserved, or an item held for a replacement.

use std::sync::atomic::Ordering;

use infinidysk_core::{ItemId, ItemKind, JobId};
use uuid::Uuid;

use crate::holds::held;
use crate::{
    Change, DAY_MS, DELETE_UNUSED_BLOB, Db, EMPTY_DIR, Error, Item, ItemRow, ListingChange, Pool,
    RELEASE_NZB, SUBTREE_BLOBS, delete_subtree, item_columns, now_ms, on, release_nzb,
    select_items,
};

/// When the unlinked-file cleanup first and last saw a file unlinked, Unix milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnlinkedRecord {
    pub id: ItemId,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

/// A published download that remove unread downloads may consider: a folder right
/// below `/content/<category>` stamped with its job, whose history, while it lasts, says
/// it completed into this folder. See [`Db::unread_roots`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadRoot {
    pub dir: ItemId,
    pub job: JobId,
    pub path: String,
    /// The category folder's name as it is below `/content`.
    pub folder_category: String,
    /// The job's SAB category, while its history row lasts.
    pub history_category: Option<String>,
    pub unread_consent: bool,
    /// When the download finished, Unix milliseconds: the later of the folder's creation
    /// and its history row, or the folder's creation once history is gone.
    pub completed_ms: i64,
}

/// One item of an [`UnreadRoot`]'s tree, the root included. See [`Db::unread_members`].
#[allow(clippy::struct_excessive_bools)] // Independent reasons to keep it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadMember {
    pub id: ItemId,
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    /// When a qualifying read through FUSE or `WebDAV` was last recorded, Unix milliseconds.
    pub read_ms: Option<i64>,
    /// An Arr imported it.
    pub owned: bool,
    /// Another job's history row names it as its download folder.
    pub other_history: bool,
    /// It is a hosted file, or held for a replacement: no cleanup may take it.
    pub kept: bool,
}

/// Whether item `$id` is in no download that history still lists or a torrent job
/// published. Not `NOT IN`: PostgreSQL 17 cannot turn that into a join, and can read the
/// whole list again for every item once it expects the list to outgrow its memory limit.
macro_rules! outside_history {
    ($id:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM (WITH RECURSIVE kept (id) AS ( \
                SELECT download_dir FROM history WHERE download_dir IS NOT NULL \
                UNION ALL SELECT download_dir FROM torrent_jobs WHERE download_dir IS NOT NULL \
                UNION ALL SELECT i.id FROM items i JOIN kept ON i.parent_id = kept.id) \
             SELECT id FROM kept) listed WHERE listed.id = ",
            $id,
            ")"
        )
    };
}

/// `1` when Usenet file `$1` is under `/content`, created before `$2`, in no download
/// history lists or a torrent job published, and not held.
const STILL_OUTSIDE_HISTORY: &str = concat!(
    "WITH RECURSIVE up (id, parent_id) AS ( \
        SELECT id, parent_id FROM items WHERE id = $1 \
        UNION ALL SELECT p.id, p.parent_id FROM items p JOIN up ON p.id = up.parent_id) \
    SELECT 1 FROM items WHERE id = $1 AND kind NOT IN (1, 4) AND path LIKE '/content/%' \
    AND created_at < $2 \
    AND NOT EXISTS (SELECT 1 FROM history h JOIN up ON h.download_dir = up.id) \
    AND NOT EXISTS (SELECT 1 FROM torrent_jobs t JOIN up ON t.download_dir = up.id) \
    AND NOT ",
    held!("$1")
);

/// `1` when the cleanup first saw file `$1` unlinked at `$2` or earlier and saw it again
/// at `$3` or later.
const SEEN_UNLINKED: &str = "SELECT 1 FROM unlinked_files \
    WHERE item_id = $1 AND first_seen_at <= $2 AND last_seen_at >= $3";

/// Records file `$1` as seen unlinked at `$2`, if it still exists. A record last seen
/// before `$3` starts over at `$2`.
const NOTE_UNLINKED: &str = "INSERT INTO unlinked_files (item_id, first_seen_at, last_seen_at) \
    SELECT $1, $2, $2 WHERE EXISTS (SELECT 1 FROM items WHERE id = $1) \
    ON CONFLICT (item_id) DO UPDATE SET \
    first_seen_at = CASE WHEN unlinked_files.last_seen_at < $3 \
        THEN excluded.first_seen_at ELSE unlinked_files.first_seen_at END, \
    last_seen_at = excluded.last_seen_at";

/// Empty folders below `/content/<category>` created before `$1` in no download history
/// lists or a torrent job published, none of them held or reserved.
const EMPTY_DIRS_OUTSIDE_HISTORY: &str = concat!(
    "SELECT id FROM items d WHERE kind = 1 AND path LIKE '/content/%/%' AND created_at < $1 \
     AND NOT EXISTS (SELECT 1 FROM items c WHERE c.parent_id = d.id) \
     AND NOT EXISTS (SELECT 1 FROM torrent_jobs r WHERE r.reserved_parent = d.id \
         OR (r.reserved_parent = d.parent_id AND r.reserved_name_folded = d.name_folded)) \
     AND NOT ",
    held!("d.id"),
    " AND ",
    outside_history!("d.id"),
    " LIMIT 500"
);

/// Published downloads below `/content` (`$1`) that finished at `$2` or earlier, oldest
/// first, as [`UnreadRoot`]s; `$extra` narrows the folders further. A download qualifies
/// while it has no queue entry, no other job's history names its folder, its own history
/// row, if it is still there, completed into this folder, and its job is not a torrent.
macro_rules! unread_roots {
    ($extra:literal) => {
        concat!(
            "WITH roots AS ( \
                SELECT d.id, d.job_id, d.path, c.name AS folder_category, \
                    h.category AS history_category, d.unread_consent, \
                    CASE WHEN h.created_at > d.created_at THEN h.created_at \
                        ELSE d.created_at END AS completed_ms \
                FROM items d JOIN items c ON c.id = d.parent_id \
                LEFT JOIN history h ON h.id = d.job_id \
                WHERE c.parent_id = $1 AND c.kind = 1 AND d.kind = 1 AND d.job_id IS NOT NULL \
                AND (h.id IS NULL OR (h.status = 1 AND h.download_dir = d.id)) \
                AND NOT EXISTS (SELECT 1 FROM history h2 \
                    WHERE h2.download_dir = d.id AND h2.id <> d.job_id) \
                AND NOT EXISTS (SELECT 1 FROM queue q WHERE q.id = d.job_id) \
                AND NOT EXISTS (SELECT 1 FROM torrent_jobs t \
                    WHERE t.id = d.job_id OR t.download_dir = d.id) ",
            $extra,
            ") SELECT id, job_id, path, folder_category, history_category, unread_consent, completed_ms \
             FROM roots WHERE completed_ms <= $2 ORDER BY completed_ms, id"
        )
    };
}

/// Every item of the tree at `$1`, the root included, in id order, with whether an Arr
/// owns it, whether a history row other than job `$2`'s names it as its folder, and whether
/// it is hosted or held.
const UNREAD_MEMBERS: &str = concat!(
    "WITH RECURSIVE sub (id) AS ( \
        SELECT id FROM items WHERE id = $1 \
        UNION ALL SELECT child.id FROM items child JOIN sub ON child.parent_id = sub.id) \
    SELECT i.id, i.path, i.kind, i.size, i.last_read_at, \
        (EXISTS (SELECT 1 FROM arr_owners a WHERE a.item_id = i.id) \
            OR EXISTS (SELECT 1 FROM arr_link_holds h WHERE h.item_id = i.id)) AS owned, \
        EXISTS (SELECT 1 FROM history other \
            WHERE other.download_dir = i.id AND other.id <> $2) AS other_history, \
        (i.kind = 4 OR ",
    held!("i.id"),
    ") AS kept \
    FROM items i JOIN sub ON sub.id = i.id ORDER BY i.id"
);

type UnreadRootRow = (Uuid, Uuid, String, String, Option<String>, bool, i64);

type UnreadMemberRow = (
    Uuid,
    String,
    i16,
    Option<i64>,
    Option<i64>,
    bool,
    bool,
    bool,
);

fn unread_root(row: UnreadRootRow) -> UnreadRoot {
    let (dir, job, path, folder_category, history_category, unread_consent, completed_ms) = row;
    UnreadRoot {
        dir: ItemId(dir),
        job: JobId(job),
        path,
        folder_category,
        history_category,
        unread_consent,
        completed_ms,
    }
}

fn unread_member(row: UnreadMemberRow) -> UnreadMember {
    let (id, path, kind, size, read_ms, owned, other_history, kept) = row;
    UnreadMember {
        id: ItemId(id),
        path,
        is_dir: kind == ItemKind::Directory as i16,
        size_bytes: size.map_or(0, i64::cast_unsigned),
        read_ms,
        owned,
        other_history,
        kept,
    }
}

impl Db {
    /// Usenet files under `/content` created before `before` that no download in history
    /// holds, in path order: what the unlinked-file cleanup may remove.
    pub async fn files_outside_history(&self, before: i64) -> Result<Vec<Item>, Error> {
        const SQL: &str = concat!(
            select_items!(
                "WHERE kind NOT IN (1, 4) AND path LIKE '/content/%' AND created_at < $1 \
                 AND id NOT IN (SELECT item_id FROM replacement_holds) AND "
            ),
            outside_history!("items.id"),
            " ORDER BY path"
        );
        let rows: Vec<ItemRow> =
            on!(self, pool => sqlx::query_as(SQL).bind(before).fetch_all(pool).await?);
        rows.into_iter().map(Item::try_from).collect()
    }

    /// When the unlinked-file cleanup first and last saw each file unlinked.
    pub async fn unlinked_records(&self) -> Result<Vec<UnlinkedRecord>, Error> {
        const SQL: &str = "SELECT item_id, first_seen_at, last_seen_at FROM unlinked_files";
        let rows: Vec<(Uuid, i64, i64)> =
            on!(self, pool => sqlx::query_as(SQL).fetch_all(pool).await?);
        Ok(rows
            .into_iter()
            .map(|(id, first_seen_at, last_seen_at)| UnlinkedRecord {
                id: ItemId(id),
                first_seen_at,
                last_seen_at,
            })
            .collect())
    }

    /// Records that a cleanup run at `at` saw `seen` unlinked, and forgets the record of
    /// every file not in `unlinked` (linked again, or back in history). A record last
    /// seen before `stale_before` starts over at `at`; one of a file in `unlinked` but not
    /// in `seen` is forgotten, so that file starts over when a run next sees it. One
    /// transaction.
    pub async fn note_unlinked(
        &self,
        unlinked: &[ItemId],
        seen: &[ItemId],
        at: i64,
        stale_before: i64,
    ) -> Result<(), Error> {
        let unlinked: std::collections::HashSet<Uuid> = unlinked.iter().map(|id| id.0).collect();
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let recorded: Vec<Uuid> = sqlx::query_scalar("SELECT item_id FROM unlinked_files")
                .fetch_all(&mut *tx)
                .await?;
            for id in recorded.into_iter().filter(|id| !unlinked.contains(id)) {
                sqlx::query("DELETE FROM unlinked_files WHERE item_id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            let seen_ids: std::collections::HashSet<Uuid> = seen.iter().map(|id| id.0).collect();
            for id in unlinked.iter().filter(|id| !seen_ids.contains(id)) {
                sqlx::query("DELETE FROM unlinked_files WHERE item_id = $1 AND last_seen_at < $2")
                    .bind(id)
                    .bind(stale_before)
                    .execute(&mut *tx)
                    .await?;
            }
            for id in seen {
                sqlx::query(NOTE_UNLINKED)
                    .bind(id.0)
                    .bind(at)
                    .bind(stale_before)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }

    /// Deletes file `id` like [`Db::delete_item`] if it still is one of
    /// [`Db::files_outside_history`] for `before`, and the cleanup run at `before` saw it
    /// unlinked after first seeing it at `seen_by` or earlier, checked in the same
    /// transaction. Returns whether it went.
    pub async fn delete_unlinked(
        &self,
        id: ItemId,
        before: i64,
        seen_by: i64,
    ) -> Result<bool, Error> {
        // History keeps a file through its download folder, any folder above it. A history
        // insert's foreign-key check share-locks that folder's row; SQLite has one writer.
        // The lock skips busy rows instead of waiting: other deletes lock a file before its
        // folder (removing the job folder it empties) or a folder before its files (the
        // cascade), so waiting in either order can deadlock. A file whose file or folder row
        // is busy stays, and its sighting stays for the next run.
        const ISOLATION: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
        const LOCK: &str = "WITH RECURSIVE up (id, parent_id) AS ( \
                SELECT id, parent_id FROM items WHERE id = $1 \
                UNION ALL SELECT p.id, p.parent_id FROM items p JOIN up ON p.id = up.parent_id), \
            locked AS (SELECT id FROM items WHERE id IN (SELECT id FROM up) \
                FOR UPDATE SKIP LOCKED) \
            SELECT (SELECT count(*) FROM locked) = (SELECT count(*) FROM up)";
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let deleted = on!(self, pool => {
            let still: Option<i32> = sqlx::query_scalar(STILL_OUTSIDE_HISTORY)
                .bind(id.0)
                .bind(before)
                .fetch_optional(pool)
                .await?;
            if still.is_none() {
                return Ok(false);
            }
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(ISOLATION).execute(&mut *tx).await?;
                let all: bool = sqlx::query_scalar(LOCK).bind(id.0).fetch_one(&mut *tx).await?;
                if !all {
                    tx.rollback().await?;
                    return Ok(false);
                }
            }
            let still: Option<i32> = sqlx::query_scalar(STILL_OUTSIDE_HISTORY)
                .bind(id.0)
                .bind(before)
                .fetch_optional(&mut *tx)
                .await?;
            let seen: Option<i32> = sqlx::query_scalar(SEEN_UNLINKED)
                .bind(id.0)
                .bind(seen_by)
                .bind(before)
                .fetch_optional(&mut *tx)
                .await?;
            let removed = if still.is_some() && seen.is_some() {
                let (removed, _) = delete_subtree!(self, tx, id.0);
                tx.commit().await?;
                removed
            } else {
                tx.rollback().await?;
                0
            };
            removed > 0
        });
        if deleted {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
        }
        Ok(deleted)
    }

    /// Deletes one batch of the empty folders below `/content/<category>` created before
    /// `before` that no download in history holds, and the folders that leaves empty up to
    /// their job folder. Returns how many folders went; 0 once none is left.
    pub async fn delete_empty_dirs(&self, before: i64) -> Result<u64, Error> {
        let removed = on!(self, pool => {
            let any: Vec<Uuid> = sqlx::query_scalar(EMPTY_DIRS_OUTSIDE_HISTORY)
                .bind(before)
                .fetch_all(pool)
                .await?;
            if any.is_empty() {
                return Ok(0);
            }
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let dirs: Vec<Uuid> = sqlx::query_scalar(EMPTY_DIRS_OUTSIDE_HISTORY)
                .bind(before)
                .fetch_all(&mut *tx)
                .await?;
            let mut removed = 0;
            for &dir in &dirs {
                removed += delete_subtree!(self, tx, dir).0;
            }
            tx.commit().await?;
            removed
        });
        if removed > 0 {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
        }
        Ok(removed)
    }

    /// Records a qualifying external read of file `id` at `at_ms`, at most once a day:
    /// a stamp less than a day older than `at_ms`, or newer, stays. Returns the stamp the
    /// file has now, or `None` when it is gone or a folder.
    pub async fn note_external_read(&self, id: ItemId, at_ms: i64) -> Result<Option<i64>, Error> {
        // Only a row that changes is updated, so an unchanged one fires no transfer trigger.
        const NOTE: &str = "UPDATE items SET last_read_at = $2 \
            WHERE id = $1 AND kind <> 1 AND (last_read_at IS NULL OR last_read_at <= $3) \
            RETURNING last_read_at";
        const CURRENT: &str = "SELECT last_read_at FROM items WHERE id = $1 AND kind <> 1";
        on!(self, pool => {
            let noted: Option<Option<i64>> = sqlx::query_scalar(NOTE)
                .bind(id.0)
                .bind(at_ms)
                .bind(at_ms.saturating_sub(DAY_MS))
                .fetch_optional(pool)
                .await?;
            if let Some(stamp) = noted {
                return Ok(stamp);
            }
            // The outer option is whether the file exists; the inner one is SQL NULL.
            let current: Option<Option<i64>> = sqlx::query_scalar(CURRENT)
                .bind(id.0)
                .fetch_optional(pool)
                .await?;
            Ok(current.flatten())
        })
    }

    /// Published downloads that finished at `cutoff` or earlier, oldest first; see
    /// [`UnreadRoot`]. Their files, owners and reads are checked one download at a time
    /// with [`Db::unread_members`].
    pub async fn unread_roots(&self, cutoff: i64) -> Result<Vec<UnreadRoot>, Error> {
        const SQL: &str = unread_roots!("");
        let rows: Vec<UnreadRootRow> = on!(self, pool => sqlx::query_as(SQL)
            .bind(ItemId::CONTENT.0)
            .bind(cutoff)
            .fetch_all(pool)
            .await?);
        Ok(rows.into_iter().map(unread_root).collect())
    }

    /// Every item of `root`'s tree, the folder included, in id order.
    pub async fn unread_members(&self, root: &UnreadRoot) -> Result<Vec<UnreadMember>, Error> {
        let rows: Vec<UnreadMemberRow> = on!(self, pool => sqlx::query_as(UNREAD_MEMBERS)
            .bind(root.dir.0)
            .bind(root.job.0)
            .fetch_all(pool)
            .await?);
        Ok(rows.into_iter().map(unread_member).collect())
    }

    /// Deletes download `root` with its completed history row and every item below it, if,
    /// checked in the same transaction, it is still `root` for `cutoff`, its tree is
    /// exactly `expected` (ids and paths), no member has an owner or another job's history,
    /// is hosted or held, and no file was read after `cutoff` less a day. Returns whether it
    /// went.
    pub async fn delete_unread_download(
        &self,
        root: &UnreadRoot,
        expected: &[UnreadMember],
        cutoff: i64,
    ) -> Result<bool, Error> {
        // As in `delete_unlinked`: locking every row of the tree holds out new children,
        // owners and history rows that would reference it, and busy rows skip the download
        // instead of waiting. SQLite has one writer.
        const ISOLATION: &str = "SET TRANSACTION ISOLATION LEVEL READ COMMITTED";
        const LOCK: &str = "WITH RECURSIVE sub (id) AS ( \
                SELECT id FROM items WHERE id = $1 \
                UNION ALL SELECT i.id FROM items i JOIN sub ON i.parent_id = sub.id), \
            locked AS (SELECT id FROM items WHERE id IN (SELECT id FROM sub) \
                FOR UPDATE SKIP LOCKED) \
            SELECT (SELECT count(*) FROM locked) = (SELECT count(*) FROM sub)";
        const ROOT: &str = unread_roots!("AND d.id = $3");
        const DELETE_HISTORY: &str = "DELETE FROM history \
            WHERE id = $1 AND download_dir = $2 AND status = 1 RETURNING nzb_blob";
        let read_by = cutoff.saturating_sub(DAY_MS);
        let postgres = matches!(self.pool, Pool::Postgres(_));
        let deleted = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            if postgres {
                sqlx::query(ISOLATION).execute(&mut *tx).await?;
                let all: bool = sqlx::query_scalar(LOCK)
                    .bind(root.dir.0)
                    .fetch_one(&mut *tx)
                    .await?;
                if !all {
                    tx.rollback().await?;
                    return Ok(false);
                }
            }
            let now: Option<UnreadRootRow> = sqlx::query_as(ROOT)
                .bind(ItemId::CONTENT.0)
                .bind(cutoff)
                .bind(root.dir.0)
                .fetch_optional(&mut *tx)
                .await?;
            if now.map(unread_root).as_ref() != Some(root) {
                tx.rollback().await?;
                return Ok(false);
            }
            let members: Vec<UnreadMemberRow> = sqlx::query_as(UNREAD_MEMBERS)
                .bind(root.dir.0)
                .bind(root.job.0)
                .fetch_all(&mut *tx)
                .await?;
            let members: Vec<UnreadMember> = members.into_iter().map(unread_member).collect();
            let same = members.len() == expected.len()
                && members
                    .iter()
                    .zip(expected)
                    .all(|(m, e)| m.id == e.id && m.path == e.path);
            let free = members.iter().all(|m| {
                !m.owned
                    && !m.other_history
                    && !m.kept
                    && m.read_ms.is_none_or(|ms| ms <= read_by)
            });
            if !same || !free || members.iter().all(|m| m.is_dir) {
                tx.rollback().await?;
                return Ok(false);
            }
            // Pruned history leaves no row, which is normal.
            let blob: Option<Option<Uuid>> = sqlx::query_scalar(DELETE_HISTORY)
                .bind(root.job.0)
                .bind(root.dir.0)
                .fetch_optional(&mut *tx)
                .await?;
            if delete_subtree!(self, tx, root.dir.0).0 == 0 {
                tx.rollback().await?;
                return Ok(false);
            }
            if let Some(Some(blob)) = blob {
                release_nzb!(self, tx, blob);
            }
            tx.commit().await?;
            true
        });
        if deleted {
            self.legacy_paths_changed();
            self.listing_changed(|| ListingChange::Tree);
            self.notify(Change::History);
        }
        Ok(deleted)
    }
}
