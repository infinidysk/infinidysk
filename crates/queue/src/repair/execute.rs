//! Bounded streaming passes over complete protected sources; never uses playback filler.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, LazyLock};

use infinidysk_core::{
    ByteRange, PatchId,
    repair::{Patch, Source},
};
use infinidysk_nntp::{Body, Client, Error as ReadError};
use infinidysk_par2::{Id, Reader, Repair, RepairSet, Verifier};
use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::{Budget, Context, Error, Layout, Limits, VerifiedSource, read_parity, resolve_budget};
use crate::nzb;

static WORKER: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// Health policy §7.2: repair at most this many missing slices.
const MAX_MISSING_SLICES: usize = 8;
/// Health policy §7.2: repair releases of at most 16 GB, counted as the NZB's article
/// bytes as SABnzbd sizes a job.
const MAX_RELEASE_BYTES: u64 = 16_000_000_000;

pub struct Execution {
    pub patches: Vec<(Patch, Vec<u8>)>,
    pub verified_bytes: u64,
    pub transferred_bytes: u64,
    pub remaining: Limits,
    pub sources: Vec<VerifiedSource>,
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
            &nzb,
            &reader,
            set,
            limits,
            verify_only,
            context,
            &cancel,
        ))
    })
    .await?
}

#[allow(clippy::too_many_arguments)] // Mirrors admitted execution inputs.
async fn run(
    client: &Arc<Client>,
    nzb: &nzb::Nzb,
    reader: &Reader,
    id: Id,
    limits: Limits,
    verify_only: bool,
    context: Context,
    cancel: &CancellationToken,
) -> Result<Execution, Error> {
    let set = if verify_only {
        reader.verification_set(id)?
    } else {
        reader.repair_set(id)?
    };
    let (layouts, mut budget) = resolve_budget(client, nzb, &set, limits, context, cancel).await?;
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
        let retained = proof_bytes(&set, &layouts)?;
        budget.metadata(retained)?;
        let sources = layouts
            .iter()
            .map(|layout| VerifiedSource::new(&set, layout))
            .collect::<Result<Vec<_>, _>>()?;
        let verified_bytes = set.sources().iter().map(|source| source.file.length).sum();
        budget.limits.memory_bytes = limits.memory_bytes - retained;
        return Ok(Execution {
            patches: Vec::new(),
            verified_bytes,
            transferred_bytes: budget.network_bytes,
            remaining: budget.limits,
            sources,
        });
    }
    let inputs = set.inputs().ok_or(Error::Unavailable("slice checksums"))?;
    let cached_article = layouts
        .iter()
        .flat_map(super::Layout::articles)
        .map(|article| article.range.end - article.range.start)
        .max()
        .unwrap_or(0);
    budget
        .metadata(usize::try_from(cached_article).map_err(|_| Error::Limit("cached article"))?)?;
    // Slice input, concatenation and the largest returned NNTP body can coexist.
    budget.metadata(
        set.slice_size()
            .checked_mul(3)
            .ok_or(Error::Limit("slice workspace"))?,
    )?;
    budget.metadata(
        inputs
            .len()
            .checked_mul(32)
            .ok_or(Error::Limit("slice metadata"))?,
    )?;
    let mut fetching = Fetch {
        width: 1,
        source: usize::MAX,
        ready: VecDeque::new(),
    };
    let mut missing = Vec::new();
    let mut damaged = BTreeSet::new();
    let mut cached = None;
    for (index, input) in inputs.iter().enumerate() {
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
            .is_some_and(|bytes| input.checksum.matches(set.slice_size() as u64, &bytes))
            {
                continue;
            }
            missing.push(index);
            if !verify_only && missing.len() > MAX_MISSING_SLICES {
                return Err(Error::Limit("8 missing slice"));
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
    let mut patches = Vec::new();
    for &(source, article) in &damaged {
        let layout = layouts
            .iter()
            .find(|l| l.source() == source)
            .ok_or(Error::Unavailable("source layout"))?;
        let part = &layout.articles()[article];
        let length = usize::try_from(part.range.end - part.range.start)
            .map_err(|_| Error::Limit("article"))?;
        budget.limits.retained_bytes = budget
            .limits
            .retained_bytes
            .checked_sub(length as u64 + infinidysk_core::repair::MAX_HEADER_BYTES as u64)
            .ok_or(Error::Limit("retained byte"))?;
        budget.metadata(
            length
                .checked_add(1024)
                .ok_or(Error::Limit("output memory"))?,
        )?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| Error::Allocation)?;
        let total =
            u32::try_from(layout.articles().len()).map_err(|_| Error::Limit("part count"))?;
        patches.push((
            Patch {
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
            bytes,
        ));
    }
    let mut recovered = Vec::new();
    if missing.is_empty() {
        fetching.width = budget.admit_reads(client, 0)?;
    } else {
        let supplemental;
        let rows;
        // Buffered rows may be fewer than the missing slices, or enough in number but
        // dependent over them; either way read the remaining PAR2 volumes.
        let rank_bytes =
            infinidysk_par2::Rank::bytes(missing.len()).ok_or(Error::Limit("PAR2 rank"))?;
        budget.metadata(rank_bytes)?;
        let mut rank = infinidysk_par2::Rank::new(&missing)?;
        for row in set.recovery() {
            rank.add(row);
        }
        let recovery = if rank.full() {
            set.recovery()
        } else {
            supplemental = read_parity(
                client,
                nzb,
                &mut budget,
                Some((id, set.slice_size(), &mut rank)),
            )
            .await?;
            // Keep the rows already buffered: the provider may no longer serve them.
            // The solver selects independent rows, so a repeated exponent adds nothing.
            rows = set
                .recovery()
                .iter()
                .copied()
                .chain(supplemental.recovery_slices(id, set.slice_size())?)
                .collect::<Vec<_>>();
            rows.as_slice()
        };
        drop(rank);
        budget.limits.memory_bytes += rank_bytes;
        let mut solver = Repair::new(
            set.slice_size(),
            inputs,
            &missing,
            recovery,
            budget.limits.memory_bytes,
            || cancel.is_cancelled(),
        )?;
        budget.metadata(solver.workspace_bytes())?;
        fetching.width = budget.admit_reads(client, 0)?;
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
            .ok_or(Error::Changed("another article became unavailable"))?;
            solver
                .feed(index, &bytes, || cancel.is_cancelled())
                .map_err(|error| {
                    if matches!(error, infinidysk_par2::Error::Slice { .. }) {
                        Error::Changed("a previously verified slice no longer matches")
                    } else {
                        error.into()
                    }
                })?;
        }
        recovered = solver.finish(|| cancel.is_cancelled())?;
    }
    let mut verified_bytes = 0;
    for source in set.sources() {
        let file = &source.file;
        let mut verifier = Verifier::new(
            file.length,
            file.hash,
            set.slice_size() as u64,
            &file.slices,
        )?;
        if source.slices.is_empty() && file.length > 0 {
            let layout = layouts
                .iter()
                .find(|layout| layout.file_id() == file.id)
                .ok_or(Error::Unavailable("source layout"))?;
            for position in 0..layout.articles().len() {
                let body = fetching
                    .body(client, &set, layout, position, &mut budget)
                    .await?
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
            let fresh;
            let bytes = if let Some(repaired) = recovered.iter().find(|r| r.index == index) {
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
                .ok_or(Error::Changed(
                    "an article disappeared during final verification",
                ))?;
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
        }
        verified_bytes += verifier.finish(|| cancel.is_cancelled())?.bytes;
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
    let retained = proof_bytes(&set, &layouts)?;
    budget.metadata(retained)?;
    let sources = layouts
        .iter()
        .map(|layout| VerifiedSource::new(&set, layout))
        .collect::<Result<Vec<_>, _>>()?;
    budget.limits.memory_bytes = limits.memory_bytes - retained;
    Ok(Execution {
        patches,
        verified_bytes,
        transferred_bytes: budget.network_bytes,
        remaining: budget.limits,
        sources,
    })
}

fn proof_bytes(set: &infinidysk_par2::RepairSet<'_>, layouts: &[Layout]) -> Result<usize, Error> {
    layouts.iter().try_fold(0usize, |total, layout| {
        VerifiedSource::heap_bytes(set, layout)
            .and_then(|bytes| bytes.checked_add(size_of::<VerifiedSource>()))
            .and_then(|bytes| bytes.checked_add(total))
            .ok_or(Error::Limit("proof output"))
    })
}

async fn slice(
    client: &Client,
    set: &RepairSet<'_>,
    layouts: &[Layout],
    index: usize,
    budget: &mut Budget,
    cached: &mut Option<(usize, usize, Body)>,
    fetching: &mut Fetch,
) -> Result<Option<Vec<u8>>, Error> {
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
            let Some(body) = fetching.body(client, set, layout, position, budget).await? else {
                return Ok(None);
            };
            *cached = Some((source, position, body));
        }
        let body = &cached.as_ref().expect("body loaded above").2;
        data.extend_from_slice(&body.data[range]);
    }
    Ok(Some(data))
}

struct Fetch {
    width: usize,
    source: usize,
    ready: VecDeque<(usize, Result<Option<Body>, Error>)>,
}

impl Fetch {
    async fn body(
        &mut self,
        client: &Client,
        set: &RepairSet<'_>,
        layout: &Layout,
        position: usize,
        budget: &mut Budget,
    ) -> Result<Option<Body>, Error> {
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
                .filter_map(|article| article.id.as_deref())
                .collect::<Vec<_>>();
            let mut bodies = budget.bodies(client, &ids).await?.into_iter();
            for index in position..end {
                let article = &layout.articles()[index];
                let body = if article.id.is_some() {
                    match bodies.next().expect("one result per requested article") {
                        Ok(body) => Ok(Some(body)),
                        Err(Error::Source(
                            ReadError::NotFound
                            | ReadError::Yenc(_)
                            | ReadError::CrcMismatch { .. }
                            | ReadError::TooLarge
                            | ReadError::Placement(_),
                        )) => Ok(None),
                        Err(error) => Err(error),
                    }
                } else {
                    Ok(None)
                };
                self.ready.push_back((index, body));
            }
        }
        let (_, body) = self
            .ready
            .pop_front()
            .expect("requested article queued above");
        let article = &layout.articles()[position];
        let body = if article.id.is_none() {
            fetch_article(client, set, layout, position, budget).await?
        } else {
            body?
        };
        if body.as_ref().is_some_and(|body| {
            body.offset != article.range.start
                || body.data.len() as u64 != article.range.end - article.range.start
                || body.file_size != set.sources()[layout.source()].file.length
        }) {
            return Err(Error::Changed("article layout changed"));
        }
        Ok(body)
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
        match budget.body(client, id).await {
            Ok(body) => Some(body),
            Err(Error::Source(
                ReadError::NotFound
                | ReadError::Yenc(_)
                | ReadError::CrcMismatch { .. }
                | ReadError::TooLarge
                | ReadError::Placement(_),
            )) => None,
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
            || body.file_size != file_length)
    {
        return Err(Error::Changed("article layout changed"));
    }
    Ok(body)
}
