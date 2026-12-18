//! Private PAR2 set indexes and recovery packets in the bound bucket
//! (`infinidysk-lab:plans/issue-2236.md` §3 and §6).
//!
//! [`Archive`] is what a repair or a maintenance run passes around: the client, the
//! binding the work started under, the tested write mode, the one shared background slot
//! and the cancel token of the binding's revision. It starts no task and queues nothing.
//!
//! - [`Archive::seed`] reads a source's recorded set inventory and this destination's
//!   verified indexes for [`discover_seeded`](infinidysk_queue::repair::discover_seeded).
//!   The inventory comes only from full discovery passes, never from saved indexes, so a
//!   partial archive still needs provider discovery.
//! - [`Archive::recovery`] hands a set's saved packets to the repair as lazy, exact reads.
//! - [`Archive::offer`] stores a set's index and up to 16 recovery packets and records each
//!   one only while the binding and the source generation hold.
//!
//! Every read is one exact key with its recorded digest and size, and its bound is checked
//! before any request or allocation. Nothing here lists, deletes or reads Usenet.

use std::collections::BTreeSet;
use std::sync::Arc;

use bytes::{Buf as _, Bytes};
use infinidysk_db::repair::Source;
use infinidysk_db::repair_bucket::{
    Binding, MAX_RECOVERY_PACKETS, Mode, Object, RecoverySaved, SavedSet,
};
use infinidysk_db::{Db, now_ms};
use infinidysk_par2::{Id, Recovery};
use infinidysk_queue::repair::{ArchivedRecovery, Captured, Fetched, RecoveryFetch, Seed};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::format::{Envelope, Header, Kind, verify_index, verify_recovery};
use super::{Bucket, Key, Lane, OBJECT_MAX, Problem, WriteMode};

/// PAR2 packet header and exponent before a recovery packet's payload.
const RECOVERY_PACKET_HEADER: u64 = 68;

/// Bucket access for kept PAR2 data under one binding revision. Cheap to clone.
#[derive(Clone, Debug)]
pub(crate) struct Archive {
    pub bucket: Bucket,
    /// The binding the work started under. Only its destination's references are read.
    pub binding: Binding,
    /// The connection test's write mode; `None` reads only.
    pub mode: Option<WriteMode>,
    /// The background transfer slot shared with the copy loop: one object at a time.
    pub slot: Arc<Semaphore>,
    /// Cancelled when the binding's revision ends or the server stops.
    pub cancel: CancellationToken,
    /// Lost or rejected during this source's discovery. A provider can supply the
    /// original canonical bytes again. A conflicting object must stay untouched.
    pub retry_indexes: Arc<[Id]>,
}

/// What [`Archive::seed`] read.
#[derive(Clone, Default)]
pub(crate) struct Seeding {
    pub seed: Seed,
    /// The generation's saved sets at this destination, for [`Archive::recovery`].
    pub sets: Vec<SavedSet>,
    /// Heap bytes the seed's indexes hold: each is its whole object's buffer.
    pub held_bytes: usize,
    /// Indexes whose object failed its checks. Do not use their references again.
    pub rejected: Vec<Id>,
    /// Indexes the bucket answered `NoSuchKey` for.
    pub missing: Vec<Id>,
    /// The bucket gave no verdict on a recorded index (an outage or the end of the
    /// revision). If the repair then fails for lack of PAR2 data, defer it without
    /// spending an attempt.
    pub unavailable: bool,
}

/// What [`Archive::offer`] kept.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Kept {
    /// The set's index is saved at this destination, by this offer or before.
    pub index: bool,
    /// Recovery packets this offer saved.
    pub packets: usize,
    /// Why the offer ended before it kept every useful object, if it did.
    pub stopped: Option<Stop>,
}

/// Why an offer stopped. Shown as it is: no service text or identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Stop {
    #[error("the bucket binding ended or the server is stopping")]
    Cancelled,
    #[error("the bucket is not open for uploads")]
    ReadOnly,
    #[error("no full discovery recorded this PAR2 set for the source")]
    NoInventory,
    #[error("the bucket binding or the source changed")]
    Stale,
    #[error("the PAR2 set has no saved index at this destination")]
    NoIndex,
    #[error(
        "the set index cannot be kept: it is too large, or it differs from the saved one or the object at its key"
    )]
    Conflict,
    #[error(transparent)]
    Bucket(#[from] Problem),
    #[error("the repair catalog cannot be read or updated")]
    Catalog,
}

/// One exact, verified read.
enum Read {
    Payload(Vec<u8>),
    Missing,
    /// The object at the key is not the recorded one.
    Rejected,
    /// No verdict: the bucket failed or the revision ended.
    Unavailable,
}

