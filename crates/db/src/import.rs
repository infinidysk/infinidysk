//! Writes of the one-time importer: items, finished jobs and download directories
//! carried over from another install.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use infinidysk_core::{BlobId, InfoHash, ItemId, ItemKind, JobId, name::fold};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

fn sha256_hex(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

use crate::{
    Change, Db, Error, HealthStatus, HistoryEntry, Item, ListingChange, Pool,
    history::insert_history_row, insert_rows, on,
};

/// One row from `legacy_paths` joined with its target item's destination path and NZB blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyPathItem {
    pub virtual_path: String,
    pub item_id: ItemId,
    pub item_path: String,
    pub nzb_blob: Option<BlobId>,
}

/// A finished torrent job carried over from another install. Nobody has looked at the
/// account, so nothing is recorded about access to its files.
#[derive(Clone, Debug)]
pub struct ImportedTorrent {
    pub id: JobId,
    pub info_hash: InfoHash,
    /// The debrid account's id in the settings.
    pub account: Uuid,
    /// The account's item that holds the torrent.
    pub remote_id: String,
    /// The name of its category folder.
    pub category: String,
    pub name: String,
    /// Unix milliseconds.
    pub created_at: i64,
    pub finished_at: i64,
    /// What a new job for it would submit, and its layout, as versioned blobs.
    pub source: Vec<u8>,
    pub manifest: Vec<u8>,
    /// Its folder, new and its own.
    pub folder: Item,
    pub files: Vec<ImportedTorrentFile>,
}

#[derive(Clone, Debug)]
pub struct ImportedTorrentFile {
    /// A sized torrent file in the job's folder.
    pub item: Item,
    /// Its path in the torrent, `/`-separated: the torrent's name, the folders that are
    /// known, and the file name.
    pub path: String,
    pub remote_file_id: String,
    /// The paths old links use.
    pub legacy_paths: Vec<String>,
}

impl Db {
    /// Writes finished torrent jobs with their folders, files and `legacy_paths` rows in one
    /// transaction. No client is offered them, no Arr hears about them, and their files count
    /// as unchecked until the next listing of their account. `now` starts their generation.
    ///
    /// The folders carry no job of their own, as those of imported Usenet files do not. An
    /// Arr's history names the download of the old app, so the reconciliation would never
    /// take a file of ours for that import and would leave it without an owner.
    pub async fn import_torrents(
        &self,
        torrents: &[ImportedTorrent],
        now: i64,
    ) -> Result<(), Error> {
        // Origin 2 is an imported library, state 6 a completed job.
        const JOB: &str = "INSERT INTO torrent_jobs (id, created_at, updated_at, finished_at, \
             origin, info_hash, generation, account_id, downloads, category, submitted_category, \
             name, name_folded, state, remote_id, manifest_id, total_bytes, done_bytes, \
             download_dir, client_visible, history_visible) \
             VALUES ($1, $2, $3, $4, 2, $5, $3, $6, FALSE, $7, $7, $8, $9, 6, $10, $11, $12, $12, \
             $13, FALSE, TRUE)";
        const FILE: &str = "INSERT INTO torrent_files (item_id, job_id, manifest_id, account_id, \
             info_hash, path, size, remote_id, remote_file_id, generation) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)";
        const LEGACY: &str = "INSERT INTO legacy_paths (path_hash, virtual_path, item_id) \
             VALUES ($1, $2, $3) ON CONFLICT (path_hash) DO NOTHING";
        let size = |file: &ImportedTorrentFile| match (file.item.kind, file.item.size) {
            (ItemKind::TorrentFile, Some(size)) => Ok(size),
            _ => Err(Error::TorrentOutput("an item is not a sized torrent file")),
        };
        on!(self, pool => {
            let mut tx = pool.begin_with(self.begin_write()).await?;
            for t in torrents {
                let hash = t.info_hash.to_string();
                let manifest = Uuid::now_v7();
                let mut total = 0_u64;
                for file in &t.files {
                    total = total.saturating_add(size(file)?);
                }
                sqlx::query("INSERT INTO torrent_manifests (id, info_hash, data) VALUES ($1, $2, $3)")
                    .bind(manifest)
                    .bind(&hash)
                    .bind(&t.manifest)
                    .execute(&mut *tx)
                    .await?;
                insert_rows!(tx, [&t.folder], &[] as &[(BlobId, &[u8])]);
                sqlx::query(JOB)
                    .bind(t.id.0)
                    .bind(t.created_at)
                    .bind(now)
                    .bind(t.finished_at)
                    .bind(&hash)
                    .bind(t.account)
                    .bind(&t.category)
                    .bind(&t.name)
                    .bind(fold(&t.name))
                    .bind(&t.remote_id)
                    .bind(manifest)
                    .bind(total.cast_signed())
                    .bind(t.folder.id.0)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("INSERT INTO torrent_sources (job_id, data) VALUES ($1, $2)")
                    .bind(t.id.0)
                    .bind(&t.source)
                    .execute(&mut *tx)
                    .await?;
                insert_rows!(tx, t.files.iter().map(|f| &f.item), &[] as &[(BlobId, &[u8])]);
                for file in &t.files {
                    sqlx::query(FILE)
                        .bind(file.item.id.0)
                        .bind(t.id.0)
                        .bind(manifest)
                        .bind(t.account)
                        .bind(&hash)
                        .bind(&file.path)
                        .bind(size(file)?.cast_signed())
                        .bind(&t.remote_id)
                        .bind(&file.remote_file_id)
                        .bind(now)
                        .execute(&mut *tx)
                        .await?;
                    for path in &file.legacy_paths {
                        sqlx::query(LEGACY)
                            .bind(sha256_hex(path))
                            .bind(path)
                            .bind(file.item.id.0)
                            .execute(&mut *tx)
                            .await?;
                    }
                }
            }
            tx.commit().await?;
        });
        let items: Vec<&Item> = torrents
            .iter()
            .flat_map(|t| std::iter::once(&t.folder).chain(t.files.iter().map(|f| &f.item)))
            .collect();
        self.items_changed(items);
        self.legacy_paths_changed();
        self.notify(Change::Torrents);
        Ok(())
    }

