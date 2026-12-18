//! Idle trim: free local repair space by removing local copies that the bucket verifiably
//! holds (`infinidysk-lab:plans/issue-2236.md` §4, health policy §7.3).
//!
//! [`trim`] is one bounded pass. The caller runs [`Repairs::cleanup`] first, so unused
//! files go before live copies, and calls again while [`Stop::Budget`] says more room
//! is needed. Staging never calls it.
//!
//! A pass removes nothing while the binding is not active and current, while any saved
//! rollback database exists or cannot be scanned, or once the bucket stops answering
//! clearly. It holds no lifecycle lock, writer pause, SQL transaction or reader permit
//! across bucket I/O. For each candidate, least recently read first:
//!
//! 1. Check the committed descriptor, bounds and exact key, then GET the whole object on
//!    the background lane in the shared background slot and verify it.
//! 2. Under the lifecycle lock and a writer pause, after reconciling uncertain
//!    publications, recheck the binding, rollback databases, the candidate row and VFS
//!    pins, and skip unpublished receipts.
//! 3. Drain local readers, commit [`Db::release_patch_copy`] durably, then unlink and
//!    sync the directory. The repair row, health, owner, attempts and defects stay.
//!
//! [`Db::release_patch_copy`]: infinidysk_db::Db::release_patch_copy

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use infinidysk_core::{BlobId, PatchId};
use infinidysk_db::now_ms;
use infinidysk_db::repair_bucket::{Binding, CopyWork, Mode};
use infinidysk_nntp::{MAX_DECODED_LEN, patch};
use infinidysk_vfs::Vfs;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::{Bucket, Key, Lane, Marker, Problem, format};
use crate::repair::{READERS, Repairs, worker};

#[cfg(test)]
mod tests;

/// Free space kept for one maximum repair batch: the worker's memory ceiling plus a
/// descriptor header for each article it may stage.
pub(crate) const RESERVE_BYTES: u64 = worker::MEMORY_BYTES as u64
    + infinidysk_db::repair::MAX_PATCHES as u64 * infinidysk_core::repair::MAX_HEADER_BYTES as u64;
/// Least recently read files one pass looks at.
const SCAN: usize = 4096;
/// Objects one pass reads from the bucket.
const READS: usize = 64;

/// The store size a pass keeps free space in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Room {
    pub capacity: u64,
    pub reserve: u64,
}

impl Room {
    pub(crate) const STORE: Self = Self {
        capacity: worker::STORE_BYTES,
        reserve: RESERVE_BYTES,
    };

    /// Bytes to free before `reserve` fits beside `used`.
    const fn short(self, used: u64) -> u64 {
        used.saturating_add(self.reserve)
            .saturating_sub(self.capacity)
    }
}

/// Why a pass ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// The store has room for one batch.
    Room,
    /// The pass read its share of objects first. Call again.
    Budget,
    /// No other least recently read file has a verified copy that may go now.
    Candidates,
    /// The binding is not active, or it changed.
    Inactive,
    /// A saved rollback database exists or could not be scanned.
    Rollback,
    /// The bucket gave no clear answer, so nothing more is removed.
    Outage(Problem),
    Cancelled,
}

/// What one pass did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Trimmed {
    /// Local files removed and their bytes.
    pub files: u64,
    pub bytes: u64,
    /// Verified copies whose object read as missing or held other bytes. Their local
    /// files stay. Confirming a loss is the caller's call.
    pub unconfirmed: Vec<PatchId>,
    pub stop: Stop,
}

/// A candidate whose object matched its descriptor at `verified_at`.
struct Confirmed {
    work: CopyWork,
    verified_at: i64,
}

type Pins = (BTreeSet<BlobId>, BTreeSet<String>);

fn pinned(work: &CopyWork, (nzbs, articles): &Pins) -> bool {
    nzbs.contains(&work.nzb)
        || work
            .patch
            .source
            .message_id
            .as_ref()
            .is_some_and(|id| articles.contains(id))
}

