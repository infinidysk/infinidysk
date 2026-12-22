//! Read-only matching of complete posted files to PAR2 recovery sources.

mod archive;
mod execute;
mod identity;
mod layout;
mod metadata;

pub use archive::{
    ArchiveOutcomes, ArchiveReport, ArchivedRecovery, Capture, Captured, Collection, Fetched,
    RecoveryFetch, Seed, Seeded, collect_recovery, discover_seeded,
};
pub use execute::{Execution, Supplement, check_release_size, execute, execute_with};
pub use metadata::{VerifiedSource, refresh_metadata, refresh_metadata_bounded};

/// PAR2 classification recorded during discovery so supplemental recovery skips
/// positively non-PAR2 postings and tries target-set volumes before unknown or other sets.
#[derive(Default)]
pub struct ParityFiles {
    stopped_early: bool,
    non_parity: HashSet<usize>,
    sets: std::collections::HashMap<usize, Id>,
}

impl ParityFiles {
    /// A work limit stopped a volume probe. Its known sets can still repair a
    /// file, but they cannot stand in for a full discovery on the next run.
    #[must_use]
    pub const fn stopped_early(&self) -> bool {
        self.stopped_early
    }

    /// Estimated heap bytes held by the discovery classification maps.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.non_parity
            .capacity()
            .saturating_mul(size_of::<usize>() + 1)
            .saturating_add(
                self.sets
                    .capacity()
                    .saturating_mul(size_of::<(usize, Id)>() + 1),
            )
    }

    fn insert_non_parity(
        &mut self,
        file: usize,
        budget: &mut Budget,
        charged: &mut usize,
    ) -> Result<(), Error> {
        if !self.non_parity.contains(&file) && self.non_parity.len() == self.non_parity.capacity() {
            let need = self
                .non_parity
                .capacity()
                .max(4)
                .saturating_mul(size_of::<usize>() + 1);
            if need > budget.available() {
                return Err(Error::Memory {
                    required: need,
                    available: budget.available(),
                });
            }
            self.non_parity
                .try_reserve(1)
                .map_err(|_| Error::Allocation)?;
        }
        self.non_parity.insert(file);
        settle_bytes(self.retained_bytes(), budget, charged)
    }

    fn insert_set(
        &mut self,
        file: usize,
        set: Id,
        budget: &mut Budget,
        charged: &mut usize,
    ) -> Result<(), Error> {
        if !self.sets.contains_key(&file) && self.sets.len() == self.sets.capacity() {
            let need = self
                .sets
                .capacity()
                .max(4)
                .saturating_mul(size_of::<(usize, Id)>() + 1);
            if need > budget.available() {
                return Err(Error::Memory {
                    required: need,
                    available: budget.available(),
                });
            }
            self.sets.try_reserve(1).map_err(|_| Error::Allocation)?;
        }
        self.sets.insert(file, set);
        settle_bytes(self.retained_bytes(), budget, charged)
    }
}

/// Discover verified PAR2 packets without depending on displayed NZB filenames.
/// Caller runs this on its admitted blocking worker; buffers count against memory.
pub async fn discover(
    client: &Client,
    nzb: &nzb::Nzb,
    limits: Limits,
    cancel: &CancellationToken,
) -> Result<(infinidysk_par2::Reader, Limits, u64), Error> {
    discover_with_context(client, nzb, limits, Context::default(), cancel).await
}

pub async fn discover_with_context(
    client: &Client,
    nzb: &nzb::Nzb,
    limits: Limits,
    context: Context,
    cancel: &CancellationToken,
) -> Result<(infinidysk_par2::Reader, Limits, u64), Error> {
    let (reader, parity, mut limits, bytes) =
        discover_with_parity(client, nzb, limits, context, cancel).await?;
    limits.memory_bytes = limits.memory_bytes.saturating_add(parity.retained_bytes());
    Ok((reader, limits, bytes))
}

pub async fn discover_with_parity(
    client: &Client,
    nzb: &nzb::Nzb,
    limits: Limits,
    context: Context,
    cancel: &CancellationToken,
) -> Result<(infinidysk_par2::Reader, ParityFiles, Limits, u64), Error> {
    let mut budget = Budget::new(limits, cancel.clone(), context);
    budget.scratch(MAX_DECODED_LEN)?;
    let reader = discovery_reader(&budget);
    let (reader, parity) = read_parity(client, nzb, reader, 0, &mut budget).await?;
    budget.scratch(0)?;
    if reader.sets().is_empty() {
        return Err(Error::Unavailable("no verified PAR2 packets are available"));
    }
    Ok((reader, parity, budget.limits, budget.network_bytes))
}

fn volume_stem(name: &str) -> Option<&str> {
    let (stem, range) = name.strip_suffix(".par2")?.rsplit_once(".vol")?;
    let (start, count) = range.split_once('+').or_else(|| range.split_once('-'))?;
    (start.parse::<u32>().is_ok() && count.parse::<u32>().is_ok()).then_some(stem)
}

/// Discovery keeps some recovery rows, since a provider may not serve them again, but
/// redundant volumes must not crowd out the metadata of a set read later.
fn discovery_reader(budget: &Budget) -> infinidysk_par2::Reader {
    infinidysk_par2::Reader::with_recovery_limit(budget.available() / 4)
}

/// `charged` is what `budget` already holds for `reader`.
async fn read_parity(
    client: &Client,
    nzb: &nzb::Nzb,
    reader: infinidysk_par2::Reader,
    charged: usize,
    budget: &mut Budget,
) -> Result<(infinidysk_par2::Reader, ParityFiles), Error> {
    let mut order = Vec::new();
    let mut names = 0;
    for (index, file) in nzb.files.iter().enumerate() {
        budget.comparison()?;
        let name = file.name().to_ascii_lowercase();
        budget.metadata(name.len() + 64)?;
        names += name.len() + 64;
        order.push((index, file, name));
    }
    let result = read_volumes(client, order, reader, charged, budget).await?;
    // The sorted names are gone; the reader stays charged for what it keeps.
    budget.refund(names);
    Ok(result)
}

/// Charges or refunds the change in the bytes `now` held.
fn settle_bytes(now: usize, budget: &mut Budget, charged: &mut usize) -> Result<(), Error> {
    if now >= *charged {
        budget.metadata(now - *charged)?;
    } else {
        budget.refund(*charged - now);
    }
    *charged = now;
    Ok(())
}

/// Charges or refunds the change in the bytes `reader` holds.
fn settle(
    reader: &infinidysk_par2::Reader,
    budget: &mut Budget,
    charged: &mut usize,
) -> Result<(), Error> {
    settle_bytes(reader.retained_bytes(), budget, charged)
}

/// Feeds `data` to `reader` without letting it hold more than the budget has left.
fn feed(
    reader: &mut infinidysk_par2::Reader,
    data: &[u8],
    budget: &mut Budget,
    charged: &mut usize,
) -> Result<(), Error> {
    let available = budget.available();
    let limit = charged.saturating_add(available);
    let result = reader.push_retained(data, limit);
    settle(reader, budget, charged)?;
    result.map_err(Error::from)
}

/// Ends the current volume and refunds the input the reader drops with it.
fn end_volume(
    reader: &mut infinidysk_par2::Reader,
    budget: &mut Budget,
    charged: &mut usize,
) -> Result<(), Error> {
    reader.end_volume();
    settle(reader, budget, charged)?;
    if let Some(error) = reader.memory_error() {
        return Err(error.into());
    }
    Ok(())
}