impl Archive {
    /// The seed for discovering `source`'s PAR2 sets. Reads the recorded inventory, then
    /// each inventoried set's verified index at this destination, one at a time under the
    /// shared slot, while the indexes' buffers stay within `byte_limit`. An index over
    /// the limit, missing or rejected is left out; discovery then reads providers for it.
    /// An empty inventory reads nothing: it is unknown, and providers are read anyway.
    ///
    /// Call it with the source captured before discovery and charge
    /// [`Seeding::held_bytes`] against the repair's memory until discovery returns.
    pub(crate) async fn seed(
        &self,
        db: &Db,
        source: &Source,
        byte_limit: usize,
    ) -> Result<Seeding, infinidysk_db::Error> {
        let (nzb, generation) = (source.nzb(), source.generation());
        let inventory = db.set_inventory(nzb, generation).await?;
        let mut sets = db.bucket_sets(nzb, generation).await?;
        sets.retain(|set| set.destination == self.binding.destination);
        let mut out = Seeding::default();
        for saved in sets.iter().filter(|set| inventory.contains(&set.set)) {
            let index = &saved.index;
            let Ok(held) = usize::try_from(index.encoded_bytes) else {
                continue;
            };
            if index.encoded_bytes > OBJECT_MAX || out.held_bytes.saturating_add(held) > byte_limit
            {
                tracing::debug!("a saved PAR2 set index does not fit the seed allowance");
                continue;
            }
            let read = self
                .read(index, |object| {
                    verify_index(object, &saved.set, saved.slice_size, &index.sha256)
                        .ok()
                        .map(<[u8]>::len)
                })
                .await;
            match read {
                Read::Payload(payload) => {
                    out.held_bytes += payload.capacity();
                    out.seed.indexes.push((saved.set, payload));
                }
                Read::Missing => out.missing.push(saved.set),
                Read::Rejected => out.rejected.push(saved.set),
                Read::Unavailable => {
                    out.unavailable = true;
                    break;
                }
            }
        }
        out.seed.inventory = inventory;
        out.sets = sets;
        Ok(out)
    }

    /// The saved recovery packets of one set at this destination as lazy reads, or
    /// `None` without any. A read takes the shared slot, reads only when the recorded
    /// object is exactly the packet length the repair reserved, and returns the packet in
    /// the object's own buffer (header bytes beyond the packet stay in its capacity, which
    /// the repair charges). A packet that fails its checks returns empty, so the repair
    /// records it in the [`ArchiveReport`](infinidysk_queue::repair::ArchiveReport) as
    /// rejected. A confirmed failure removes just that reference from the catalog.
    pub(crate) fn recovery(
        &self,
        db: &Db,
        source: &Source,
        saved: &SavedSet,
    ) -> Option<ArchivedRecovery> {
        if saved.destination != self.binding.destination {
            return None;
        }
        let exponents: Vec<_> = saved
            .recovery
            .iter()
            .filter(|p| p.destination == self.binding.destination)
            .map(|p| p.exponent)
            .collect();
        if exponents.is_empty() {
            return None;
        }
        let saved = Arc::new(saved.clone());
        let (archive, db, source) = (self.clone(), db.clone(), source.clone());
        let fetch: RecoveryFetch = Arc::new(move |exponent, length| {
            let (archive, saved, db, source) = (
                archive.clone(),
                Arc::clone(&saved),
                db.clone(),
                source.clone(),
            );
            Box::pin(async move { archive.fetch(&db, &source, &saved, exponent, length).await })
        });
        Some(ArchivedRecovery {
            exponents,
            fetch,
            report: Arc::default(),
        })
    }

    async fn fetch(
        &self,
        db: &Db,
        source: &Source,
        saved: &SavedSet,
        exponent: u32,
        length: usize,
    ) -> Fetched {
        // A bad local descriptor is not evidence about the remote object.
        let rejected = || Fetched::Packet(Vec::new());
        let Some(packet) = saved
            .recovery
            .iter()
            .find(|p| p.exponent == exponent && p.destination == self.binding.destination)
        else {
            return Fetched::Missing;
        };
        let object = &packet.object;
        let (set, slice_size) = (saved.set, saved.slice_size);
        let expected = Header {
            set,
            kind: Kind::Recovery {
                slice_size,
                exponent,
            },
            payload_len: length as u64,
            payload_sha256: [0; 32],
        }
        .object_len();
        if slice_size.checked_add(RECOVERY_PACKET_HEADER) != Some(length as u64)
            || object.encoded_bytes != expected
            || expected > OBJECT_MAX
        {
            return rejected();
        }
        let read = self
            .read(object, |found| {
                verify_recovery(found, &set, slice_size, exponent, &object.sha256)
                    .ok()
                    .filter(|packet| packet.len() == length)
                    .map(<[u8]>::len)
            })
            .await;
        match read {
            Read::Payload(payload) => Fetched::Packet(payload),
            Read::Unavailable => Fetched::Unavailable,
            Read::Missing | Read::Rejected => {
                if self.cancel.is_cancelled() {
                    return Fetched::Unavailable;
                }
                match db
                    .quarantine_recovery(&self.binding, source, saved, exponent)
                    .await
                {
                    Ok(true) if matches!(read, Read::Missing) => Fetched::Missing,
                    Ok(true) => rejected(),
                    // A concurrent re-verification or binding change can invalidate this read.
                    Ok(false) | Err(_) => Fetched::Unavailable,
                }
            }
        }
    }