/// The exact key and size a verified copy must have, from its committed descriptor.
fn expected(work: &CopyWork, binding: &Binding) -> Option<(Key, u64)> {
    let copy = work.copy.as_ref()?;
    if copy.destination != binding.destination
        || !copy.on_disk
        || copy.verified_at.is_none()
        || work.patch.source.range.len() > MAX_DECODED_LEN as u64
    {
        return None;
    }
    let header = format::Header::patch(&work.patch).ok()?;
    if header.object_len() != copy.object.encoded_bytes
        || header.key(&copy.object.sha256) != copy.object.key
    {
        return None;
    }
    Some((
        Key::new(copy.object.key.clone())?,
        copy.object.encoded_bytes,
    ))
}

/// The same committed repair and the same object at the same destination.
fn unchanged(planned: &CopyWork, current: &CopyWork) -> bool {
    let same_copy = match (&planned.copy, &current.copy) {
        (Some(a), Some(b)) => a.destination == b.destination && a.object == b.object && b.on_disk,
        _ => false,
    };
    same_copy
        && planned.patch == current.patch
        && planned.nzb == current.nzb
        && planned.generation == current.generation
}

/// One bounded pass at the store's normal size. See the module docs.
pub(crate) async fn trim(
    repairs: &Arc<Repairs>,
    vfs: &Vfs,
    binding: &Binding,
    bucket: &Bucket,
    slot: &Arc<Semaphore>,
    cancel: &CancellationToken,
) -> Result<Trimmed> {
    trim_within(repairs, vfs, binding, bucket, slot, cancel, Room::STORE).await
}

/// [`trim`] against another store size.
pub(crate) async fn trim_within(
    repairs: &Arc<Repairs>,
    vfs: &Vfs,
    binding: &Binding,
    bucket: &Bucket,
    slot: &Arc<Semaphore>,
    cancel: &CancellationToken,
    room: Room,
) -> Result<Trimmed> {
    let mut trimmed = Trimmed {
        files: 0,
        bytes: 0,
        unconfirmed: Vec::new(),
        stop: Stop::Room,
    };
    let pass = Pass {
        repairs,
        binding,
        cancel,
    };
    let short = match pass.ready(room).await? {
        Ok(short) => short,
        Err(stop) => {
            trimmed.stop = stop;
            return Ok(trimmed);
        }
    };
    if let Err(stop) = pass.marker(bucket, slot).await? {
        trimmed.stop = stop;
        return Ok(trimmed);
    }
    let (confirmed, stop) = pass.confirm(vfs, bucket, slot, short, &mut trimmed).await?;
    trimmed.stop = stop;
    if confirmed.is_empty() || matches!(stop, Stop::Outage(_) | Stop::Cancelled) {
        return Ok(trimmed);
    }
    trimmed.stop = match pass.release(vfs, room, confirmed, &mut trimmed).await? {
        Some(stop) => stop,
        // Pins or changed rows kept some planned files. A later pass tries again.
        None if stop == Stop::Room => Stop::Candidates,
        None => stop,
    };
    Ok(trimmed)
}

struct Pass<'a> {
    repairs: &'a Arc<Repairs>,
    binding: &'a Binding,
    cancel: &'a CancellationToken,
}

