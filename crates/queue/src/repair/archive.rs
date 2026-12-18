//! Kept PAR2 data: discovery seeded from stored indexes, stored recovery rows, copies of
//! packets a repair reads anyway, and bounded background collection of recovery packets.
//!
//! Storage stays with the caller. This module checks every packet it is given like one
//! read from a provider, and never trusts a stored packet over the original posting.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use infinidysk_nntp::{Client, MAX_DECODED_LEN};
use infinidysk_par2::{
    CriticalSet, Id, MAX_ARCHIVED_RECOVERY, OwnedRecovery, Rank, Reader, Repair, RepairSet,
};
use tokio_util::sync::CancellationToken;

use super::execute::check_release_size;
use super::{
    Budget, Context, Error, Limits, MAGIC, ParityFiles, discovery_reader, end_volume, feed,
    read_parity, settle, volume_stem,
};
use crate::nzb;

/// Bytes of a recovery packet before its payload: header and exponent.
const ROW_HEADER: usize = 68;

/// Stored critical sets for one NZB generation.
#[derive(Clone, Default)]
pub struct Seed {
    /// Each set's stored [`CriticalSet`] bytes, as the caller read them.
    pub indexes: Vec<(Id, Vec<u8>)>,
    /// Every PAR2 set recorded for this NZB generation; empty when unknown. A recorded
    /// set without a complete index after discovery fails it.
    pub inventory: Vec<Id>,
}

pub struct Seeded {
    pub reader: Reader,
    pub parity: ParityFiles,
    pub limits: Limits,
    pub network_bytes: u64,
    /// Seeded sets whose stored index failed its checks and was not used.
    pub rejected: Vec<Id>,
    /// The seeds completed every recorded set, so no provider parity was read.
    pub provider_skipped: bool,
}

/// [`super::discover_with_parity`] that first reads stored critical sets. Provider
/// discovery still runs, as before, unless the seeds complete every set in a nonempty
/// inventory. Stored packets that disagree with provider packets make the set fail
/// [`Reader::repair_set`], as two disagreeing postings do.
pub async fn discover_seeded(
    client: &Client,
    nzb: &nzb::Nzb,
    limits: Limits,
    context: Context,
    seed: &Seed,
    cancel: &CancellationToken,
) -> Result<Seeded, Error> {
    let mut budget = Budget::new(limits, cancel.clone(), context);
    let mut reader = discovery_reader(&budget);
    let mut charged = 0;
    let mut rejected = Vec::new();
    for (set, bytes) in &seed.indexes {
        budget.comparison()?;
        if !seed.inventory.is_empty() && !seed.inventory.contains(set) {
            rejected.push(*set);
            continue;
        }
        // Parsing holds the input, the parsed packets and the canonical copy at once.
        let check = bytes
            .len()
            .checked_mul(3)
            .and_then(|bytes| bytes.checked_add(4096))
            .ok_or(Error::Limit("stored index"))?;
        budget.metadata(check)?;
        let parsed = CriticalSet::parse(bytes, *set);
        budget.refund(check);
        if parsed.is_err() {
            rejected.push(*set);
            continue;
        }
        feed(&mut reader, bytes, &mut budget, &mut charged)?;
        end_volume(&mut reader, &mut budget, &mut charged)?;
    }
    let covered = !seed.inventory.is_empty()
        && seed
            .inventory
            .iter()
            .all(|&set| reader.repair_set(set).is_ok());
    let (reader, parity) = if covered {
        (reader, ParityFiles::default())
    } else {
        budget.scratch(MAX_DECODED_LEN)?;
        let found = read_parity(client, nzb, reader, charged, &mut budget).await?;
        budget.scratch(0)?;
        found
    };
    if reader.sets().is_empty() {
        return Err(Error::Unavailable("no verified PAR2 packets are available"));
    }
    if seed
        .inventory
        .iter()
        .any(|&set| reader.repair_set(set).is_err())
    {
        return Err(Error::Unavailable(
            "a recorded PAR2 set has no complete index",
        ));
    }
    Ok(Seeded {
        reader,
        parity,
        limits: budget.limits,
        network_bytes: budget.network_bytes,
        rejected,
        provider_skipped: covered,
    })
}

/// The result of reading one stored recovery packet.
pub enum Fetched {
    Packet(Vec<u8>),
    /// The storage holds no such packet.
    Missing,
    /// The storage could not be reached; no verdict on the packet.
    Unavailable,
}

/// Reads the stored recovery packet with an exponent. It must never hold more than the
/// given byte count, which is the exact packet length.
pub type RecoveryFetch =
    Arc<dyn Fn(u32, usize) -> Pin<Box<dyn Future<Output = Fetched> + Send>> + Send + Sync>;

