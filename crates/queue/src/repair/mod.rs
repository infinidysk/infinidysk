//! Read-only matching of complete posted files to PAR2 recovery sources.

mod execute;
mod identity;
mod layout;
mod metadata;

pub use execute::{Execution, check_release_size, execute};
pub use metadata::{VerifiedSource, refresh_metadata, refresh_metadata_bounded};

/// PAR2 classification recorded during discovery so supplemental recovery skips
/// positively non-PAR2 postings and tries target-set volumes before unknown or other sets.
#[derive(Default)]
pub struct ParityFiles {
    non_parity: HashSet<usize>,
    sets: std::collections::HashMap<usize, Id>,
}

impl ParityFiles {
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
    let mut budget = Budget {
        limits,
        scratch: 0,
        cancel: cancel.clone(),
        network_bytes: 0,
        source: context.source,
        candidates: context.candidates,
        probe: context.probe,
        progress: context.progress,
        legacy_ids: std::collections::BTreeSet::new(),
        legacy_bytes: 0,
    };
    budget.scratch(MAX_DECODED_LEN)?;
    let (reader, parity) = read_parity(client, nzb, &mut budget).await?;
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

async fn read_parity(
    client: &Client,
    nzb: &nzb::Nzb,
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
    let result = read_volumes(client, order, budget).await?;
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
    budget: &mut Budget,
) -> Result<(infinidysk_par2::Reader, ParityFiles), Error> {
    // Discovery keeps some recovery rows, since a provider may not serve them again, but
    // redundant volumes must not crowd out the metadata of a set read later.
    let mut reader = infinidysk_par2::Reader::with_recovery_limit(budget.available() / 4);
    let mut found_files = ParityFiles::default();
    // Bytes of `reader` and `found_files` already charged to the budget.
    let mut charged = 0;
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
        // The set this file's packets belong to; another set's metadata must not
        // end its read or stand in for its index.
        let start = reader.buffered();
        for segment in &file.segments {
            // A part missing from the NZB is a gap: packets must not span it.
            if previous.is_some_and(|number: i64| segment.number != number.saturating_add(1)) {
                end_volume(&mut reader, budget, &mut charged)?;
                classified |= !head.is_empty();
                at_file_start = false;
                head.clear();
            }
            previous = Some(segment.number);
            if classified && !parity {
                break;
            }
            let body = match budget.body(client, &segment.id).await {
                Ok(body) => body,
                Err(Error::Limit(_)) if probe => return Ok((reader, found_files)),
                Err(Error::Source(
                    infinidysk_nntp::Error::NotFound
                    | infinidysk_nntp::Error::Yenc(_)
                    | infinidysk_nntp::Error::TooLarge
                    | infinidysk_nntp::Error::CrcMismatch { .. }
                    | infinidysk_nntp::Error::Placement(_),
                )) => {
                    end_volume(&mut reader, budget, &mut charged)?;
                    classified |= !head.is_empty();
                    at_file_start = false;
                    head.clear();
                    continue;
                }
                Err(error) => return Err(error),
            };
            let data = body.data.as_ref();
            if !parity && !classified {
                // Only an uninterrupted prefix beginning at byte 0 of the file can prove
                // the posting is not PAR2; a missing or skipped first article leaves it
                // uncertain so supplemental recovery may still inspect it later.
                let contiguous_start = at_file_start && body.offset == head.len() as u64;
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
        for segment in &file.segments {
            if previous.is_some_and(|number: i64| segment.number != number.saturating_add(1)) {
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
            let body = match budget.body(client, &segment.id).await {
                Ok(body) => body,
                Err(Error::Source(
                    infinidysk_nntp::Error::NotFound
                    | infinidysk_nntp::Error::Yenc(_)
                    | infinidysk_nntp::Error::TooLarge
                    | infinidysk_nntp::Error::CrcMismatch { .. }
                    | infinidysk_nntp::Error::Placement(_),
                )) => {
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
            let data = body.data.as_ref();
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
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use futures_util::{StreamExt as _, stream};
use infinidysk_nntp::{Body, Client, MAX_DECODED_LEN, Workload};
use infinidysk_par2::{File, Id, RepairSet, Verifier};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::nzb;
use identity::Identity;
use layout::Slots;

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
}

/// Completed provider read requests and definitive misses, including cached misses and repeated reads.
#[derive(Default)]
pub struct Progress(Mutex<(u64, u64)>);

impl Progress {
    pub fn requests(&self) -> (u64, u64) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn finish(&self, missing: bool) {
        let mut counts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        counts.0 += 1;
        counts.1 += u64::from(missing);
    }
}

/// Per-call work bounds. Caller-owned NZB/PAR2 buffers and NNTP transport buffers are separate.
#[derive(Clone, Copy)]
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

#[derive(Debug)]
pub struct Layout {
    source: usize,
    file: usize,
    set_id: Id,
    file_id: Id,
    articles: Vec<Article>,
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
        Context::default(),
        cancel,
    )
    .await
    .map(|(layouts, _)| layouts)
}

async fn resolve_budget(
    client: &Arc<Client>,
    nzb: Arc<nzb::Nzb>,
    set: &RepairSet<'_>,
    limits: Limits,
    context: Context,
    cancel: &CancellationToken,
) -> Result<(Vec<Layout>, Budget), Error> {
    let cancel = cancel.child_token();
    let _stop = cancel.clone().drop_guard();
    let permit = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::Cancelled),
        permit = Arc::clone(&RESOLUTION).acquire_owned() =>
            permit.expect("source resolution semaphore is never closed"),
    };
    let (sources, sources_bytes, mut budget) = snapshot(&nzb, set, limits, cancel.clone())?;
    budget.candidates = context.candidates;
    budget.probe = context.probe;
    budget.progress = context.progress;
    budget.source = context.source;
    let metadata = context.metadata;
    let client = Arc::clone(client);
    let size = set.slice_size();
    let set_id = set.id();
    let runtime = tokio::runtime::Handle::current();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let layouts = runtime.block_on(run(
            &client,
            &nzb.files,
            &sources,
            size,
            set_id,
            metadata.as_deref(),
            &mut budget,
        ))?;
        drop(sources);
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
    legacy_ids: std::collections::BTreeSet<String>,
    /// Charged bytes of `legacy_ids`.
    legacy_bytes: usize,
}

impl Budget {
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
        ids: &[&str],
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
            let results = stream::iter(chunk.iter().map(|id| {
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
                    legacy_ids: std::collections::BTreeSet::new(),
                    legacy_bytes: 0,
                };
                async move {
                    let limits = read.limits;
                    let result = read.body(client, id).await;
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
        self.check()?;
        let local = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(Error::Cancelled),
            result = client.repaired(id, None) => result,
        };
        match local {
            Ok(Some(body)) => return Ok(body),
            Ok(None) => {}
            // A damaged local repair must not hide a provider's copy of this article.
            Err(error) => {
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
                    self.retain_id(id.to_owned())?;
                    return Ok(body);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(reason = %error, "a legacy repair cannot be read; asking providers");
                }
            }
        }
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
            result = client.provider_body_with(id, Workload::Health, self.probe.as_ref(), None, None) => result,
        };
        if let Some(progress) = &self.progress {
            progress.finish(matches!(result, Err(infinidysk_nntp::Error::NotFound)));
        }
        let bytes = match &result {
            Ok(body) => body.data.len().min(MAX_DECODED_LEN),
            Err(infinidysk_nntp::Error::NotFound) => 0,
            Err(_) => MAX_DECODED_LEN,
        };
        self.limits.decoded_bytes = self
            .limits
            .decoded_bytes
            .checked_sub(bytes as u64)
            .ok_or(Error::Limit("decoded byte"))?;
        if result.is_ok() {
            self.network_bytes += bytes as u64;
        }
        if result
            .as_ref()
            .is_ok_and(|body| body.data.len() > MAX_DECODED_LEN)
        {
            return Err(Error::Source(infinidysk_nntp::Error::TooLarge));
        }
        result.map_err(Error::Source)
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
) -> Result<(Vec<File>, usize, Budget), Error> {
    let mut budget = Budget {
        limits,
        scratch: 0,
        cancel,
        network_bytes: 0,
        source: None,
        candidates: None,
        probe: None,
        progress: None,
        legacy_ids: std::collections::BTreeSet::new(),
        legacy_bytes: 0,
    };
    // Conservatively covers per-source working metadata while resolution runs.
    let mut sources_bytes = set
        .sources()
        .len()
        .checked_mul(256)
        .ok_or(Error::Limit("metadata"))?;
    budget.metadata(sources_bytes)?;
    let mut ids = HashSet::new();
    let mut ids_bytes = 0usize;
    for file in &nzb.files {
        budget.check()?;
        for segment in &file.segments {
            budget.metadata(32)?;
            ids_bytes = ids_bytes.checked_add(32).ok_or(Error::Limit("metadata"))?;
            ids.try_reserve(1).map_err(|_| Error::Allocation)?;
            if !ids.insert(segment.id.as_str()) {
                return Err(Error::Ambiguous(
                    "article IDs must belong uniquely to one posted part",
                ));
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
    Ok((sources, sources_bytes, budget))
}

async fn run(
    client: &Client,
    files: &[nzb::File],
    sources: &[File],
    size: usize,
    set_id: Id,
    metadata: Option<&infinidysk_core::FileMeta>,
    budget: &mut Budget,
) -> Result<Vec<Layout>, Error> {
    let mut resolved: Vec<Option<Layout>> = (0..sources.len()).map(|_| None).collect();
    let mut reason = "a protected source could not be identified; surviving checksums or trusted stored metadata are needed";
    for (file, candidate) in files.iter().enumerate() {
        budget.check()?;
        budget.scratch(0)?;
        let memory = budget.limits.memory_bytes;
        let legacy = budget.legacy_bytes;
        let result = observe(client, candidate, sources, size, set_id, metadata, budget).await;
        // Candidate buffers are gone; only successful output metadata and retained
        // candidate IDs remain live.
        budget.scratch(0)?;
        budget.limits.memory_bytes = memory;
        budget.metadata(budget.legacy_bytes - legacy)?;
        match result {
            Ok(Some((source, articles, verified, checked))) => {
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
                resolved[source] = Some(Layout {
                    source,
                    file,
                    set_id,
                    file_id: sources[source].id,
                    articles,
                    verified,
                    checked,
                });
            }
            Ok(None) => {}
            Err(Error::Unavailable(message)) => reason = message,
            Err(error) => return Err(error),
        }
    }
    if sources
        .iter()
        .zip(&resolved)
        .any(|(source, layout)| source.length > 0 && layout.is_none())
    {
        return Err(Error::Unavailable(reason));
    }
    Ok(resolved.into_iter().flatten().collect())
}

async fn observe(
    client: &Client,
    file: &nzb::File,
    sources: &[File],
    size: usize,
    set_id: Id,
    metadata: Option<&infinidysk_core::FileMeta>,
    budget: &mut Budget,
) -> Result<Option<(usize, Vec<Article>, bool, Vec<bool>)>, Error> {
    let mut slots = Slots::new(file, budget)?;
    let stored_source = metadata::restore(metadata, &mut slots, sources, set_id, size, budget)?;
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
    let mut length_checked = false;
    let mut offset = 0;
    let mut at = 0;
    while at < slots.len() {
        let end = (at + width).min(slots.len());
        let ids = (at..end).filter_map(|i| slots.id(i)).collect::<Vec<_>>();
        let results = budget.bodies(client, &ids).await?;
        let mut results = results.into_iter();
        for i in at..end {
            if slots.id(i).is_none() {
                intact = false;
                verifier = None;
                prefix.clear();
                continue;
            }
            match results.next().expect("one result per requested article") {
                Ok(body) => {
                    slots.observe(i, &body, budget)?;
                    // Slots holds every later body to this length.
                    if !length_checked {
                        if !sources.iter().any(|source| source.length == body.file_size) {
                            return Ok(None);
                        }
                        length_checked = true;
                    }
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
                Err(Error::Source(infinidysk_nntp::Error::NotFound)) => {
                    slots.damage(i, Damage::Missing);
                    intact = false;
                    verifier = None;
                    prefix.clear();
                }
                Err(Error::Source(
                    infinidysk_nntp::Error::Yenc(_)
                    | infinidysk_nntp::Error::CrcMismatch { .. }
                    | infinidysk_nntp::Error::TooLarge
                    | infinidysk_nntp::Error::Placement(_),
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
        return Ok(None);
    };
    let verified = verifier
        .is_some_and(|verifier| intact && verifier.finish(|| budget.cancel.is_cancelled()).is_ok());
    budget.check()?;
    Ok(Some((
        source,
        slots.finish(sources[source].length)?,
        verified && checked.iter().all(|checked| *checked),
        checked,
    )))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use infinidysk_nntp::{Body, Client, RepairKey, RepairLookup};
    use tokio_util::sync::CancellationToken;

    use super::{Budget, Limits};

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
            legacy_ids: std::collections::BTreeSet::new(),
            legacy_bytes: 0,
        };
        let reads = budget.bodies(&Client::new([]), &ids).await.unwrap();
        assert!(reads.iter().all(Result::is_ok), "{reads:?}");
        assert_eq!(budget.limits.memory_bytes, 0);
        assert_eq!(budget.legacy_ids.len(), 2);
    }
}