impl Pass<'_> {
    /// The bytes to free, or why the pass may not run.
    async fn ready(&self, room: Room) -> Result<Result<u64, Stop>> {
        if self.cancel.is_cancelled() {
            return Ok(Err(Stop::Cancelled));
        }
        if self.binding.mode != Mode::Active || !self.current().await? {
            return Ok(Err(Stop::Inactive));
        }
        if !self.repairs.path.try_exists()? {
            return Ok(Err(Stop::Room));
        }
        let repairs = Arc::clone(self.repairs);
        let used =
            tokio::task::spawn_blocking(move || repairs.store(u64::MAX)?.used_bytes()).await??;
        let short = room.short(used);
        if short == 0 {
            return Ok(Err(Stop::Room));
        }
        Ok(self.rollback_free().await?.map(|()| short))
    }

    async fn current(&self) -> Result<bool> {
        Ok(self.repairs.db.repair_bucket().await?.as_ref() == Some(self.binding))
    }

    /// No saved rollback database, even an empty one, and a complete scan.
    async fn rollback_free(&self) -> Result<Result<(), Stop>> {
        match self.repairs.rollback_patches(self.cancel).await {
            Ok(None) => Ok(Ok(())),
            Ok(Some(_)) => Ok(Err(Stop::Rollback)),
            Err(_) if self.cancel.is_cancelled() => Ok(Err(Stop::Cancelled)),
            Err(error) => {
                tracing::debug!(reason = %format!("{error:#}"), "repair trim waits for rollback files");
                Ok(Err(Stop::Rollback))
            }
        }
    }

    /// The bucket still answers for this destination.
    async fn marker(&self, bucket: &Bucket, slot: &Arc<Semaphore>) -> Result<Result<(), Stop>> {
        let Some(key) = Key::new(self.binding.marker_key.clone()) else {
            return Ok(Err(Stop::Outage(Problem::Settings)));
        };
        let marker = Marker {
            key,
            sha256: self.binding.marker_sha256,
        };
        let Some(_slot) = self.slot(slot).await? else {
            return Ok(Err(Stop::Cancelled));
        };
        Ok(bucket
            .check_marker(Lane::Background, &marker)
            .await
            .map_err(Stop::Outage))
    }

    async fn slot(
        &self,
        slot: &Arc<Semaphore>,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>> {
        tokio::select! {
            permit = Arc::clone(slot).acquire_owned() => {
                Ok(Some(permit.context("background transfers stopped")?))
            }
            () = self.cancel.cancelled() => Ok(None),
        }
    }

    /// Reads the least recently read verified copies until their files cover `short`.
    async fn confirm(
        &self,
        vfs: &Vfs,
        bucket: &Bucket,
        slot: &Arc<Semaphore>,
        short: u64,
        trimmed: &mut Trimmed,
    ) -> Result<(Vec<Confirmed>, Stop)> {
        let repairs = Arc::clone(self.repairs);
        let oldest =
            tokio::task::spawn_blocking(move || repairs.store(u64::MAX)?.least_recent(SCAN))
                .await??;
        // Rechecked under the lifecycle lock; this only saves reads of pinned repairs.
        let pins = vfs.repair_pins();
        let (mut confirmed, mut covered, mut reads) = (Vec::new(), 0u64, 0usize);
        for (id, size) in oldest {
            if covered >= short {
                return Ok((confirmed, Stop::Room));
            }
            if reads == READS {
                return Ok((confirmed, Stop::Budget));
            }
            if self.cancel.is_cancelled() {
                return Ok((confirmed, Stop::Cancelled));
            }
            let Some(work) = self
                .repairs
                .db
                .verified_patch_copy(self.binding, id)
                .await?
            else {
                continue;
            };
            if pinned(&work, &pins) {
                continue;
            }
            let Some((key, length)) = expected(&work, self.binding) else {
                tracing::warn!(patch = %id, "a repair's bucket reference does not match its descriptor; its local file stays");
                continue;
            };
            reads += 1;
            let Some(permit) = self.slot(slot).await? else {
                return Ok((confirmed, Stop::Cancelled));
            };
            let read = bucket.get(Lane::Background, &key, length, None).await;
            drop(permit);
            let object = match read {
                Ok(Some(object)) => object,
                // A copy too large for its key holds other bytes.
                Ok(None) | Err(Problem::TooLarge) => {
                    trimmed.unconfirmed.push(id);
                    continue;
                }
                // Never remove a local copy while the bucket is unclear.
                Err(problem) => return Ok((Vec::new(), Stop::Outage(problem))),
            };
            let digest = work.copy.as_ref().map(|copy| copy.object.sha256);
            if digest
                .is_none_or(|digest| format::verify_patch(&object, &work.patch, &digest).is_err())
            {
                trimmed.unconfirmed.push(id);
                continue;
            }
            drop(object);
            covered = covered.saturating_add(size);
            confirmed.push(Confirmed {
                work,
                verified_at: now_ms(),
            });
        }
        let stop = if covered >= short {
            Stop::Room
        } else {
            Stop::Candidates
        };
        Ok((confirmed, stop))
    }

    /// Releases confirmed copies under the lifecycle lock and a writer pause. `None`
    /// when every one was handled and the store is still short.
    async fn release(
        &self,
        vfs: &Vfs,
        room: Room,
        confirmed: Vec<Confirmed>,
        trimmed: &mut Trimmed,
    ) -> Result<Option<Stop>> {
        let repairs = self.repairs;
        let lifecycle = tokio::select! {
            lifecycle = Arc::clone(&repairs.lifecycle).lock_owned() => lifecycle,
            () = self.cancel.cancelled() => return Ok(Some(Stop::Cancelled)),
        };
        if !self.current().await? {
            return Ok(Some(Stop::Inactive));
        }
        if let Err(stop) = self.rollback_free().await? {
            return Ok(Some(stop));
        }
        let paused = tokio::select! {
            paused = repairs.db.pause_writes() => paused,
            () = self.cancel.cancelled() => return Ok(Some(Stop::Cancelled)),
        };
        // Resolve uncertain publications before the rows are read again.
        if self
            .cancel
            .run_until_cancelled(repairs.db.drain_repair_writes())
            .await
            .transpose()?
            .is_none()
        {
            return Ok(Some(Stop::Cancelled));
        }
        let pins = vfs.repair_pins();
        let repairs = Arc::clone(repairs);
        let binding = self.binding.clone();
        let cancel = self.cancel.clone();
        let runtime = tokio::runtime::Handle::current();
        let (files, bytes, stop) = tokio::task::spawn_blocking(move || -> Result<_> {
            let _guards = (lifecycle, paused);
            let store = repairs.store(u64::MAX)?;
            let (mut files, mut bytes) = (0u64, 0u64);
            for Confirmed { work, verified_at } in confirmed {
                if cancel.is_cancelled() {
                    return Ok((files, bytes, Some(Stop::Cancelled)));
                }
                if room.short(store.used_bytes()?) == 0 {
                    return Ok((files, bytes, Some(Stop::Room)));
                }
                let id = work.patch.id;
                let current = runtime.block_on(repairs.db.verified_patch_copy(&binding, id))?;
                if !current.is_some_and(|current| unchanged(&work, &current)) || pinned(&work, &pins) {
                    continue;
                }
                let Some(object) = work.copy.as_ref().map(|copy| copy.object.clone()) else {
                    continue;
                };
                let freed = store.release(id, || {
                    runtime.block_on(async {
                        let readers = tokio::select! {
                            readers = Arc::clone(&repairs.readers)
                                .acquire_many_owned(u32::try_from(READERS).expect("32 readers fit u32")) => {
                                readers.map_err(|_| patch::Error::Recovery)?
                            }
                            () = cancel.cancelled() => return Err(patch::Error::Cancelled),
                        };
                        if cancel.is_cancelled() {
                            return Err(patch::Error::Cancelled);
                        }
                        // Durable when true. An error may have committed: keep the file,
                        // an extra local copy is still valid.
                        let released = repairs
                            .db
                            .release_patch_copy(&binding, &work, &object, verified_at)
                            .await
                            .map_err(|_| patch::Error::Integrity("repair copy state cannot be updated"))?;
                        Ok(released.then_some(readers))
                    })
                });
                match freed {
                    Ok(Some(size)) => {
                        files += 1;
                        bytes = bytes.saturating_add(size);
                    }
                    Ok(None) => {}
                    Err(patch::Error::Cancelled) => return Ok((files, bytes, Some(Stop::Cancelled))),
                    Err(error) => {
                        tracing::warn!(patch = %id, files, reason = %error, "repair trim stopped");
                        return Err(anyhow::Error::from(error).context("repair trim stopped"));
                    }
                }
            }
            let stop = (room.short(store.used_bytes()?) == 0).then_some(Stop::Room);
            Ok((files, bytes, stop))
        })
        .await??;
        trimmed.files += files;
        trimmed.bytes = trimmed.bytes.saturating_add(bytes);
        if files > 0 {
            tracing::info!(files, bytes, "removed local repair copies the bucket holds");
        }
        Ok(stop)
    }
}