/// Stored recovery packets of one set, read only when they add rank for its holes.
#[derive(Clone)]
pub struct ArchivedRecovery {
    /// Exponents of the stored packets, in the order to try them.
    pub exponents: Vec<u32>,
    pub fetch: RecoveryFetch,
    /// What happened to each exponent read; filled in even when the execution fails.
    pub report: Arc<ArchiveReport>,
}

#[derive(Default)]
pub struct ArchiveReport(Mutex<ArchiveOutcomes>);

impl ArchiveReport {
    pub fn outcomes(&self) -> ArchiveOutcomes {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, list: fn(&mut ArchiveOutcomes) -> &mut Vec<u32>, exponent: u32) {
        list(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner)).push(exponent);
    }
}

/// Exponents by outcome. A stored packet becomes a solver row only after its PAR2 packet
/// checks; final source verification still decides the repair.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveOutcomes {
    pub used: Vec<u32>,
    /// Failed the packet checks or contradicted a provider packet: quarantine these.
    pub rejected: Vec<u32>,
    pub missing: Vec<u32>,
    pub unavailable: Vec<u32>,
}

/// Adds stored rows that raise `rank`, charging each before it is read. Returns whether
/// storage was unreachable for a row the rank wanted.
pub(super) async fn add_kept_rows(
    kept: &ArchivedRecovery,
    reader: &Reader,
    set: &RepairSet<'_>,
    rank: &mut Rank<'_>,
    rows: &mut Vec<OwnedRecovery>,
    rows_bytes: &mut usize,
    budget: &mut Budget,
) -> Result<bool, Error> {
    let size = set.slice_size();
    let length = size
        .checked_add(ROW_HEADER)
        .ok_or(Error::Limit("recovery packet"))?;
    let mut tried = BTreeSet::new();
    let mut outage = false;
    for &exponent in &kept.exponents {
        if rank.full() {
            break;
        }
        budget.comparison()?;
        if !tried.insert(exponent % 65_535) || !rank.adds(exponent) {
            continue;
        }
        budget.metadata(length)?;
        let fetched = tokio::select! {
            biased;
            () = budget.cancel.cancelled() => return Err(Error::Cancelled),
            fetched = (kept.fetch)(exponent, length) => fetched,
        };
        let packet = match fetched {
            Fetched::Packet(packet) => packet,
            Fetched::Missing => {
                budget.refund(length);
                kept.report.record(|o| &mut o.missing, exponent);
                continue;
            }
            Fetched::Unavailable => {
                budget.refund(length);
                outage = true;
                kept.report.record(|o| &mut o.unavailable, exponent);
                continue;
            }
        };
        if packet.len() != length {
            budget.refund(length);
            kept.report.record(|o| &mut o.rejected, exponent);
            continue;
        }
        let held = packet.capacity();
        budget.metadata(held - length)?;
        let row = OwnedRecovery::from_packet(packet, set.id(), size)
            .ok()
            .filter(|row| {
                row.exponent() % 65_535 == exponent % 65_535
                    && !reader.contradicts(&row.as_recovery())
            });
        let Some(row) = row else {
            budget.refund(held);
            kept.report.record(|o| &mut o.rejected, exponent);
            continue;
        };
        rank.add(&row.as_recovery());
        *rows_bytes += held;
        rows.push(row);
        kept.report.record(|o| &mut o.used, exponent);
    }
    Ok(outage)
}

/// Which packets an execution copies for keeping.
#[derive(Clone, Debug)]
pub struct Capture {
    /// At most [`MAX_ARCHIVED_RECOVERY`].
    pub max_packets: usize,
    /// Most bytes of copies, critical set included.
    pub byte_limit: usize,
    /// Exponents already kept; never copied again.
    pub known: Vec<u32>,
}

/// Copies an execution made of packets it read, once the whole set verified. Copies are
/// optional: memory the execution needs, or the capture limits, skip them.
#[derive(Debug, Default)]
pub struct Captured {
    /// `None` when the set lacks slice checksums or the copy did not fit.
    pub critical: Option<CriticalSet>,
    /// Exact recovery packets, one per exponent, supplemental rows first.
    pub recovery: Vec<Vec<u8>>,
}

/// Bytes [`Captured`] holds, as charged.
pub(super) fn held(captured: Option<&Captured>) -> usize {
    captured.map_or(0, |captured| {
        captured.critical.as_ref().map_or(0, |c| c.as_bytes().len())
            + captured.recovery.iter().map(Vec::capacity).sum::<usize>()
    })
}

/// What the rest of a repair still needs once the supplemental rows are read.
#[derive(Clone, Copy)]
pub(super) struct Headroom {
    pub missing: usize,
    pub inputs: usize,
    pub slice_size: usize,
    /// Solver rows already charged.
    pub rows: usize,
    /// Peak of the final verification pass.
    pub pass4: usize,
}

