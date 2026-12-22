//! Bounded streaming passes over complete protected sources; never uses playback filler.

use std::collections::{BTreeSet, VecDeque};
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use infinidysk_core::{
    ByteRange, PatchId,
    repair::{Patch, Source},
};
use infinidysk_nntp::{Body, Client, Error as ReadError, MAX_DECODED_LEN};
use infinidysk_par2::{Id, OwnedRecovery, Reader, Repair, RepairSet, Verifier};
use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::archive::{self, ArchivedRecovery, Capture, Captured};
use super::{
    Budget, Context, Damage, Error, Layout, Limits, Loss, Pass, Phase, PhaseProgress, Progress,
    VerifiedSource, complete, read_recovery, resolve_budget,
};
use crate::nzb;

static WORKER: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// Health policy §7.2: repair at most this many missing slices.
const MAX_MISSING_SLICES: usize = 8;
/// The limit error source resolution and the slice pass both report.
pub(super) const SLICE_LIMIT: &str = "8 missing slice";
/// Health policy §7.2: repair releases of at most 16 GB, counted as the NZB's article
/// bytes as SABnzbd sizes a job.
const MAX_RELEASE_BYTES: u64 = 16_000_000_000;

pub struct Execution {
    pub patches: Vec<(Patch, Vec<u8>)>,
    pub verified_bytes: u64,
    pub transferred_bytes: u64,
    pub remaining: Limits,
    pub sources: Vec<VerifiedSource>,
    /// Packets [`Supplement::capture`] copied; `remaining` is already charged for them.
    pub captured: Option<Captured>,
}

/// Optional inputs and outputs of one execution beyond the provider postings.
#[derive(Clone, Default)]
pub struct Supplement {
    /// Kept recovery packets of the set, read after the reader's rows and before
    /// supplemental provider parity, and only when they add rank for the holes.
    pub recovery: Option<ArchivedRecovery>,
    /// Copies of packets this execution reads anyway, returned once the whole set verified.
    pub capture: Option<Capture>,
}

/// Refuses a release over the 16 GB repair limit before any provider read.
pub fn check_release_size(nzb: &nzb::Nzb) -> Result<(), Error> {
    if nzb
        .files
        .iter()
        .flat_map(|file| &file.segments)
        .try_fold(0_u64, |total, segment| {
            total.checked_add(segment.bytes.into())
        })
        .is_none_or(|total| total > MAX_RELEASE_BYTES)
    {
        return Err(Error::Limit("16 GB release size"));
    }
    Ok(())
}

/// Caller admits its NZB/packet buffers separately. Output and solver workspace share
/// the memory allowance. Dropping the future stops its worker.
#[allow(clippy::too_many_arguments)] // Explicit operation, admission and source context are independent inputs.
pub async fn execute(
    client: &Arc<Client>,
    nzb: Arc<nzb::Nzb>,
    reader: Arc<Reader>,
    set: Id,
    limits: Limits,
    verify_only: bool,
    context: Context,
    cancel: &CancellationToken,
) -> Result<Execution, Error> {
    execute_with(
        client,
        nzb,
        reader,
        set,
        limits,
        verify_only,
        context,
        Supplement::default(),
        cancel,
    )
    .await
}

/// [`execute`] with kept recovery packets and packet capture.
#[allow(clippy::too_many_arguments)] // `execute`'s inputs plus the supplement.
pub async fn execute_with(
    client: &Arc<Client>,
    nzb: Arc<nzb::Nzb>,
    reader: Arc<Reader>,
    set: Id,
    limits: Limits,
    verify_only: bool,
    context: Context,
    supplement: Supplement,
    cancel: &CancellationToken,
) -> Result<Execution, Error> {
    let cancel = cancel.child_token();
    let _stop = cancel.clone().drop_guard();
    if !verify_only {
        check_release_size(&nzb)?;
    }
    let permit = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::Cancelled),
        permit = Arc::clone(&WORKER).acquire_owned() => permit.expect("worker admission never closes"),
    };
    let client = Arc::clone(client);
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        runtime.block_on(run(
            &client,
            nzb,
            &reader,
            set,
            limits,
            verify_only,
            context,
            supplement,
            &cancel,
        ))
    })
    .await?
}

