//! Publishing a torrent job: reserving its folder, committing what was written there, and
//! completing it once a read through the committed path worked.
//!
//! The reservation is stored before the first output is written. A restart finds it, writes
//! the same outputs with the same item ids, and commits them.

use std::collections::{HashMap, HashSet};

use infinidysk_core::{BlobId, InfoHash, ItemId, ItemKind, JobId, name::fold};
use uuid::Uuid;

use super::{TorrentStamp, TorrentState, stamped};
use crate::handoffs::insert_handoff;
use crate::{Change, Db, Error, Handoff, Item, Pool, insert_rows, on};

/// What [`Db::reserve_torrent_folder`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reserved {
    /// The job is [`TorrentState::Publishing`] and the folder is its own.
    Done(TorrentStamp),
    /// The category has a folder of this name, or another job reserved it.
    Taken,
    /// The job moved on, or it is paused.
    Stale,
}

/// The bytes one hosted item of a [`TorrentOutput`] serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedFile {
    pub item: ItemId,
    /// Its index in the torrent, when known.
    pub index: Option<u32>,
    /// Its full path in the torrent, `/`-separated.
    pub path: String,
    /// The hash the account shows for the remote item, which can differ from the job's.
    pub info_hash: InfoHash,
    pub remote_id: String,
    pub remote_file_id: String,
    /// What its verification reads were proved by; `None` when it was not read, as most
    /// files of a large pack.
    pub proof: Option<String>,
}

/// What a publication commits.
#[derive(Clone, Copy, Debug)]
pub struct TorrentOutput<'a> {
    /// The reserved folder, then what is below it, parents before children.
    pub items: &'a [Item],
    /// One for each hosted item in `items`.
    pub files: &'a [PublishedFile],
    /// Files written outside the tree for an Arr to import.
    pub handoffs: &'a [Handoff],
    /// The path the client reports.
    pub storage: &'a str,
}

impl TorrentOutput<'_> {
    /// The folder, its category's id and the size of each hosted item, once it is sure that
    /// every one of them gets its file record and nothing else is published.
    fn checked(&self, job: JobId) -> Result<(&Item, ItemId, HashMap<ItemId, u64>), Error> {
        let Some((folder, parent)) = self
            .items
            .first()
            .filter(|i| i.kind == ItemKind::Directory)
            .and_then(|i| Some((i, i.parent?)))
        else {
            return Err(Error::TorrentOutput("it does not start with its folder"));
        };
        let mut sizes = HashMap::new();
        for item in self.items {
            match (item.kind, item.size) {
                (ItemKind::Directory, _) => {}
                (ItemKind::TorrentFile, Some(size)) => {
                    sizes.insert(item.id, size);
                }
                _ => return Err(Error::TorrentOutput("an item is not a sized torrent file")),
            }
            if item.meta_blob.is_some() || item.nzb_blob.is_some() {
                return Err(Error::TorrentOutput("an item has Usenet metadata"));
            }
        }
        if self
            .handoffs
            .iter()
            .any(|h| h.job != Some(job) || !sizes.contains_key(&h.item))
        {
            return Err(Error::TorrentOutput("a handoff is not one of its files"));
        }
        let recorded: HashSet<ItemId> = self.files.iter().map(|f| f.item).collect();
        if self.files.len() != sizes.len()
            || recorded.len() != sizes.len()
            || !recorded.iter().all(|id| sizes.contains_key(id))
        {
            return Err(Error::TorrentOutput(
                "its files and their records do not match",
            ));
        }
        Ok((folder, parent, sizes))
    }
}