async fn read_volumes(
    client: &Client,
    mut order: Vec<(usize, &nzb::File, String)>,
    mut reader: infinidysk_par2::Reader,
    mut charged: usize,
    budget: &mut Budget,
) -> Result<(infinidysk_par2::Reader, ParityFiles), Error> {
    let mut found_files = ParityFiles::default();
    // `charged` is what the budget holds for `reader`; `parity_charged` for `found_files`.
    let mut parity_charged = 0;
    order.sort_by_key(|(_, file, name)| (volume_stem(name).is_some(), file.segments.len()));
    let mut indexes = HashSet::new();
    for (file_index, file, name) in order {
        // A filename stem is not proof of the volume's set. Probe its first article,
        // and stop at a work limit because the named index already completed.
        let mut probe = volume_stem(&name).is_some_and(|stem| indexes.contains(stem));
        let mut parity = std::path::Path::new(&name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("par2"));
        let mut classified = false;
        let mut mismatched_magic = false;
        let mut at_file_start = true;
        let mut probed_set = None;
        // Leading bytes while they are still a prefix of the packet magic.
        let mut head = Vec::new();
        let mut previous = None;
        let mut run = crate::repair::PacketRun::default();
        // The set this file's packets belong to; another set's metadata must not
        // end its read or stand in for its index.
        let start = reader.buffered();
        for segment in &file.segments {
            // A part missing from the NZB is a gap: packets must not span it.
            let gap =
                previous.is_some_and(|number: i64| segment.number != number.saturating_add(1));
            if !parity && (classified || (gap && !head.is_empty())) {
                break;
            }
            let reply = budget.body(client, &segment.id).await;
            if gap || run.split(&reply) {
                run = crate::repair::PacketRun::default();
                end_volume(&mut reader, budget, &mut charged)?;
                classified |= !head.is_empty();
                at_file_start = false;
                head.clear();
            }
            previous = Some(segment.number);
            if classified && !parity {
                break;
            }
            let (bytes, starts) = match run.read(reply, segment.number) {
                Ok(body) => body,
                Err(Error::Limit(_)) if probe => {
                    found_files.stopped_early = true;
                    return Ok((reader, found_files));
                }
                Err(Error::Source(
                    infinidysk_nntp::Error::NotFound
                    | infinidysk_nntp::Error::Yenc(_)
                    | infinidysk_nntp::Error::TooLarge
                    | infinidysk_nntp::Error::CrcMismatch { .. }
                    | infinidysk_nntp::Error::Placement(_)
                    | infinidysk_nntp::Error::Unresolved,
                )) => {
                    run = crate::repair::PacketRun::default();
                    end_volume(&mut reader, budget, &mut charged)?;
                    classified |= !head.is_empty();
                    at_file_start = false;
                    head.clear();
                    continue;
                }
                Err(error) => return Err(error),
            };
            let data = bytes.as_ref();
            if !parity && !classified {
                // Only an uninterrupted prefix beginning at byte 0 of the file can prove
                // the posting is not PAR2; a missing or skipped first article leaves it
                // uncertain so supplemental recovery may still inspect it later.
                let contiguous_start = at_file_start && (!head.is_empty() || starts);
                // The magic may split across consecutive articles; `head` stays shorter than it.
                let needed = MAGIC.len() - head.len();
                let take = data.len().min(needed);
                if !head
                    .iter()
                    .chain(&data[..take])
                    .eq(&MAGIC[..head.len() + take])
                {
                    classified = true;
                    mismatched_magic = contiguous_start;
                    continue;
                }
                if take < needed {
                    at_file_start = contiguous_start;
                    head.extend_from_slice(data);
                    continue;
                }
                parity = true;
                feed(&mut reader, &head, budget, &mut charged)?;
                head.clear();
            }
            classified = true;
            if parity {
                feed(&mut reader, data, budget, &mut charged)?;
                if std::mem::take(&mut probe)
                    && data.starts_with(MAGIC)
                    && let Some(set) = data.get(32..48).and_then(|set| Id::try_from(set).ok())
                    && reader.repair_set(set).is_ok()
                {
                    // The volume's first packet names the complete set; its
                    // remaining packets add nothing to discovery.
                    probed_set = Some(set);
                    break;
                }
                if reader.reached_recovery()
                    && reader
                        .volume_set(start)
                        .is_some_and(|set| reader.repair_set(set).is_ok())
                {
                    break;
                }
            }
        }
        end_volume(&mut reader, budget, &mut charged)?;
        if mismatched_magic && !parity {
            found_files.insert_non_parity(file_index, budget, &mut parity_charged)?;
        } else if let Some(set) = reader.volume_set(start).or(probed_set) {
            found_files.insert_set(file_index, set, budget, &mut parity_charged)?;
        }
        if volume_stem(&name).is_none()
            && let Some(stem) = name.strip_suffix(".par2")
            && reader
                .volume_set(start)
                .is_some_and(|set| reader.repair_set(set).is_ok())
        {
            indexes.insert(stem.to_owned());
        }
    }
    Ok((reader, found_files))
}

/// Reads supplemental independent recovery slices for `(set, slice_size)`, skipping
/// resolved source files and non-PAR2 postings and stopping as soon as `rank.full()`.
/// Returns the collected owned slices and the exact bytes kept charged for their buffers.
#[allow(clippy::too_many_arguments)] // Independent read inputs for targeted recovery.
async fn read_recovery(
    client: &Client,
    nzb: &nzb::Nzb,
    layouts: &[Layout],
    parity_files: Option<&ParityFiles>,
    seed: &infinidysk_par2::Reader,
    set: Id,
    slice_size: usize,
    rank: &mut infinidysk_par2::Rank<'_>,
    budget: &mut Budget,
) -> Result<(Vec<infinidysk_par2::OwnedRecovery>, usize), Error> {
    let mut order = Vec::new();
    let mut names = 0;
    for (index, file) in nzb.files.iter().enumerate() {
        budget.comparison()?;
        if layouts.iter().any(|layout| layout.file() == index)
            || parity_files.is_some_and(|known| known.non_parity.contains(&index))
        {
            continue;
        }
        let name = file.name().to_ascii_lowercase();
        budget.metadata(name.len() + 64)?;
        names += name.len() + 64;
        order.push((index, file, name));
    }
    // Try known target-set volumes first, then unclassified candidates, and known
    // unrelated-set volumes only if those are exhausted; prefer `.vol` files over indexes.
    order.sort_by_key(|(index, file, name)| {
        let bucket = match parity_files.and_then(|known| known.sets.get(index)) {
            Some(known_set) if *known_set == set => 0u8,
            None => 1u8,
            Some(_) => 2u8,
        };
        let is_index = volume_stem(name).is_none();
        (bucket, is_index, file.segments.len())
    });

    budget.scratch(MAX_DECODED_LEN)?;
    let mut collector =
        infinidysk_par2::RecoveryReader::new(set, slice_size, seed, budget.available())?;
    let mut charged = 0;
    settle_bytes(collector.retained_bytes(), budget, &mut charged)?;
    let cancel = budget.cancel.clone();
    let cancelled = || cancel.is_cancelled();

    'files: for (_, file, name) in order {
        let mut parity = std::path::Path::new(&name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("par2"));
        let mut classified = false;
        let mut head = Vec::new();
        let mut previous = None;
        let mut run = crate::repair::PacketRun::default();
        for segment in &file.segments {
            let gap =
                previous.is_some_and(|number: i64| segment.number != number.saturating_add(1));
            if !parity && (classified || (gap && !head.is_empty())) {
                break;
            }
            let reply = budget.body(client, &segment.id).await;
            if gap || run.split(&reply) {
                run = crate::repair::PacketRun::default();
                let res = collector.end_volume(rank, &cancelled);
                settle_bytes(collector.retained_bytes(), budget, &mut charged)?;
                res?;
                if rank.full() {
                    break 'files;
                }
                classified |= !head.is_empty();
                head.clear();
            }
            previous = Some(segment.number);
            if classified && !parity {
                break;
            }
            let (bytes, _starts) = match run.read(reply, segment.number) {
                Ok(body) => body,
                Err(Error::Source(
                    infinidysk_nntp::Error::NotFound
                    | infinidysk_nntp::Error::Yenc(_)
                    | infinidysk_nntp::Error::TooLarge
                    | infinidysk_nntp::Error::CrcMismatch { .. }
                    | infinidysk_nntp::Error::Placement(_)
                    | infinidysk_nntp::Error::Unresolved,
                )) => {
                    run = crate::repair::PacketRun::default();
                    let res = collector.end_volume(rank, &cancelled);
                    settle_bytes(collector.retained_bytes(), budget, &mut charged)?;
                    res?;
                    if rank.full() {
                        break 'files;
                    }
                    classified |= !head.is_empty();
                    head.clear();
                    continue;
                }
                Err(error) => return Err(error),
            };
            let data = bytes.as_ref();
            if !parity && !classified {
                let needed = MAGIC.len() - head.len();
                let take = data.len().min(needed);
                if !head
                    .iter()
                    .chain(&data[..take])
                    .eq(&MAGIC[..head.len() + take])
                {
                    classified = true;
                    continue;
                }
                if take < needed {
                    head.extend_from_slice(data);
                    continue;
                }
                parity = true;
                let limit = charged.saturating_add(budget.available());
                let res = collector.push_retained(&head, limit, rank, &cancelled);
                settle_bytes(collector.retained_bytes(), budget, &mut charged)?;
                res?;
                head.clear();
            }
            classified = true;
            if parity {
                let limit = charged.saturating_add(budget.available());
                let res = collector.push_retained(data, limit, rank, &cancelled);
                settle_bytes(collector.retained_bytes(), budget, &mut charged)?;
                res?;
                if rank.full() {
                    break 'files;
                }
            }
        }
        let res = collector.end_volume(rank, &cancelled);
        settle_bytes(collector.retained_bytes(), budget, &mut charged)?;
        res?;
        if rank.full() {
            break 'files;
        }
    }

    let rows_bytes = collector.rows_bytes();
    let rows = collector.finish()?;
    // Collector window and exponent digest map are gone; only owned slice buffers stay live.
    budget.refund(charged.saturating_sub(rows_bytes));
    budget.refund(names);
    budget.scratch(0)?;
    Ok((rows, rows_bytes))
}

