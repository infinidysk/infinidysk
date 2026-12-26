//! Standalone SQLite backups carry verified patch bytes; the live store stays separate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use infinidysk_core::PatchId;
use infinidysk_db::Db;
use infinidysk_nntp::patch;
use infinidysk_vfs::Vfs;
use serde::Serialize;
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

use super::{READERS, Repairs, bucket};

/// Which saved rollback database prevented repair cleanup from running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RollbackDatabase {
    /// `infinidysk.sqlite` left beside PostgreSQL after an incomplete rename.
    PreviousSqlite,
    /// `infinidysk.sqlite.pre-postgres` kept by a switch to PostgreSQL.
    Cutover,
    /// `<db>.before-restore` kept by a SQLite backup restore.
    Undo,
}

impl RollbackDatabase {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::PreviousSqlite => "previous SQLite database",
            Self::Cutover => "pre-PostgreSQL database",
            Self::Undo => "database kept for undo",
        }
    }
}

/// Recorded reason repair cleanup or capacity eviction paused for rollback safety.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CleanupPause {
    pub database: RollbackDatabase,
    pub path: PathBuf,
    pub reason: String,
    /// True when the file was missing and syncing its parent folder failed.
    pub directory_sync: bool,
}

/// Rollback copies are made at boot and stay offline. Never open them through
/// `Db::connect`, which would migrate the catalog and change its journal.
async fn read_rollback(
    database: RollbackDatabase,
    path: &Path,
    ids: &mut Option<Vec<PatchId>>,
    cancel: &CancellationToken,
) -> std::result::Result<(), (anyhow::Error, Option<CleanupPause>)> {
    // Bound the combined list of 16-byte IDs. On overflow keep everything.
    const MAX_IDS: usize = 1 << 18;
    if cancel.is_cancelled() {
        return Err((anyhow::anyhow!("rollback scan cancelled"), None));
    }
    let pause = |reason: String, directory_sync: bool| {
        Some(CleanupPause {
            database,
            path: path.to_path_buf(),
            reason,
            directory_sync,
        })
    };
    // Immutable mode ignores uncheckpointed changes. Opening in WAL mode
    // instead could create or modify shared memory beside the saved copy.
    for suffix in ["-wal", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match tokio::fs::try_exists(&sidecar).await {
            Ok(true) => {
                let reason = format!("rollback database has a journal ({suffix})");
                return Err((anyhow::anyhow!("{reason}"), pause(reason, false)));
            }
            Ok(false) => {}
            Err(error) => {
                let reason = format!("could not check for {suffix} journal file: {error}");
                return Err((anyhow::Error::from(error), pause(reason, false)));
            }
        }
    }
    let meta = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A concurrent delete may have unlinked the copy without syncing its
            // directory yet. Make the absence durable before releasing any repairs.
            let sync = async {
                tokio::fs::File::open(path.with_file_name("."))
                    .await?
                    .sync_all()
                    .await
            }
            .await;
            if let Err(error) = sync {
                let reason = format!(
                    "could not sync the folder after checking that the saved database is gone: {error}"
                );
                return Err((anyhow::Error::from(error), pause(reason, true)));
            }
            return Ok(());
        }
        Err(error) => {
            let reason = format!("could not inspect the saved database: {error}");
            return Err((anyhow::Error::from(error), pause(reason, false)));
        }
    };
    if !meta.is_file() || meta.len() == 0 {
        let reason = if meta.is_file() {
            "saved database file is empty"
        } else {
            "saved database path is not a regular file"
        };
        return Err((
            anyhow::anyhow!("invalid rollback database: {reason}"),
            pause(reason.to_owned(), false),
        ));
    }
    let ids = ids.get_or_insert_default();
    let mut overflow = false;
    if let Err(error) = infinidysk_db::repair::rollback_patch_ids(path, |id| {
        if cancel.is_cancelled() {
            return false;
        }
        if ids.len() == MAX_IDS {
            overflow = true;
            return false;
        }
        ids.push(id);
        true
    })
    .await
    {
        if cancel.is_cancelled() {
            return Err((anyhow::anyhow!("rollback scan cancelled"), None));
        }
        if overflow {
            let reason = "saved database references more repair files than the rollback scan limit";
            return Err((anyhow::anyhow!("{reason}"), pause(reason.to_owned(), false)));
        }
        let reason = error.to_string();
        return Err((anyhow::Error::from(error), pause(reason, false)));
    }
    Ok(())
}

