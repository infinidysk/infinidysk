//! The repair worker and maintenance share discovery and the same private inventory.
//! Uploads from repair are optional. They never start a provider request.

use super::{
    Session,
    archive::{Archive, Seeding, Stop},
};
use infinidysk_db::repair_bucket::SavedSet;
use infinidysk_db::{Db, repair::Source, repair_bucket::MAX_RECOVERY_PACKETS};
use infinidysk_nntp::Client;
use infinidysk_par2::Id;
use infinidysk_queue::{
    nzb,
    repair::{self, Capture, Captured, Limits, Seeded},
};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

impl Session {
    fn archive(&self) -> Archive {
        Archive {
            bucket: self.client.clone(),
            binding: self.binding.clone(),
            mode: self.write_mode.filter(|_| self.save_recovery),
            slot: Arc::clone(&self.background),
            cancel: self.cancel.clone(),
            retry_indexes: Arc::default(),
        }
    }
}

/// At most one batch (including the batch being built) in the server. Fits the
/// normal sixteen 2.5 MB packets plus the index. Oversized copies are optional.
const BATCH_BYTES: usize = 48_000_000;

#[derive(Default)]
pub(crate) struct Kept {
    pub(super) archive: Option<Archive>,
    sets: Vec<SavedSet>,
}

impl Kept {
    pub(super) fn saved(&self, set: Id) -> Option<&SavedSet> {
        self.sets.iter().find(|s| s.set == set)
    }

    pub(crate) fn recovery(
        &self,
        db: &Db,
        source: &Source,
        set: Id,
    ) -> Option<repair::ArchivedRecovery> {
        self.archive
            .as_ref()?
            .recovery(db, source, self.saved(set)?)
    }

    pub(crate) fn known(&self, set: Id) -> Vec<u32> {
        self.saved(set)
            .into_iter()
            .flat_map(|s| &s.recovery)
            .map(|p| p.exponent % 65_535)
            .collect()
    }

    pub(crate) fn batch(&self, slot: &Arc<Semaphore>, inventory: &[Id]) -> Option<Batch> {
        let archive = self.archive.as_ref()?;
        if archive.mode.is_none() || archive.cancel.is_cancelled() {
            return None;
        }
        Some(Batch {
            _permit: Arc::clone(slot).try_acquire_owned().ok()?,
            archive: archive.clone(),
            inventory: inventory.to_vec(),
            remaining: BATCH_BYTES,
            copies: Vec::new(),
        })
    }
}

/// Runs inside the blocking discovery task. Drop the stored index buffers before
/// verification. Keep the small references for fetching just the rows we need.
#[allow(clippy::too_many_arguments)] // Discovery arguments plus the captured storage binding.
pub(crate) async fn discover(
    db: &Db,
    client: &Client,
    session: Option<&Session>,
    source: &Source,
    nzb: &nzb::Nzb,
    mut limits: Limits,
    context: repair::Context,
    cancel: &CancellationToken,
) -> Result<(Seeded, Kept), repair::Error> {
    let Some(session) = session else {
        // Preserve the original reader and its memory allowance without a bucket.
        let (reader, parity, limits, network_bytes) =
            repair::discover_with_parity(client, nzb, limits, context, cancel).await?;
        return Ok((
            Seeded {
                reader,
                parity,
                limits,
                network_bytes,
                rejected: Vec::new(),
                provider_skipped: false,
            },
            Kept::default(),
        ));
    };
    let mut archive = session.archive();
    let Seeding {
        seed,
        held_bytes: held,
        sets,
        unavailable,
        missing,
        mut rejected,
    } = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(repair::Error::Cancelled),
        result = archive.seed(db, source, limits.memory_bytes / 4) =>
            result.map_err(|_|repair::Error::Archive("saved PAR2 catalog unavailable"))?,
    };
    limits.memory_bytes = limits.memory_bytes.saturating_sub(held);
    let mut found = repair::discover_seeded(client, nzb, limits, context, &seed, cancel)
        .await
        .map_err(|error| {
            if unavailable && matches!(error, repair::Error::Unavailable(_)) {
                repair::Error::Archive("saved PAR2 indexes unavailable")
            } else {
                error
            }
        })?;
    drop(seed);
    rejected.extend(missing);
    rejected.extend_from_slice(&found.rejected);
    archive.retry_indexes = rejected.into();
    found.limits.memory_bytes = found.limits.memory_bytes.saturating_add(held);
    Ok((
        found,
        Kept {
            archive: Some(archive),
            sets,
        },
    ))
}

pub(crate) struct Batch {
    _permit: OwnedSemaphorePermit,
    archive: Archive,
    inventory: Vec<Id>,
    remaining: usize,
    copies: Vec<Captured>,
}

impl Batch {
    pub(crate) fn capture(&self, set: Id, known: Vec<u32>) -> Option<Capture> {
        if self.remaining == 0
            || self.archive.cancel.is_cancelled()
            || (known.len() >= MAX_RECOVERY_PACKETS && !self.archive.retry_indexes.contains(&set))
        {
            return None;
        }
        Some(Capture {
            max_packets: MAX_RECOVERY_PACKETS.saturating_sub(known.len()),
            byte_limit: self.remaining,
            known,
        })
    }

    /// Return only memory already charged for the optional copies by execution.
    pub(crate) fn push(&mut self, captured: Captured) -> usize {
        let bytes = captured.critical.as_ref().map_or(0, |c| c.as_bytes().len())
            + captured.recovery.iter().map(Vec::capacity).sum::<usize>();
        if bytes <= self.remaining && captured.critical.is_some() {
            self.remaining -= bytes;
            self.copies.push(captured);
        }
        bytes
    }

    pub(crate) fn offer(batch: Option<Self>, db: &Db, source: &Source, cancel: &CancellationToken) {
        let Some(batch) = batch else {
            return;
        };
        if batch.copies.is_empty() || cancel.is_cancelled() || batch.archive.cancel.is_cancelled() {
            return;
        }
        let (db, source) = (db.clone(), source.clone());
        tokio::spawn(async move {
            let cancel = batch.archive.cancel.clone();
            tokio::select! {
                biased;
                () = cancel.cancelled() => {}
                result = batch.upload(&db, &source) => if let Err(reason) = result && !matches!(reason, Stop::Cancelled | Stop::Stale) {
                    tracing::warn!(reason = %reason, "could not save optional PAR2 recovery data");
                }
            }
        });
    }

    async fn upload(self, db: &Db, source: &Source) -> Result<(), Stop> {
        if !db
            .record_set_inventory(&self.archive.binding, source, &self.inventory)
            .await
            .map_err(|_| Stop::Catalog)?
        {
            return Ok(());
        }
        for copy in self.copies {
            let Some(index) = copy.critical.as_ref() else {
                continue;
            };
            let saved = self
                .archive
                .offer(db, source, index.set(), index.slice_size(), copy)
                .await;
            if let Some(reason) = saved.stopped {
                return Err(reason);
            }
        }
        Ok(())
    }
}