struct PatchSpec {
    source: usize,
    first_slice: Option<usize>,
    length: usize,
    patch: Patch,
}

impl PatchSpec {
    fn charge(&self) -> Result<usize, Error> {
        self.length
            .checked_add(1024)
            .ok_or(Error::Limit("output memory"))
    }

    fn allocate(self, budget: &mut Budget) -> Result<(Patch, Vec<u8>), Error> {
        budget.metadata(self.charge()?)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(self.length)
            .map_err(|_| Error::Allocation)?;
        Ok((self.patch, bytes))
    }
}

/// Exact peak of `remaining_recovered_capacity + allocated_patch_charges` during Pass 4.
/// Walks `specs` and `missing` linearly in the same order Pass 4 consumes them.
fn pass4_peak_bytes(
    set: &RepairSet<'_>,
    missing: &[usize],
    specs: &[PatchSpec],
) -> Result<usize, Error> {
    let slice_cap = set.slice_size();
    let mut live = missing
        .len()
        .checked_mul(slice_cap)
        .ok_or(Error::Limit("output memory"))?;
    let mut peak = live;
    let mut next_spec = 0usize;
    let mut next_missing = 0usize;
    for (source_idx, source) in set.sources().iter().enumerate() {
        if source.slices.is_empty() && source.file.length > 0 {
            while let Some(spec) = specs.get(next_spec) {
                if spec.source != source_idx || spec.first_slice.is_some() {
                    break;
                }
                live = live
                    .checked_add(spec.charge()?)
                    .ok_or(Error::Limit("output memory"))?;
                next_spec += 1;
            }
            peak = peak.max(live);
            continue;
        }
        for index in source.slices.clone() {
            while let Some(spec) = specs.get(next_spec) {
                if spec.first_slice != Some(index) {
                    break;
                }
                live = live
                    .checked_add(spec.charge()?)
                    .ok_or(Error::Limit("output memory"))?;
                next_spec += 1;
            }
            peak = peak.max(live);
            if missing.get(next_missing) == Some(&index) {
                live -= slice_cap;
                next_missing += 1;
            }
        }
    }
    if next_spec != specs.len() {
        return Err(Error::Unavailable("incomplete replacement article"));
    }
    Ok(peak)
}

/// Estimated decoded article bytes of one pass over the intact source slices. Each pass
/// counts a whole article on first use, even when only part of it overlaps an intact slice.
/// The caller checks `set.inputs()` first, so every non-empty source has slices. `None` when
/// one does not, or when the arithmetic overflows.
fn source_work(set: &RepairSet<'_>, missing: &[usize], specs: &[PatchSpec]) -> Option<u64> {
    let mut bytes = 0_u64;
    for source in set.sources() {
        if source.slices.is_empty() && source.file.length > 0 {
            return None;
        }
        bytes = bytes.checked_add(source.file.length)?;
    }
    // An article that only missing slices touch always has a spec; no pass reads it.
    for spec in specs {
        let first = spec.first_slice?;
        let local = spec.patch.source.range.end.checked_sub(1)? / set.slice_size() as u64;
        let last = set
            .sources()
            .get(spec.source)?
            .slices
            .start
            .checked_add(usize::try_from(local).ok()?)?;
        let touched = last.checked_sub(first)?.checked_add(1)?;
        let rebuilt = missing.partition_point(|&index| index <= last)
            - missing.partition_point(|&index| index < first);
        if rebuilt == touched {
            bytes = bytes.checked_sub(spec.length as u64)?;
        }
    }
    Some(bytes)
}