impl Repairs {
    /// Payload bytes a backup embeds: only repairs the live catalog references.
    pub async fn backup_bytes(&self) -> Result<u64> {
        let (mut after, mut bytes) = (None, 0u64);
        loop {
            let patches = self.db.repair_files(after).await?;
            let Some(last) = patches.last() else {
                return Ok(bytes);
            };
            after = Some(last.id);
            for patch in &patches {
                bytes = bytes.saturating_add(patch.source.range.len());
            }
        }
    }

    /// Writes a self-contained SQLite copy to `path`: every repair it references carries
    /// its bytes. Local and already embedded bytes are taken under the lifecycle lock.
    /// Repairs whose only usable copy is in the bucket are fetched after it, one article at
    /// a time, into the private copy. If one of them cannot be fetched and verified, the
    /// backup fails.
    pub async fn backup_into(
        self: &Arc<Self>,
        path: &Path,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let lifecycle = tokio::select! {
            lifecycle = self.lifecycle.lock() => lifecycle,
            () = cancel.cancelled() => anyhow::bail!("backup cancelled"),
        };
        let stopped = cancel.clone();
        self.db
            .backup_into(path, move || stopped.is_cancelled())
            .await?;
        let snapshot = Db::connect(&crate::app::sqlite_url(path)).await?;
        let result = async {
            self.embed_local(&snapshot, cancel).await?;
            // From here on only the private copy and the bucket are read, so publication,
            // staging and eviction may go on.
            drop(lifecycle);
            self.embed_remote(&snapshot, cancel).await
        }
        .await;
        snapshot.close().await;
        result?;
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || std::fs::File::open(path)?.sync_all()).await??;
        Ok(())
    }

    /// Embeds the local or previously embedded bytes of every repair in `snapshot`. Leaves
    /// repairs with a confirmed bucket copy for [`Self::embed_remote`] and drops the rest.
    /// If the store itself cannot open, a repair with no other copy fails the backup.
    async fn embed_local(
        self: &Arc<Self>,
        snapshot: &Db,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let bound = snapshot.repair_bucket().await?.map(|b| b.destination);
        let mut after = None;
        loop {
            let patches = snapshot.repair_files(after).await?;
            if patches.is_empty() {
                return Ok(());
            }
            for patch in patches {
                anyhow::ensure!(!cancel.is_cancelled(), "backup cancelled");
                after = Some(patch.id);
                let repairs = Arc::clone(self);
                // A backup is not a client read, so it keeps the eviction order.
                let (patch, opened, data) = tokio::task::spawn_blocking(move || {
                    // A store that cannot open is a failed read; an embedded copy may remain.
                    let store = repairs.store(u64::MAX);
                    let opened = store.is_ok();
                    let data = store
                        .and_then(|store| store.read_untouched(&patch))
                        .map(|body| body.data);
                    (patch, opened, data)
                })
                .await?;
                let error = match data {
                    Ok(data) => {
                        snapshot.set_repair_payload(&patch, Some(&data)).await?;
                        continue;
                    }
                    Err(error) => error,
                };
                // Startup keeps an embedded payload it could not move into the live store,
                // so the copied catalog may still hold it. Keep it only if its bytes match.
                if let Some(data) = snapshot.repair_payload(patch.id).await? {
                    match snapshot.set_repair_payload(&patch, Some(&data)).await {
                        Ok(()) => continue,
                        Err(infinidysk_db::Error::Corrupt(_)) => {
                            // The remote pass visits only rows without a payload.
                            snapshot.set_repair_payload(&patch, None).await?;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                // A released local copy, or a verified one at the bound destination: the
                // bucket has the bytes. Never drop such a reference from the backup.
                let remote = snapshot.patch_copy(patch.id).await?.is_some_and(|copy| {
                    !copy.on_disk || (copy.verified_at.is_some() && Some(copy.destination) == bound)
                });
                if remote {
                    continue;
                }
                // Nothing shows that this repair is damaged. Publishing without it could
                // prune the last backup that has it.
                if !opened {
                    anyhow::bail!(
                        "the repair folder {} cannot be opened: {:#}. Check its owner and \
                         permissions, then back up again",
                        self.path.display(),
                        anyhow::Error::from(error)
                    );
                }
                // A restore has no live store, so the backup drops the reference
                // as eviction would, and its files are checked again after restore.
                tracing::warn!(
                    patch = %patch.id,
                    reason = %error,
                    "a stored repair cannot be read and is left out of the backup"
                );
                snapshot.evict_patch(patch.id).await?;
            }
        }
    }

    /// Fetches every repair [`Self::embed_local`] left without bytes from the bucket, one
    /// article at a time in the shared background slot, and embeds it. Reads only the
    /// references in `snapshot`; holds no lock, permit or transaction across the request.
    async fn embed_remote(&self, snapshot: &Db, cancel: &CancellationToken) -> Result<()> {
        const PAGE: usize = 64;
        let failed = |reason: &dyn std::fmt::Display| {
            anyhow::anyhow!(
                "a repair kept in the bucket could not be added to the backup: {reason}"
            )
        };
        let mut after = None;
        loop {
            let page = snapshot.unembedded_patches(after, PAGE).await?;
            let Some(last) = page.last() else {
                return Ok(());
            };
            after = Some(last.patch.id);
            for work in &page {
                anyhow::ensure!(!cancel.is_cancelled(), "backup cancelled");
                let Some(copy) = &work.copy else {
                    return Err(failed(&"it has no bucket copy"));
                };
                let session = self
                    .bucket_session()
                    .ok_or_else(|| failed(&"the repair bucket is not connected"))?;
                let article = {
                    let _slot = tokio::select! {
                        biased;
                        () = cancel.cancelled() => anyhow::bail!("backup cancelled"),
                        () = session.cancel.cancelled() => return Err(failed(&bucket::fetch::Error::Cancelled)),
                        slot = session.background.acquire() => slot.map_err(|_| failed(&bucket::fetch::Error::Cancelled))?,
                    };
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => anyhow::bail!("backup cancelled"),
                        article = bucket::fetch::patch(&session, bucket::Lane::Background, &work.patch, copy, None) => article,
                    }
                };
                let article = article.map_err(|error| failed(&error))?;
                snapshot
                    .set_repair_payload(&work.patch, Some(&article))
                    .await?;
            }
        }
    }

    async fn scan_rollback(
        &self,
        database: RollbackDatabase,
        path: &Path,
        ids: &mut Option<Vec<PatchId>>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        match read_rollback(database, path, ids, cancel).await {
            Ok(()) => Ok(()),
            Err((error, pause)) => {
                if let Some(pause) = pause {
                    self.set_cleanup_pause(Some(pause));
                }
                Err(error.context(format!("cannot read the {}", database.label())))
            }
        }
    }

    /// Keep the union across cutover and restore. An undo copy can still
    /// exist after switching to PostgreSQL. A failed rename can also leave
    /// the original SQLite file beside the cutover copy.
    /// `None` means no saved database. Even an empty catalog blocks idle bucket eviction.
    pub(super) async fn rollback_patches(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<PatchId>>> {
        let mut ids = None;
        let live = if let Some(stats) = self.db.sqlite_stats().await? {
            stats.path
        } else {
            let path = self.path.with_file_name(crate::database::DEFAULT_SQLITE);
            self.scan_rollback(RollbackDatabase::PreviousSqlite, &path, &mut ids, cancel)
                .await?;
            path
        };
        let undo = crate::backup::boot::Paths { live }.undo();
        let cutover = self.path.with_file_name(crate::database::PRE_POSTGRES);
        self.scan_rollback(RollbackDatabase::Cutover, &cutover, &mut ids, cancel)
            .await?;
        self.scan_rollback(RollbackDatabase::Undo, &undo, &mut ids, cancel)
            .await?;
        if let Some(ids) = &mut ids {
            ids.sort_unstable();
        }
        self.set_cleanup_pause(None);
        Ok(ids)
    }

    /// Called before delivery starts. Keep embedded bytes until the store is durable.
    pub async fn restore_embedded(self: &Arc<Self>) -> Result<()> {
        let mut after = None;
        let mut missing_local = 0_u64;
        let mut failed_restores = 0_u64;
        // A single unavailable store can affect every file in a large backup.
        let mut rechecks = 0_u64;
        let mut first_failure = None;
        loop {
            let patches = self.db.startup_repairs(after).await?;
            if patches.is_empty() {
                break;
            }
            for entry in patches {
                let id = entry.id;
                after = Some(id);
                let patch = match entry.patch {
                    Ok(patch) => patch,
                    Err(error) => {
                        first_failure.get_or_insert_with(|| error.to_string());
                        rechecks += 1;
                        self.db.recheck_missing_repair(id).await?;
                        continue;
                    }
                };
                let data = if entry.embedded {
                    self.db.repair_payload(id).await?
                } else {
                    None
                };
                let repairs = Arc::clone(self);
                let result = tokio::task::spawn_blocking(move || -> Result<_> {
                    let store = repairs.store(u64::MAX)?;
                    if let Some(data) = data {
                        store.restore(&patch, &data, || false)?;
                    }
                    store.read_untouched(&patch)?;
                    Ok(patch)
                })
                .await?;
                match result {
                    Ok(patch) => {
                        // An interrupted unlink can leave both copies. Restore local
                        // presence before releasing a backup's last embedded bytes.
                        if entry.on_disk == Some(false) {
                            self.db.mark_patch_local(id).await?;
                        }
                        if entry.embedded {
                            self.db.set_repair_payload(&patch, None).await?;
                        }
                    }
                    Err(error) if entry.on_disk.is_some() => {
                        // Bucket-only rows normally have no file. No startup S3 scan,
                        // provider recheck or reset of a healthy file on that account.
                        if entry.on_disk == Some(true) || entry.embedded {
                            first_failure.get_or_insert_with(|| error.to_string());
                        }
                        if entry.on_disk == Some(true) {
                            self.db.record_missing_local_patch(id).await?;
                            missing_local += 1;
                        }
                        failed_restores += u64::from(entry.embedded);
                    }
                    Err(error) => {
                        first_failure.get_or_insert_with(|| error.to_string());
                        failed_restores += u64::from(entry.embedded);
                        missing_local += u64::from(!entry.embedded);
                        rechecks += 1;
                        self.db.recheck_missing_repair(id).await?;
                    }
                }
            }
        }
        if let Some(reason) = first_failure {
            tracing::warn!(
                missing_local,
                failed_restores,
                rechecks,
                reason,
                "some saved repairs could not be loaded. Embedded data will be retried on the next start"
            );
        }
        Ok(())
    }

    /// Staging and cleanup hold the lifecycle lock through unlink. Recheck the live
    /// catalog and drain readers that could still hold a now-unreferenced descriptor.
    pub(super) async fn guard_unused_patch(
        &self,
        id: PatchId,
        cancel: &CancellationToken,
    ) -> Result<Option<OwnedSemaphorePermit>, patch::Error> {
        let owner = self
            .db
            .patch_nzb(id)
            .await
            .map_err(|_| patch::Error::Integrity("repair references cannot be read"))?;
        if owner.is_some() {
            return Ok(None);
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(patch::Error::Cancelled),
            readers = Arc::clone(&self.readers)
                .acquire_many_owned(u32::try_from(READERS).expect("32 readers fit u32")) =>
                readers.map(Some).map_err(|_| patch::Error::Recovery),
        }
    }

    pub async fn cleanup(self: &Arc<Self>, vfs: &Vfs, cancel: &CancellationToken) -> Result<u64> {
        let lifecycle = tokio::select! {
            lifecycle = Arc::clone(&self.lifecycle).lock_owned() => lifecycle,
            () = cancel.cancelled() => anyhow::bail!("cleanup cancelled"),
        };
        if !self.path.try_exists()? {
            self.set_cleanup_pause(None);
            return Ok(0);
        }
        let retained = match self.rollback_patches(cancel).await {
            Ok(ids) => ids.unwrap_or_default(),
            Err(error) if cancel.is_cancelled() => return Err(error),
            Err(error) => {
                if self.cleanup_pause().is_none() {
                    tracing::warn!(reason = %error, "repair cleanup paused to protect rollback files");
                }
                return Ok(0);
            }
        };
        let paused = tokio::select! {
            paused = self.db.pause_writes() => paused,
            () = cancel.cancelled() => anyhow::bail!("cleanup cancelled"),
        };
        let (nzbs, articles) = vfs.repair_pins();
        // Reconcile uncertain commits before taking the authoritative keep snapshot.
        self.db.drain_repair_writes().await?;
        let mut after = None;
        loop {
            let patches = self.db.repair_files(after).await?;
            if patches.is_empty() {
                break;
            }
            for patch in patches {
                anyhow::ensure!(!cancel.is_cancelled(), "cleanup cancelled");
                after = Some(patch.id);
                // File/reader identities can outlive SQL owners and cache eviction.
                let source = self.db.patch_nzb(patch.id).await?;
                let pinned = source.is_some_and(|source| nzbs.contains(&source))
                    || patch
                        .source
                        .message_id
                        .as_ref()
                        .is_some_and(|id| articles.contains(id));
                if !pinned {
                    self.db.remove_unused_patch(patch.id).await?;
                }
            }
        }
        let repairs = Arc::clone(self);
        let stopped = cancel.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _guards = (lifecycle, paused);
            repairs.store(u64::MAX)?.prune(
                |id| {
                    if retained.binary_search(&id).is_ok() {
                        return Ok(None);
                    }
                    runtime.block_on(repairs.guard_unused_patch(id, &stopped))
                },
                || stopped.is_cancelled(),
            )
        })
        .await
        .context("repair cleanup stopped")?
        .map_err(Into::into)
    }
}
