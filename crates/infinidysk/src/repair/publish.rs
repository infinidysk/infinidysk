//! The commit boundary owns background admission, reader fences and finalization.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use infinidysk_core::repair::Patch;
use infinidysk_db::repair::{MAX_PATCHES, Source};
use infinidysk_db::repair_jobs::{Claim, Settlement};
use infinidysk_nntp::patch::Durable;
use infinidysk_vfs::{Vfs, WriteLease};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::Repairs;

/// Only admission conflicts yield an attempt. Storage errors must still count.
#[derive(Debug, thiserror::Error)]
#[error("waiting for a previous FUSE refresh")]
pub(super) struct RefreshBusy;

#[derive(Clone)]
pub struct Publisher {
    /// A worker's result, saved with the work it publishes.
    pub(super) settlement: Option<Settlement>,
    tasks: TaskTracker,
    pub(super) shutdown: CancellationToken,
    repairs: Arc<Repairs>,
    pub(super) vfs: Arc<Vfs>,
    #[cfg(target_os = "linux")]
    mount: Option<Arc<infinidysk_mount::Invalidator>>,
}

impl Publisher {
    pub(super) async fn cleanup(
        &self,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<u64> {
        self.repairs.cleanup(&self.vfs, cancel).await
    }
    /// Both services must use clones of the same database owner.
    pub fn new(repairs: Arc<Repairs>, vfs: Arc<Vfs>) -> Result<Self> {
        anyhow::ensure!(
            vfs.uses_database(&repairs.db),
            "repair and delivery database owners differ"
        );
        Ok(Self {
            settlement: None,
            tasks: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            repairs,
            vfs,
            #[cfg(target_os = "linux")]
            mount: None,
        })
    }

    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn with_mount(mut self, mount: Arc<infinidysk_mount::Invalidator>) -> Self {
        self.mount = Some(mount);
        self
    }

    /// Stop retrying kernel notifications and drain admitted commits.
    pub(super) async fn shutdown(&self) {
        self.shutdown.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Publish one job's repaired articles and refreshed metadata under one fence.
    /// Caller verifies complete protected sources with PAR2 before issuing receipts.
    /// `stopped` refuses publication only until COMMIT starts. After that, neither it
    /// nor cancellation of this caller cancels COMMIT, and the SQL result is returned.
    pub async fn publish(
        &self,
        source: Source,
        receipts: Vec<Durable>,
        metadata: Option<Vec<u8>>,
        stopped: &CancellationToken,
    ) -> Result<bool> {
        let updates = metadata
            .map(|data| (source.clone(), data))
            .into_iter()
            .collect();
        self.publish_files(source, receipts, updates, stopped).await
    }

    pub(super) async fn publish_files(
        &self,
        source: Source,
        receipts: Vec<Durable>,
        metadata: Vec<(Source, Vec<u8>)>,
        stopped: &CancellationToken,
    ) -> Result<bool> {
        anyhow::ensure!(
            receipts.len() <= MAX_PATCHES && (!receipts.is_empty() || !metadata.is_empty()),
            "invalid repair batch size"
        );
        let (publisher, stopped) = (self.clone(), stopped.clone());
        let (settle, settled) = oneshot::channel();
        self.tasks.spawn(async move {
            let mut settle = Some(settle);
            let result = publisher
                .complete(source, receipts, metadata, &stopped, &mut settle)
                .await;
            // The worker reports pre-commit failures. Report an error here only
            // if it happened after handoff or the worker stopped listening.
            let undelivered = match settle {
                Some(sender) => sender.send(result).err(),
                None => Some(result),
            };
            if let Some(Err(error)) = undelivered {
                tracing::warn!(reason = %error, "repair publication did not finish");
            }
        });
        settled
            .await
            .context("repair publication task stopped unexpectedly")?
    }

    #[allow(clippy::significant_drop_tightening)] // Native plans span COMMIT and are consumed by finalization.
    async fn complete(
        &self,
        source: Source,
        receipts: Vec<Durable>,
        metadata: Vec<(Source, Vec<u8>)>,
        stopped: &CancellationToken,
        // Only native invalidation can report before finalization ends.
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] settle: &mut Option<
            oneshot::Sender<Result<bool>>,
        >,
    ) -> Result<bool> {
        let mut lifecycle = tokio::select! {
            lifecycle = self.repairs.lifecycle.lock() => lifecycle,
            () = stopped.cancelled() => anyhow::bail!("repair stopped before publication"),
        };
        let refused = || anyhow::anyhow!("repair stopped before publication");
        let repairs = Arc::clone(&self.repairs);
        let (patches, receipts) = if receipts.is_empty() {
            (Vec::new(), receipts)
        } else {
            let permit = tokio::select! {
                permit = Arc::clone(&repairs.readers).acquire_owned() => permit?,
                () = stopped.cancelled() => return Err(refused()),
            };
            let stop = stopped.clone();
            // Receipts and the permit stay in the blocking task until its last read exits.
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let store = repairs.store(u64::MAX)?;
                let mut patches = Vec::with_capacity(receipts.len());
                for receipt in &receipts {
                    if stop.is_cancelled() {
                        return Ok(None);
                    }
                    // Verification must not reorder eviction as a client read would.
                    store.read_untouched(receipt.patch())?;
                    patches.push(receipt.patch().clone());
                }
                Ok::<_, infinidysk_nntp::patch::Error>(Some((patches, receipts)))
            })
            .await
            .context("repair file verification stopped")??
            .ok_or_else(refused)?
        };
        anyhow::ensure!(!stopped.is_cancelled(), "repair stopped before publication");