#[allow(clippy::too_many_arguments)] // Mirrors admitted execution inputs.
async fn run(
    client: &Arc<Client>,
    nzb: Arc<nzb::Nzb>,
    reader: &Reader,
    id: Id,
    limits: Limits,
    verify_only: bool,
    context: Context,
    supplement: Supplement,
    cancel: &CancellationToken,
) -> Result<Execution, Error> {
    let set = if verify_only {
        reader.verification_set(id)?
    } else {
        reader.repair_set(id)?
    };
    let parity_files = context.parity.clone();
    let progress = context.progress.clone();
    let enter = |phase, total, affected, source_bytes| {
        Progress::enter(progress.as_deref(), phase, total, affected, source_bytes)
    };
    // Verification reports every damaged slice; only a repair can stop at the limit.
    let limit = (!verify_only).then_some(MAX_MISSING_SLICES);
    let (layouts, mut budget) = resolve_budget(
        client,
        Arc::clone(&nzb),
        &set,
        limits,
        limit,
        context,
        cancel,
    )
    .await?;
    budget.cancel = cancel.clone();
    if layouts.iter().all(|layout| layout.verified) && budget.legacy_ids.is_empty() {
        for source in set
            .sources()
            .iter()
            .filter(|source| source.file.length == 0)
        {
            Verifier::new(
                0,
                source.file.hash,
                set.slice_size() as u64,
                &source.file.slices,
            )?
            .finish(|| cancel.is_cancelled())?;
        }
        let retained = proof_bytes(&set, &layouts, &nzb)?;
        budget.metadata(retained)?;
        let sources = layouts
            .iter()
            .map(|layout| VerifiedSource::new(&set, layout, &nzb))
            .collect::<Result<Vec<_>, _>>()?;
        let verified_bytes = set.sources().iter().map(|source| source.file.length).sum();
        let captured = supplement
            .capture
            .as_ref()
            .map(|capture| archive::finish_capture(capture, reader, &set, Vec::new(), &mut budget));
        budget.limits.memory_bytes =
            (limits.memory_bytes - retained).saturating_sub(archive::held(captured.as_ref()));
        return Ok(Execution {
            patches: Vec::new(),
            verified_bytes,
            transferred_bytes: budget.network_bytes,
            remaining: budget.limits,
            sources,
            captured,
        });
    }
    let step = enter(
        Phase::Slices,
        set.inputs().map_or(0, <[_]>::len),
        None,
        None,
    );
    let inputs = set.inputs().ok_or(Error::Unavailable("slice checksums"))?;
    let cached_article = usize::try_from(
        layouts
            .iter()
            .flat_map(super::Layout::articles)
            .map(|article| article.range.end - article.range.start)
            .max()
            .unwrap_or(0),
    )
    .map_err(|_| Error::Limit("cached article"))?;
    let slice_bytes = set.slice_size();
    let meta_work = inputs
        .len()
        .checked_mul(32)
        .ok_or(Error::Limit("slice metadata"))?;
    budget.metadata(cached_article)?;
    budget.metadata(slice_bytes)?;
    budget.metadata(meta_work)?;
    // Pass 2 reads one article at a time (`width = 1`); reserve that body explicitly.
    budget.metadata(MAX_DECODED_LEN)?;
    let mut fetching = Fetch {
        width: 1,
        strict: false,
        source: usize::MAX,
        ready: VecDeque::new(),
        measured: None,
        last_used: None,
    };
    let mut missing = Vec::new();
    let mut damaged = BTreeSet::new();
    let mut cached = None;
    for (index, input) in inputs.iter().enumerate() {
        complete(step.as_deref(), index);
        let (source, _) = set
            .source(index)
            .ok_or(Error::Unavailable("source slice"))?;
        let layout = layouts
            .iter()
            .find(|layout| layout.source() == source)
            .ok_or(Error::Unavailable("source layout"))?;
        let local = index - set.sources()[source].slices.start;
        if !layout.checked.get(local).copied().unwrap_or(false) {
            // Missing posted ranges may already have a committed local replacement.
            if slice(
                client,
                &set,
                &layouts,
                index,
                &mut budget,
                &mut cached,
                &mut fetching,
            )
            .await?
            .is_ok_and(|bytes| input.checksum.matches(set.slice_size() as u64, &bytes))
            {
                continue;
            }
            missing.push(index);
            if !verify_only && missing.len() > MAX_MISSING_SLICES {
                return Err(Error::Limit(SLICE_LIMIT));
            }
            let (source, _) = set
                .source(index)
                .ok_or(Error::Unavailable("source slice"))?;
            let layout = layouts
                .iter()
                .find(|l| l.source() == source)
                .ok_or(Error::Unavailable("source layout"))?;
            let spans = layout.spans(&set, index)?;
            // A known missing article does not exonerate its neighbours. Their
            // yEnc CRCs establish transport integrity, not the PAR2 slice hash.
            for (article, _) in spans {
                damaged.insert((source, article));
            }
        }
    }
    complete(step.as_deref(), inputs.len());
    fetching.ready.clear();
    // Passes 3 and 4 read only slices that already matched their checksums.
    fetching.strict = true;
    budget.refund(MAX_DECODED_LEN);
    cached = None;
    budget.refund(cached_article);
    if verify_only && !missing.is_empty() {
        return Err(Error::Unavailable(
            "complete source verification found damaged slices",
        ));
    }
    // Legacy bytes become authoritative only after the final complete-file hash pass.
    for layout in &layouts {
        for (position, article) in layout.articles().iter().enumerate() {
            if article
                .id
                .as_ref()
                .is_some_and(|id| budget.legacy_ids.contains(id))
            {
                damaged.insert((layout.source(), position));
            }
        }
    }
    if damaged.len() > infinidysk_db::repair::MAX_PATCHES {
        return Err(Error::Limit("replacement article count"));
    }
    let mut specs = Vec::with_capacity(damaged.len());
    for &(source, article) in &damaged {
        let layout = layouts
            .iter()
            .find(|l| l.source() == source)
            .ok_or(Error::Unavailable("source layout"))?;
        let part = &layout.articles()[article];
        // A global message-ID patch cannot describe two different posted ranges.
        if layout.repeated
            && let Some(id) = &part.id
        {
            for (i, other) in layout.articles().iter().enumerate() {
                budget.comparison()?;
                if i != article && other.id.as_ref() == Some(id) {
                    return Err(Error::Ambiguous(
                        "replacement article has multiple posted ranges",
                    ));
                }
            }
        }
        let length = usize::try_from(part.range.end - part.range.start)
            .map_err(|_| Error::Limit("article"))?;
        budget.limits.retained_bytes = budget
            .limits
            .retained_bytes
            .checked_sub(length as u64 + infinidysk_core::repair::MAX_HEADER_BYTES as u64)
            .ok_or(Error::Limit("retained byte"))?;
        let total =
            u32::try_from(layout.articles().len()).map_err(|_| Error::Limit("part count"))?;
        let source_slices = &set.sources()[source].slices;
        let first_slice = if source_slices.is_empty() {
            None
        } else {
            let local = usize::try_from(part.range.start / set.slice_size() as u64)
                .map_err(|_| Error::Limit("slice index"))?;
            Some(source_slices.start + local)
        };
        specs.push(PatchSpec {
            source,
            first_slice,
            length,
            patch: Patch {
                id: PatchId::new(),
                source: Source {
                    set: id,
                    file: layout.file_id(),
                    range: ByteRange {
                        start: part.range.start,
                        end: part.range.end,
                    },
                    file_length: set.sources()[source].file.length,
                    message_id: part.id.clone(),
                    part: Some(
                        u32::try_from(article + 1).map_err(|_| Error::Limit("part number"))?,
                    ),
                    total: Some(total),
                },
                sha256: [0; 32],
            },
        });
    }
    let pass4_peak = pass4_peak_bytes(&set, &missing, &specs)?;
    let affected = Some(missing.len());
    let work = step
        .as_ref()
        .and_then(|_| source_work(&set, &missing, &specs));
    // Fail before fetching parity if Pass 4 cannot fit even with single-article reads.
    let pass4_min = pass4_peak
        .checked_add(MAX_DECODED_LEN)
        .and_then(|bytes| bytes.checked_add(cached_article))
        .ok_or(Error::Limit("output memory"))?;
    if pass4_min > budget.available() {
        return Err(Error::Memory {
            required: pass4_min,
            available: budget.available(),
        });
    }
    let mut recovered = VecDeque::new();
    let mut recovered_bytes = 0usize;
    // Copies of supplemental rows, made before the solver consumes them.
    let mut read_rows = Vec::new();
    if missing.is_empty() {
        budget.metadata(cached_article)?;
    } else {
        let step = enter(Phase::Recovery, missing.len(), affected, None);
        // Buffered rows may be fewer than the missing slices, or enough in number but
        // dependent over them; either way read only the remaining needed rows.
        let rank_bytes =
            infinidysk_par2::Rank::bytes(missing.len()).ok_or(Error::Limit("PAR2 rank"))?;
        budget.metadata(rank_bytes)?;
        let mut rank = infinidysk_par2::Rank::new(&missing)?;
        let mut owned_rows: Vec<OwnedRecovery> = Vec::new();
        let mut owned_bytes = 0usize;
        for row in set.recovery() {
            if rank.add(row) {
                budget.metadata(set.slice_size())?;
                let owned = row.to_owned_row()?;
                let cap = owned.capacity();
                if cap > set.slice_size() {
                    budget.metadata(cap - set.slice_size())?;
                }
                owned_bytes += cap;
                owned_rows.push(owned);
                if rank.full() {
                    break;
                }
            }
        }
        complete(step.as_deref(), owned_rows.len());
        let mut outage = false;
        if !rank.full()
            && let Some(kept) = &supplement.recovery
        {
            outage = archive::add_kept_rows(
                kept,
                reader,
                &set,
                &mut rank,
                &mut owned_rows,
                &mut owned_bytes,
                &mut budget,
            )
            .await?;
            complete(step.as_deref(), owned_rows.len());
        }
        if !rank.full() {
            let (extra_rows, extra_bytes) = read_recovery(
                client,
                &nzb,
                &layouts,
                parity_files.as_deref(),
                reader,
                id,
                set.slice_size(),
                &mut rank,
                &mut budget,
            )
            .await?;
            if let Some(capture) = &supplement.capture {
                read_rows = archive::copy_rows(
                    capture,
                    &extra_rows,
                    archive::Headroom {
                        missing: missing.len(),
                        inputs: inputs.len(),
                        slice_size: set.slice_size(),
                        rows: owned_bytes + extra_bytes,
                        pass4: pass4_min,
                    },
                    &mut budget,
                );
            }
            owned_rows.extend(extra_rows);
            owned_bytes += extra_bytes;
            complete(step.as_deref(), owned_rows.len());
        }
        if outage && !rank.full() {
            return Err(Error::Archive(
                "kept recovery packets could not be read and the posted parity is not enough",
            ));
        }
        drop(rank);
        budget.refund(rank_bytes);
        budget.metadata(cached_article)?;
        let mut solver = Repair::from_owned(
            set.slice_size(),
            inputs,
            &missing,
            owned_rows,
            budget.available().saturating_add(owned_bytes),
            || cancel.is_cancelled(),
        )?;
        let step = enter(
            Phase::Reconstruction,
            inputs.len() - missing.len(),
            affected,
            work.and_then(|bytes| bytes.checked_mul(2)),
        );
        fetching.measure(step.clone());
        let mut fed = 0;
        let solver_overhead = solver.workspace_bytes().saturating_sub(owned_bytes);
        budget.metadata(solver_overhead)?;
        let (width, fetch_reserved) = budget.admit_reads(client, 0)?;
        fetching.width = width;
        for index in 0..inputs.len() {
            if missing.binary_search(&index).is_ok() {
                continue;
            }
            let bytes = slice(
                client,
                &set,
                &layouts,
                index,
                &mut budget,
                &mut cached,
                &mut fetching,
            )
            .await?
            .map_err(|unread| unread.late(id, Pass::Reconstruction))?;
            solver
                .feed(index, &bytes, || cancel.is_cancelled())
                .map_err(|error| {
                    if matches!(error, infinidysk_par2::Error::Slice { .. }) {
                        Error::Changed("a previously verified slice no longer matches")
                    } else {
                        error.into()
                    }
                })?;
            fed += 1;
            complete(step.as_deref(), fed);
        }
        fetching.ready.clear();
        fetching.width = 1;
        budget.refund(fetch_reserved);
        let finished = solver.finish(|| cancel.is_cancelled())?;
        budget.refund(solver_overhead);
        recovered = finished.into();
        recovered_bytes = owned_bytes;
    }
    let step = enter(Phase::Verification, set.sources().len(), affected, work);
    fetching.measure(step.clone());
    let pass4_extra_peak = pass4_peak.saturating_sub(recovered_bytes);
    let (width, fetch_reserved) = budget.admit_reads(client, pass4_extra_peak)?;
    fetching.width = width;
    let mut pending_specs: VecDeque<PatchSpec> = specs.into();
    let mut patches: Vec<(Patch, Vec<u8>)> = Vec::with_capacity(pending_specs.len());
    let mut verified_bytes = 0;
    for (source_idx, source) in set.sources().iter().enumerate() {
        let file = &source.file;
        let mut verifier = Verifier::new(
            file.length,
            file.hash,
            set.slice_size() as u64,
            &file.slices,
        )?;
        if source.slices.is_empty() && file.length > 0 {
            while pending_specs
                .front()
                .is_some_and(|spec| spec.source == source_idx && spec.first_slice.is_none())
            {
                let spec = pending_specs.pop_front().expect("checked front");
                patches.push(spec.allocate(&mut budget)?);
            }
            let layout = layouts
                .iter()
                .find(|layout| layout.file_id() == file.id)
                .ok_or(Error::Unavailable("source layout"))?;
            for position in 0..layout.articles().len() {
                let body = fetching
                    .body(client, &set, layout, position, &mut budget)
                    .await?
                    .ok()
                    .ok_or(Error::Unavailable(
                        "complete source verification could not read an article",
                    ))?;
                verifier.push(&body.data, || cancel.is_cancelled())?;
                for (patch, output) in &mut patches {
                    if patch.source.file == file.id && patch.source.range.start == body.offset {
                        output.extend_from_slice(&body.data);
                    }
                }
            }
        }
        for index in source.slices.clone() {
            budget.check()?;
            while pending_specs
                .front()
                .is_some_and(|spec| spec.first_slice == Some(index))
            {
                let spec = pending_specs.pop_front().expect("checked front");
                patches.push(spec.allocate(&mut budget)?);
            }
            let popped = recovered
                .front()
                .is_some_and(|repaired| repaired.index == index)
                .then(|| recovered.pop_front().expect("checked front"));
            let fresh;
            let bytes = if let Some(repaired) = &popped {
                &repaired.data
            } else {
                fresh = slice(
                    client,
                    &set,
                    &layouts,
                    index,
                    &mut budget,
                    &mut cached,
                    &mut fetching,
                )
                .await?
                .map_err(|unread| unread.late(id, Pass::Verification))?;
                &fresh
            };
            verifier.push(bytes, || cancel.is_cancelled())?;
            let (_, range) = set
                .source(index)
                .ok_or(Error::Unavailable("source slice"))?;
            for (patch, output) in &mut patches {
                if patch.source.file != file.id {
                    continue;
                }
                let start = range.start.max(patch.source.range.start);
                let end = range.end.min(patch.source.range.end);
                if start < end {
                    output.extend_from_slice(
                        &bytes[usize::try_from(start - range.start)
                            .map_err(|_| Error::Limit("slice offset"))?
                            ..usize::try_from(end - range.start)
                                .map_err(|_| Error::Limit("slice offset"))?],
                    );
                }
            }
            if let Some(repaired) = popped {
                let freed = repaired.data.capacity();
                drop(repaired);
                budget.refund(freed);
            }
        }
        verified_bytes += verifier.finish(|| cancel.is_cancelled())?.bytes;
        complete(step.as_deref(), source_idx + 1);
    }
    fetching.ready.clear();
    drop(cached);
    budget.refund(fetch_reserved);
    budget.refund(cached_article);
    budget.refund(slice_bytes);
    budget.refund(meta_work);
    if !pending_specs.is_empty() {
        return Err(Error::Unavailable("incomplete replacement article"));
    }
    for (patch, bytes) in &mut patches {
        if bytes.len() as u64 != patch.source.range.len() {
            return Err(Error::Unavailable("incomplete replacement article"));
        }
        patch.sha256 = Sha256::digest(bytes).into();
    }
    budget.check()?;
    budget.metadata(
        inputs
            .len()
            .checked_mul(24)
            .ok_or(Error::Limit("proof output"))?,
    )?;
    let retained = proof_bytes(&set, &layouts, &nzb)?;
    budget.metadata(retained)?;
    let sources = layouts
        .iter()
        .map(|layout| VerifiedSource::new(&set, layout, &nzb))
        .collect::<Result<Vec<_>, _>>()?;
    let captured = supplement
        .capture
        .as_ref()
        .map(|capture| archive::finish_capture(capture, reader, &set, read_rows, &mut budget));
    budget.limits.memory_bytes =
        (limits.memory_bytes - retained).saturating_sub(archive::held(captured.as_ref()));
    Ok(Execution {
        patches,
        verified_bytes,
        transferred_bytes: budget.network_bytes,
        remaining: budget.limits,
        sources,
        captured,
    })
}