use std::collections::HashSet;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use futures_util::{StreamExt as _, stream};
use infinidysk_nntp::{Body, Client, Expect, MAX_DECODED_LEN, Workload};
use infinidysk_par2::{File, Id, RepairSet, Verifier};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::nzb;
use execute::SLICE_LIMIT;
use identity::Identity;
use layout::{ADJACENT, Slots, missing_slices};

static RESOLUTION: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));
const PREFIX: usize = 16_384;
const MAGIC: &[u8; 8] = b"PAR2\0PKT";

#[derive(Clone, Default)]
pub struct Context {
    pub source: Option<(infinidysk_core::BlobId, i64)>,
    /// Importer-only unverified candidates. Never install this lookup on the delivery client.
    pub candidates: Option<Arc<infinidysk_nntp::RepairLookup>>,
    pub probe: Option<infinidysk_core::trace::Probe>,
    pub progress: Option<Arc<Progress>>,
    /// Previously observed yEnc ranges and PAR2 identity, captured with the current source.
    pub metadata: Option<Arc<infinidysk_core::FileMeta>>,
    /// Parity classification recorded during discovery to avoid re-probing non-PAR2 files.
    pub parity: Option<Arc<ParityFiles>>,
    /// Provider download budget shared by a whole run, across calls, sets and sources.
    /// Every provider transfer is charged, retries included; once it cannot cover
    /// another, reads stop with [`Error::Limit`]. `None` leaves reads uncharged.
    pub run: Option<Arc<infinidysk_nntp::RunBudget>>,
}

/// A step of one [`execute`] call, reported when it starts. A call skips the steps it
/// does not need and never repeats one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Matching posted files to the set's sources. A set verified here has no later step.
    Sources,
    /// Checking the slices that source matching did not prove.
    Slices,
    /// Selecting recovery rows for the missing slices.
    Recovery,
    /// Rebuilding the missing slices; the selected rows are enough.
    Reconstruction,
    /// Hashing every complete file, with rebuilt slices in place.
    Verification,
}

/// How far one entered [`Phase`] got. It covers the current recovery set only.
#[derive(Debug)]
pub struct PhaseProgress {
    phase: Phase,
    total: usize,
    /// Telemetry only; no other state depends on it.
    completed: AtomicUsize,
}

impl PhaseProgress {
    pub const fn phase(&self) -> Phase {
        self.phase
    }

    /// Units of this phase, fixed when it starts. Zero when there is nothing to count.
    pub const fn total(&self) -> usize {
        self.total
    }

    /// `Sources`: NZB files examined, whether or not they match a protected source.
    /// `Slices`: slices checked, including those source matching proved.
    /// `Recovery`: independent rows accepted. `Reconstruction`: intact slices the solver
    /// took. `Verification`: protected files whose complete hash matched.
    pub fn completed(&self) -> usize {
        self.completed.load(Ordering::Relaxed)
    }
}

/// Publishes the finished units of an observed phase.
fn complete(step: Option<&PhaseProgress>, completed: usize) {
    if let Some(step) = step {
        step.completed.store(completed, Ordering::Relaxed);
    }
}

/// Live progress of the calls that share one [`Context`].
#[derive(Default)]
pub struct Progress {
    /// Completed provider read requests and definitive misses, including cached misses
    /// and repeated reads.
    requests: Mutex<(u64, u64)>,
    observer: Option<Box<dyn Fn(Arc<PhaseProgress>) + Send + Sync>>,
}

impl Progress {
    /// Calls `observer` once as each [`Phase`] starts, with nothing completed yet; the
    /// handle follows the phase from there. It runs on the executor's thread, so it must
    /// return quickly.
    pub fn with_observer(observer: impl Fn(Arc<PhaseProgress>) + Send + Sync + 'static) -> Self {
        Self {
            observer: Some(Box::new(observer)),
            ..Self::default()
        }
    }