    /// Writes `blobs`, then items carried over from another install with their health
    /// bookkeeping (parents before children), in one transaction.
    pub async fn import_items(
        &self,
        items: &[(Item, HealthStatus)],
        blobs: &[(BlobId, &[u8])],
    ) -> Result<(), Error> {
        self.import_items_with_legacy_paths(items, blobs, &[]).await
    }

    /// Writes `blobs`, items carried over from another install, and their `legacy_paths`
    /// rows (keeping existing paths on conflict) in one transaction.
    pub async fn import_items_with_legacy_paths(
        &self,
        items: &[(Item, HealthStatus)],
        blobs: &[(BlobId, &[u8])],
        legacy_paths: &[(String, ItemId)],
    ) -> Result<(), Error> {
        let legacy_sql = "INSERT INTO legacy_paths (path_hash, virtual_path, item_id) \
                          VALUES ($1, $2, $3) ON CONFLICT (path_hash) DO NOTHING";
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            insert_rows!(tx, &[] as &[Item], blobs);
            for (item, h) in items {
                sqlx::query(
                    "INSERT INTO items (id, parent_id, name, path, kind, size, meta_blob, \
                     nzb_blob, created_at, release_date, health_state, last_health_check, \
                     next_health_check, encrypted, name_folded, path_folded) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                     $16)",
                )
                .bind(item.id.0)
                .bind(item.parent.map(|p| p.0))
                .bind(&item.name)
                .bind(&item.path)
                .bind(item.kind as i16)
                .bind(item.size.map(u64::cast_signed))
                .bind(item.meta_blob.map(|b| b.0))
                .bind(item.nzb_blob.map(|b| b.0))
                .bind(item.created_at)
                .bind(item.release_date)
                .bind(h.state as i16)
                .bind(h.last_check)
                .bind(h.next_check)
                .bind(i16::from(item.encrypted))
                .bind(fold(&item.name))
                .bind(fold(&item.path))
                .execute(&mut *tx)
                .await?;
            }
            for (path, item) in legacy_paths {
                let hash = sha256_hex(path);
                sqlx::query(legacy_sql)
                    .bind(&hash)
                    .bind(path)
                    .bind(item.0)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        });
        self.items_changed(items.iter().map(|(item, _)| item));
        if !legacy_paths.is_empty() {
            self.legacy_paths_changed();
        }
        Ok(())
    }

    /// Records finished jobs carried over from another install, in one transaction.
    /// Unlike [`Db::add_history`], no Arr hears about them: they finished long ago.
    pub async fn import_history(&self, entries: &[HistoryEntry]) -> Result<(), Error> {
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for h in entries {
                insert_history_row!(tx, h);
            }
            tx.commit().await?;
        });
        if !entries.is_empty() {
            self.listing_changed(|| ListingChange::Completed);
        }
        self.notify(Change::History);
        Ok(())
    }

    /// Stamps download directories carried over without a job, as `(path, job)`, with
    /// that job and their own name, in one transaction. Directories that already have a
    /// job, and jobs another directory has, are left alone. Returns how many changed.
    pub async fn stamp_jobs(&self, dirs: &[(String, JobId)]) -> Result<u64, Error> {
        let sql = "UPDATE items SET job_id = $2, job_name = name WHERE path = $1 \
                   AND job_id IS NULL AND NOT EXISTS (SELECT 1 FROM items WHERE job_id = $2)";
        let mut stamped = 0;
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for (path, job) in dirs {
                let done = sqlx::query(sql).bind(path).bind(job.0).execute(&mut *tx).await?;
                stamped += done.rows_affected();
            }
            tx.commit().await?;
        });
        Ok(stamped)
    }

    /// Records `(virtual_path, item_id)` rows carried over from an imported app, in one
    /// transaction. Existing paths are kept so a resumed import is idempotent.
    pub async fn import_legacy_paths(&self, paths: &[(String, ItemId)]) -> Result<(), Error> {
        if paths.is_empty() {
            return Ok(());
        }
        let sql = "INSERT INTO legacy_paths (path_hash, virtual_path, item_id) \
                   VALUES ($1, $2, $3) ON CONFLICT (path_hash) DO NOTHING";
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for (path, item) in paths {
                let hash = sha256_hex(path);
                sqlx::query(sql)
                    .bind(&hash)
                    .bind(path)
                    .bind(item.0)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        });
        self.legacy_paths_changed();
        Ok(())
    }

    /// The item mapped to an imported app's `virtual_path` (no leading slash), if any.
    pub async fn legacy_path(&self, virtual_path: &str) -> Result<Option<ItemId>, Error> {
        let sql = "SELECT item_id FROM legacy_paths WHERE path_hash = $1 AND virtual_path = $2";
        let hash = sha256_hex(virtual_path);
        let id: Option<Uuid> = on!(self, pool => {
            sqlx::query_scalar(sql)
                .bind(&hash)
                .bind(virtual_path)
                .fetch_optional(pool)
                .await?
        });
        Ok(id.map(ItemId))
    }

    /// All recorded `(virtual_path, item_id)` rows, for the library sweep, Arr adoption,
    /// maintenance protection, and post-sweep rollback.
    pub async fn legacy_path_entries(&self) -> Result<Vec<(String, ItemId)>, Error> {
        let sql = "SELECT virtual_path, item_id FROM legacy_paths";
        let rows: Vec<(String, Uuid)> = on!(self, pool => {
            sqlx::query_as(sql).fetch_all(pool).await?
        });
        Ok(rows.into_iter().map(|(p, id)| (p, ItemId(id))).collect())
    }

    /// Attach signed stream identities only to committed files. Repeating this
    /// step on resume also covers batches committed before an interruption.
    pub async fn import_decypharr_streams(
        &self,
        rows: &[(String, String, String)],
    ) -> Result<u64, Error> {
        let sql = "UPDATE legacy_paths SET strm_identity = $1, strm_verifier = $2 WHERE path_hash = $3 AND virtual_path = $4";
        let mut count = 0;
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for (path, identity, verifier) in rows {
                count += sqlx::query(sql).bind(identity).bind(verifier).bind(sha256_hex(path)).bind(path)
                    .execute(&mut *tx).await?.rows_affected();
            }
            tx.commit().await?;
        });
        Ok(count)
    }

    /// (job/file identity, verifier, destination). Never store a replayable signature.
    pub async fn decypharr_streams(&self) -> Result<Vec<(String, String, ItemId)>, Error> {
        let sql = "SELECT strm_identity, strm_verifier, item_id FROM legacy_paths WHERE strm_identity IS NOT NULL AND strm_verifier IS NOT NULL";
        let rows: Vec<(String, String, Uuid)> = on!(self, pool => {
            sqlx::query_as(sql).fetch_all(pool).await?
        });
        Ok(rows
            .into_iter()
            .map(|(id, verifier, item)| (id, verifier, ItemId(item)))
            .collect())
    }

    /// Removes every row from `legacy_paths`, called once both altmount compatibility
    /// flags have retired. Returns how many rows were deleted.
    pub async fn clear_legacy_paths(&self) -> Result<u64, Error> {
        let sql = "DELETE FROM legacy_paths";
        let deleted = on!(self, pool => sqlx::query(sql).execute(pool).await?.rows_affected());
        if deleted > 0 {
            self.legacy_paths_changed();
        }
        Ok(deleted)
    }

    /// All recorded `virtual_path` values, for resuming an interrupted import and
    /// building the `lookup`-only synthetic directory cache.
    pub async fn legacy_paths(&self) -> Result<Vec<String>, Error> {
        let sql = "SELECT virtual_path FROM legacy_paths";
        on!(self, pool => {
            Ok(sqlx::query_scalar(sql).fetch_all(pool).await?)
        })
    }

    /// Whether any `legacy_paths` row is persisted.
    pub async fn has_legacy_paths(&self) -> Result<bool, Error> {
        let sql = "SELECT EXISTS (SELECT 1 FROM legacy_paths)";
        Ok(on!(self, pool => sqlx::query_scalar(sql).fetch_one(pool).await?))
    }

    /// All persisted `legacy_paths` rows joined with their target item's path and NZB blob,
    /// used on resume to detect destination collisions and recover history NZB references.
    pub async fn legacy_path_items(&self) -> Result<Vec<LegacyPathItem>, Error> {
        let sql = "SELECT l.virtual_path, i.id, i.path, i.nzb_blob \
                   FROM legacy_paths l JOIN items i ON i.id = l.item_id";
        let rows: Vec<(String, Uuid, String, Option<Uuid>)> = on!(self, pool => {
            sqlx::query_as(sql).fetch_all(pool).await?
        });
        Ok(rows
            .into_iter()
            .map(
                |(virtual_path, item_id, item_path, nzb_blob)| LegacyPathItem {
                    virtual_path,
                    item_id: ItemId(item_id),
                    item_path,
                    nzb_blob: nzb_blob.map(BlobId),
                },
            )
            .collect())
    }

    /// Records `(external_nzo_id, job_id)` rows for imported non-UUID SAB download IDs in one
    /// transaction. Existing external IDs are kept so resumed imports stay idempotent.
    pub async fn import_legacy_job_ids(&self, ids: &[(String, JobId)]) -> Result<(), Error> {
        if ids.is_empty() {
            return Ok(());
        }
        let sql = "INSERT INTO legacy_job_ids (external_id_hash, external_id, job_id) \
                   VALUES ($1, $2, $3) ON CONFLICT (external_id_hash) DO NOTHING";
        on!(self, pool => {
            let mut tx = pool.begin().await?;
            for (external_id, job_id) in ids {
                let hash = sha256_hex(external_id);
                sqlx::query(sql)
                    .bind(&hash)
                    .bind(external_id)
                    .bind(job_id.0)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        });
        self.legacy_paths_changed();
        Ok(())
    }

    /// Resolves an imported non-UUID SAB `nzo_id` to its internal [`JobId`].
    pub async fn legacy_job_id_by_external(
        &self,
        external_id: &str,
    ) -> Result<Option<JobId>, Error> {
        let sql = "SELECT job_id FROM legacy_job_ids \
                   WHERE external_id_hash = $1 AND external_id = $2";
        let hash = sha256_hex(external_id);
        let id: Option<Uuid> = on!(self, pool => {
            sqlx::query_scalar(sql)
                .bind(&hash)
                .bind(external_id)
                .fetch_optional(pool)
                .await?
        });
        Ok(id.map(JobId))
    }

    /// Maps internal [`JobId`]s back to their imported external SAB `nzo_id`s, when present.
    pub async fn legacy_external_ids(
        &self,
        job_ids: &[JobId],
    ) -> Result<HashMap<JobId, String>, Error> {
        // Bounded `IN` lists keep a 10,000-job SAB history to a few queries and stay well
        // under SQLite's bound-parameter limit. `MIN` keeps the smallest alias per job.
        const BATCH: usize = 500;
        if job_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut out = HashMap::new();
        for chunk in job_ids.chunks(BATCH) {
            let mut sql = String::from(
                "SELECT job_id, MIN(external_id) FROM legacy_job_ids WHERE job_id IN (",
            );
            for i in 1..=chunk.len() {
                if i > 1 {
                    sql.push_str(", ");
                }
                let _ = write!(sql, "${i}");
            }
            sql.push_str(") GROUP BY job_id");
            let rows: Vec<(Uuid, String)> = on!(self, pool => {
                let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql)).persistent(false);
                for id in chunk {
                    query = query.bind(id.0);
                }
                query.fetch_all(pool).await?
            });
            out.extend(rows.into_iter().map(|(id, ext)| (JobId(id), ext)));
        }
        Ok(out)
    }

    /// Directories already claimed as `download_dir` by persisted history rows.
    pub async fn claimed_history_dirs(&self) -> Result<HashSet<ItemId>, Error> {
        let sql = "SELECT DISTINCT download_dir FROM history WHERE download_dir IS NOT NULL";
        let rows: Vec<Uuid> = on!(self, pool => sqlx::query_scalar(sql).fetch_all(pool).await?);
        Ok(rows.into_iter().map(ItemId).collect())
    }
}