fn proof_bytes(
    set: &infinidysk_par2::RepairSet<'_>,
    layouts: &[Layout],
    nzb: &nzb::Nzb,
) -> Result<usize, Error> {
    layouts.iter().try_fold(0usize, |total, layout| {
        VerifiedSource::heap_bytes(set, layout, nzb)
            .and_then(|bytes| bytes.checked_add(size_of::<VerifiedSource>()))
            .and_then(|bytes| bytes.checked_add(total))
            .ok_or(Error::Limit("proof output"))
    })
}

/// The article that left a slice unread, and why.
struct Unread {
    file: Id,
    range: Range<u64>,
    damage: Damage,
}

impl Unread {
    /// The error for a slice this execution had already verified.
    fn late(self, set: Id, pass: Pass) -> Error {
        match self.damage {
            Damage::Missing => Error::Lost(Loss {
                pass,
                set,
                file: self.file,
                range: self.range,
            }),
            Damage::Corrupt => Error::Changed("an article read earlier is now corrupt"),
            Damage::Omitted => Error::Changed("a local replacement read earlier is gone"),
        }
    }
}

/// The inner error is damage in the slice; the outer one ends the execution.
async fn slice(
    client: &Client,
    set: &RepairSet<'_>,
    layouts: &[Layout],
    index: usize,
    budget: &mut Budget,
    cached: &mut Option<(usize, usize, Body)>,
    fetching: &mut Fetch,
) -> Result<Result<Vec<u8>, Unread>, Error> {
    let (source, range) = set
        .source(index)
        .ok_or(Error::Unavailable("source slice"))?;
    let layout = layouts
        .iter()
        .find(|l| l.source() == source)
        .ok_or(Error::Unavailable("source layout"))?;
    let mut data = Vec::new();
    data.try_reserve_exact(
        usize::try_from(range.end - range.start).map_err(|_| Error::Limit("slice length"))?,
    )
    .map_err(|_| Error::Allocation)?;
    for (position, range) in layout.spans(set, index)? {
        if cached
            .as_ref()
            .is_none_or(|(file, part, _)| *file != source || *part != position)
        {
            let body = match fetching.body(client, set, layout, position, budget).await? {
                Ok(body) => body,
                Err(damage) => {
                    return Ok(Err(Unread {
                        file: layout.file_id(),
                        range: layout.articles()[position].range.clone(),
                        damage,
                    }));
                }
            };
            *cached = Some((source, position, body));
        }
        let body = &cached.as_ref().expect("body loaded above").2;
        data.extend_from_slice(&body.data[range]);
        fetching.used(source, position, body.data.len());
    }
    Ok(Ok(data))
}