/// Copies supplemental rows before the solver consumes them, leaving the solver and the
/// final pass all they may need.
pub(super) fn copy_rows(
    capture: &Capture,
    rows: &[OwnedRecovery],
    headroom: Headroom,
    budget: &mut Budget,
) -> Vec<Vec<u8>> {
    let reserve = Repair::workspace_for(headroom.slice_size, headroom.inputs, headroom.missing)
        .map_or(usize::MAX, |solver| {
            solver
                .saturating_sub(headroom.rows)
                .saturating_add(headroom.pass4)
        });
    let known: BTreeSet<u32> = capture.known.iter().map(|e| e % 65_535).collect();
    let limit = capture.max_packets.min(MAX_ARCHIVED_RECOVERY);
    let mut copies = Vec::new();
    let mut bytes = 0usize;
    for row in rows {
        if copies.len() >= limit {
            break;
        }
        if known.contains(&(row.exponent() % 65_535)) {
            continue;
        }
        let length = row.data().len() + ROW_HEADER;
        if bytes.saturating_add(length) > capture.byte_limit
            || budget.available() < reserve.saturating_add(length)
        {
            break;
        }
        let Ok(packet) = row.to_packet() else { break };
        if budget.metadata(packet.capacity()).is_err() {
            break;
        }
        bytes += packet.capacity();
        copies.push(packet);
    }
    copies
}

/// Adds the critical set and the reader's rows to the supplemental copies, within the
/// capture limits and the memory still free.
pub(super) fn finish_capture(
    capture: &Capture,
    reader: &Reader,
    set: &RepairSet<'_>,
    mut recovery: Vec<Vec<u8>>,
    budget: &mut Budget,
) -> Captured {
    let mut bytes: usize = recovery.iter().map(Vec::capacity).sum();
    let room = |bytes: usize, budget: &Budget| {
        capture
            .byte_limit
            .saturating_sub(bytes)
            .min(budget.available())
    };
    let critical = reader
        .critical_set(set.id(), room(bytes, budget))
        .ok()
        .filter(|critical| budget.metadata(critical.as_bytes().len()).is_ok());
    bytes += critical.as_ref().map_or(0, |c| c.as_bytes().len());
    let exponent = |packet: &[u8]| {
        u32::from_le_bytes(
            packet[64..ROW_HEADER]
                .try_into()
                .expect("verified recovery packets hold an exponent"),
        ) % 65_535
    };
    let mut seen: BTreeSet<u32> = capture.known.iter().map(|e| e % 65_535).collect();
    seen.extend(recovery.iter().map(|packet| exponent(packet)));
    let limit = capture.max_packets.min(MAX_ARCHIVED_RECOVERY);
    for packet in reader
        .recovery_packets(set.id(), set.slice_size())
        .unwrap_or_default()
    {
        if recovery.len() >= limit {
            break;
        }
        if seen.contains(&exponent(packet)) {
            continue;
        }
        if packet.len() > room(bytes, budget) {
            break;
        }
        let mut copy = Vec::new();
        if copy.try_reserve_exact(packet.len()).is_err()
            || budget.metadata(copy.capacity()).is_err()
        {
            break;
        }
        copy.extend_from_slice(packet);
        seen.insert(exponent(packet));
        bytes += copy.capacity();
        recovery.push(copy);
    }
    Captured { critical, recovery }
}

/// New recovery packets read for keeping.
#[derive(Debug)]
pub struct Collection {
    /// Verified recovery packets of the set, exactly as posted, one per exponent, none
    /// of them known. At most [`MAX_ARCHIVED_RECOVERY`] minus the known exponents.
    pub packets: Vec<Vec<u8>>,
    /// `memory_bytes` is already charged for `packets`.
    pub remaining: Limits,
    pub transferred_bytes: u64,
    /// Why collection ended before its target: cancellation, a limit, memory or a
    /// provider failure. `packets` still holds every complete packet read before it.
    /// `None` when the target was reached or no posting held more.
    pub stopped: Option<Error>,
}