        let (paused, publication) = loop {
            // No COMMIT has started, so a stop may drop a SELECT waiting on a lock.
            if let Some(settlement) = &self.settlement {
                let cancelled = tokio::select! {
                    cancelled = self.repairs.db.par2_cancelled(settlement.claim) => cancelled?,
                    () = stopped.cancelled() => return Err(refused()),
                };
                if cancelled {
                    return Err(refused());
                }
            }
            // Drain old health/import observations before taking any item writers.
            let paused = tokio::select! {
                paused = self.repairs.db.pause_writes() => paused,
                () = stopped.cancelled() => return Err(refused()),
            };
            match self.vfs.begin_publication(source.nzb(), &patches) {
                Ok(publication) => break (paused, publication),
                // An earlier publication still waiting for FUSE invalidation holds the slot.
                // Wait without the write pause or the lifecycle lock; this repair has not
                // failed, and receipts keep its verified files from eviction meanwhile.
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    drop(paused);
                    drop(lifecycle);
                    tokio::select! {
                        () = stopped.cancelled() => return Err(refused()),
                        () = tokio::time::sleep(Duration::from_millis(250)) => {}
                    }
                    lifecycle = tokio::select! {
                        lifecycle = self.repairs.lifecycle.lock() => lifecycle,
                        () = stopped.cancelled() => return Err(refused()),
                    };
                }
                Err(error) if error.kind() == std::io::ErrorKind::ResourceBusy => {
                    return Err(RefreshBusy.into());
                }
                Err(error) => return Err(error.into()),
            }
        };
        let mut writers = tokio::select! {
            writers = publication.writers() => writers,
            () = stopped.cancelled() => return Err(refused()),
        };
        let commit = self.commit(receipts, &source, &patches, metadata, &mut lifecycle);
        #[cfg(target_os = "linux")]
        if let Some(mount) = &self.mount
            && let Some(mut native) = mount.capture(&mut writers)?
        {
            let blocked = tokio::select! {
                result = native.block() => result,
                () = stopped.cancelled() => {
                    native.abort();
                    return Err(refused());
                }
            };
            if let Err(error) = blocked {
                native.abort();
                return Err(error).context("repair publication could not close delivery");
            }
            // The last point that may refuse. From here on the caller observes the result.
            if stopped.is_cancelled() {
                native.abort();
                return Err(refused());
            }
            let committed = commit.await;
            // Writes resume once SQL settles; delivery stays fenced until invalidation.
            drop(paused);
            if matches!(committed, Ok(false)) {
                native.abort();
                return committed;
            }
            // A SQL error can leave the outcome uncertain. Reconcile those
            // writes too, independent of a caller cancelling after COMMIT.
            let refresh = native.finish(&publication, &self.shutdown);
            // COMMIT announced the result before this refresh was pending.
            if refresh.is_ok() && self.settlement.is_some() {
                self.repairs.db.notify(infinidysk_db::Change::Health);
            }
            // Serialize manual restarts with registration, never with kernel I/O.
            drop(lifecycle);
            if let Some(settle) = settle.take() {
                let _ = settle.send(committed);
            }
            refresh?.await?;
            return Ok(true);
        }
        // The last point that may refuse. From here on the caller observes the result.
        anyhow::ensure!(!stopped.is_cancelled(), "repair stopped before publication");
        let armed = WriteLease::arm(&mut writers);
        let committed = commit.await;
        drop(paused);
        drop(lifecycle);
        if matches!(committed, Ok(false)) {
            armed.abort();
        } else {
            armed.retire()?.acknowledge_after(async { Ok(()) }).await?;
        }
        drop(writers);
        drop(publication);
        committed
    }

    /// Receipts keep staged files from eviction until the transaction settles.
    /// References, metadata and a worker's result commit together, so none is visible alone.
    async fn commit(
        &self,
        receipts: Vec<Durable>,
        source: &Source,
        patches: &[Patch],
        metadata: Vec<(Source, Vec<u8>)>,
        published: &mut Option<Claim>,
    ) -> Result<bool> {
        let db = &self.repairs.db;
        let settlement = self.settlement;
        if !patches.is_empty() || settlement.is_some() {
            let replacements = receipts
                .iter()
                .filter_map(|receipt| receipt.replaces().map(|old| (receipt.patch().id, old)))
                .collect();
            let committed = db
                .publish_replacements(
                    receipts,
                    source,
                    patches,
                    metadata,
                    replacements,
                    settlement,
                )
                .await
                .context("could not confirm publication of repair references");
            // A lost COMMIT reply can still mean the repair is visible.
            if !patches.is_empty() && !matches!(committed, Ok(false)) {
                self.repairs.copy_wake.notify_one();
            }
            if !matches!(committed, Ok(false))
                && let Some(settlement) = settlement
            {
                *published = Some(settlement.claim);
            }
            return committed;
        }
        let [(_, data)] = metadata.as_slice() else {
            anyhow::bail!("metadata batch requires a repair claim");
        };
        db.publish_repair_metadata(source, data, None)
            .await
            .context("repaired file metadata could not be published")
    }
}