/// One article: its body, the damage that hides it, or an error that is no verdict on it.
type Read = Result<Result<Body, Damage>, Error>;

struct Fetch {
    width: usize,
    /// See [`Budget::read_bodies`].
    strict: bool,
    source: usize,
    /// Reads ahead of the slice pass. Their damage and errors count only once consumed.
    ready: VecDeque<(usize, Read)>,
    /// The pass whose source estimate follows the articles it uses.
    measured: Option<Arc<PhaseProgress>>,
    /// Source and position of the last article counted. A pass uses articles in order, so
    /// one pair counts each once.
    last_used: Option<(usize, usize)>,
}

impl Fetch {
    fn measure(&mut self, step: Option<Arc<PhaseProgress>>) {
        self.measured = step;
        self.last_used = None;
    }

    /// Counts an article the measured pass consumed, wherever its body came from.
    fn used(&mut self, source: usize, position: usize, bytes: usize) {
        if let Some(step) = &self.measured
            && self.last_used.replace((source, position)) != Some((source, position))
        {
            step.used(bytes);
        }
    }

    async fn body(
        &mut self,
        client: &Client,
        set: &RepairSet<'_>,
        layout: &Layout,
        position: usize,
        budget: &mut Budget,
    ) -> Read {
        budget.check()?;
        if self.source == layout.source() {
            while self.ready.front().is_some_and(|(next, _)| *next < position) {
                self.ready.pop_front();
            }
        }
        if self.source != layout.source()
            || self.ready.front().is_none_or(|(next, _)| *next != position)
        {
            self.ready.clear();
            self.source = layout.source();
            let end = (position + self.width).min(layout.articles().len());
            let ids = layout.articles()[position..end]
                .iter()
                .filter_map(|article| {
                    article
                        .id
                        .as_deref()
                        .map(|id| (id, Some(article.placement())))
                })
                .collect::<Vec<_>>();
            let mut bodies = budget
                .read_bodies(client, &ids, self.strict)
                .await?
                .into_iter();
            for index in position..end {
                let read = match layout.articles()[index].id.as_deref() {
                    Some(id) => match bodies.next().expect("one result per requested article") {
                        Ok(body) => Ok(Ok(body)),
                        // An empty ID names no posted article, so nothing was asked.
                        Err(Error::Source(ReadError::NotFound)) if id.is_empty() => {
                            Ok(Err(Damage::Omitted))
                        }
                        Err(Error::Source(ReadError::NotFound)) => Ok(Err(Damage::Missing)),
                        Err(Error::Source(
                            ReadError::Yenc(_)
                            | ReadError::CrcMismatch { .. }
                            | ReadError::TooLarge,
                        )) => Ok(Err(Damage::Corrupt)),
                        Err(Error::Source(ReadError::Placement(_))) => {
                            Err(Error::Changed("article layout changed"))
                        }
                        Err(error) => Err(error),
                    },
                    None => Ok(Err(Damage::Omitted)),
                };
                self.ready.push_back((index, read));
            }
        }
        let (_, read) = self
            .ready
            .pop_front()
            .expect("requested article queued above");
        let article = &layout.articles()[position];
        let read = if article.id.is_none() {
            fetch_article(client, set, layout, position, budget)
                .await?
                .ok_or(Damage::Omitted)
        } else {
            read?
        };
        if read.as_ref().is_ok_and(|body| {
            body.offset != article.range.start
                || body.data.len() as u64 != article.range.end - article.range.start
                || (body.file_size != 0
                    && body.file_size != set.sources()[layout.source()].file.length)
        }) {
            return Err(Error::Changed("article layout changed"));
        }
        Ok(read)
    }
}