/// Reads PAR2 postings of the NZB for recovery packets of `critical`'s set that `known`
/// lacks, up to [`MAX_ARCHIVED_RECOVERY`] in all. Reads only PAR2 postings: a posting
/// that does not start with PAR2 data ends after its first article, so source files are
/// never read whole. Reads use the health workload and count against `limits`, so the
/// caller sets the run budget and cancels to yield. Ignores `context.candidates`.
///
/// Fails, keeping nothing, for a release over the repair size limit or a posting whose
/// packets disagree with `critical` or with each other.
pub async fn collect_recovery(
    client: &Client,
    nzb: &nzb::Nzb,
    critical: &CriticalSet,
    known: &[u32],
    limits: Limits,
    context: Context,
    cancel: &CancellationToken,
) -> Result<Collection, Error> {
    check_release_size(nzb)?;
    let set = critical.set();
    let size = critical.slice_size();
    let known: Vec<u32> = known
        .iter()
        .map(|e| e % 65_535)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let target = MAX_ARCHIVED_RECOVERY.saturating_sub(known.len());
    let parity = context.parity.clone();
    let mut budget = Budget::new(
        limits,
        cancel.clone(),
        Context {
            candidates: None,
            ..context
        },
    );
    if target == 0 {
        return Ok(Collection {
            packets: Vec::new(),
            remaining: limits,
            transferred_bytes: 0,
            stopped: None,
        });
    }
    let mut reader = Reader::collecting(set, size, target, &known);
    let mut charged = 0;
    // The stored index goes first, so posted metadata that disagrees with it conflicts.
    feed(&mut reader, critical.as_bytes(), &mut budget, &mut charged)?;
    end_volume(&mut reader, &mut budget, &mut charged)?;
    let mut order = Vec::new();
    let mut names = 0;
    for (index, file) in nzb.files.iter().enumerate() {
        budget.comparison()?;
        if parity
            .as_ref()
            .is_some_and(|known| known.non_parity.contains(&index))
        {
            continue;
        }
        let name = file.name().to_ascii_lowercase();
        budget.metadata(name.len() + 64)?;
        names += name.len() + 64;
        let declared: u64 = file.segments.iter().map(|s| u64::from(s.bytes)).sum();
        order.push((index, file, name, declared));
    }
    let need = (target as u64).saturating_mul((size + ROW_HEADER) as u64);
    // Known volumes of this set, then unclassified postings, then other sets' volumes.
    // Within each, recovery volumes before indexes, and the smallest volume that may
    // hold the remaining rows first. Names and sizes only order reads.
    order.sort_by_key(|(index, _, name, declared)| {
        let bucket = match parity.as_ref().and_then(|known| known.sets.get(index)) {
            Some(known) if *known == set => 0u8,
            None => 1,
            Some(_) => 2,
        };
        (
            bucket,
            volume_stem(name).is_none(),
            *declared < need,
            *declared,
        )
    });
    budget.scratch(MAX_DECODED_LEN)?;
    let mut stopped = None;
    let files = order
        .iter()
        .map(|(_, file, name, _)| (*file, name.as_str()));
    if let Err(error) = collect(
        client,
        files,
        &mut reader,
        target,
        &mut budget,
        &mut charged,
    )
    .await
    {
        if matches!(error, Error::Content(_) | Error::Ambiguous(_)) {
            return Err(error);
        }
        stopped = Some(error);
    }
    budget.scratch(0)?;
    if reader.recovery_conflict(set, size) {
        return Err(Error::Content(infinidysk_par2::Error::Invalid(
            "conflicting recovery slices",
        )));
    }
    if reader
        .critical_set(set, critical.as_bytes().len())
        .ok()
        .as_ref()
        != Some(critical)
    {
        return Err(Error::Ambiguous(
            "posted PAR2 metadata disagrees with the kept index",
        ));
    }
    let kept = reader.recovery_packets(set, size)?;
    let mut packets = Vec::new();
    let mut held = 0usize;
    for packet in kept.into_iter().take(target) {
        let length = packet.len();
        budget.metadata(length)?;
        let mut copy = Vec::new();
        copy.try_reserve_exact(length)
            .map_err(|_| Error::Allocation)?;
        copy.extend_from_slice(packet);
        held += length;
        packets.push(copy);
    }
    drop(reader);
    budget.refund(charged);
    budget.refund(names);
    let mut remaining = budget.limits;
    remaining.memory_bytes = limits.memory_bytes.saturating_sub(held);
    Ok(Collection {
        packets,
        remaining,
        transferred_bytes: budget.network_bytes,
        stopped,
    })
}

async fn collect(
    client: &Client,
    files: impl Iterator<Item = (&nzb::File, &str)>,
    reader: &mut Reader,
    target: usize,
    budget: &mut Budget,
    charged: &mut usize,
) -> Result<(), Error> {
    for (file, name) in files {
        if reader.collected() >= target {
            break;
        }
        let mut parity = std::path::Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("par2"));
        let mut classified = false;
        let mut head = Vec::new();
        let mut previous = None;
        for segment in &file.segments {
            if previous.is_some_and(|number: i64| segment.number != number.saturating_add(1)) {
                end_volume(reader, budget, charged)?;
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
                    end_volume(reader, budget, charged)?;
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
                feed(reader, &head, budget, charged)?;
                head.clear();
            }
            classified = true;
            feed(reader, data, budget, charged)?;
            if reader.collected() >= target {
                break;
            }
        }
        end_volume(reader, budget, charged)?;
    }
    settle(reader, budget, charged)
}