    /// Completed provider read requests and definitive misses, including cached misses
    /// and repeated reads.
    pub fn requests(&self) -> (u64, u64) {
        *self.requests.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn finish(&self, missing: bool) {
        let mut counts = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        counts.0 += 1;
        counts.1 += u64::from(missing);
    }

    /// Reports the start of `phase`. `None` when nothing observes it.
    fn enter(progress: Option<&Self>, phase: Phase, total: usize) -> Option<Arc<PhaseProgress>> {
        let observer = progress?.observer.as_ref()?;
        let step = Arc::new(PhaseProgress {
            phase,
            total,
            completed: AtomicUsize::new(0),
        });
        observer(Arc::clone(&step));
        Some(step)
    }
}

/// Per-call work bounds. Caller-owned NZB/PAR2 buffers and NNTP transport buffers are separate.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub requests: usize,
    /// Accepted decoded payload; uncertain failures reserve a full article allowance.
    /// Clean missing replies carry no payload. NNTP retries and wire overhead are separate.
    pub decoded_bytes: u64,
    /// Requested owned metadata, body, prefix and fallback slice storage; allocator
    /// overhead is separate from this allowance.
    pub memory_bytes: usize,
    pub comparisons: u64,
    /// Persistent output allowance, including a conservative descriptor/header reserve.
    pub retained_bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("source resolution cancelled")]
    Cancelled,
    #[error("source resolution exceeds its {0} limit")]
    Limit(&'static str),
    #[error(
        "source resolution needs another {required} working-memory bytes; {available} bytes available"
    )]
    Memory { required: usize, available: usize },
    #[error("source resolution unavailable: {0}")]
    Unavailable(&'static str),
    #[error("source changed during repair: {0}")]
    Changed(&'static str),
    #[error("ambiguous source identity: {0}")]
    Ambiguous(&'static str),
    #[error("source provider read failed")]
    Source(#[source] infinidysk_nntp::Error),
    #[error("source resolution worker failed")]
    Worker(#[from] tokio::task::JoinError),
    #[error("source resolution allocation failed")]
    Allocation,
    #[error("PAR2 content verification failed: {0}")]
    Content(#[source] infinidysk_par2::Error),
    /// Kept recovery data could not be read and the repair lacked other rows. No verdict
    /// on the source was reached.
    #[error("kept PAR2 data is unavailable: {0}")]
    Archive(&'static str),
}

impl From<infinidysk_par2::Error> for Error {
    fn from(error: infinidysk_par2::Error) -> Self {
        match error {
            infinidysk_par2::Error::Memory { required, limit } => Self::Memory {
                required,
                available: limit,
            },
            infinidysk_par2::Error::Cancelled => Self::Cancelled,
            error => Self::Content(error),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    Missing,
    Corrupt,
    Omitted,
}

#[derive(Debug)]
pub struct Article {
    /// None for an omitted part; its identity is the set/file ID plus this source range.
    pub id: Option<String>,
    pub range: Range<u64>,
    /// NNTP/yEnc observation only; PAR2 verification may find additional damage.
    pub damage: Option<Damage>,
}

impl Article {
    fn placement(&self) -> Expect {
        let len = u32::try_from(self.range.end - self.range.start)
            .expect("finalized article ranges fit MAX_DECODED_LEN");
        Expect::exact(self.range.start, len)
    }
}

#[derive(Debug)]
pub struct Layout {
    source: usize,
    file: usize,
    set_id: Id,
    file_id: Id,
    articles: Vec<Article>,
    repeated: bool,
    verified: bool,
    checked: Vec<bool>,
}

impl Layout {
    pub const fn set_id(&self) -> Id {
        self.set_id
    }
    pub const fn file_id(&self) -> Id {
        self.file_id
    }
    pub const fn source(&self) -> usize {
        self.source
    }
    pub const fn file(&self) -> usize {
        self.file
    }
    pub fn articles(&self) -> &[Article] {
        &self.articles
    }

    /// Map a global repair input to local ranges in this layout's articles.
    pub fn spans(
        &self,
        set: &RepairSet<'_>,
        index: usize,
    ) -> Result<Vec<(usize, Range<usize>)>, Error> {
        if set.id() != self.set_id
            || set
                .sources()
                .get(self.source)
                .is_none_or(|source| source.file.id != self.file_id)
            || set
                .source(index)
                .is_none_or(|(source, _)| source != self.source)
        {
            return Err(Error::Unavailable(
                "slice does not belong to this protected source",
            ));
        }
        let (_, range) = set
            .source(index)
            .ok_or(Error::Unavailable("source slice"))?;
        let first = self
            .articles
            .partition_point(|article| article.range.end <= range.start);
        let mut spans = Vec::new();
        let mut covered = range.start;
        for (position, article) in self.articles.iter().enumerate().skip(first) {
            if article.range.start >= range.end {
                break;
            }
            let start = article.range.start.max(range.start);
            let end = article.range.end.min(range.end);
            if start != covered {
                return Err(Error::Unavailable("inconsistent source layout"));
            }
            spans.push((
                position,
                usize::try_from(start - article.range.start)
                    .map_err(|_| Error::Limit("article range"))?
                    ..usize::try_from(end - article.range.start)
                        .map_err(|_| Error::Limit("article range"))?,
            ));
            covered = end;
        }
        if covered != range.end {
            return Err(Error::Unavailable("inconsistent source layout"));
        }
        Ok(spans)
    }
}

/// Resolve every nonempty protected source, independently of displayed names or members.
/// This can read complete posted files. It retains metadata and bounded working buffers,
/// never publishes repair data or updates health. Ambiguous missing boundaries need
/// trusted stored ranges before repair can proceed.
pub async fn resolve(
    client: &Arc<Client>,
    nzb: &nzb::Nzb,
    set: &RepairSet<'_>,
    limits: Limits,
    cancel: &CancellationToken,
) -> Result<Vec<Layout>, Error> {
    resolve_budget(
        client,
        Arc::new(nzb::Nzb {
            files: nzb.files.clone(),
            meta: Vec::new(),
        }),
        set,
        limits,
        None,
        Context::default(),
        cancel,
    )
    .await
    .map(|(layouts, _)| layouts)
}

/// With `limit`, resolution stops once no later posting can complete the set or keep
/// its proven missing slices within the limit (#2238).
async fn resolve_budget(
    client: &Arc<Client>,
    nzb: Arc<nzb::Nzb>,
    set: &RepairSet<'_>,
    limits: Limits,
    limit: Option<usize>,
    context: Context,
    cancel: &CancellationToken,
) -> Result<(Vec<Layout>, Budget), Error> {
    let step = Progress::enter(context.progress.as_deref(), Phase::Sources, nzb.files.len());
    let cancel = cancel.child_token();
    let _stop = cancel.clone().drop_guard();
    let permit = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::Cancelled),
        permit = Arc::clone(&RESOLUTION).acquire_owned() =>
            permit.expect("source resolution semaphore is never closed"),
    };
    let (sources, repeated, sources_bytes, mut budget) =
        snapshot(&nzb, set, limits, cancel.clone())?;
    budget.candidates = context.candidates;
    budget.probe = context.probe;
    budget.progress = context.progress;
    budget.run = context.run;
    budget.source = context.source;
    let metadata = context.metadata;
    let checksums = set.inputs().is_some();
    let client = Arc::clone(client);
    let size = set.slice_size();
    let set_id = set.id();
    let runtime = tokio::runtime::Handle::current();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut early_bytes = 0;
        let early = if let Some(limit) = limit {
            early_bytes = Early::bytes(nzb.files.len(), sources.len())?;
            budget.metadata(early_bytes)?;
            Some(Early::new(limit, checksums, &nzb.files, &sources))
        } else {
            None
        };
        let layouts = runtime.block_on(run(
            &client,
            &nzb.files,
            &repeated,
            &sources,
            size,
            set_id,
            metadata.as_deref(),
            early,
            &mut budget,
            step.as_deref(),
        ))?;
        budget.refund(early_bytes);
        drop((sources, repeated));
        budget.refund(sources_bytes);
        Ok((layouts, budget))
    })
    .await?;
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    result
}

struct Budget {
    limits: Limits,
    scratch: usize,
    cancel: CancellationToken,
    network_bytes: u64,
    source: Option<(infinidysk_core::BlobId, i64)>,
    candidates: Option<Arc<infinidysk_nntp::RepairLookup>>,
    probe: Option<infinidysk_core::trace::Probe>,
    progress: Option<Arc<Progress>>,
    run: Option<Arc<infinidysk_nntp::RunBudget>>,
    legacy_ids: std::collections::BTreeSet<String>,
    /// Charged bytes of `legacy_ids`.
    legacy_bytes: usize,
}

impl Budget {
    fn new(limits: Limits, cancel: CancellationToken, context: Context) -> Self {
        Self {
            limits,
            scratch: 0,
            cancel,
            network_bytes: 0,
            source: context.source,
            candidates: context.candidates,
            probe: context.probe,
            progress: context.progress,
            run: context.run,
            legacy_ids: std::collections::BTreeSet::new(),
            legacy_bytes: 0,
        }
    }

    fn available(&self) -> usize {
        self.limits.memory_bytes.saturating_sub(self.scratch)
    }

    fn refund(&mut self, bytes: usize) {
        self.limits.memory_bytes = self.limits.memory_bytes.saturating_add(bytes);
    }

    /// Reserves `width * MAX_DECODED_LEN` bytes for concurrent article reads, leaving
    /// `scratch + headroom` free before scaling `width` above 1. Returns `(width, reserved)`.
    fn admit_reads(&mut self, client: &Client, headroom: usize) -> Result<(usize, usize), Error> {
        // Reserve the first maximum-sized body explicitly rather than relying on an
        // unrefunded prior phase. Active `scratch` is already subtracted by `available()`.
        self.metadata(MAX_DECODED_LEN)?;
        let extra = self.available().saturating_sub(headroom) / MAX_DECODED_LEN;
        let width = (extra + 1)
            .min(client.free_permits().unwrap_or(16).max(1))
            .min(self.limits.requests.max(1))
            .min(
                usize::try_from(self.limits.decoded_bytes / MAX_DECODED_LEN as u64)
                    .unwrap_or(usize::MAX)
                    .max(1),
            );
        let additional = (width - 1) * MAX_DECODED_LEN;
        self.metadata(additional)?;
        Ok((width, width * MAX_DECODED_LEN))
    }

    async fn bodies(
        &mut self,
        client: &Client,
        ids: &[(&str, Option<Expect>)],
    ) -> Result<Vec<Result<Body, Error>>, Error> {
        self.check()?;
        let mut output = Vec::new();
        let mut at = 0;
        while at < ids.len() {
            let width = (ids.len() - at).min(self.limits.requests.max(1)).min(
                usize::try_from(self.limits.decoded_bytes / MAX_DECODED_LEN as u64)
                    .unwrap_or(usize::MAX)
                    .max(1),
            );
            let chunk = &ids[at..at + width];
            // A read only charges candidate IDs, which the parent charges again once when
            // merging, so a concurrent read may check them against all of it as a lone read would.
            let available = self.limits.memory_bytes.saturating_sub(self.scratch);
            let results = stream::iter(chunk.iter().map(|&(id, expect)| {
                let mut read = Self {
                    limits: Limits {
                        requests: self.limits.requests.min(1),
                        decoded_bytes: self.limits.decoded_bytes.min(MAX_DECODED_LEN as u64),
                        memory_bytes: available,
                        ..self.limits
                    },
                    scratch: 0,
                    cancel: self.cancel.clone(),
                    network_bytes: 0,
                    source: self.source,
                    candidates: self.candidates.clone(),
                    probe: self.probe.clone(),
                    progress: self.progress.clone(),
                    run: self.run.clone(),
                    legacy_ids: std::collections::BTreeSet::new(),
                    legacy_bytes: 0,
                };
                async move {
                    let limits = read.limits;
                    let result = read.body_at(client, id, expect).await;
                    (result, read, limits)
                }
            }))
            .buffered(chunk.len())
            .collect::<Vec<_>>()
            .await;
            for (result, read, limits) in results {
                self.limits.requests = self
                    .limits
                    .requests
                    .checked_sub(limits.requests - read.limits.requests)
                    .ok_or(Error::Limit("request"))?;
                self.limits.decoded_bytes = self
                    .limits
                    .decoded_bytes
                    .checked_sub(limits.decoded_bytes - read.limits.decoded_bytes)
                    .ok_or(Error::Limit("decoded byte"))?;
                self.network_bytes += read.network_bytes;
                for id in read.legacy_ids {
                    self.retain_id(id)?;
                }
                output.push(result);
            }
            at += width;
        }
        Ok(output)
    }

    fn check(&self) -> Result<(), Error> {
        if self.cancel.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Charges each distinct candidate ID once.
    fn retain_id(&mut self, id: String) -> Result<(), Error> {
        if self.legacy_ids.contains(&id) {
            return Ok(());
        }
        let bytes = id
            .len()
            .checked_add(128)
            .ok_or(Error::Limit("candidate identity"))?;
        self.metadata(bytes)?;
        self.legacy_bytes += bytes;
        self.legacy_ids.insert(id);
        Ok(())
    }

    fn metadata(&mut self, bytes: usize) -> Result<(), Error> {
        let available = self.limits.memory_bytes.saturating_sub(self.scratch);
        if bytes > available {
            return Err(Error::Memory {
                required: bytes,
                available,
            });
        }
        self.limits.memory_bytes -= bytes;
        Ok(())
    }

    fn scratch(&mut self, bytes: usize) -> Result<(), Error> {
        if bytes > self.limits.memory_bytes {
            return Err(Error::Memory {
                required: bytes,
                available: self.limits.memory_bytes,
            });
        }
        self.scratch = bytes;
        Ok(())
    }

    fn comparison(&mut self) -> Result<(), Error> {
        self.check()?;
        self.limits.comparisons = self
            .limits
            .comparisons
            .checked_sub(1)
            .ok_or(Error::Limit("comparison"))?;
        Ok(())
    }

    async fn body(&mut self, client: &Client, id: &str) -> Result<Body, Error> {
        self.body_at(client, id, None).await
    }

    async fn body_at(
        &mut self,
        client: &Client,
        id: &str,
        expect: Option<Expect>,
    ) -> Result<Body, Error> {
        self.check()?;
        let local = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(Error::Cancelled),
            result = client.repaired(id, expect) => result,
        };
        // A repair that storage could not read is no evidence of loss: a provider failure
        // after it reports the outage, never a missing article.
        let mut outage = false;
        match local {
            Ok(Some(body)) => return Ok(body),
            Ok(None) => {}
            // A damaged local repair must not hide a provider's copy of this article.
            Err(error) => {
                outage = matches!(error, infinidysk_nntp::Error::RepairUnavailable);
                tracing::debug!(reason = %error, "a stored repair cannot be read; asking providers");
            }
        }
        let candidate = self
            .candidates
            .as_ref()
            .and_then(|lookup| lookup(infinidysk_nntp::RepairKey::Article(id)));
        if let Some(read) = candidate {
            let body = tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Err(Error::Cancelled),
                result = read => result,
            };
            match body {
                Ok(Some(body)) => {
                    if body.data.is_empty() || body.data.len() > MAX_DECODED_LEN {
                        return Err(Error::Limit("candidate article"));
                    }
                    if expect.is_none_or(|expected| expected.admits_body(&body)) {
                        self.retain_id(id.to_owned())?;
                        return Ok(body);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    outage |= matches!(error, infinidysk_nntp::Error::RepairUnavailable);
                    tracing::debug!(reason = %error, "a legacy repair cannot be read; asking providers");
                }
            }
        }
        self.provider(client, id, expect, outage, &[]).await
    }

    async fn provider(
        &mut self,
        client: &Client,
        id: &str,
        expect: Option<Expect>,
        outage: bool,
        except: &[u16],
    ) -> Result<Body, Error> {
        self.limits.requests = self
            .limits
            .requests
            .checked_sub(1)
            .ok_or(Error::Limit("request"))?;
        if self.limits.decoded_bytes < MAX_DECODED_LEN as u64 {
            return Err(Error::Limit("decoded byte"));
        }
        let result = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(Error::Cancelled),
            result = client.provider_body_placed_within(id, Workload::Health, self.probe.as_ref(), self.run.as_ref(), Some(expect.unwrap_or_else(Expect::discovery)), except) => result,
        };
        // The run's limit: no verdict on the article, like the decoded-byte limit.
        if matches!(result, Err(infinidysk_nntp::Error::BudgetSpent)) {
            return Err(Error::Limit("provider download"));
        }
        if let Some(progress) = &self.progress {
            progress.finish(
                except.is_empty()
                    && !outage
                    && matches!(result, Err(infinidysk_nntp::Error::NotFound)),
            );
        }
        let bytes = match &result {
            Ok(body) => body.data.len().min(MAX_DECODED_LEN),
            Err(infinidysk_nntp::Error::NoRange(p)) => p.data.len().min(MAX_DECODED_LEN),
            Err(infinidysk_nntp::Error::NotFound) => 0,
            Err(_) => MAX_DECODED_LEN,
        };
        self.limits.decoded_bytes = self
            .limits
            .decoded_bytes
            .checked_sub(bytes as u64)
            .ok_or(Error::Limit("decoded byte"))?;
        if result.is_ok() || matches!(result, Err(infinidysk_nntp::Error::NoRange(_))) {
            self.network_bytes += bytes as u64;
        }
        if result
            .as_ref()
            .is_ok_and(|body| body.data.len() > MAX_DECODED_LEN)
        {
            return Err(Error::Source(infinidysk_nntp::Error::TooLarge));
        }
        result.map_err(|error| {
            if expect.is_some() && matches!(error, infinidysk_nntp::Error::Unresolved) && !outage {
                return Error::Unavailable("Could not verify multipart article positions.");
            }
            Error::Source(
                if outage && !matches!(error, infinidysk_nntp::Error::NoRange(_)) {
                    infinidysk_nntp::Error::RepairUnavailable
                } else {
                    error
                },
            )
        })
    }
}

// PAR2 packets provide their own integrity checks. A missing part or a
// numbering discontinuity must end the current packet before feeding more bytes.
#[derive(Default)]
struct PacketRun {
    file: Option<u64>,
    total: Option<u32>,
    next: Option<u64>,
}

impl PacketRun {
    fn split(&self, result: &Result<Body, Error>) -> bool {
        result
            .as_ref()
            .is_ok_and(|b| self.next.is_some_and(|end| end != b.offset))
    }

    fn read(
        &mut self,
        result: Result<Body, Error>,
        number: i64,
    ) -> Result<(bytes::Bytes, bool), Error> {
        let (data, size, part, total) = match result {
            Ok(b) => {
                // Explicit ranges can be correct even when the file size is wrong.
                self.next = b.offset.checked_add(b.data.len() as u64);
                if b.offset == 0
                    && b.total.unwrap_or(1) == 1
                    && b.part.unwrap_or(1) == 1
                    && b.file_size == b.data.len() as u64
                {
                    *self = Self::default();
                }
                return Ok((b.data, b.offset == 0));
            }
            Err(Error::Source(infinidysk_nntp::Error::NoRange(p))) => {
                (p.data, p.file_size, Some(p.part), p.total)
            }
            Err(e) => return Err(e),
        };
        let bad = || Error::Source(infinidysk_nntp::Error::Unresolved);
        if self.file.is_some_and(|f| f != size)
            || self.total.zip(total).is_some_and(|(a, b)| a != b)
            || part.map(i64::from) != Some(number)
        {
            return Err(bad());
        }
        let begin = self.next.or_else(|| (number == 1).then_some(0));
        self.file = Some(size);
        self.total = self.total.or(total);
        if let Some(at) = begin {
            let end = at
                .checked_add(data.len() as u64)
                .filter(|end| *end <= size)
                .ok_or_else(bad)?;
            if self.total.is_some() && self.total == part && end != size {
                return Err(bad());
            }
            self.next = Some(end);
        }
        Ok((data, begin == Some(0)))
    }
}

fn layout_bytes(articles: &[Article], checked: &[bool]) -> Result<usize, Error> {
    let mut total = checked.len();
    for article in articles {
        total = total
            .checked_add(size_of::<Article>())
            .and_then(|bytes| bytes.checked_add(article.id.as_ref().map_or(0, String::len)))
            .ok_or(Error::Limit("metadata"))?;
    }
    Ok(total)
}

fn snapshot(
    nzb: &nzb::Nzb,
    set: &RepairSet<'_>,
    limits: Limits,
    cancel: CancellationToken,
) -> Result<(Vec<File>, Vec<bool>, usize, Budget), Error> {
    let mut budget = Budget {
        limits,
        scratch: 0,
        cancel,
        network_bytes: 0,
        source: None,
        candidates: None,
        probe: None,
        progress: None,
        run: None,
        legacy_ids: std::collections::BTreeSet::new(),
        legacy_bytes: 0,
    };
    // Conservatively covers per-source working metadata while resolution runs.
    let mut sources_bytes = set
        .sources()
        .len()
        .checked_mul(256)
        .and_then(|bytes| bytes.checked_add(nzb.files.len()))
        .ok_or(Error::Limit("metadata"))?;
    budget.metadata(sources_bytes)?;
    let mut repeated = vec![false; nzb.files.len()];
    let mut ids = std::collections::HashMap::new();
    let mut ids_bytes = 0usize;
    for (file_index, file) in nzb.files.iter().enumerate() {
        budget.check()?;
        for segment in &file.segments {
            // Borrowed ID, owner index and hash table growth.
            budget.metadata(64)?;
            ids_bytes = ids_bytes.checked_add(64).ok_or(Error::Limit("metadata"))?;
            ids.try_reserve(1).map_err(|_| Error::Allocation)?;
            if let Some(owner) = ids.insert(segment.id.as_str(), file_index) {
                if owner != file_index {
                    return Err(Error::Ambiguous(
                        "article IDs must belong uniquely to one posted file",
                    ));
                }
                repeated[file_index] = true;
            }
        }
    }
    drop(ids);
    budget.refund(ids_bytes);
    for source in set.sources() {
        let extra = source
            .file
            .slices
            .len()
            .checked_mul(size_of::<infinidysk_par2::Slice>())
            .and_then(|bytes| bytes.checked_add(source.file.name.len()))
            .ok_or(Error::Limit("metadata"))?;
        budget.metadata(extra)?;
        sources_bytes = sources_bytes
            .checked_add(extra)
            .ok_or(Error::Limit("metadata"))?;
    }
    let sources = set
        .sources()
        .iter()
        .map(|source| source.file.clone())
        .collect();
    Ok((sources, repeated, sources_bytes, budget))
}

/// Stops source resolution once no later posting can complete the recovery set.
struct Early<'a> {
    limit: usize,
    /// Every source has slice checksums, so the slice pass applies the limit.
    checksums: bool,
    files: &'a [nzb::File],
    sources: &'a [File],
    /// Proven missing slices of each source's selected layout; `None` without one.
    layouts: Vec<Option<usize>>,
    /// The sum of `layouts`.
    damage: usize,
    /// Each posting's NZB-declared article bytes. Only orders probes; never proof.
    declared: Vec<u64>,
    /// What a probe learned about each later posting.
    probed: Vec<Probed>,
    /// The posting being read.
    file: usize,
    /// Trigger kinds already judged unable to stop while `file` is read. Within one
    /// posting the selected layouts do not change, so the same kind gets the same answer.
    settled: u8,
}

#[derive(Clone, Copy)]
enum Probed {
    Not,
    /// The read failed; the posting stays a candidate.
    Unknown,
    /// The yEnc file length the posting claims.
    Length(u64),
}

enum Trigger {
    /// The current posting cannot give its source a layout. Callers check that no
    /// earlier posting gave one, so the source counts as needed.
    Lost,
    /// Proven missing slices changed. Carries the current posting's source and slices.
    Damage(Option<(usize, usize)>),
}

impl Trigger {
    /// One bit per kind with its own targets, for `Early::settled`.
    const fn kind(&self) -> u8 {
        match self {
            Self::Lost => 1,
            Self::Damage(None) => 2,
            Self::Damage(Some((_, 0))) => 4,
            Self::Damage(Some(_)) => 8,
        }
    }
}

impl<'a> Early<'a> {
    /// Per posting: `probed`, `declared` and a probe candidate. Per source: `layouts`
    /// and a needed length.
    fn bytes(files: usize, sources: usize) -> Result<usize, Error> {
        files
            .checked_mul(size_of::<Probed>() + size_of::<u64>() + size_of::<(u64, usize)>())
            .zip(sources.checked_mul(size_of::<Option<usize>>() + size_of::<u64>()))
            .and_then(|(files, sources)| files.checked_add(sources))
            .ok_or(Error::Limit("metadata"))
    }

    /// Callers charge `Early::bytes` first.
    fn new(limit: usize, checksums: bool, files: &'a [nzb::File], sources: &'a [File]) -> Self {
        Self {
            limit,
            checksums,
            files,
            sources,
            layouts: vec![None; sources.len()],
            damage: 0,
            declared: files
                .iter()
                .map(|file| {
                    file.segments
                        .iter()
                        .map(|segment| u64::from(segment.bytes))
                        .sum()
                })
                .collect(),
            probed: vec![Probed::Not; files.len()],
            file: 0,
            settled: 0,
        }
    }

    /// Moves to the next posting.
    const fn reading(&mut self, file: usize) {
        self.file = file;
        self.settled = 0;
    }

    /// Records the proven missing slices of a source's selected layout.
    fn select(&mut self, source: usize, slices: usize) {
        let previous = self.layouts[source].replace(slices).unwrap_or(0);
        self.damage = self.damage.saturating_sub(previous).saturating_add(slices);
    }

    /// Whether resolution can stop. Each posting gives at most one source a layout, so the
    /// set cannot succeed when fewer later postings could still post a needed source than
    /// there are sources that need one. A lost source needs a posting. Proven missing
    /// slices over the limit need one more posting, to replace a damaged one.
    ///
    /// A later posting is ruled out only by proof: the yEnc file length of its first
    /// part matches no needed source, so `observe` would stop at that part as well.
    /// Probes read that part, only once the counts are known to decide, and stop when
    /// they do or when the postings left to probe cannot decide.
    /// `reserved`: the caller holds an idle article allowance a probe can use.
    async fn stop(
        &mut self,
        client: &Client,
        budget: &mut Budget,
        trigger: Trigger,
        reserved: bool,
    ) -> Result<bool, Error> {
        let kind = trigger.kind();
        let (current, mut required) = match trigger {
            Trigger::Lost => (None, 0),
            Trigger::Damage(current) => {
                let damage = self
                    .damage
                    .saturating_add(current.map_or(0, |(_, slices)| slices));
                if !self.checksums || damage <= self.limit {
                    return Ok(false);
                }
                (current, 1)
            }
        };
        if self.settled & kind != 0 {
            return Ok(false);
        }
        budget.check()?;
        let replace = required > 0;
        let mut targets = Vec::new();
        for (index, source) in self.sources.iter().enumerate() {
            let (selected, damaged) = match current {
                Some((at, slices)) if at == index => (true, slices > 0),
                _ => (
                    self.layouts[index].is_some(),
                    self.layouts[index].is_some_and(|slices| slices > 0),
                ),
            };
            let unresolved = source.length > 0 && !selected;
            required += usize::from(unresolved);
            if unresolved || (replace && damaged) {
                targets.push(source.length);
            }
        }
        targets.sort_unstable();
        targets.dedup();
        let mut useful = 0_usize;
        // Unprobed candidates, furthest declared size from any target first: those are
        // the likeliest to be ruled out.
        let mut unprobed = Vec::new();
        for file in self.file + 1..self.files.len() {
            if self.excluded(file, &targets) {
                continue;
            }
            useful += 1;
            if matches!(self.probed[file], Probed::Not) {
                unprobed.push((distance(&targets, self.declared[file]), file));
            }
        }
        // Each probe can rule out at most one posting.
        let mut needed = (useful + 1).saturating_sub(required);
        if needed > 0 && unprobed.len() >= needed {
            unprobed.sort_unstable_by_key(|&(distance, file)| (std::cmp::Reverse(distance), file));
            for (index, &(_, file)) in unprobed.iter().enumerate() {
                if needed == 0 || unprobed.len() - index < needed {
                    break;
                }
                let Some(probed) = self.probe(client, budget, file, reserved).await? else {
                    break;
                };
                self.probed[file] = probed;
                if self.excluded(file, &targets) {
                    useful -= 1;
                    needed -= 1;
                }
            }
        }
        let stop = useful < required;
        if stop {
            tracing::debug!(
                file = self.file,
                required,
                useful,
                "no later posting can complete the PAR2 recovery set"
            );
        } else {
            self.settled |= kind;
        }
        Ok(stop)
    }

    /// `targets` is sorted.
    fn excluded(&self, file: usize, targets: &[u64]) -> bool {
        matches!(self.probed[file], Probed::Length(length) if targets.binary_search(&length).is_err())
    }

    /// The yEnc file length a later posting claims, from the part `observe` reads first.
    /// Unknown is not "no": a read that fails leaves the posting a candidate. `None`:
    /// the budget cannot afford another read, so probing ends.
    ///
    /// A probe is not charged to the request or decoded byte limits. If resolution goes
    /// on, it reads this part again and that read is charged, so the job keeps the
    /// allowance it has without the early stop. Probes are bounded by one per later
    /// posting per attempt.
    /// ponytail: on a path where a later posting can still rescue the set, the provider
    /// serves each probed part twice; holding the probed body for that read would save
    /// one read per posting, at the cost of evicting it under memory pressure.
    async fn probe(
        &self,
        client: &Client,
        budget: &mut Budget,
        file: usize,
        reserved: bool,
    ) -> Result<Option<Probed>, Error> {
        let segments = &self.files[file].segments;
        // `Slots::new` refuses such a posting before reading it.
        if segments.iter().any(|segment| segment.number < 1) {
            return Ok(Some(Probed::Unknown));
        }
        let Some(segment) = segments.iter().min_by_key(|segment| segment.number) else {
            return Ok(Some(Probed::Unknown));
        };
        let (requests, decoded) = (budget.limits.requests, budget.limits.decoded_bytes);
        if requests == 0 || decoded < MAX_DECODED_LEN as u64 {
            return Ok(None);
        }
        if !reserved && budget.metadata(MAX_DECODED_LEN).is_err() {
            return Ok(Some(Probed::Unknown));
        }
        let result = budget.body(client, &segment.id).await;
        if !reserved {
            budget.refund(MAX_DECODED_LEN);
        }
        budget.limits.requests = requests;
        budget.limits.decoded_bytes = decoded;
        match result {
            Ok(body) => Ok(Some(Probed::Length(body.file_size))),
            Err(Error::Cancelled) => Err(Error::Cancelled),
            // An unplaced numbered copy cannot rule out another provider's
            // length. Leave the posting for the budgeted survivor search.
            Err(_) => Ok(Some(Probed::Unknown)),
        }
    }
}

/// Distance from `bytes` to the nearest of the sorted `targets`.
fn distance(targets: &[u64], bytes: u64) -> u64 {
    let at = targets.partition_point(|&target| target < bytes);
    let above = targets.get(at).map(|&target| target - bytes);
    let below = at
        .checked_sub(1)
        .and_then(|below| targets.get(below))
        .map(|&target| bytes - target);
    above.into_iter().chain(below).min().unwrap_or(u64::MAX)
}

/// What one posting is to the recovery set.
enum Observed {
    /// A layout of this protected source, whether the whole-file hash verified it, and
    /// which of its slices matched their checksums.
    Source(usize, Vec<Article>, bool, Vec<bool>),
    /// The listed order disagrees with the posted parts. Retry once by decoded range.
    Reorder,
    /// Not a protected source of this set.
    Other,
    /// No later posting can complete the set; resolution ends with this error.
    Stop(Error),
}

/// The source the 16 KiB prefix proved, unless a stored proof names another.
fn proven(identity: &Identity<'_>, stored: Option<usize>) -> Option<usize> {
    identity
        .proven()
        .filter(|&source| stored.is_none_or(|stored| stored == source))
}

#[allow(clippy::too_many_arguments)] // Independent resolution inputs plus the optional early stop.
async fn run(
    client: &Client,
    files: &[nzb::File],
    repeated: &[bool],
    sources: &[File],
    size: usize,
    set_id: Id,
    metadata: Option<&infinidysk_core::FileMeta>,
    mut early: Option<Early<'_>>,
    budget: &mut Budget,
    step: Option<&PhaseProgress>,
) -> Result<Vec<Layout>, Error> {
    let mut resolved: Vec<Option<Layout>> = (0..sources.len()).map(|_| None).collect();
    let mut reason = "a protected source could not be identified; surviving checksums or trusted stored metadata are needed";
    for (file, candidate) in files.iter().enumerate() {
        complete(step, file);
        budget.check()?;
        budget.scratch(0)?;
        let memory = budget.limits.memory_bytes;
        let legacy = budget.legacy_bytes;
        if let Some(early) = &mut early {
            early.reading(file);
        }
        let mut reorder = repeated[file];
        let result = loop {
            let result = observe(
                client,
                candidate,
                sources,
                size,
                set_id,
                metadata,
                early.as_mut(),
                budget,
                reorder,
            )
            .await;
            // Only retained candidate IDs survive a discarded observation.
            budget.scratch(0)?;
            budget.limits.memory_bytes = memory;
            budget.metadata(budget.legacy_bytes - legacy)?;
            if !matches!(result, Ok(Observed::Reorder)) || reorder {
                break result;
            }
            reorder = true;
        };
        match result {
            Ok(Observed::Source(source, articles, verified, checked)) => {
                // A posting that passed the whole-file hash wins over one that matched
                // only by prefix; two of the same standing stay ambiguous.
                match &resolved[source] {
                    Some(previous) if previous.verified && !verified => continue,
                    Some(previous) if previous.verified || !verified => {
                        return Err(Error::Ambiguous(
                            "multiple posted files match one protected source",
                        ));
                    }
                    // The replaced layout's charge was admitted, so it cannot overflow.
                    Some(previous) => {
                        let old = layout_bytes(&previous.articles, &previous.checked)
                            .expect("replaced layout was admitted");
                        budget.refund(old);
                    }
                    None => {}
                }
                budget.metadata(layout_bytes(&articles, &checked)?)?;
                let missing = missing_slices(&articles, size as u64);
                resolved[source] = Some(Layout {
                    source,
                    file,
                    set_id,
                    file_id: sources[source].id,
                    articles,
                    repeated: repeated[file],
                    verified,
                    checked,
                });
                if let Some(early) = &mut early {
                    early.select(source, missing);
                    if early
                        .stop(client, budget, Trigger::Damage(None), false)
                        .await?
                    {
                        return Err(Error::Limit(SLICE_LIMIT));
                    }
                }
            }
            Ok(Observed::Reorder) => {
                return Err(Error::Changed("article order changed during repair"));
            }
            Ok(Observed::Other) => {}
            Err(Error::Unavailable(message)) => reason = message,
            Ok(Observed::Stop(error)) | Err(error) => return Err(error),
        }
    }
    complete(step, files.len());
    if sources
        .iter()
        .zip(&resolved)
        .any(|(source, layout)| source.length > 0 && layout.is_none())
    {
        return Err(Error::Unavailable(reason));
    }
    Ok(resolved.into_iter().flatten().collect())
}

fn unique_source(sources: &[File], length: Option<u64>) -> Option<usize> {
    let mut matches = sources
        .iter()
        .enumerate()
        .filter(|(_, f)| Some(f.length) == length);
    match (matches.next(), matches.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
}

// A numbered survivor needs independent slice evidence before it can affect
// the layout. Identity still checks the source, including any missing prefix.
async fn survivor(
    client: &Client,
    id: &str,
    expected: Option<Expect>,
    mut result: Result<Body, Error>,
    sources: &[File],
    size: usize,
    budget: &mut Budget,
) -> Result<Body, Error> {
    use infinidysk_nntp::Error as ReadError;
    let unknown = || Error::Unavailable("Could not verify multipart article positions.");
    let mut rejected = Vec::new();
    while let Err(Error::Source(ReadError::NoRange(part))) = result {
        let start = u64::from(part.part - 1)
            .checked_mul(size as u64)
            .ok_or_else(unknown)?;
        if expected.is_none_or(|e| e.admits(start, part.data.len() as u64)) {
            for file in sources {
                budget.comparison()?;
                if file.length == part.file_size
                    && let Some(e) = Expect::at(start).source(file, size)
                    && let Ok(body) = part.clone().place(e)
                {
                    return Ok(body);
                }
            }
        }
        rejected.push(part.provider);
        drop(part);
        result = budget
            .provider(
                client,
                id,
                expected.map(Expect::discover_at),
                false,
                &rejected,
            )
            .await;
    }
    // A miss after rejecting the first copy cannot prove a hole.
    match result {
        Err(Error::Source(ReadError::Unresolved)) => Err(unknown()),
        Err(Error::Source(
            ReadError::NotFound
            | ReadError::Yenc(_)
            | ReadError::CrcMismatch { .. }
            | ReadError::TooLarge
            | ReadError::Placement(_),
        )) if !rejected.is_empty() => Err(unknown()),
        other => other,
    }
}

#[allow(clippy::too_many_arguments)] // Independent resolution inputs plus the optional early stop.
async fn observe(
    client: &Client,
    file: &nzb::File,
    sources: &[File],
    size: usize,
    set_id: Id,
    metadata: Option<&infinidysk_core::FileMeta>,
    mut early: Option<&mut Early<'_>>,
    budget: &mut Budget,
    reorder: bool,
) -> Result<Observed, Error> {
    let mut slots = if reorder {
        Slots::placed(client, file, sources, size, budget).await?
    } else {
        Slots::new(file, budget)?
    };
    // A stored member can consist of just one shifted ID. Its old offset
    // cannot override fresh placement. Prove reordered sources from their bytes.
    let stored_source = if reorder {
        None
    } else {
        metadata::restore(metadata, &mut slots, sources, set_id, size, budget)?
    };
    let selected = if reorder {
        unique_source(sources, slots.length())
    } else {
        stored_source
    };
    let mut identity = Identity::new(sources, size, budget)?;
    if identity.checks_slices() {
        // Reserved before reads are admitted, so no body is fetched for a buffer that cannot fit.
        budget.scratch(size)?;
    }
    // The prefix first, so the read width fits what is left.
    budget.metadata(PREFIX)?;
    // Keep one body's worth of headroom above 1 concurrent read so a reply revealing a
    // larger `total` part count can still grow `Slots`. Any slice buffer is already
    // reserved in `budget.scratch` above.
    let (width, _fetch_reserved) = budget.admit_reads(client, MAX_DECODED_LEN)?;
    let mut prefix = Vec::new();
    let mut verifier = None;
    let mut intact = true;
    let mut numbered_slices = true;
    let mut length_checked = false;
    let mut offset = 0;
    let mut at = 0;
    // Proven missing slices and lost layout already judged, so each change is judged once.
    let mut judged = (0, false);
    while at < slots.len() {
        let end = (at + width).min(slots.len());
        let ids = (at..end)
            .filter_map(|i| {
                slots.id(i).map(|id| {
                    let expected = slots.expect(i).map(|e| {
                        selected
                            .and_then(|source| e.source(&sources[source], size))
                            .unwrap_or_else(|| e.discover_at())
                    });
                    (id, expected)
                })
            })
            .collect::<Vec<_>>();
        let results = budget.bodies(client, &ids).await?;
        let mut results = results.into_iter();
        for i in at..end {
            let Some(id) = slots.id(i) else {
                intact = false;
                verifier = None;
                prefix.clear();
                continue;
            };
            let result = results.next().expect("one result per requested article");
            match survivor(client, id, slots.expect(i), result, sources, size, budget).await {
                Ok(body) => {
                    if !length_checked
                        && !sources.iter().any(|source| source.length == body.file_size)
                    {
                        return Ok(Observed::Other);
                    }
                    length_checked = true;
                    if !reorder
                        && (body.part.is_some_and(|part| part as usize != i + 1)
                            || body
                                .total
                                .is_some_and(|total| (total as usize) < slots.len()))
                    {
                        return Ok(Observed::Reorder);
                    }
                    if let Err(error) = slots.observe(i, &body, budget) {
                        // This posting cannot give its proven source a layout. The rest
                        // of the batch is still held, so a probe needs its own allowance.
                        if matches!(error, Error::Unavailable(_))
                            && let Some(early) = early.as_deref_mut()
                            && let Some(source) = proven(&identity, stored_source)
                            && early.layouts[source].is_none()
                            && early.stop(client, budget, Trigger::Lost, false).await?
                        {
                            return Ok(Observed::Stop(error));
                        }
                        return Err(error);
                    }
                    numbered_slices &= body.inferred.is_some_and(|e| e.check.is_some())
                        && body.total.is_none()
                        && body.data.len() == size;
                    identity.feed(&body, budget)?;
                    if body.offset != offset {
                        intact = false;
                        verifier = None;
                        prefix.clear();
                    }
                    if intact {
                        if verifier.is_none()
                            && let Some(source) = identity.proven()
                        {
                            let file = &sources[source];
                            let mut check =
                                Verifier::new(file.length, file.hash, size as u64, &[])?;
                            if check
                                .push(&prefix, || budget.cancel.is_cancelled())
                                .is_err()
                            {
                                intact = false;
                            }
                            prefix.clear();
                            verifier = Some(check);
                        }
                        if let Some(check) = &mut verifier {
                            if check
                                .push(&body.data, || budget.cancel.is_cancelled())
                                .is_err()
                            {
                                intact = false;
                                verifier = None;
                            }
                        } else if prefix.len() + body.data.len() < PREFIX {
                            prefix.extend_from_slice(&body.data);
                        } else {
                            intact = false;
                            prefix.clear();
                        }
                    }
                    offset = body.offset + body.data.len() as u64;
                }
                Err(Error::Source(infinidysk_nntp::Error::Placement(_))) => {
                    if !reorder {
                        return Ok(Observed::Reorder);
                    }
                    return Err(Error::Changed("article layout changed"));
                }
                Err(Error::Source(infinidysk_nntp::Error::NotFound)) => {
                    slots.damage(i, Damage::Missing);
                    intact = false;
                    verifier = None;
                    prefix.clear();
                }
                Err(Error::Source(
                    infinidysk_nntp::Error::Yenc(_)
                    | infinidysk_nntp::Error::CrcMismatch { .. }
                    | infinidysk_nntp::Error::TooLarge,
                )) => {
                    slots.damage(i, Damage::Corrupt);
                    intact = false;
                    verifier = None;
                    prefix.clear();
                }
                Err(error) => return Err(error),
            }
        }
        at = end;
        slots.advance(end, size as u64);
        // The fetch allowance is idle between batches, so a probe can use it.
        if let Some(early) = early.as_deref_mut()
            && let Some(source) = proven(&identity, stored_source)
            && early.layouts[source].is_none()
            && slots
                .length()
                .is_none_or(|length| length == sources[source].length)
        {
            let judging = (slots.missing_slices(), slots.ambiguous());
            if judging != judged {
                judged = judging;
                let (trigger, error) = if judging.1 {
                    (Trigger::Lost, Error::Unavailable(ADJACENT))
                } else {
                    (
                        Trigger::Damage(Some((source, judging.0))),
                        Error::Limit(SLICE_LIMIT),
                    )
                };
                if early.stop(client, budget, trigger, true).await? {
                    return Ok(Observed::Stop(error));
                }
            }
        }
    }
    let observed = identity.finish(stored_source, budget)?;
    if let (Some(stored), Some((observed, _))) = (stored_source, &observed)
        && stored != *observed
    {
        return Err(Error::Changed(
            "stored source identity disagrees with PAR2 observations",
        ));
    }
    let Some((source, checked)) =
        observed.or_else(|| stored_source.map(|i| (i, vec![false; sources[i].slices.len()])))
    else {
        return Ok(Observed::Other);
    };
    let verified = verifier
        .is_some_and(|verifier| intact && verifier.finish(|| budget.cancel.is_cancelled()).is_ok());
    budget.check()?;
    // A missing last entry leaves no gap in the NZB numbering. Restore
    // exactly one trailing range only after identifying the source and
    // checking every preceding numbered article against its own slice.
    let length = sources[source].length;
    let n = slots.len();
    if intact
        && numbered_slices
        && n > 0
        && checked.len() == n + 1
        && checked[..n].iter().all(|&ok| ok)
        && (1..=size as u64).contains(&length.saturating_sub(offset))
    {
        slots.grow(n + 1, budget)?;
        slots.remember(n, offset..length)?;
    }
    let articles = match slots.finish(length) {
        Ok(articles) => articles,
        Err(error) => {
            // Identity is settled even when the first article was unavailable. No body
            // is held, so a probe can use the idle fetch allowance.
            if matches!(error, Error::Unavailable(_))
                && let Some(early) = early
                && early.layouts[source].is_none()
                && early.stop(client, budget, Trigger::Lost, true).await?
            {
                return Ok(Observed::Stop(error));
            }
            return Err(error);
        }
    };
    Ok(Observed::Source(
        source,
        articles,
        verified && checked.iter().all(|checked| *checked),
        checked,
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use infinidysk_nntp::{Body, Client, RepairKey, RepairLookup};
    use tokio_util::sync::CancellationToken;

    use super::{Budget, Limits};

    #[test]
    fn probe_order_measures_the_nearest_needed_length() {
        assert_eq!(super::distance(&[10, 100], 40), 30);
        assert_eq!(super::distance(&[10, 100], 5), 5);
        assert_eq!(super::distance(&[10, 100], 150), 50);
        assert_eq!(super::distance(&[10, 100], 100), 0);
        assert_eq!(super::distance(&[], 7), u64::MAX);
    }

    #[test]
    fn a_cancelled_par2_computation_is_a_cancellation() {
        assert!(matches!(
            super::Error::from(infinidysk_par2::Error::Cancelled),
            super::Error::Cancelled
        ));
    }

    #[tokio::test]
    async fn concurrent_candidate_reads_fit_where_serial_reads_fit() {
        let lookup: RepairLookup = Box::new(|key| {
            matches!(key, RepairKey::Article(_)).then(|| {
                Box::pin(async {
                    Ok(Some(Body {
                        provider: None,
                        inferred: None,
                        announced: 1,
                        data: bytes::Bytes::from_static(b"x"),
                        offset: 0,
                        file_size: 1,
                        part: None,
                        total: None,
                    }))
                }) as _
            })
        });
        let ids = ["a@test", "bb@test"];
        // Both candidate charges fit, but half of the allowance does not hold the longer one.
        let memory = ids.iter().map(|id| id.len() + 128).sum();
        let mut budget = Budget {
            limits: Limits {
                requests: 2,
                decoded_bytes: 2 * infinidysk_nntp::MAX_DECODED_LEN as u64,
                memory_bytes: memory,
                comparisons: 0,
                retained_bytes: 0,
            },
            scratch: 0,
            cancel: CancellationToken::new(),
            network_bytes: 0,
            source: None,
            candidates: Some(Arc::new(lookup)),
            probe: None,
            progress: None,
            run: None,
            legacy_ids: std::collections::BTreeSet::new(),
            legacy_bytes: 0,
        };
        let reads = budget
            .bodies(&Client::new([]), &ids.map(|id| (id, None)))
            .await
            .unwrap();
        assert!(reads.iter().all(Result::is_ok), "{reads:?}");
        assert_eq!(budget.limits.memory_bytes, 0);
        assert_eq!(budget.legacy_ids.len(), 2);
    }
}