async fn fetch_article(
    client: &Client,
    set: &RepairSet<'_>,
    layout: &Layout,
    position: usize,
    budget: &mut Budget,
) -> Result<Option<Body>, Error> {
    let article = &layout.articles()[position];
    let file_length = set.sources()[layout.source()].file.length;
    let body = if let Some(id) = &article.id {
        match budget.body_at(client, id, Some(article.placement())).await {
            Ok(body) => Some(body),
            Err(Error::Source(
                ReadError::NotFound
                | ReadError::Yenc(_)
                | ReadError::CrcMismatch { .. }
                | ReadError::TooLarge,
            )) => None,
            Err(Error::Source(ReadError::Placement(_))) => {
                return Err(Error::Changed("article layout changed"));
            }
            Err(error) => return Err(error),
        }
    } else if let Some((nzb, generation)) = budget.source {
        let key = infinidysk_core::repair::Omitted {
            nzb,
            generation,
            set: set.id(),
            file: layout.file_id(),
            range: ByteRange {
                start: article.range.start,
                end: article.range.end,
            },
            file_length,
        };
        tokio::select! {
            () = budget.cancel.cancelled() => return Err(Error::Cancelled),
            body = client.repaired_omitted(&key) => body.map_err(Error::Source)?,
        }
    } else {
        None
    };
    if let Some(body) = &body
        && (body.offset != article.range.start
            || body.data.len() as u64 != article.range.end - article.range.start
            || (body.file_size != 0 && body.file_size != file_length))
    {
        return Err(Error::Changed("article layout changed"));
    }
    Ok(body)
}