#[cfg(test)]
mod tests {
    use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};

    use crate::{Db, HealthStatus, Item, LegacyPathItem};

    #[tokio::test]
    async fn legacy_paths_record_resume_and_cascade_on_item_delete() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        assert!(!db.has_legacy_paths().await.unwrap());
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let nzb_id = BlobId::new();
        let mut file = Item::child(&content, "1.mkv", ItemKind::NzbFile).unwrap();
        file.nzb_blob = Some(nzb_id);
        // Over 4 KB virtual path stays indexable via its 64-byte SHA-256 primary key.
        let long_path = format!("{}/1.mkv", "a/".repeat(2048));

        let initial_epoch = db.legacy_epoch();
        db.import_items_with_legacy_paths(
            &[(file.clone(), HealthStatus::default())],
            &[(nzb_id, b"nzb")],
            &[
                ("tv/1/1.mkv".to_owned(), file.id),
                (long_path.clone(), file.id),
            ],
        )
        .await
        .unwrap();
        let after_import = db.legacy_epoch();
        assert!(after_import > initial_epoch);
        assert!(db.has_legacy_paths().await.unwrap());
        // Resuming with the same path keeps the original row.
        db.import_legacy_paths(&[("tv/1/1.mkv".to_owned(), ItemId::new())])
            .await
            .unwrap();
        assert!(db.legacy_epoch() > after_import);
        assert_eq!(db.legacy_path("tv/1/1.mkv").await.unwrap(), Some(file.id));
        assert_eq!(db.legacy_path(&long_path).await.unwrap(), Some(file.id));
        let entries = db.legacy_path_entries().await.unwrap();
        assert!(entries.contains(&("tv/1/1.mkv".to_owned(), file.id)));
        assert!(entries.contains(&(long_path.clone(), file.id)));
        let items = db.legacy_path_items().await.unwrap();
        assert!(items.contains(&LegacyPathItem {
            virtual_path: "tv/1/1.mkv".to_owned(),
            item_id: file.id,
            item_path: "/content/1.mkv".to_owned(),
            nzb_blob: Some(nzb_id),
        }));

        // Health changes and listing notifications that do not alter `legacy_paths`
        // must not bump `legacy_epoch` (so busy installs never thrash the folder cache).
        let before_hide = db.legacy_epoch();
        db.set_health(
            file.id,
            &HealthStatus {
                state: crate::HealthState::Hidden,
                last_check: Some(1),
                ..HealthStatus::default()
            },
            crate::Recheck::None,
        )
        .await
        .unwrap();
        assert_eq!(db.legacy_epoch(), before_hide);

        let job = JobId::new();
        db.import_legacy_job_ids(&[("SABnzbd_nzo_custom-42".to_owned(), job)])
            .await
            .unwrap();
        assert_eq!(
            db.legacy_job_id_by_external("SABnzbd_nzo_custom-42")
                .await
                .unwrap(),
            Some(job)
        );
        assert_eq!(
            db.legacy_external_ids(&[job])
                .await
                .unwrap()
                .get(&job)
                .map(String::as_str),
            Some("SABnzbd_nzo_custom-42")
        );

        let before_delete = db.legacy_epoch();
        db.delete_item(file.id).await.unwrap();
        assert!(db.legacy_epoch() > before_delete);
        assert_eq!(db.legacy_path("tv/1/1.mkv").await.unwrap(), None);
        assert!(!db.has_legacy_paths().await.unwrap());

        // Clearing legacy_paths deletes rows and bumps legacy_epoch only when non-empty.
        let mut file2 = Item::child(&content, "2.mkv", ItemKind::NzbFile).unwrap();
        file2.nzb_blob = Some(nzb_id);
        db.import_items_with_legacy_paths(
            &[(file2.clone(), HealthStatus::default())],
            &[],
            &[("tv/2/2.mkv".to_owned(), file2.id)],
        )
        .await
        .unwrap();
        let before_clear = db.legacy_epoch();
        assert_eq!(db.clear_legacy_paths().await.unwrap(), 1);
        assert!(db.legacy_epoch() > before_clear);
        assert!(!db.has_legacy_paths().await.unwrap());
        let after_clear = db.legacy_epoch();
        assert_eq!(db.clear_legacy_paths().await.unwrap(), 0);
        assert_eq!(db.legacy_epoch(), after_clear);
    }
}