impl Db {
    /// Reserves `folder`, a new folder below its category, for the outputs a publication
    /// is about to write. `reservation` describes them as the caller's versioned blob.
    /// A job that is already publishing replaces its reservation; the caller removed the
    /// outputs of the old one first.
    ///
    /// Hold the queue's publish lock, as for picking the folder.
    pub async fn reserve_torrent_folder(
        &self,
        stamp: &TorrentStamp,
        folder: &Item,
        reservation: &[u8],
        now: i64,
    ) -> Result<Reserved, Error> {
        const TAKEN: &str = "SELECT EXISTS (SELECT 1 FROM items \
                 WHERE parent_id = $1 AND name_folded = $2) \
             OR EXISTS (SELECT 1 FROM torrent_jobs \
                 WHERE reserved_parent = $1 AND reserved_name_folded = $2 AND id <> $3)";
        const RESERVE: &str = concat!(
            "UPDATE torrent_jobs SET state = 5, updated_at = $4, retry_at = NULL, \
             reservation = $5, reserved_parent = $6, reserved_name_folded = $7 WHERE ",
            stamped!(),
            " AND state IN (4, 5) AND download_dir IS NULL AND NOT paused"
        );
        let Some(parent) = folder.parent else {
            return Err(Error::TorrentOutput("the folder has no category"));
        };
        let name = fold(&folder.name);
        let reserved = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let taken: bool = sqlx::query_scalar(TAKEN)
                .bind(parent.0)
                .bind(&name)
                .bind(stamp.id.0)
                .fetch_one(&mut *tx)
                .await?;
            if taken {
                tx.rollback().await?;
                return Ok(Reserved::Taken);
            }
            let changed = sqlx::query(RESERVE)
                .bind(stamp.id.0)
                .bind(stamp.state as i16)
                .bind(stamp.generation)
                .bind(now)
                .bind(reservation)
                .bind(parent.0)
                .bind(&name)
                .execute(&mut *tx)
                .await;
            match changed {
                Ok(done) => {
                    tx.commit().await?;
                    done.rows_affected() > 0
                }
                // Reserved by another job since the check.
                Err(sqlx::Error::Database(e)) if e.constraint() == Some("torrent_jobs_reserved") => {
                    tx.rollback().await?;
                    return Ok(Reserved::Taken);
                }
                Err(error) => return Err(error.into()),
            }
        });
        if !reserved {
            return Ok(Reserved::Stale);
        }
        self.notify(Change::Torrents);
        Ok(Reserved::Done(TorrentStamp {
            state: TorrentState::Publishing,
            ..*stamp
        }))
    }

    /// Whether a torrent job reserved folder `name` below `parent`, compared as
    /// [`Db::has_child_named`] does. Both publishers treat such a folder as taken.
    pub async fn folder_reserved(&self, parent: ItemId, name: &str) -> Result<bool, Error> {
        Ok(on!(self, pool => sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM torrent_jobs \
             WHERE reserved_parent = $1 AND reserved_name_folded = $2)",
        )
        .bind(parent.0)
        .bind(fold(name))
        .fetch_one(pool)
        .await?))
    }

    /// What job `id` publishes or published, as [`Db::reserve_torrent_folder`] stored it.
    pub async fn torrent_reservation(&self, id: JobId) -> Result<Option<Vec<u8>>, Error> {
        let row: Option<Option<Vec<u8>>> = on!(self, pool => sqlx::query_scalar(
            "SELECT reservation FROM torrent_jobs WHERE id = $1",
        )
        .bind(id.0)
        .fetch_optional(pool)
        .await?);
        Ok(row.flatten())
    }

    /// Gives a reserved folder up, once its outputs are gone from disk. A publishing job
    /// goes back to [`TorrentState::Verifying`]; one that ended keeps its state. `None`,
    /// changing nothing, when the job moved on or its folder is committed.
    pub async fn clear_torrent_reservation(
        &self,
        stamp: &TorrentStamp,
        now: i64,
    ) -> Result<Option<TorrentStamp>, Error> {
        const CLEAR: &str = concat!(
            "UPDATE torrent_jobs SET reservation = NULL, reserved_parent = NULL, \
             reserved_name_folded = NULL, updated_at = $4, \
             state = CASE WHEN state = 5 THEN 4 ELSE state END WHERE ",
            stamped!(),
            " AND reserved_parent IS NOT NULL RETURNING state"
        );
        let state: Option<i16> = on!(self, pool => sqlx::query_scalar(CLEAR)
            .bind(stamp.id.0)
            .bind(stamp.state as i16)
            .bind(stamp.generation)
            .bind(now)
            .fetch_optional(pool)
            .await?);
        let Some(state) = state else { return Ok(None) };
        self.notify(Change::Torrents);
        Ok(Some(TorrentStamp {
            state: state.try_into()?,
            ..*stamp
        }))
    }

    /// Commits a publication: its folder, items and file records, the handoffs and the
    /// path the client reports, and ends the reservation of the folder. The job stays
    /// [`TorrentState::Publishing`] until [`Db::finish_torrent`]. Asked again after an
    /// unconfirmed commit it writes nothing and answers `true` if that commit is saved.
    /// `false`, writing nothing, when the job moved on.
    ///
    /// # Errors
    ///
    /// [`Error::CommitUnconfirmed`] when the COMMIT failed and the outputs may be saved. From
    /// then on an error of any kind proves nothing, and only `false` says that they are not.
    /// Any other error before that means they are not saved, so what was written on disk may
    /// be removed.
    pub async fn publish_torrent(
        &self,
        stamp: &TorrentStamp,
        output: &TorrentOutput<'_>,
        now: i64,
    ) -> Result<bool, Error> {
        const CLAIM: &str = concat!(
            "UPDATE torrent_jobs SET updated_at = $4, retry_at = NULL, attempts = 0, \
             last_error = NULL, storage = $5, reserved_parent = NULL, reserved_name_folded = NULL \
             WHERE ",
            stamped!(),
            " AND state = 5 AND download_dir IS NULL \
             AND reserved_parent = $6 AND reserved_name_folded = $7 \
             RETURNING account_id, manifest_id, name"
        );
        const COMMITTED: &str = "SELECT EXISTS (SELECT 1 FROM torrent_jobs \
             WHERE id = $1 AND generation = $2 AND download_dir = $3)";
        const FILE: &str = "INSERT INTO torrent_files (item_id, job_id, manifest_id, account_id, \
             info_hash, file_index, path, size, remote_id, remote_file_id, generation, presence, \
             presence_at, read_ok_at, proof) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1, $12, $13, $14)";
        let (folder, parent, sizes) = output.checked(stamp.id)?;
        let published = on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let job: Option<(Uuid, Option<Uuid>, String)> = sqlx::query_as(CLAIM)
                .bind(stamp.id.0)
                .bind(stamp.state as i16)
                .bind(stamp.generation)
                .bind(now)
                .bind(output.storage)
                .bind(parent.0)
                .bind(fold(&folder.name))
                .fetch_optional(&mut *tx)
                .await?;
            let Some((account, manifest, name)) = job else {
                let committed: bool = sqlx::query_scalar(COMMITTED)
                    .bind(stamp.id.0)
                    .bind(stamp.generation)
                    .bind(folder.id.0)
                    .fetch_one(&mut *tx)
                    .await?;
                tx.rollback().await?;
                if committed {
                    // The attempt that saved it could not announce it.
                    self.items_changed(output.items);
                }
                return Ok(committed);
            };
            let Some(manifest) = manifest else {
                tx.rollback().await?;
                return Err(Error::TorrentOutput("the job has no file layout"));
            };
            insert_rows!(tx, output.items, &[] as &[(BlobId, &[u8])]);
            sqlx::query("UPDATE items SET job_id = $2, job_name = $3 WHERE id = $1")
                .bind(folder.id.0)
                .bind(stamp.id.0)
                .bind(name)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE torrent_jobs SET download_dir = $2 WHERE id = $1")
                .bind(stamp.id.0)
                .bind(folder.id.0)
                .execute(&mut *tx)
                .await?;
            for file in output.files {
                sqlx::query(FILE)
                    .bind(file.item.0)
                    .bind(stamp.id.0)
                    .bind(manifest)
                    .bind(account)
                    .bind(file.info_hash.to_string())
                    .bind(file.index.and_then(|i| i32::try_from(i).ok()))
                    .bind(&file.path)
                    .bind(sizes[&file.item].cast_signed())
                    .bind(&file.remote_id)
                    .bind(&file.remote_file_id)
                    .bind(stamp.generation)
                    .bind(now)
                    .bind(file.proof.as_ref().map(|_| now))
                    .bind(&file.proof)
                    .execute(&mut *tx)
                    .await?;
            }
            // A path left by an earlier job holds this job's file now.
            for f in output.handoffs {
                insert_handoff!(tx, f, "DO UPDATE SET item_id = excluded.item_id, \
                    job_id = excluded.job_id, size = excluded.size");
            }
            match tx.commit().await {
                Ok(()) => true,
                Err(error) => {
                    // PostgreSQL can still be committing when its reply is lost. This write
                    // waits for that transaction, where a plain read would not. A set folder
                    // means it committed, a reservation that it rolled back.
                    let now: Result<Option<(bool, Option<Uuid>)>, _> = sqlx::query_as(
                        "UPDATE torrent_jobs SET attempts = attempts WHERE id = $1 \
                         RETURNING reserved_parent IS NOT NULL, download_dir",
                    )
                    .bind(stamp.id.0)
                    .fetch_optional(pool)
                    .await;
                    match now {
                        Ok(Some((false, Some(dir)))) if dir == folder.id.0 => true,
                        Ok(Some((true, None))) => return Err(error.into()),
                        // Unreadable, or changed again since.
                        _ => return Err(Error::CommitUnconfirmed(Box::new(error.into()))),
                    }
                }
            }
        });
        if published {
            self.items_changed(output.items);
            self.notify(Change::Torrents);
        }
        Ok(published)
    }

    /// Completes a published job once a read through its committed path worked, and marks
    /// its Arrs for a refresh while its client is still offered it. `false`, changing
    /// nothing, when the job moved on or its folder is gone.
    ///
    /// # Errors
    ///
    /// [`Error::CommitUnconfirmed`] when the COMMIT failed and may still have been saved.
    /// Trying again is safe.
    pub async fn finish_torrent(&self, stamp: &TorrentStamp, now: i64) -> Result<bool, Error> {
        const FINISH: &str = concat!(
            "UPDATE torrent_jobs SET state = 6, finished_at = $4, updated_at = $4, \
             retry_at = NULL, attempts = 0, last_error = NULL, paused = FALSE WHERE ",
            stamped!(),
            " AND state = 5 AND download_dir IS NOT NULL RETURNING category, client_visible"
        );
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            let finished: Option<(String, bool)> = sqlx::query_as(FINISH)
                .bind(stamp.id.0)
                .bind(stamp.state as i16)
                .bind(stamp.generation)
                .bind(now)
                .fetch_optional(&mut *tx)
                .await?;
            let Some((category, offered)) = finished else {
                tx.rollback().await?;
                return Ok(false);
            };
            if offered {
                sqlx::query(
                    "INSERT INTO arr_refresh (category, generation) VALUES ($1, 1) \
                     ON CONFLICT (category) DO UPDATE SET generation = arr_refresh.generation + 1",
                )
                .bind(category.to_lowercase())
                .execute(&mut *tx)
                .await?;
            }
            if let Err(error) = tx.commit().await {
                // As in `publish_torrent`.
                let now: Result<Option<(i16, i64)>, _> = sqlx::query_as(
                    "UPDATE torrent_jobs SET attempts = attempts WHERE id = $1 \
                     RETURNING state, generation",
                )
                .bind(stamp.id.0)
                .fetch_optional(pool)
                .await;
                match now {
                    Ok(Some((state, generation))) if generation == stamp.generation => {
                        if state != TorrentState::Completed as i16 {
                            return Err(error.into());
                        }
                    }
                    _ => return Err(Error::CommitUnconfirmed(Box::new(error.into()))),
                }
            }
        });
        self.notify(Change::Torrents);
        Ok(true)
    }
}