    /// One failed read cannot prove loss. A second independent read must agree,
    /// and the connection marker must still verify at the bound destination.
    async fn read(&self, object: &Object, verify: impl Fn(&[u8]) -> Option<usize>) -> Read {
        let first = self.read_once(object, &verify).await;
        if !matches!(first, Read::Missing | Read::Rejected) {
            return first;
        }
        let again = self.read_once(object, &verify).await;
        match (&first, &again) {
            (_, Read::Payload(_) | Read::Unavailable) => return again,
            (Read::Missing, Read::Missing) | (Read::Rejected, Read::Rejected) => {}
            _ => return Read::Unavailable,
        }
        let confirm = async {
            let marker = super::runtime::marker(&self.binding)?;
            let _slot = self.slot.acquire().await.map_err(|_| Problem::Ambiguous)?;
            self.bucket.check_marker(Lane::Background, &marker).await
        };
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Read::Unavailable,
            result = confirm => if result.is_ok() { again } else { Read::Unavailable },
        }
    }

    /// Return the payload in the GET buffer so no second packet allocation is needed.
    async fn read_once(&self, object: &Object, verify: &impl Fn(&[u8]) -> Option<usize>) -> Read {
        let Some(key) = Key::new(object.key.clone()) else {
            return Read::Rejected;
        };
        let _slot = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Read::Unavailable,
            slot = self.slot.acquire() => match slot {
                Ok(slot) => slot,
                Err(_) => return Read::Unavailable,
            },
        };
        let found = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Read::Unavailable,
            found = self.bucket.get(Lane::Background, &key, object.encoded_bytes, None) => found,
        };
        match found {
            Ok(Some(found)) if found.len() as u64 == object.encoded_bytes => {
                let Some(len) = verify(&found) else {
                    return Read::Rejected;
                };
                let header = found.len() - len;
                Read::Payload(payload_of(found, header))
            }
            Ok(Some(_)) | Err(Problem::TooLarge) => Read::Rejected,
            Ok(None) => Read::Missing,
            Err(_) => Read::Unavailable,
        }
    }

    /// Stores and records `set`'s index and recovery packets for `source`, in the
    /// background, one object at a time under the shared slot. Takes the copies a repair
    /// captured ([`Captured`]) or, for collection, the kept index with the collected
    /// packets (`Captured { critical: Some(critical), recovery: collection.packets }`).
    ///
    /// Precondition, checked here: a full discovery pass of this source generation has
    /// already recorded `set` with [`Db::record_set_inventory`], so call that after every
    /// discovery that read providers ([`Seeded::provider_skipped`] false) and before the
    /// first offer. `source` must be the one captured before that discovery.
    ///
    /// Without a `critical` set, packets are kept only if the index is already saved.
    /// Packets that fail their checks, repeat an exponent (mod 65535) or exceed 16 per set
    /// are skipped. Each object grows by its envelope header in its own buffer, and
    /// [`Bucket::store`] reads it back, so reserve one more object of the largest offered
    /// size until this returns. Nothing is recorded after cancellation.
    ///
    /// [`Seeded::provider_skipped`]: infinidysk_queue::repair::Seeded::provider_skipped
    pub(crate) async fn offer(
        &self,
        db: &Db,
        source: &Source,
        set: Id,
        slice_size: usize,
        captured: Captured,
    ) -> Kept {
        let mut kept = Kept::default();
        kept.stopped = self
            .offer_into(db, source, set, slice_size, captured, &mut kept)
            .await
            .err();
        kept
    }

    async fn offer_into(
        &self,
        db: &Db,
        source: &Source,
        set: Id,
        slice_size: usize,
        captured: Captured,
        kept: &mut Kept,
    ) -> Result<(), Stop> {
        if self.cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        let Some(mode) = self.mode.filter(|_| self.binding.mode == Mode::Active) else {
            return Err(Stop::ReadOnly);
        };
        let slice = slice_size as u64;
        let (nzb, generation) = (source.nzb(), source.generation());
        let inventory = db.set_inventory(nzb, generation).await;
        if !inventory.map_err(|_| Stop::Catalog)?.contains(&set) {
            return Err(Stop::NoInventory);
        }
        let saved = db
            .bucket_sets(nzb, generation)
            .await
            .map_err(|_| Stop::Catalog)?
            .into_iter()
            .find(|saved| saved.set == set && saved.destination == self.binding.destination);
        if saved
            .as_ref()
            .is_some_and(|saved| saved.slice_size != slice)
        {
            return Err(Stop::Conflict);
        }
        let Captured { critical, recovery } = captured;
        if saved.is_none() || self.retry_indexes.contains(&set) {
            let critical = critical.ok_or(Stop::NoIndex)?;
            if critical.set() != set || critical.slice_size() != slice_size {
                return Err(Stop::Conflict);
            }
            let envelope =
                Envelope::index(set, slice, critical.as_bytes()).map_err(|_| Stop::Conflict)?;
            if saved.as_ref().is_some_and(|prior| {
                prior.index.sha256 != *envelope.digest()
                    || prior.index.encoded_bytes != envelope.object_len()
                    || prior.index.key != envelope.key()
            }) {
                return Err(Stop::Conflict);
            }
            let object = self
                .store(mode, &envelope, critical.into_bytes())
                .await?
                .ok_or(Stop::Conflict)?;
            let recorded = db
                .save_bucket_index(&self.binding, source, set, slice, &object, now_ms())
                .await
                .map_err(|error| catalog(&error))?;
            if !recorded {
                return Err(Stop::Stale);
            }
        }
        kept.index = true;
        let mut known: BTreeSet<u32> = saved
            .iter()
            .flat_map(|saved| &saved.recovery)
            .map(|packet| packet.exponent % 65_535)
            .collect();
        for packet in recovery {
            if known.len() >= MAX_RECOVERY_PACKETS {
                break;
            }
            let Ok(exponent) = Recovery::read(&packet, set, slice_size).map(|r| r.exponent())
            else {
                continue;
            };
            if !known.insert(exponent % 65_535) {
                continue;
            }
            let Ok(envelope) = Envelope::recovery(set, slice, exponent, &packet) else {
                continue;
            };
            let Some(object) = self.store(mode, &envelope, packet).await? else {
                continue;
            };
            let saved = db
                .save_bucket_recovery(
                    &self.binding,
                    source,
                    set,
                    slice,
                    exponent,
                    &object,
                    now_ms(),
                )
                .await;
            match saved {
                Ok(RecoverySaved::Saved) => kept.packets += 1,
                Ok(RecoverySaved::Full) => break,
                Ok(RecoverySaved::Stale) => return Err(Stop::Stale),
                Ok(RecoverySaved::NoIndex) => return Err(Stop::NoIndex),
                Err(error) => {
                    if catalog(&error) != Stop::Conflict {
                        return Err(Stop::Catalog);
                    }
                }
            }
        }
        Ok(())
    }

    /// Uploads `envelope` around `payload`, extended in place, and returns its verified
    /// reference. `None` when this object cannot be kept: too large, no memory for the
    /// header, or another object at its key.
    async fn store(
        &self,
        mode: WriteMode,
        envelope: &Envelope,
        mut payload: Vec<u8>,
    ) -> Result<Option<Object>, Stop> {
        let object = Object {
            key: envelope.key(),
            sha256: *envelope.digest(),
            encoded_bytes: envelope.object_len(),
        };
        let header = envelope.header_bytes();
        let Some(key) = Key::new(object.key.clone()) else {
            return Ok(None);
        };
        if object.encoded_bytes > OBJECT_MAX || payload.try_reserve_exact(header.len()).is_err() {
            return Ok(None);
        }
        payload.splice(..0, header.iter().copied());
        let body = Bytes::from(payload);
        let _slot = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(Stop::Cancelled),
            slot = self.slot.acquire() => slot.map_err(|_| Stop::Cancelled)?,
        };
        let stored = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(Stop::Cancelled),
            stored = self.bucket.store(mode, &key, body) => stored,
        };
        // The revision ended while the reply was on its way.
        if self.cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        match stored {
            Ok(_) => Ok(Some(object)),
            Err(Problem::Mismatch | Problem::TooLarge) => Ok(None),
            Err(problem) => Err(Stop::Bucket(problem)),
        }
    }
}

/// A catalog refusal of this one reference is a conflict; anything else is the catalog.
fn catalog(error: &infinidysk_db::Error) -> Stop {
    match error {
        infinidysk_db::Error::RepairConflict | infinidysk_db::Error::BucketReference(_) => {
            Stop::Conflict
        }
        _ => Stop::Catalog,
    }
}

/// The payload after `header` bytes, in the object's own buffer: the transport's read is
/// its only owner, so this moves the bytes down instead of copying them elsewhere.
fn payload_of(mut object: Bytes, header: usize) -> Vec<u8> {
    object.advance(header);
    Vec::from(object)
}
