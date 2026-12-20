//! PAR2 parsing, verification, and incremental repair (sans-I/O).
//!
//! [`read`] takes whatever prefix of a PAR2 file has been fetched and returns the file
//! descriptions and slice checksums of its recovery set. Damaged packets are skipped by
//! rescanning for the next packet magic, like other PAR2 clients do.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use md5::{Digest, Md5};

mod archive;
mod field;
mod plan;
mod repair;
mod verify;

pub use archive::{CriticalSet, MAX_ARCHIVED_RECOVERY};
pub use plan::{RepairSet, Source};
pub use repair::{Error, Input, OwnedRecovery, Rank, Recovered, Recovery, Repair};
pub use verify::{Verified, Verifier};

const MAGIC: &[u8; 8] = b"PAR2\0PKT";
const HEADER: usize = 64;
/// Non-recovery packets larger than this are treated as damage.
const MAX_PACKET: usize = 16 << 20;
/// Candidate packets up to this size are always checksummed even after the large-packet
/// failed-MD5 budget is exhausted. Because `PAR2\0PKT` + valid length headers cannot start
/// closer than 16 bytes apart, checking every small candidate stays O(n).
const SMALL_PACKET: usize = 256;
/// Failed MD5 bytes hashed per byte of scanned input for packets larger than
/// [`SMALL_PACKET`], keeping damage rescanning O(n).
const FAILED_HASH_FACTOR: usize = 4;
/// Base failed-MD5 allowance so small damaged prefixes can resync.
const FAILED_HASH_SLACK: usize = 64 << 10;
const MAIN: &[u8; 16] = b"PAR 2.0\0Main\0\0\0\0";
const FILE_DESC: &[u8; 16] = b"PAR 2.0\0FileDesc";
const IFSC: &[u8; 16] = b"PAR 2.0\0IFSC\0\0\0\0";
const RECOVERY: &[u8; 16] = b"PAR 2.0\0RecvSlic";
const UNICODE_NAME: &[u8; 16] = b"PAR 2.0\0UniFileN";

pub type Id = [u8; 16];

#[derive(Debug, Default)]
pub struct Index {
    pub set_id: Option<Id>,
    /// Zero when no main packet was found.
    pub slice_size: u64,
    /// Files in main-packet order (or packet order without a main packet).
    pub files: Vec<File>,
    /// A recovery-slice header was seen; metadata may still be incomplete.
    pub reached_recovery: bool,
    /// The buffer ended inside a packet; more bytes may yield more packets.
    pub truncated: bool,
    /// Damage rescanning hit its failed-MD5 work budget and skipped at least one
    /// candidate packet larger than 256 bytes.
    pub rescan_limited: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub id: Id,
    /// MD5 of the whole file.
    pub hash: Id,
    /// MD5 of the first 16 KiB, used to match obfuscated files.
    pub hash_16k: Id,
    pub length: u64,
    pub name: String,
    /// Per-slice checksums; empty when the IFSC packet was not seen.
    pub slices: Vec<Slice>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slice {
    pub md5: Id,
    pub crc32: u32,
}

/// MD5 of the first 16 KiB of a file, as stored in [`File::hash_16k`].
pub fn hash_16k(start: &[u8]) -> Id {
    Md5::digest(&start[..start.len().min(16 << 10)]).into()
}

impl Slice {
    /// Checks one slice of file data; the last slice may be short and is zero-padded.
    pub fn matches(&self, slice_size: u64, data: &[u8]) -> bool {
        Self::checksum(slice_size, data).as_ref() == Some(self)
    }

    /// Hash one unpadded input slice, including PAR2's final zero padding.
    pub fn checksum(slice_size: u64, data: &[u8]) -> Option<Self> {
        // The callback is always false, so cancellation cannot discard a checksum.
        Self::checksum_cancellable(slice_size, data, &|| false)
            .ok()
            .flatten()
    }

    pub(crate) fn matches_cancellable(
        &self,
        slice_size: u64,
        data: &[u8],
        cancelled: &impl Fn() -> bool,
    ) -> Result<bool, Error> {
        Ok(Self::checksum_cancellable(slice_size, data, cancelled)?.as_ref() == Some(self))
    }

    fn checksum_cancellable(
        slice_size: u64,
        data: &[u8],
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<Self>, Error> {
        static ZEROS: [u8; 4096] = [0; 4096];
        let Some(mut pad) = slice_size.checked_sub(data.len() as u64) else {
            return Ok(None);
        };
        let mut md5 = Md5::new();
        let mut crc = 0;
        for chunk in data.chunks(65_536) {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            md5.update(chunk);
            crc = simd_yenc::crc32(crc, chunk);
        }
        while pad > 0 {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            let n = usize::try_from(pad).map_or(ZEROS.len(), |p| p.min(ZEROS.len()));
            md5.update(&ZEROS[..n]);
            crc = simd_yenc::crc32(crc, &ZEROS[..n]);
            pad -= n as u64;
        }
        Ok(Some(Self {
            md5: md5.finalize().into(),
            crc32: crc,
        }))
    }
}

struct Packet<'a> {
    set: Id,
    kind: &'a [u8],
    body: &'a [u8],
}

/// A verified packet of the scanned buffer.
struct Found {
    set: Id,
    kind: [u8; 16],
    body: Range<usize>,
}

/// Tracks large-packet failed-MD5 work so damage rescanning stays O(n).
#[derive(Default)]
struct RescanBudget {
    /// Furthest packet end (`p + len`) whose large-packet MD5 was evaluated.
    max_end: usize,
    /// Cumulative bytes hashed by failed large-packet MD5 checks.
    hashed_fail: usize,
    /// At least one candidate packet was skipped due to the failed-MD5 budget.
    limited: bool,
    /// Bytes admitted shadow discards may hash, charged up front because they run in
    /// parallel and would otherwise only be charged after they fail.
    discard_hashed: usize,
}

impl RescanBudget {
    /// Admits a large candidate packet ending at `end` of length `len`, or records that
    /// the budget was exhausted.
    fn admit(&mut self, end: usize, len: usize) -> bool {
        let candidate_max_end = self.max_end.max(end);
        let budget = candidate_max_end
            .saturating_mul(FAILED_HASH_FACTOR)
            .saturating_add(FAILED_HASH_SLACK);
        if self.hashed_fail.saturating_add(len) > budget {
            self.limited = true;
            return false;
        }
        self.max_end = candidate_max_end;
        true
    }

    /// Admits a large dependent shadow discard that may hash up to `len` bytes, keeping all
    /// in-flight discard hashing within the same O(n) allowance as failed MD5 checks.
    /// Uses its own counter so a refused discard never blocks an independent target row.
    fn admit_discard(&mut self, start: usize, len: usize) -> bool {
        // A forged outer length must not enlarge the allowance for overlapping rows.
        let budget = start
            .saturating_add(len)
            .saturating_mul(FAILED_HASH_FACTOR)
            .saturating_add(FAILED_HASH_SLACK);
        if self.discard_hashed.saturating_add(len) > budget {
            return false;
        }
        self.discard_hashed += len;
        true
    }

    const fn record_failure(&mut self, len: usize) {
        self.hashed_fail = self.hashed_fail.saturating_add(len);
    }
}

/// Where scanning a growing buffer stopped.
#[derive(Default)]
struct Scan {
    pos: usize,
    reached_recovery: bool,
    truncated: bool,
    /// `pos` is a candidate packet that needs more bytes.
    waiting: bool,
    budget: RescanBudget,
}

impl Scan {
    /// Scans `buf` from where the previous call stopped; `buf` extends that call's buffer.
    /// `base` is the stream offset of `buf[0]`, so the work budget survives dropped input.
    /// `accept` gets the range of each checksum-verified packet, header included.
    fn run(&mut self, buf: &[u8], base: usize, mut accept: impl FnMut(Range<usize>)) {
        self.truncated = false;
        self.waiting = false;
        while let Some(p) = buf[self.pos..]
            .windows(MAGIC.len())
            .position(|w| w == MAGIC)
            .map(|p| p + self.pos)
        {
            let Some(header) = buf.get(p..p + HEADER) else {
                (self.pos, self.truncated, self.waiting) = (p, true, true);
                return;
            };
            let len = usize::try_from(u64::from_le_bytes(
                header[8..16].try_into().expect("8-byte slice"),
            ))
            .unwrap_or(usize::MAX);
            let kind = &header[48..64];
            let recovery = kind == RECOVERY;
            if len < HEADER || len % 4 != 0 || (!recovery && len > MAX_PACKET) {
                self.pos = p + MAGIC.len();
                continue;
            }
            if recovery {
                self.reached_recovery = true;
            }
            let Some(packet) = p.checked_add(len).and_then(|end| buf.get(p..end)) else {
                (self.pos, self.truncated, self.waiting) = (p, !recovery, true);
                return;
            };
            let end = p + len;
            let large = len > SMALL_PACKET;
            if large && !self.budget.admit(base.saturating_add(end), len) {
                self.pos = p + MAGIC.len();
                continue;
            }
            if <[u8; 16]>::from(Md5::digest(&packet[32..])) != header[16..32] {
                if large {
                    self.budget.record_failure(len);
                }
                self.pos = p + MAGIC.len();
                continue;
            }
            self.pos = end;
            accept(p..end);
        }
        // Magic may straddle the end of `buf`.
        self.pos = self.pos.max(buf.len().saturating_sub(MAGIC.len() - 1));
    }
}

impl Found {
    /// The verified packet at `packet` of `buf`.
    fn new(buf: &[u8], packet: Range<usize>) -> Self {
        Self {
            set: buf[packet.start + 32..packet.start + 48]
                .try_into()
                .expect("16-byte slice"),
            kind: buf[packet.start + 48..packet.start + HEADER]
                .try_into()
                .expect("16-byte slice"),
            body: packet.start + HEADER..packet.end,
        }
    }
}

fn index(scan: &Scan, found: &[Found], buf: &[u8]) -> Index {
    let mut index = Index {
        reached_recovery: scan.reached_recovery,
        truncated: scan.truncated,
        rescan_limited: scan.budget.limited,
        ..Index::default()
    };
    let packets: Vec<Packet> = found
        .iter()
        .filter(|f| &f.kind != RECOVERY)
        .map(|f| Packet {
            set: f.set,
            kind: &f.kind,
            body: &buf[f.body.clone()],
        })
        .collect();
    build(&mut index, &packets);
    index
}

/// Parses the PAR2 packets in `buf`, which may be any prefix of a PAR2 file.
pub fn read(buf: &[u8]) -> Index {
    let mut scan = Scan::default();
    let mut found = Vec::new();
    scan.run(buf, 0, |packet| found.push(Found::new(buf, packet)));
    index(&scan, &found, buf)
}

/// Charge for one ordered-map entry, including its share of a B-tree node.
const MAP_ENTRY: usize = 64;

#[derive(Clone, Copy)]
enum Overflow {
    Memory { required: usize, limit: usize },
    Allocation,
}

impl Overflow {
    const fn into_error(self) -> Error {
        match self {
            Self::Memory { required, limit } => Error::Memory { required, limit },
            Self::Allocation => Error::Allocation,
        }
    }
}

/// Makes room for `extra` more items in `vec` within `spare` bytes, doubling when it can.
fn grow<T>(vec: &mut Vec<T>, extra: usize, spare: usize) -> Result<(), Overflow> {
    let Some(needed) = vec.len().checked_add(extra) else {
        return Err(Overflow::Memory {
            required: usize::MAX,
            limit: spare,
        });
    };
    if needed <= vec.capacity() {
        return Ok(());
    }
    let item = size_of::<T>().max(1);
    let need_bytes = (needed - vec.capacity())
        .checked_mul(item)
        .ok_or(Overflow::Memory {
            required: usize::MAX,
            limit: spare,
        })?;
    if need_bytes > spare {
        return Err(Overflow::Memory {
            required: need_bytes,
            limit: spare,
        });
    }
    let most = vec.capacity().saturating_add(spare / item);
    let target = needed.max(vec.capacity().saturating_mul(2)).min(most);
    vec.try_reserve_exact(target - vec.len())
        .map_err(|_| Overflow::Allocation)
}

/// The verified packets a [`Reader`] keeps after it drops their input.
#[derive(Default)]
struct Kept {
    /// Verified metadata packets (`Main`, `FileDesc`, `IFSC`, `UniFileN`), header included.
    meta_bytes: Vec<u8>,
    meta_found: Vec<Found>,
    /// Metadata packet MD5 to the first kept packet with it, so repeats are kept once.
    meta_digests: BTreeMap<Id, usize>,
    /// Kept verified recovery packets, each exact-sized so optional rows can be evicted.
    recovery_packets: Vec<Vec<u8>>,
    /// Sum of `packet.capacity()` across `recovery_packets`.
    recovery_bytes: usize,
    /// Payload MD5 per `(set, slice_size, exponent % 65_535)` across every verified recovery
    /// packet seen, including rows dropped by `recovery_limit` or evicted for metadata.
    recovery_digests: BTreeMap<(Id, usize, u32), Id>,
    /// `(set, slice_size)` pairs where two verified recovery rows shared an exponent with
    /// different payloads.
    recovery_conflicts: BTreeSet<(Id, usize)>,
    /// Sets with at least one verified packet, kept or not.
    sets: BTreeSet<Id>,
    /// Stream offset and set of the first verified packet after each volume boundary.
    firsts: Vec<(usize, Id)>,
    /// A verified packet was seen since the last volume boundary.
    started: bool,
    /// Most allocated recovery bytes to keep; `Some(_)` makes recovery rows optional and
    /// evictable when required metadata needs space. `None` keeps them all.
    recovery_limit: Option<usize>,
    /// What [`Self::retained`] may reach while scanning the current input.
    limit: usize,
    /// First limit/allocation failure for a required packet. Sticky: the reader is incomplete.
    overflow: Option<Overflow>,
    /// Keeps only the rows one collection wants; see [`Reader::collecting`].
    target: Option<Target>,
}

/// The recovery rows a collecting [`Reader`] keeps: up to `max_rows` new exponents of
/// one `(set, slice_size)`.
struct Target {
    set: Id,
    slice_size: usize,
    max_rows: usize,
    /// Normalized exponents the caller already holds.
    skip: BTreeSet<u32>,
    kept: usize,
}

impl Kept {
    fn recovery_retained(&self) -> usize {
        self.recovery_bytes + self.recovery_packets.capacity() * size_of::<Vec<u8>>()
    }

    fn retained(&self) -> usize {
        self.meta_bytes.capacity()
            + self.meta_found.capacity() * size_of::<Found>()
            + self.recovery_retained()
            + (self.meta_digests.len()
                + self.recovery_digests.len()
                + self.recovery_conflicts.len()
                + self.sets.len())
                * MAP_ENTRY
            + self.firsts.capacity() * size_of::<(usize, Id)>()
    }

    fn spare(&self) -> usize {
        self.limit.saturating_sub(self.retained())
    }

    /// Evicts optional recovery payloads until at least `shortfall` bytes are freed.
    /// Keeps `recovery_digests` and `recovery_conflicts` so conflict detection still holds.
    fn evict_recovery(&mut self, mut shortfall: usize) {
        if self.recovery_limit.is_none() {
            return;
        }
        while shortfall > 0 {
            let Some(packet) = self.recovery_packets.pop() else {
                break;
            };
            let freed = packet.capacity();
            self.recovery_bytes -= freed;
            shortfall = shortfall.saturating_sub(freed);
            if self.recovery_packets.is_empty() {
                let slots = self.recovery_packets.capacity() * size_of::<Vec<u8>>();
                self.recovery_packets = Vec::new();
                shortfall = shortfall.saturating_sub(slots);
            }
        }
    }

    fn ensure_room(&mut self, need: usize) -> Result<(), Overflow> {
        let shortfall = self
            .retained()
            .saturating_add(need)
            .saturating_sub(self.limit);
        if shortfall > 0 {
            self.evict_recovery(shortfall);
        }
        let spare = self.spare();
        if need > spare {
            return Err(Overflow::Memory {
                required: need,
                limit: spare,
            });
        }
        Ok(())
    }

    /// Records a verified packet found at stream `offset`.
    fn accept(&mut self, packet: &[u8], offset: usize) {
        if self.overflow.is_some() {
            return;
        }
        if let Err(error) = self.record(packet, offset) {
            self.overflow = Some(error);
        }
    }

    fn record(&mut self, packet: &[u8], offset: usize) -> Result<(), Overflow> {
        let set: Id = packet[32..48].try_into().expect("16-byte slice");
        if !self.sets.contains(&set) {
            self.ensure_room(MAP_ENTRY)?;
            self.sets.insert(set);
        }
        if !self.started {
            let need = if self.firsts.len() == self.firsts.capacity() {
                size_of::<(usize, Id)>()
            } else {
                0
            };
            self.ensure_room(need)?;
            let spare = self.spare();
            grow(&mut self.firsts, 1, spare)?;
            self.firsts.push((offset, set));
            self.started = true;
        }
        let kind = &packet[48..64];
        if kind == RECOVERY {
            return self.record_recovery(set, packet);
        }
        if kind != MAIN && kind != FILE_DESC && kind != IFSC && kind != UNICODE_NAME {
            return Ok(());
        }
        let digest: Id = packet[16..32].try_into().expect("16-byte slice");
        let known = self.meta_digests.get(&digest).copied();
        if known.is_some_and(|i| {
            let f = &self.meta_found[i];
            self.meta_bytes[f.body.start - HEADER..f.body.end] == *packet
        }) {
            return Ok(());
        }
        // A digest shared by different bytes keeps both packets but maps only the first.
        let entry = if known.is_none() { MAP_ENTRY } else { 0 };
        let bytes_need = self
            .meta_bytes
            .len()
            .checked_add(packet.len())
            .map(|n| n.saturating_sub(self.meta_bytes.capacity()));
        let found_need = if self.meta_found.len() == self.meta_found.capacity() {
            size_of::<Found>()
        } else {
            0
        };
        let total_need = bytes_need
            .and_then(|b| b.checked_add(found_need))
            .and_then(|b| b.checked_add(entry))
            .ok_or_else(|| Overflow::Memory {
                required: usize::MAX,
                limit: self.spare(),
            })?;
        self.ensure_room(total_need)?;
        let spare = self.spare() - found_need - entry;
        grow(&mut self.meta_bytes, packet.len(), spare)?;
        let spare = self.spare() - entry;
        grow(&mut self.meta_found, 1, spare)?;
        if known.is_none() {
            self.meta_digests.insert(digest, self.meta_found.len());
        }
        let start = self.meta_bytes.len();
        self.meta_bytes.extend_from_slice(packet);
        self.meta_found
            .push(Found::new(&self.meta_bytes, start..self.meta_bytes.len()));
        Ok(())
    }

    fn record_recovery(&mut self, set: Id, packet: &[u8]) -> Result<(), Overflow> {
        let Some(slice_size) = packet.len().checked_sub(HEADER + 4) else {
            return Ok(());
        };
        let exponent =
            u32::from_le_bytes(packet[HEADER..HEADER + 4].try_into().expect("4-byte slice"))
                % 65_535;
        let payload_md5: Id = Md5::digest(&packet[HEADER + 4..]).into();
        let key = (set, slice_size, exponent);
        if let Some(&previous) = self.recovery_digests.get(&key) {
            if previous != payload_md5 && !self.recovery_conflicts.contains(&(set, slice_size)) {
                self.ensure_room(MAP_ENTRY)?;
                self.recovery_conflicts.insert((set, slice_size));
            }
            return Ok(());
        }
        self.ensure_room(MAP_ENTRY)?;
        self.recovery_digests.insert(key, payload_md5);
        if let Some(target) = &self.target
            && ((target.set, target.slice_size) != (set, slice_size)
                || target.skip.contains(&exponent)
                || target.kept >= target.max_rows)
        {
            return Ok(());
        }
        let slot_need = if self.recovery_packets.len() == self.recovery_packets.capacity() {
            size_of::<Vec<u8>>()
        } else {
            0
        };
        let total_need = packet.len().checked_add(slot_need);
        if let Some(cap) = self.recovery_limit {
            let rem_cap = cap.saturating_sub(self.recovery_retained());
            let budget = self.spare().min(rem_cap);
            if total_need.is_none_or(|n| n > budget) {
                return Ok(());
            }
            if grow(&mut self.recovery_packets, 1, budget - packet.len()).is_err() {
                return Ok(());
            }
            let mut stored = Vec::new();
            if stored.try_reserve_exact(packet.len()).is_err() {
                return Ok(());
            }
            stored.extend_from_slice(packet);
            self.recovery_bytes += stored.capacity();
            self.recovery_packets.push(stored);
            return Ok(());
        }
        let total_need = total_need.ok_or_else(|| Overflow::Memory {
            required: usize::MAX,
            limit: self.spare(),
        })?;
        self.ensure_room(total_need)?;
        let spare = self.spare() - packet.len();
        grow(&mut self.recovery_packets, 1, spare)?;
        let mut stored = Vec::new();
        stored
            .try_reserve_exact(packet.len())
            .map_err(|_| Overflow::Allocation)?;
        stored.extend_from_slice(packet);
        self.recovery_bytes += stored.capacity();
        self.recovery_packets.push(stored);
        if let Some(target) = &mut self.target {
            target.kept += 1;
        }
        Ok(())
    }
}

/// [`read`] over PAR2 data fetched piece by piece, scanning each byte once. It keeps
/// each distinct verified packet once and drops the rest of the input, so redundant
/// recovery volumes cost only the packets they add.
#[derive(Default)]
pub struct Reader {
    /// Unscanned input, plus scanned input not yet dropped; starts at stream offset `discarded`.
    // ponytail: a recovery packet waits here whole even when it will be dropped, so a read
    // briefly holds up to two slices. Hash skipped packets as they stream if slices outgrow that.
    window: Vec<u8>,
    discarded: usize,
    scan: Scan,
    kept: Kept,
}

impl Reader {
    /// Keeps at most `limit` allocated bytes of recovery packets; later ones are verified,
    /// checked for exponent conflicts, and dropped. Metadata packets always take priority
    /// and evict kept recovery rows when needed to stay within the retained byte limit.
    pub fn with_recovery_limit(limit: usize) -> Self {
        Self {
            kept: Kept {
                recovery_limit: Some(limit),
                ..Kept::default()
            },
            ..Self::default()
        }
    }

    /// Keeps up to `max_rows` verified recovery packets of `(set, slice_size)` whose
    /// normalized exponents are not in `skip`, and no other recovery rows. Kept rows are
    /// required: they are never evicted, and one that does not fit makes the reader
    /// incomplete. Metadata of every set is kept as usual.
    pub fn collecting(set: Id, slice_size: usize, max_rows: usize, skip: &[u32]) -> Self {
        Self {
            kept: Kept {
                target: Some(Target {
                    set,
                    slice_size,
                    max_rows,
                    skip: skip.iter().map(|exponent| exponent % 65_535).collect(),
                    kept: 0,
                }),
                ..Kept::default()
            },
            ..Self::default()
        }
    }

    /// Recovery rows a [`Self::collecting`] reader kept so far; zero otherwise.
    pub fn collected(&self) -> usize {
        self.kept.target.as_ref().map_or(0, |target| target.kept)
    }

    /// Take the verified rows of a collecting reader, including partial progress
    /// when the next packet did not fit. Keep the original packet allocations.
    pub fn into_collected(self) -> Result<Vec<Vec<u8>>, Error> {
        let Some(target) = &self.kept.target else {
            return Err(Error::Invalid("expected a collecting reader"));
        };
        if self.recovery_conflict(target.set, target.slice_size) {
            return Err(Error::Invalid("conflicting recovery slices"));
        }
        Ok(self.kept.recovery_packets)
    }

    /// Admits input while the bytes pushed so far stay within `byte_limit`. The reader
    /// keeps no more than it was given, so its packets and records stay within it too.
    pub fn push_bounded(&mut self, data: &[u8], byte_limit: usize) -> bool {
        if self
            .buffered()
            .checked_add(data.len())
            .is_none_or(|length| length > byte_limit)
        {
            return false;
        }
        self.push_within(data, usize::MAX).is_ok()
    }

    /// Admits input while [`Self::retained_bytes`] stays within `byte_limit`. Returns
    /// [`Error::Memory`] with the required and available bytes when input or a required
    /// verified packet does not fit.
    pub fn push_retained(&mut self, data: &[u8], byte_limit: usize) -> Result<(), Error> {
        self.push_within(data, byte_limit)
    }

    pub fn push(&mut self, data: &[u8]) {
        if self.kept.overflow.is_some() {
            return;
        }
        // Unbounded input is refused only when allocation fails. Record it so `complete`
        // and `memory_error` report it, since the caller cannot retry.
        if let Err(overflow) = self.admit(data, usize::MAX) {
            self.kept.overflow = Some(overflow);
            return;
        }
        self.run();
    }

    fn push_within(&mut self, data: &[u8], byte_limit: usize) -> Result<(), Error> {
        if let Some(error) = self.kept.overflow {
            return Err(error.into_error());
        }
        // A refused input is not recorded: the caller may retry it with a larger limit.
        self.admit(data, byte_limit).map_err(Overflow::into_error)?;
        self.run();
        self.memory_error().map_or(Ok(()), Err)
    }

    /// Appends `data` to the window when it fits within `byte_limit`, evicting optional
    /// recovery rows first. Leaves the reader unchanged apart from evictions otherwise.
    fn admit(&mut self, data: &[u8], byte_limit: usize) -> Result<(), Overflow> {
        let extra = self
            .window
            .len()
            .checked_add(data.len())
            .map(|needed| needed.saturating_sub(self.window.capacity()));
        if let Some(extra) = extra {
            let shortfall = self
                .retained_bytes()
                .saturating_add(extra)
                .saturating_sub(byte_limit);
            if shortfall > 0 {
                self.kept.evict_recovery(shortfall);
            }
            // Storage already held can exceed a lowered limit even when the input needs no growth.
            let retained = self.retained_bytes();
            if retained > byte_limit {
                return Err(Overflow::Memory {
                    required: retained.saturating_add(extra) - byte_limit,
                    limit: 0,
                });
            }
        }
        let spare = byte_limit.saturating_sub(self.retained_bytes());
        grow(&mut self.window, data.len(), spare)?;
        self.window.extend_from_slice(data);
        self.kept.limit = byte_limit.saturating_sub(self.window.capacity());
        Ok(())
    }

    fn run(&mut self) {
        let (window, kept, base) = (&self.window, &mut self.kept, self.discarded);
        self.scan.run(window, base, |packet| {
            kept.accept(&window[packet.clone()], base + packet.start);
        });
        // Drop scanned input once it outweighs the rest, so bytes moved stay below bytes dropped.
        let pos = self.scan.pos;
        if pos > 0 && pos >= self.window.len() - pos {
            self.window.drain(..pos);
            self.discarded += pos;
            self.scan.pos = 0;
        }
    }

    /// A skipped article or a new volume cannot continue an incomplete packet. Whole
    /// packets buffered after it, such as metadata after recovery data, still count.
    pub fn end_volume(&mut self) {
        while self.scan.waiting {
            self.scan.pos += 1;
            self.run();
        }
        self.discarded += self.window.len();
        self.window = Vec::new();
        self.scan.pos = 0;
        self.scan.reached_recovery = false;
        self.scan.truncated = false;
        self.kept.started = false;
    }

    /// False once a verified packet could not be kept within a limit; the reader then
    /// lacks packets its input held.
    pub const fn complete(&self) -> bool {
        self.kept.overflow.is_none()
    }

    /// The limit or allocation error that made [`Self::complete`] false, if any.
    pub const fn memory_error(&self) -> Option<Error> {
        match self.kept.overflow {
            Some(overflow) => Some(overflow.into_error()),
            None => None,
        }
    }

    /// Bytes pushed so far.
    pub const fn buffered(&self) -> usize {
        self.discarded + self.window.len()
    }

    /// Estimated heap bytes held: undropped input capacity, kept packet capacities, and
    /// per-entry map allowances (excluding transient reallocation spikes and OS allocator
    /// overhead).
    pub fn retained_bytes(&self) -> usize {
        self.window.capacity() + self.kept.retained()
    }

    /// The set of the first checksum-validated packet starting at or after `start`, a
    /// volume boundary such as [`Self::buffered`] after [`Self::end_volume`].
    pub fn volume_set(&self, start: usize) -> Option<Id> {
        let firsts = &self.kept.firsts;
        let index = firsts.partition_point(|&(offset, _)| offset < start);
        firsts.get(index).map(|&(_, set)| set)
    }

    /// Recovery sets with at least one checksum-validated packet.
    pub fn sets(&self) -> Vec<Id> {
        self.kept.sets.iter().copied().collect()
    }

    pub const fn reached_recovery(&self) -> bool {
        self.scan.reached_recovery
    }

    pub const fn rescan_limited(&self) -> bool {
        self.scan.budget.limited
    }

    /// Equivalent to [`read`] on the concatenated input when no volume boundaries were
    /// declared, except that a repeated packet counts once. [`Self::end_volume`] prevents
    /// packets from spanning a gap.
    pub fn index(&self) -> Index {
        index(&self.scan, &self.kept.meta_found, &self.kept.meta_bytes)
    }

    /// Build a complete repair set from the buffered packets of one or more volumes.
    /// The caller admits buffered packet storage separately from solver workspace.
    pub fn repair_set(&self, set: Id) -> Result<RepairSet<'_>, Error> {
        plan::read(self, set, false)
    }

    /// File descriptions can verify complete hashes even without IFSC packets.
    pub fn verification_set(&self, set: Id) -> Result<RepairSet<'_>, Error> {
        plan::read(self, set, true)
    }

    pub fn recovery_slices(&self, set: Id, slice_size: usize) -> Result<Vec<Recovery<'_>>, Error> {
        plan::recovery(self, set, slice_size)
    }

    /// The exact verified recovery packets kept for `(set, slice_size)`, one per normalized
    /// exponent, in the order they were read. Refuses a set whose rows conflict.
    pub fn recovery_packets(&self, set: Id, slice_size: usize) -> Result<Vec<&[u8]>, Error> {
        archive::recovery_packets(self, set, slice_size)
    }

    /// `row` differs from a verified recovery packet with its exponent (mod 65535) that
    /// this reader saw, whether or not it kept that packet's payload.
    pub fn contradicts(&self, row: &Recovery<'_>) -> bool {
        let key = (row.set(), row.data.len(), row.exponent() % 65_535);
        self.kept
            .recovery_digests
            .get(&key)
            .is_some_and(|&seen| seen != <Id>::from(Md5::digest(row.data)))
    }

    /// Two verified recovery packets of `(set, slice_size)` shared an exponent but not
    /// their payload.
    fn recovery_conflict(&self, set: Id, slice_size: usize) -> bool {
        self.kept.recovery_conflicts.contains(&(set, slice_size))
    }

    /// The complete critical packets of `set` as canonical bytes; see [`CriticalSet`].
    pub fn critical_set(&self, set: Id, byte_limit: usize) -> Result<CriticalSet, Error> {
        archive::critical_set(self, set, byte_limit)
    }

    /// Adds `set`'s recovery rows in packets found since packet `from` to `rank`, so a
    /// growing read is counted without rescanning; returns the `from` of the next call.
    pub fn recovery_rank(
        &self,
        set: Id,
        slice_size: usize,
        from: usize,
        rank: &mut Rank<'_>,
    ) -> Result<usize, Error> {
        plan::recovery_rank(self, set, slice_size, from, rank)
    }
}

/// Streaming chunk size and unwanted-packet streaming threshold for [`RecoveryReader`].
/// Keeps `window` tiny even when articles are multi-megabyte or contain oversized packets.
const RECOVERY_SCAN_CHUNK: usize = 64 * 1024;

#[derive(Clone, Copy)]
enum RecoveryError {
    RescanLimit,
    Overflow(Overflow),
    Conflict,
    Cancelled,
}

impl RecoveryError {
    const fn into_error(self) -> Error {
        match self {
            Self::Overflow(overflow) => overflow.into_error(),
            Self::RescanLimit => Error::Invalid("recovery rescan limit exceeded"),
            Self::Conflict => Error::Invalid("conflicting recovery slices"),
            Self::Cancelled => Error::Cancelled,
        }
    }
}

struct ShadowDiscard {
    pkt_md5: Id,
    len: usize,
    exponent: u32,
    remaining: usize,
    pkt_hasher: Md5,
    payload_hasher: Md5,
}

struct ShadowCollect {
    start: usize,
    header: [u8; HEADER + 4],
    exponent: u32,
    remaining: usize,
    pkt_hasher: Md5,
    payload_hasher: Md5,
    data: Vec<u8>,
}

enum ShadowActive {
    /// Collecting bytes for a candidate 68-byte target recovery header (`len < 68`).
    Header {
        start: usize,
        buf: [u8; HEADER + 4],
        len: usize,
    },
    /// Streaming an independent target recovery row found inside an unverified outer span.
    Collect(Box<ShadowCollect>),
}

/// Shadow target-row scanner carried by streamed `Skip`/`Discard` packets. Uses zero heap
/// memory while scanning valid unrelated or dependent packets, yet still detects and
/// captures checksum-valid target recovery rows hidden inside an outer packet with a
/// corrupt length (whether truncated at `end_volume` or failing MD5 at its claimed end).
#[derive(Default)]
struct ShadowScanner {
    /// Up to 7 trailing bytes outside `active` so `MAGIC` split across chunks is caught.
    tail: [u8; MAGIC.len() - 1],
    tail_len: usize,
    active: Option<ShadowActive>,
    /// Dependent target candidates tracked in parallel with `active` so a corrupt or
    /// truncated dependent candidate never shadows an independent target row inside it.
    discards: Vec<ShadowDiscard>,
    /// Verified target rows buffered until the outer streamed packet fails or truncates.
    pending_rows: Vec<OwnedRecovery>,
    pending_rows_bytes: usize,
    /// Verified target normalized-exponent digests buffered until the outer packet fails.
    pending_digests: BTreeMap<u32, Id>,
    pending_conflict: bool,
    pending_error: Option<RecoveryError>,
}

impl ShadowScanner {
    fn retained_bytes(&self) -> usize {
        self.pending_rows_bytes
            + self.pending_rows.capacity() * size_of::<OwnedRecovery>()
            + self.discards.capacity() * size_of::<ShadowDiscard>()
            + self.pending_digests.len() * MAP_ENTRY
            + match &self.active {
                Some(ShadowActive::Collect(collect)) => collect.data.capacity(),
                _ => 0,
            }
    }

    fn set_tail(&mut self, bytes: &[u8]) {
        let keep = bytes.len().min(MAGIC.len() - 1);
        self.tail[..keep].copy_from_slice(&bytes[bytes.len() - keep..]);
        self.tail_len = keep;
    }

    fn feed_discards(
        &mut self,
        chunk: &[u8],
        existing_digests: &BTreeMap<u32, Id>,
        rescan_budget: &mut RescanBudget,
        spare_total: usize,
    ) {
        if self.discards.is_empty() || chunk.is_empty() {
            return;
        }
        // Keep the admitted allocation, including while recording finished digests.
        let mut active = std::mem::take(&mut self.discards);
        let spare = spare_total.saturating_sub(active.capacity() * size_of::<ShadowDiscard>());
        active.retain_mut(|discard| {
            let take = chunk.len().min(discard.remaining);
            let piece = &chunk[..take];
            discard.pkt_hasher.update(piece);
            discard.payload_hasher.update(piece);
            discard.remaining -= take;
            if discard.remaining > 0 {
                return true;
            }
            if <[u8; 16]>::from(discard.pkt_hasher.clone().finalize()) == discard.pkt_md5 {
                self.record_pending_digest(
                    discard.exponent % 65_535,
                    discard.payload_hasher.clone().finalize().into(),
                    existing_digests,
                    spare,
                );
            } else if discard.len > SMALL_PACKET {
                rescan_budget.record_failure(discard.len);
            }
            false
        });
        self.discards = active;
    }

    // Only surface refusals if the outer packet fails validation. Otherwise its
    // contents were never candidates. A skipped digest could hide a conflict.
    fn admit_discard(
        &mut self,
        start: usize,
        len: usize,
        spare: usize,
        budget: &mut RescanBudget,
    ) -> bool {
        let error = if len > SMALL_PACKET && !budget.admit_discard(start, len) {
            RecoveryError::RescanLimit
        } else if let Err(err) = grow(&mut self.discards, 1, spare) {
            RecoveryError::Overflow(err)
        } else {
            return true;
        };
        self.pending_error.get_or_insert(error);
        false
    }

    /// Keeps the first rank-preview memory refusal so a skipped row is not silently lost.
    fn record_preview_refusal(&mut self, result: &Result<bool, Error>) {
        if let Err(Error::Memory { required, limit }) = *result
            && self.pending_error.is_none()
        {
            self.pending_error = Some(RecoveryError::Overflow(Overflow::Memory {
                required,
                limit,
            }));
        }
    }

    fn record_pending_digest(
        &mut self,
        norm: u32,
        payload_md5: Id,
        existing_digests: &BTreeMap<u32, Id>,
        spare_total: usize,
    ) {
        if let Some(&prev) = self
            .pending_digests
            .get(&norm)
            .or_else(|| existing_digests.get(&norm))
        {
            if prev != payload_md5 {
                self.pending_conflict = true;
            }
            return;
        }
        let avail = spare_total.saturating_sub(self.retained_bytes());
        if MAP_ENTRY > avail {
            if self.pending_error.is_none() {
                self.pending_error = Some(RecoveryError::Overflow(Overflow::Memory {
                    required: MAP_ENTRY,
                    limit: avail,
                }));
            }
            return;
        }
        self.pending_digests.insert(norm, payload_md5);
    }

    #[allow(clippy::too_many_arguments)] // Shared reader state passed without borrowing `self`.
    fn feed(
        &mut self,
        input: &[u8],
        input_start: usize,
        set: Id,
        slice_size: usize,
        expected_len: Option<usize>,
        existing_digests: &BTreeMap<u32, Id>,
        rescan_budget: &mut RescanBudget,
        rank: &mut Rank<'_>,
        spare_total: usize,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), RecoveryError> {
        let mut offset = 0;
        let mut fed_discards = 0;
        while offset < input.len() {
            if cancelled() {
                return Err(RecoveryError::Cancelled);
            }
            match self.active.take() {
                None => {
                    let rest = &input[offset..];
                    let tail = &self.tail[..self.tail_len];
                    if let Some(p) = find_magic_split(tail, rest, 0) {
                        let magic_start = input_start
                            .saturating_add(offset)
                            .saturating_add(p)
                            .saturating_sub(self.tail_len);
                        let mut buf = [0u8; HEADER + 4];
                        buf[..MAGIC.len()].copy_from_slice(MAGIC);
                        // `tail_len < MAGIC.len()`, so `p + MAGIC.len() > tail_len` always.
                        let advance = p + MAGIC.len() - self.tail_len;
                        self.tail_len = 0;
                        offset += advance;
                        self.active = Some(ShadowActive::Header {
                            start: magic_start,
                            buf,
                            len: MAGIC.len(),
                        });
                    } else {
                        let total = self.tail_len + rest.len();
                        let keep = total.min(MAGIC.len() - 1);
                        let mut next_tail = [0u8; MAGIC.len() - 1];
                        copy_split(tail, rest, total - keep, &mut next_tail[..keep]);
                        self.tail = next_tail;
                        self.tail_len = keep;
                        offset = input.len();
                        break;
                    }
                }
                Some(ShadowActive::Header {
                    mut start,
                    mut buf,
                    mut len,
                }) => {
                    let take = (HEADER + 4 - len).min(input.len() - offset);
                    buf[len..len + take].copy_from_slice(&input[offset..offset + take]);
                    len += take;
                    offset += take;
                    if len < HEADER + 4 {
                        self.active = Some(ShadowActive::Header { start, buf, len });
                        break;
                    }
                    let pkt_len = usize::try_from(u64::from_le_bytes(
                        buf[8..16].try_into().expect("8-byte slice"),
                    ))
                    .unwrap_or(usize::MAX);
                    let is_target = expected_len == Some(pkt_len)
                        && &buf[32..48] == set.as_slice()
                        && &buf[48..64] == RECOVERY;
                    let large = pkt_len > SMALL_PACKET;
                    if is_target
                        && (!large || rescan_budget.admit(start.saturating_add(pkt_len), pkt_len))
                    {
                        let exponent = u32::from_le_bytes(
                            buf[HEADER..HEADER + 4].try_into().expect("4-byte slice"),
                        );
                        let preview_limit = spare_total.saturating_sub(self.retained_bytes());
                        let extra = self.pending_rows.iter().map(OwnedRecovery::exponent);
                        match rank.is_independent_with(extra, exponent, preview_limit, cancelled) {
                            Ok(true) => {
                                let norm = exponent % 65_535;
                                let digest_need = if self.pending_digests.contains_key(&norm)
                                    || existing_digests.contains_key(&norm)
                                {
                                    0
                                } else {
                                    MAP_ENTRY
                                };
                                let slot_need =
                                    if self.pending_rows.len() == self.pending_rows.capacity() {
                                        size_of::<OwnedRecovery>()
                                    } else {
                                        0
                                    };
                                let avail = spare_total.saturating_sub(self.retained_bytes());
                                let total_need = slice_size
                                    .checked_add(slot_need)
                                    .and_then(|n| n.checked_add(digest_need));
                                if let Some(need) = total_need
                                    && need <= avail
                                {
                                    let mut data = Vec::new();
                                    if data.try_reserve_exact(slice_size).is_ok() {
                                        let mut pkt_hasher = Md5::new();
                                        pkt_hasher.update(&buf[32..HEADER + 4]);
                                        self.active =
                                            Some(ShadowActive::Collect(Box::new(ShadowCollect {
                                                start,
                                                header: buf,
                                                exponent,
                                                remaining: slice_size,
                                                pkt_hasher,
                                                payload_hasher: Md5::new(),
                                                data,
                                            })));
                                        continue;
                                    }
                                    if self.pending_error.is_none() {
                                        self.pending_error =
                                            Some(RecoveryError::Overflow(Overflow::Allocation));
                                    }
                                } else if self.pending_error.is_none() {
                                    self.pending_error =
                                        Some(RecoveryError::Overflow(Overflow::Memory {
                                            required: total_need.unwrap_or(usize::MAX),
                                            limit: avail,
                                        }));
                                }
                            }
                            Err(Error::Cancelled) => return Err(RecoveryError::Cancelled),
                            result @ (Ok(false) | Err(_)) => {
                                self.record_preview_refusal(&result);
                                // Track dependent candidate in parallel without stopping header
                                // scanning, so a truncated dependent candidate cannot hide a
                                // valid independent target row inside its claimed span.
                                if offset > fed_discards {
                                    self.feed_discards(
                                        &input[fed_discards..offset],
                                        existing_digests,
                                        rescan_budget,
                                        spare_total,
                                    );
                                    fed_discards = offset;
                                }
                                let avail = spare_total.saturating_sub(self.retained_bytes());
                                if self.admit_discard(start, pkt_len, avail, rescan_budget) {
                                    let pkt_md5: Id =
                                        buf[16..32].try_into().expect("16-byte slice");
                                    let mut pkt_hasher = Md5::new();
                                    pkt_hasher.update(&buf[32..HEADER + 4]);
                                    self.discards.push(ShadowDiscard {
                                        pkt_md5,
                                        len: pkt_len,
                                        exponent,
                                        remaining: slice_size,
                                        pkt_hasher,
                                        payload_hasher: Md5::new(),
                                    });
                                }
                            }
                        }
                    }
                    // Continue scanning after `MAGIC` so nested target rows are still found.
                    if let Some(rel) = buf[MAGIC.len()..]
                        .windows(MAGIC.len())
                        .position(|w| w == MAGIC)
                    {
                        let shift = MAGIC.len() + rel;
                        start = start.saturating_add(shift);
                        let rem = HEADER + 4 - shift;
                        buf.copy_within(shift..HEADER + 4, 0);
                        self.active = Some(ShadowActive::Header {
                            start,
                            buf,
                            len: rem,
                        });
                    } else {
                        self.set_tail(&buf[MAGIC.len()..]);
                    }
                }
                Some(ShadowActive::Collect(mut collect)) => {
                    let take = collect.remaining.min(input.len() - offset);
                    let chunk = &input[offset..offset + take];
                    collect.pkt_hasher.update(chunk);
                    collect.payload_hasher.update(chunk);
                    collect.data.extend_from_slice(chunk);
                    collect.remaining -= take;
                    offset += take;
                    if collect.remaining > 0 {
                        self.active = Some(ShadowActive::Collect(collect));
                        break;
                    }
                    let ShadowCollect {
                        start,
                        header,
                        exponent,
                        pkt_hasher,
                        payload_hasher,
                        data,
                        ..
                    } = *collect;
                    let len = HEADER + 4 + slice_size;
                    if <[u8; 16]>::from(pkt_hasher.finalize()) == header[16..32] {
                        let payload_md5: Id = payload_hasher.finalize().into();
                        let data_cap = data.capacity();
                        self.record_pending_digest(
                            exponent % 65_535,
                            payload_md5,
                            existing_digests,
                            spare_total.saturating_sub(data_cap),
                        );
                        let slot_spare = spare_total
                            .saturating_sub(self.retained_bytes())
                            .saturating_sub(data_cap);
                        if grow(&mut self.pending_rows, 1, slot_spare).is_ok() {
                            self.pending_rows_bytes += data_cap;
                            self.pending_rows.push(OwnedRecovery {
                                set,
                                exponent,
                                data,
                            });
                        } else if self.pending_error.is_none() {
                            self.pending_error = Some(RecoveryError::Overflow(Overflow::Memory {
                                required: size_of::<OwnedRecovery>(),
                                limit: slot_spare,
                            }));
                        }
                    } else {
                        if len > SMALL_PACKET {
                            rescan_budget.record_failure(len);
                        }
                        if offset > fed_discards {
                            self.feed_discards(
                                &input[fed_discards..offset],
                                existing_digests,
                                rescan_budget,
                                spare_total.saturating_sub(data.capacity()),
                            );
                            fed_discards = offset;
                        }
                        self.rescan_collect_failed(
                            start,
                            header,
                            data,
                            set,
                            slice_size,
                            expected_len,
                            rescan_budget,
                            rank,
                            spare_total,
                            cancelled,
                        )?;
                    }
                }
            }
        }
        if offset > fed_discards {
            self.feed_discards(
                &input[fed_discards..offset],
                existing_digests,
                rescan_budget,
                spare_total,
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // Rescan of failed shadow `Collect` reusing `data`.
    fn rescan_collect_failed(
        &mut self,
        pkt_start: usize,
        header: [u8; HEADER + 4],
        mut data: Vec<u8>,
        set: Id,
        slice_size: usize,
        expected_len: Option<usize>,
        rescan_budget: &mut RescanBudget,
        rank: &mut Rank<'_>,
        spare_total: usize,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), RecoveryError> {
        let head = &header[MAGIC.len()..];
        let hlen = head.len();
        let total = hlen + data.len();
        let base = pkt_start.saturating_add(MAGIC.len());
        let mut at = 0;
        while let Some(p) = find_magic_split(head, &data, at) {
            if cancelled() {
                return Err(RecoveryError::Cancelled);
            }
            let cand_start = base.saturating_add(p);
            if p + HEADER + 4 > total {
                let rem = total - p;
                let mut buf = [0u8; HEADER + 4];
                copy_split(head, &data, p, &mut buf[..rem]);
                self.active = Some(ShadowActive::Header {
                    start: cand_start,
                    buf,
                    len: rem,
                });
                return Ok(());
            }
            let mut header68 = [0u8; HEADER + 4];
            copy_split(head, &data, p, &mut header68);
            let pkt_len = usize::try_from(u64::from_le_bytes(
                header68[8..16].try_into().expect("8-byte slice"),
            ))
            .unwrap_or(usize::MAX);
            let is_target = expected_len == Some(pkt_len)
                && &header68[32..48] == set.as_slice()
                && &header68[48..64] == RECOVERY;
            let large = pkt_len > SMALL_PACKET;
            if !is_target
                || (large && !rescan_budget.admit(cand_start.saturating_add(pkt_len), pkt_len))
            {
                at = p + MAGIC.len();
                continue;
            }
            let exponent = u32::from_le_bytes(
                header68[HEADER..HEADER + 4]
                    .try_into()
                    .expect("4-byte slice"),
            );
            let data_start = p + HEADER + 4 - hlen;
            let preview_limit = spare_total
                .saturating_sub(self.retained_bytes())
                .saturating_sub(data.capacity());
            let extra = self.pending_rows.iter().map(OwnedRecovery::exponent);
            match rank.is_independent_with(extra, exponent, preview_limit, cancelled) {
                Ok(true) => {
                    data.drain(..data_start);
                    let mut pkt_hasher = Md5::new();
                    pkt_hasher.update(&header68[32..HEADER + 4]);
                    pkt_hasher.update(&data);
                    let mut payload_hasher = Md5::new();
                    payload_hasher.update(&data);
                    let remaining = slice_size - data.len();
                    self.active = Some(ShadowActive::Collect(Box::new(ShadowCollect {
                        start: cand_start,
                        header: header68,
                        exponent,
                        remaining,
                        pkt_hasher,
                        payload_hasher,
                        data,
                    })));
                    return Ok(());
                }
                Err(Error::Cancelled) => return Err(RecoveryError::Cancelled),
                result @ (Ok(false) | Err(_)) => {
                    self.record_preview_refusal(&result);
                    let avail = spare_total
                        .saturating_sub(self.retained_bytes())
                        .saturating_sub(data.capacity());
                    if self.admit_discard(cand_start, pkt_len, avail, rescan_budget) {
                        let pkt_md5: Id = header68[16..32].try_into().expect("16-byte slice");
                        let mut pkt_hasher = Md5::new();
                        pkt_hasher.update(&header68[32..HEADER + 4]);
                        pkt_hasher.update(&data[data_start..]);
                        let mut payload_hasher = Md5::new();
                        payload_hasher.update(&data[data_start..]);
                        let remaining = slice_size - (data.len() - data_start);
                        self.discards.push(ShadowDiscard {
                            pkt_md5,
                            len: pkt_len,
                            exponent,
                            remaining,
                            pkt_hasher,
                            payload_hasher,
                        });
                    }
                    at = p + MAGIC.len();
                }
            }
        }
        let keep = total.min(MAGIC.len() - 1);
        let mut tail = [0u8; MAGIC.len() - 1];
        copy_split(head, &data, total - keep, &mut tail[..keep]);
        self.tail = tail;
        self.tail_len = keep;
        Ok(())
    }
}

enum StreamPacket {
    /// Unwanted packet larger than [`RECOVERY_SCAN_CHUNK`] (wrong set, wrong slice size,
    /// or non-recovery): stream-hashed with zero payload retention, with a shadow target
    /// detector so corrupt lengths cannot hide valid target recovery rows.
    Skip {
        pkt_md5: Id,
        len: usize,
        remaining: usize,
        pkt_hasher: Md5,
        shadow: Box<ShadowScanner>,
    },
    /// Target `(set, slice_size)` recovery packet larger than [`RECOVERY_SCAN_CHUNK`] whose
    /// exponent is linearly dependent: stream-hashed for packet integrity and conflict
    /// detection with zero payload retention, plus shadow detection on corruption.
    Discard {
        pkt_md5: Id,
        len: usize,
        exponent: u32,
        remaining: usize,
        pkt_hasher: Md5,
        payload_hasher: Md5,
        shadow: Box<ShadowScanner>,
    },
    /// Independent target `(set, slice_size)` recovery packet written directly into its
    /// exact-sized owned slice buffer with zero duplicate copy.
    Collect {
        start: usize,
        header: [u8; HEADER + 4],
        exponent: u32,
        remaining: usize,
        pkt_hasher: Md5,
        payload_hasher: Md5,
        data: Vec<u8>,
    },
}

impl StreamPacket {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Skip { shadow, .. } | Self::Discard { shadow, .. } => shadow.retained_bytes(),
            Self::Collect { data, .. } => data.capacity(),
        }
    }
}

/// Finds `MAGIC` inside the virtual concatenation `head ++ tail` at or after `from`.
fn find_magic_split(head: &[u8], tail: &[u8], from: usize) -> Option<usize> {
    let hlen = head.len();
    let total = hlen + tail.len();
    if from + MAGIC.len() > total {
        return None;
    }
    if from + MAGIC.len() <= hlen
        && let Some(pos) = head[from..].windows(MAGIC.len()).position(|w| w == MAGIC)
    {
        return Some(from + pos);
    }
    let bridge_start = from.max(hlen.saturating_sub(MAGIC.len() - 1));
    let bridge_end = hlen.min(total - MAGIC.len() + 1);
    for pos in bridge_start..bridge_end {
        let in_head = hlen - pos;
        if head[pos..].eq(&MAGIC[..in_head]) && tail[..MAGIC.len() - in_head].eq(&MAGIC[in_head..])
        {
            return Some(pos);
        }
    }
    let tail_from = from.saturating_sub(hlen);
    tail.get(tail_from..)?
        .windows(MAGIC.len())
        .position(|w| w == MAGIC)
        .map(|pos| hlen + tail_from + pos)
}

/// Copies `dst.len()` bytes starting at `offset` from virtual buffer `head ++ tail`.
fn copy_split(head: &[u8], tail: &[u8], offset: usize, dst: &mut [u8]) {
    let hlen = head.len();
    let dlen = dst.len();
    if offset < hlen {
        let take = (hlen - offset).min(dlen);
        dst[..take].copy_from_slice(&head[offset..offset + take]);
        if take < dlen {
            dst[take..].copy_from_slice(&tail[..dlen - take]);
        }
    } else {
        let t = offset - hlen;
        dst.copy_from_slice(&tail[t..t + dlen]);
    }
}

/// Feeds `range` of virtual buffer `head ++ tail` into `hasher`.
fn update_split(hasher: &mut Md5, head: &[u8], tail: &[u8], range: Range<usize>) {
    let hlen = head.len();
    if range.start < hlen {
        let end_head = range.end.min(hlen);
        hasher.update(&head[range.start..end_head]);
        if range.end > hlen {
            hasher.update(&tail[..range.end - hlen]);
        }
    } else {
        hasher.update(&tail[range.start - hlen..range.end - hlen]);
    }
}

fn record_recovery_digest(
    digests: &mut BTreeMap<u32, Id>,
    norm: u32,
    payload_md5: Id,
    available: usize,
) -> Result<(), RecoveryError> {
    if let Some(&previous) = digests.get(&norm) {
        if previous != payload_md5 {
            return Err(RecoveryError::Conflict);
        }
        return Ok(());
    }
    if MAP_ENTRY > available {
        return Err(RecoveryError::Overflow(Overflow::Memory {
            required: MAP_ENTRY,
            limit: available,
        }));
    }
    digests.insert(norm, payload_md5);
    Ok(())
}

/// Targeted supplemental recovery scanner built on [`Scan`]'s validation and linear-work
/// rescan budget. Retains only verified, linearly independent recovery payloads for one
/// `(set, slice_size)`, writing large target slices directly into their owned buffers and
/// stream-hashing unwanted or linearly dependent packets without buffering their payloads.
pub struct RecoveryReader {
    set: Id,
    slice_size: usize,
    window: Vec<u8>,
    discarded: usize,
    scan: Scan,
    stream: Option<StreamPacket>,
    /// Payload MD5 per normalized exponent (`exponent % 65_535`) for `(set, slice_size)`.
    digests: BTreeMap<u32, Id>,
    /// Independent verified recovery rows kept in exact-sized payload buffers.
    rows: Vec<OwnedRecovery>,
    /// Sum of `row.data.capacity()` across `rows`.
    rows_bytes: usize,
    /// Active caller byte limit for the current call (`window + kept_retained <= byte_limit`).
    byte_limit: usize,
    error: Option<RecoveryError>,
}

impl RecoveryReader {
    /// Starts a collector for `(set, slice_size)`, seeded with exponent digests and
    /// conflict state already observed by `seed` during discovery. Verifies the seed
    /// digest storage fits inside `byte_limit` before allocating it.
    pub fn new(
        set: Id,
        slice_size: usize,
        seed: &Reader,
        byte_limit: usize,
    ) -> Result<Self, Error> {
        if slice_size == 0 || !slice_size.is_multiple_of(4) {
            return Err(Error::Invalid(
                "slice size must be a positive multiple of four",
            ));
        }
        if seed.kept.recovery_conflicts.contains(&(set, slice_size)) {
            return Err(Error::Invalid("conflicting recovery slices"));
        }
        let seed_entries = seed
            .kept
            .recovery_digests
            .keys()
            .filter(|&&(seen_set, seen_size, _)| seen_set == set && seen_size == slice_size)
            .count();
        let needed = seed_entries.saturating_mul(MAP_ENTRY);
        if needed > byte_limit {
            return Err(Error::Memory {
                required: needed,
                limit: byte_limit,
            });
        }
        let mut digests = BTreeMap::new();
        for (&(seen_set, seen_size, exp), &payload_md5) in &seed.kept.recovery_digests {
            if seen_set == set && seen_size == slice_size {
                digests.insert(exp, payload_md5);
            }
        }
        Ok(Self {
            set,
            slice_size,
            window: Vec::new(),
            discarded: 0,
            scan: Scan::default(),
            stream: None,
            digests,
            rows: Vec::new(),
            rows_bytes: 0,
            byte_limit,
            error: None,
        })
    }

    fn kept_retained(&self) -> usize {
        self.rows_bytes
            + self.rows.capacity() * size_of::<OwnedRecovery>()
            + self.digests.len() * MAP_ENTRY
            + self.stream.as_ref().map_or(0, StreamPacket::retained_bytes)
    }

    /// Estimated heap bytes held: undropped input window, in-flight target slice buffer,
    /// kept independent slice buffers, and per-exponent digest map entries.
    pub fn retained_bytes(&self) -> usize {
        self.window.capacity() + self.kept_retained()
    }

    /// Sum of owned slice buffer capacities currently collected in [`Self::rows`].
    pub const fn rows_bytes(&self) -> usize {
        self.rows_bytes
    }

    fn status(&self) -> Result<(), Error> {
        self.error.map_or(Ok(()), |error| Err(error.into_error()))
    }

    fn spare(&self) -> usize {
        self.byte_limit.saturating_sub(self.retained_bytes())
    }

    fn expected_len(&self) -> Option<usize> {
        HEADER
            .checked_add(4)
            .and_then(|n| n.checked_add(self.slice_size))
    }

    /// Scans `data` within `byte_limit`, keeping only verified recovery payloads for
    /// `(set, slice_size)` that increase `rank`.
    pub fn push_retained(
        &mut self,
        data: &[u8],
        byte_limit: usize,
        rank: &mut Rank<'_>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), Error> {
        self.status()?;
        if cancelled() {
            self.error = Some(RecoveryError::Cancelled);
            return Err(Error::Cancelled);
        }
        let retained = self.retained_bytes();
        if retained > byte_limit {
            return Err(Error::Memory {
                required: retained - byte_limit,
                limit: 0,
            });
        }
        self.byte_limit = byte_limit;
        let mut rest = data;
        while !rest.is_empty() && self.error.is_none() {
            if cancelled() {
                self.error = Some(RecoveryError::Cancelled);
                break;
            }
            if self.stream.is_some() {
                let consumed = self.feed_stream(rest, rank, cancelled);
                rest = &rest[consumed..];
                continue;
            }
            let take = rest.len().min(RECOVERY_SCAN_CHUNK);
            let piece = &rest[..take];
            let spare = self.spare();
            if let Err(overflow) = grow(&mut self.window, piece.len(), spare) {
                return Err(overflow.into_error());
            }
            self.window.extend_from_slice(piece);
            rest = &rest[take..];
            self.scan_window(rank, cancelled, false);
        }
        self.status()
    }

    fn feed_stream(
        &mut self,
        input: &[u8],
        rank: &mut Rank<'_>,
        cancelled: &impl Fn() -> bool,
    ) -> usize {
        let Some(mut stream) = self.stream.take() else {
            return 0;
        };
        let chunk_start = self.discarded;
        let expected_len = self.expected_len();
        let spare_total = self.spare();
        let (consumed, done) = match &mut stream {
            StreamPacket::Skip {
                remaining,
                pkt_hasher,
                shadow,
                ..
            } => {
                let take = input.len().min(*remaining);
                let chunk = &input[..take];
                pkt_hasher.update(chunk);
                *remaining -= take;
                if let Err(err) = shadow.feed(
                    chunk,
                    chunk_start,
                    self.set,
                    self.slice_size,
                    expected_len,
                    &self.digests,
                    &mut self.scan.budget,
                    rank,
                    spare_total,
                    cancelled,
                ) {
                    self.error = Some(err);
                }
                (take, *remaining == 0)
            }
            StreamPacket::Discard {
                remaining,
                pkt_hasher,
                payload_hasher,
                shadow,
                ..
            } => {
                let take = input.len().min(*remaining);
                let chunk = &input[..take];
                pkt_hasher.update(chunk);
                payload_hasher.update(chunk);
                *remaining -= take;
                if let Err(err) = shadow.feed(
                    chunk,
                    chunk_start,
                    self.set,
                    self.slice_size,
                    expected_len,
                    &self.digests,
                    &mut self.scan.budget,
                    rank,
                    spare_total,
                    cancelled,
                ) {
                    self.error = Some(err);
                }
                (take, *remaining == 0)
            }
            StreamPacket::Collect {
                remaining,
                pkt_hasher,
                payload_hasher,
                data,
                ..
            } => {
                let take = input.len().min(*remaining);
                pkt_hasher.update(&input[..take]);
                payload_hasher.update(&input[..take]);
                data.extend_from_slice(&input[..take]);
                *remaining -= take;
                (take, *remaining == 0)
            }
        };
        self.discarded += consumed;
        if self.error.is_some() {
            return consumed;
        }
        if !done {
            self.stream = Some(stream);
            return consumed;
        }
        match stream {
            StreamPacket::Skip {
                pkt_md5,
                len,
                pkt_hasher,
                shadow,
                ..
            } => {
                if <[u8; 16]>::from(pkt_hasher.finalize()) != pkt_md5 {
                    if len > SMALL_PACKET {
                        self.scan.budget.record_failure(len);
                    }
                    self.commit_shadow(*shadow, true, rank, cancelled);
                }
            }
            StreamPacket::Discard {
                pkt_md5,
                len,
                exponent,
                pkt_hasher,
                payload_hasher,
                shadow,
                ..
            } => {
                if <[u8; 16]>::from(pkt_hasher.finalize()) == pkt_md5 {
                    let payload_md5: Id = payload_hasher.finalize().into();
                    let available = self.spare();
                    if let Err(err) = record_recovery_digest(
                        &mut self.digests,
                        exponent % 65_535,
                        payload_md5,
                        available,
                    ) {
                        self.error = Some(err);
                    }
                } else {
                    if len > SMALL_PACKET {
                        self.scan.budget.record_failure(len);
                    }
                    self.commit_shadow(*shadow, true, rank, cancelled);
                }
            }
            StreamPacket::Collect {
                start,
                header,
                exponent,
                pkt_hasher,
                payload_hasher,
                data,
                ..
            } => {
                let len = HEADER + 4 + self.slice_size;
                if <[u8; 16]>::from(pkt_hasher.finalize()) == header[16..32] {
                    let payload_md5: Id = payload_hasher.finalize().into();
                    // `data` is already out of `self.stream`; keep its capacity reserved while
                    // checking digest and `rows` slot headroom.
                    let data_cap = data.capacity();
                    let available = self.spare().saturating_sub(data_cap);
                    if let Err(err) = record_recovery_digest(
                        &mut self.digests,
                        exponent % 65_535,
                        payload_md5,
                        available,
                    ) {
                        self.error = Some(err);
                        return consumed;
                    }
                    let slot_spare = self.spare().saturating_sub(data_cap);
                    if let Err(overflow) = grow(&mut self.rows, 1, slot_spare) {
                        self.error = Some(RecoveryError::Overflow(overflow));
                        return consumed;
                    }
                    match rank.add_exponent(exponent, cancelled) {
                        Ok(true) => {
                            self.rows_bytes += data_cap;
                            self.rows.push(OwnedRecovery {
                                set: self.set,
                                exponent,
                                data,
                            });
                        }
                        Err(Error::Cancelled) => {
                            self.error = Some(RecoveryError::Cancelled);
                        }
                        Ok(false) | Err(_) => {}
                    }
                } else {
                    if len > SMALL_PACKET {
                        self.scan.budget.record_failure(len);
                    }
                    self.rescan_failed(start, header, data, rank, cancelled);
                }
            }
        }
        consumed
    }

    fn clear_window_to_stream(&mut self) {
        self.discarded += self.window.len();
        self.window.clear();
        if self.window.capacity() > RECOVERY_SCAN_CHUNK {
            self.window = Vec::new();
        }
        self.scan.pos = 0;
        self.scan.waiting = false;
    }

    fn scan_window(&mut self, rank: &mut Rank<'_>, cancelled: &impl Fn() -> bool, at_eof: bool) {
        let expected_len = self.expected_len();
        self.scan.truncated = false;
        self.scan.waiting = false;
        while self.error.is_none() {
            if cancelled() {
                self.error = Some(RecoveryError::Cancelled);
                return;
            }
            let Some(p) = self.window[self.scan.pos..]
                .windows(MAGIC.len())
                .position(|w| w == MAGIC)
                .map(|offset| offset + self.scan.pos)
            else {
                self.scan.pos = self
                    .scan
                    .pos
                    .max(self.window.len().saturating_sub(MAGIC.len() - 1));
                break;
            };
            let Some(header) = self.window.get(p..p + HEADER) else {
                (self.scan.pos, self.scan.truncated, self.scan.waiting) = (p, true, true);
                break;
            };
            let len = usize::try_from(u64::from_le_bytes(
                header[8..16].try_into().expect("8-byte slice"),
            ))
            .unwrap_or(usize::MAX);
            let kind = &header[48..64];
            let recovery = kind == RECOVERY;
            if len < HEADER || len % 4 != 0 || (!recovery && len > MAX_PACKET) {
                self.scan.pos = p + MAGIC.len();
                continue;
            }
            if recovery {
                self.scan.reached_recovery = true;
            }
            let is_target =
                recovery && expected_len == Some(len) && &header[32..48] == self.set.as_slice();
            let stream_start = self.discarded.saturating_add(p);
            let large = len > SMALL_PACKET;

            if let Some(end) = p.checked_add(len).filter(|&end| end <= self.window.len()) {
                if large
                    && !self
                        .scan
                        .budget
                        .admit(stream_start.saturating_add(len), len)
                {
                    self.scan.pos = p + MAGIC.len();
                    continue;
                }
                if <[u8; 16]>::from(Md5::digest(&self.window[p + 32..end])) != header[16..32] {
                    if large {
                        self.scan.budget.record_failure(len);
                    }
                    self.scan.pos = p + MAGIC.len();
                    continue;
                }
                self.scan.pos = end;
                if is_target {
                    self.accept_in_window(p, end, rank, cancelled);
                }
                continue;
            }

            // Packet is incomplete in `window`.
            if at_eof {
                (self.scan.pos, self.scan.truncated, self.scan.waiting) = (p, !recovery, true);
                break;
            }
            if is_target {
                if p + HEADER + 4 > self.window.len() {
                    (self.scan.pos, self.scan.truncated, self.scan.waiting) = (p, false, true);
                    break;
                }
                if large
                    && !self
                        .scan
                        .budget
                        .admit(stream_start.saturating_add(len), len)
                {
                    self.scan.pos = p + MAGIC.len();
                    continue;
                }
                let header68: [u8; HEADER + 4] = self.window[p..p + HEADER + 4]
                    .try_into()
                    .expect("68-byte header");
                let exponent = u32::from_le_bytes(
                    header68[HEADER..HEADER + 4]
                        .try_into()
                        .expect("4-byte slice"),
                );
                match rank.is_independent(exponent, cancelled) {
                    Ok(true) => {
                        let norm = exponent % 65_535;
                        let digest_need = if self.digests.contains_key(&norm) {
                            0
                        } else {
                            MAP_ENTRY
                        };
                        let slot_need = if self.rows.len() == self.rows.capacity() {
                            size_of::<OwnedRecovery>()
                        } else {
                            0
                        };
                        let available = self.spare();
                        let Some(total_need) = self
                            .slice_size
                            .checked_add(slot_need)
                            .and_then(|n| n.checked_add(digest_need))
                        else {
                            self.error = Some(RecoveryError::Overflow(Overflow::Memory {
                                required: usize::MAX,
                                limit: available,
                            }));
                            break;
                        };
                        if total_need > available {
                            self.error = Some(RecoveryError::Overflow(Overflow::Memory {
                                required: total_need,
                                limit: available,
                            }));
                            break;
                        }
                        let mut data = Vec::new();
                        if data.try_reserve_exact(self.slice_size).is_err() {
                            self.error = Some(RecoveryError::Overflow(Overflow::Allocation));
                            break;
                        }
                        let mut pkt_hasher = Md5::new();
                        pkt_hasher.update(&header68[32..HEADER + 4]);
                        let mut payload_hasher = Md5::new();
                        let already = &self.window[p + HEADER + 4..];
                        pkt_hasher.update(already);
                        payload_hasher.update(already);
                        data.extend_from_slice(already);
                        let remaining = self.slice_size - data.len();
                        self.clear_window_to_stream();
                        self.stream = Some(StreamPacket::Collect {
                            start: stream_start,
                            header: header68,
                            exponent,
                            remaining,
                            pkt_hasher,
                            payload_hasher,
                            data,
                        });
                        return;
                    }
                    Err(Error::Cancelled) => {
                        self.error = Some(RecoveryError::Cancelled);
                        break;
                    }
                    Ok(false) | Err(_) => {
                        if len > RECOVERY_SCAN_CHUNK {
                            let pkt_md5: Id = header68[16..32].try_into().expect("16-byte slice");
                            let mut pkt_hasher = Md5::new();
                            pkt_hasher.update(&header68[32..HEADER + 4]);
                            let mut payload_hasher = Md5::new();
                            let already = &self.window[p + HEADER + 4..];
                            pkt_hasher.update(already);
                            payload_hasher.update(already);
                            let remaining = self.slice_size - already.len();
                            let old = std::mem::take(&mut self.window);
                            self.discarded += old.len();
                            self.scan.pos = 0;
                            self.scan.waiting = false;
                            let mut shadow = Box::new(ShadowScanner::default());
                            let spare_total = self.spare().saturating_sub(old.capacity());
                            if let Err(err) = shadow.feed(
                                &old[p + MAGIC.len()..],
                                stream_start.saturating_add(MAGIC.len()),
                                self.set,
                                self.slice_size,
                                expected_len,
                                &self.digests,
                                &mut self.scan.budget,
                                rank,
                                spare_total,
                                cancelled,
                            ) {
                                self.error = Some(err);
                                return;
                            }
                            self.stream = Some(StreamPacket::Discard {
                                pkt_md5,
                                len,
                                exponent,
                                remaining,
                                pkt_hasher,
                                payload_hasher,
                                shadow,
                            });
                            return;
                        }
                        (self.scan.pos, self.scan.truncated, self.scan.waiting) = (p, false, true);
                        break;
                    }
                }
            } else if len > RECOVERY_SCAN_CHUNK {
                if large
                    && !self
                        .scan
                        .budget
                        .admit(stream_start.saturating_add(len), len)
                {
                    self.scan.pos = p + MAGIC.len();
                    continue;
                }
                let pkt_md5: Id = header[16..32].try_into().expect("16-byte slice");
                let mut pkt_hasher = Md5::new();
                pkt_hasher.update(&self.window[p + 32..]);
                let remaining = len - (self.window.len() - p);
                let old = std::mem::take(&mut self.window);
                self.discarded += old.len();
                self.scan.pos = 0;
                self.scan.waiting = false;
                let mut shadow = Box::new(ShadowScanner::default());
                let spare_total = self.spare().saturating_sub(old.capacity());
                if let Err(err) = shadow.feed(
                    &old[p + MAGIC.len()..],
                    stream_start.saturating_add(MAGIC.len()),
                    self.set,
                    self.slice_size,
                    expected_len,
                    &self.digests,
                    &mut self.scan.budget,
                    rank,
                    spare_total,
                    cancelled,
                ) {
                    self.error = Some(err);
                    return;
                }
                self.stream = Some(StreamPacket::Skip {
                    pkt_md5,
                    len,
                    remaining,
                    pkt_hasher,
                    shadow,
                });
                return;
            }
            (self.scan.pos, self.scan.truncated, self.scan.waiting) = (p, !recovery, true);
            break;
        }

        let pos = self.scan.pos;
        if pos > 0 && pos >= self.window.len() - pos {
            self.window.drain(..pos);
            self.discarded += pos;
            self.scan.pos = 0;
            if self.window.is_empty() && self.window.capacity() > RECOVERY_SCAN_CHUNK {
                self.window = Vec::new();
            }
        }
    }

    fn accept_in_window(
        &mut self,
        p: usize,
        end: usize,
        rank: &mut Rank<'_>,
        cancelled: &impl Fn() -> bool,
    ) {
        let exponent = u32::from_le_bytes(
            self.window[p + HEADER..p + HEADER + 4]
                .try_into()
                .expect("4-byte slice"),
        );
        let payload = &self.window[p + HEADER + 4..end];
        let payload_md5: Id = Md5::digest(payload).into();
        let available = self.spare();
        if let Err(err) =
            record_recovery_digest(&mut self.digests, exponent % 65_535, payload_md5, available)
        {
            self.error = Some(err);
            return;
        }
        match rank.is_independent(exponent, cancelled) {
            Ok(true) => {}
            Err(Error::Cancelled) => {
                self.error = Some(RecoveryError::Cancelled);
                return;
            }
            Ok(false) | Err(_) => return,
        }
        let slot_need = if self.rows.len() == self.rows.capacity() {
            size_of::<OwnedRecovery>()
        } else {
            0
        };
        let available = self.spare();
        let Some(total_need) = self.slice_size.checked_add(slot_need) else {
            self.error = Some(RecoveryError::Overflow(Overflow::Memory {
                required: usize::MAX,
                limit: available,
            }));
            return;
        };
        if total_need > available {
            self.error = Some(RecoveryError::Overflow(Overflow::Memory {
                required: total_need,
                limit: available,
            }));
            return;
        }
        if let Err(overflow) = grow(&mut self.rows, 1, available - self.slice_size) {
            self.error = Some(RecoveryError::Overflow(overflow));
            return;
        }
        let mut data = Vec::new();
        if data.try_reserve_exact(self.slice_size).is_err() {
            self.error = Some(RecoveryError::Overflow(Overflow::Allocation));
            return;
        }
        data.extend_from_slice(&self.window[p + HEADER + 4..end]);
        match rank.add_exponent(exponent, cancelled) {
            Ok(true) => {
                self.rows_bytes += data.capacity();
                self.rows.push(OwnedRecovery {
                    set: self.set,
                    exponent,
                    data,
                });
            }
            Err(Error::Cancelled) => {
                self.error = Some(RecoveryError::Cancelled);
            }
            Ok(false) | Err(_) => {}
        }
    }

    /// Rescans `header[8..68] ++ data` after a `Collect` packet fails MD5 verification,
    /// reusing `data` in place if another independent target packet starts inside it.
    fn rescan_failed(
        &mut self,
        pkt_start: usize,
        header: [u8; HEADER + 4],
        mut data: Vec<u8>,
        rank: &mut Rank<'_>,
        cancelled: &impl Fn() -> bool,
    ) {
        let head = &header[MAGIC.len()..];
        let hlen = head.len();
        let total = hlen + data.len();
        let base = pkt_start.saturating_add(MAGIC.len());
        let expected_len = self.expected_len();
        let mut at = 0;
        while let Some(p) = find_magic_split(head, &data, at) {
            if cancelled() {
                self.error = Some(RecoveryError::Cancelled);
                return;
            }
            let cand_start = base.saturating_add(p);
            if p + HEADER > total {
                let rem = total - p;
                let mut tail = [0u8; HEADER];
                copy_split(head, &data, p, &mut tail[..rem]);
                drop(data);
                self.stage_tail(&tail[..rem], cand_start, true, true);
                return;
            }
            let mut hdr = [0u8; HEADER];
            copy_split(head, &data, p, &mut hdr);
            let len = usize::try_from(u64::from_le_bytes(
                hdr[8..16].try_into().expect("8-byte slice"),
            ))
            .unwrap_or(usize::MAX);
            let kind = &hdr[48..64];
            let recovery = kind == RECOVERY;
            if len < HEADER || len % 4 != 0 || (!recovery && len > MAX_PACKET) {
                at = p + MAGIC.len();
                continue;
            }
            if recovery {
                self.scan.reached_recovery = true;
            }
            let is_target =
                recovery && expected_len == Some(len) && &hdr[32..48] == self.set.as_slice();
            let large = len > SMALL_PACKET;

            if is_target {
                // `total == 60 + slice_size < 68 + slice_size == len`, so a target packet
                // starting inside `V` is always incomplete here.
                if p + HEADER + 4 > total {
                    let rem = total - p;
                    let mut tail = [0u8; HEADER + 4];
                    copy_split(head, &data, p, &mut tail[..rem]);
                    drop(data);
                    self.stage_tail(&tail[..rem], cand_start, false, true);
                    return;
                }
                if large && !self.scan.budget.admit(cand_start.saturating_add(len), len) {
                    at = p + MAGIC.len();
                    continue;
                }
                let mut header68 = [0u8; HEADER + 4];
                copy_split(head, &data, p, &mut header68);
                let exponent = u32::from_le_bytes(
                    header68[HEADER..HEADER + 4]
                        .try_into()
                        .expect("4-byte slice"),
                );
                let data_start = p + HEADER + 4 - hlen;
                match rank.is_independent(exponent, cancelled) {
                    Ok(true) => {
                        // Reuse `data`'s exact `slice_size` allocation in place.
                        data.drain(..data_start);
                        let mut pkt_hasher = Md5::new();
                        pkt_hasher.update(&header68[32..HEADER + 4]);
                        pkt_hasher.update(&data);
                        let mut payload_hasher = Md5::new();
                        payload_hasher.update(&data);
                        let remaining = self.slice_size - data.len();
                        self.discarded = base + total;
                        self.stream = Some(StreamPacket::Collect {
                            start: cand_start,
                            header: header68,
                            exponent,
                            remaining,
                            pkt_hasher,
                            payload_hasher,
                            data,
                        });
                        return;
                    }
                    Err(Error::Cancelled) => {
                        self.error = Some(RecoveryError::Cancelled);
                        return;
                    }
                    Ok(false) | Err(_) => {
                        if len > RECOVERY_SCAN_CHUNK {
                            let pkt_md5: Id = header68[16..32].try_into().expect("16-byte slice");
                            let mut pkt_hasher = Md5::new();
                            pkt_hasher.update(&header68[32..HEADER + 4]);
                            pkt_hasher.update(&data[data_start..]);
                            let mut payload_hasher = Md5::new();
                            payload_hasher.update(&data[data_start..]);
                            let remaining = self.slice_size - (data.len() - data_start);
                            let shadow = self.seed_shadow_split(
                                head,
                                &data,
                                data.capacity(),
                                p + MAGIC.len(),
                                cand_start.saturating_add(MAGIC.len()),
                                expected_len,
                                rank,
                                cancelled,
                            );
                            drop(data);
                            self.discarded = base + total;
                            if self.error.is_none() {
                                self.stream = Some(StreamPacket::Discard {
                                    pkt_md5,
                                    len,
                                    exponent,
                                    remaining,
                                    pkt_hasher,
                                    payload_hasher,
                                    shadow,
                                });
                            }
                            return;
                        }
                        self.move_split_to_window(head, data, p, cand_start, false);
                        return;
                    }
                }
            }

            if p.checked_add(len).is_some_and(|end| end <= total) {
                if large && !self.scan.budget.admit(cand_start.saturating_add(len), len) {
                    at = p + MAGIC.len();
                    continue;
                }
                let mut pkt_hasher = Md5::new();
                update_split(&mut pkt_hasher, head, &data, p + 32..p + len);
                if <[u8; 16]>::from(pkt_hasher.finalize()) != hdr[16..32] {
                    if large {
                        self.scan.budget.record_failure(len);
                    }
                    at = p + MAGIC.len();
                    continue;
                }
                at = p + len;
                continue;
            }

            // Incomplete non-target packet.
            if len > RECOVERY_SCAN_CHUNK {
                if large && !self.scan.budget.admit(cand_start.saturating_add(len), len) {
                    at = p + MAGIC.len();
                    continue;
                }
                let pkt_md5: Id = hdr[16..32].try_into().expect("16-byte slice");
                let mut pkt_hasher = Md5::new();
                update_split(&mut pkt_hasher, head, &data, p + 32..total);
                let remaining = len - (total - p);
                let shadow = self.seed_shadow_split(
                    head,
                    &data,
                    data.capacity(),
                    p + MAGIC.len(),
                    cand_start.saturating_add(MAGIC.len()),
                    expected_len,
                    rank,
                    cancelled,
                );
                drop(data);
                self.discarded = base + total;
                if self.error.is_none() {
                    self.stream = Some(StreamPacket::Skip {
                        pkt_md5,
                        len,
                        remaining,
                        pkt_hasher,
                        shadow,
                    });
                }
                return;
            }
            self.move_split_to_window(head, data, p, cand_start, !recovery);
            return;
        }

        // Preserve trailing bytes that could begin `MAGIC` on the next push.
        let keep = total.min(MAGIC.len() - 1);
        let mut tail = [0u8; MAGIC.len() - 1];
        copy_split(head, &data, total - keep, &mut tail[..keep]);
        drop(data);
        self.stage_tail(&tail[..keep], base + total - keep, false, false);
    }

    fn stage_tail(&mut self, bytes: &[u8], start: usize, truncated: bool, waiting: bool) {
        self.window.clear();
        let spare = self.spare();
        if let Err(overflow) = grow(&mut self.window, bytes.len(), spare) {
            self.error = Some(RecoveryError::Overflow(overflow));
            return;
        }
        self.window.extend_from_slice(bytes);
        self.discarded = start;
        self.scan.pos = 0;
        self.scan.truncated = truncated;
        self.scan.waiting = waiting;
    }

    fn move_split_to_window(
        &mut self,
        head: &[u8],
        mut data: Vec<u8>,
        p: usize,
        start: usize,
        truncated: bool,
    ) {
        if p >= head.len() {
            data.drain(..p - head.len());
            data.shrink_to_fit();
            self.window = data;
        } else {
            let prefix = &head[p..];
            let spare = self
                .byte_limit
                .saturating_sub(self.kept_retained())
                .saturating_sub(data.capacity());
            if let Err(overflow) = grow(&mut data, prefix.len(), spare) {
                self.error = Some(RecoveryError::Overflow(overflow));
                return;
            }
            let old_len = data.len();
            data.resize(old_len + prefix.len(), 0);
            data.copy_within(0..old_len, prefix.len());
            data[..prefix.len()].copy_from_slice(prefix);
            self.window = data;
        }
        self.discarded = start;
        self.scan.pos = 0;
        self.scan.truncated = truncated;
        self.scan.waiting = true;
    }

    #[allow(clippy::too_many_arguments)] // Feeds virtual `head ++ data` tail into a shadow scanner.
    fn seed_shadow_split(
        &mut self,
        head: &[u8],
        data: &[u8],
        data_cap: usize,
        from: usize,
        stream_start: usize,
        expected_len: Option<usize>,
        rank: &mut Rank<'_>,
        cancelled: &impl Fn() -> bool,
    ) -> Box<ShadowScanner> {
        let mut shadow = Box::new(ShadowScanner::default());
        let spare_total = self.spare().saturating_sub(data_cap);
        if from < head.len() {
            let head_part = &head[from..];
            if let Err(err) = shadow.feed(
                head_part,
                stream_start,
                self.set,
                self.slice_size,
                expected_len,
                &self.digests,
                &mut self.scan.budget,
                rank,
                spare_total,
                cancelled,
            ) {
                self.error = Some(err);
                return shadow;
            }
            if let Err(err) = shadow.feed(
                data,
                stream_start.saturating_add(head_part.len()),
                self.set,
                self.slice_size,
                expected_len,
                &self.digests,
                &mut self.scan.budget,
                rank,
                spare_total,
                cancelled,
            ) {
                self.error = Some(err);
            }
        } else if let Err(err) = shadow.feed(
            &data[from - head.len()..],
            stream_start,
            self.set,
            self.slice_size,
            expected_len,
            &self.digests,
            &mut self.scan.budget,
            rank,
            spare_total,
            cancelled,
        ) {
            self.error = Some(err);
        }
        shadow
    }

    fn commit_shadow(
        &mut self,
        shadow: ShadowScanner,
        promote_active: bool,
        rank: &mut Rank<'_>,
        cancelled: &impl Fn() -> bool,
    ) {
        if self.error.is_some() {
            return;
        }
        if cancelled() {
            self.error = Some(RecoveryError::Cancelled);
            return;
        }
        if shadow.pending_conflict {
            self.error = Some(RecoveryError::Conflict);
            return;
        }
        let active_bytes = match &shadow.active {
            Some(ShadowActive::Collect(collect)) if promote_active => collect.data.capacity(),
            _ => 0,
        };
        let mut remaining_rows_bytes = shadow.pending_rows_bytes;
        for (norm, payload_md5) in shadow.pending_digests {
            let available = self
                .spare()
                .saturating_sub(remaining_rows_bytes)
                .saturating_sub(active_bytes);
            if let Err(err) =
                record_recovery_digest(&mut self.digests, norm, payload_md5, available)
            {
                self.error = Some(err);
                return;
            }
        }
        for row in shadow.pending_rows {
            let cap = row.data.capacity();
            let slot_spare = self
                .spare()
                .saturating_sub(remaining_rows_bytes)
                .saturating_sub(active_bytes);
            if let Err(overflow) = grow(&mut self.rows, 1, slot_spare) {
                self.error = Some(RecoveryError::Overflow(overflow));
                return;
            }
            match rank.add_exponent(row.exponent, cancelled) {
                Ok(true) => {
                    self.rows_bytes += cap;
                    self.rows.push(row);
                }
                Err(Error::Cancelled) => {
                    self.error = Some(RecoveryError::Cancelled);
                    return;
                }
                Ok(false) | Err(_) => {}
            }
            remaining_rows_bytes -= cap;
        }
        if let Some(err) = shadow.pending_error {
            self.error = Some(err);
            return;
        }
        if !promote_active {
            return;
        }
        let mut discards = shadow.discards;
        match shadow.active {
            Some(ShadowActive::Collect(collect)) => {
                let ShadowCollect {
                    start,
                    header,
                    exponent,
                    remaining,
                    pkt_hasher,
                    payload_hasher,
                    data,
                } = *collect;
                self.stream = Some(StreamPacket::Collect {
                    start,
                    header,
                    exponent,
                    remaining,
                    pkt_hasher,
                    payload_hasher,
                    data,
                });
            }
            Some(ShadowActive::Header { start, buf, len }) => {
                self.stage_tail(&buf[..len], start, false, true);
            }
            None if !discards.is_empty() => {
                let first = discards.remove(0);
                self.stream = Some(StreamPacket::Discard {
                    pkt_md5: first.pkt_md5,
                    len: first.len,
                    exponent: first.exponent,
                    remaining: first.remaining,
                    pkt_hasher: first.pkt_hasher,
                    payload_hasher: first.payload_hasher,
                    shadow: Box::new(ShadowScanner {
                        tail: shadow.tail,
                        tail_len: shadow.tail_len,
                        discards,
                        ..ShadowScanner::default()
                    }),
                });
            }
            None if shadow.tail_len > 0 => {
                let start = self.discarded.saturating_sub(shadow.tail_len);
                self.stage_tail(&shadow.tail[..shadow.tail_len], start, false, false);
            }
            None => {}
        }
    }

    /// Ends the current volume, recovering any complete packet buffered after a truncated
    /// header (including target rows observed inside a truncated streamed packet) and
    /// dropping the input window and any incomplete streaming packet.
    pub fn end_volume(
        &mut self,
        rank: &mut Rank<'_>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), Error> {
        if self.error.is_none() && cancelled() {
            self.error = Some(RecoveryError::Cancelled);
        }
        // Any complete target recovery rows observed inside a truncated `Skip` or `Discard`
        // span are committed now; an incomplete `Collect` holds fewer than
        // `HEADER + 4 + slice_size` bytes total, so no complete target row can fit inside it.
        match self.stream.take() {
            Some(StreamPacket::Skip { shadow, .. } | StreamPacket::Discard { shadow, .. }) => {
                self.commit_shadow(*shadow, false, rank, cancelled);
            }
            Some(StreamPacket::Collect { .. }) | None => {}
        }
        while self.scan.waiting && self.error.is_none() {
            self.scan.pos += 1;
            self.scan_window(rank, cancelled, true);
        }
        self.discarded += self.window.len();
        self.window = Vec::new();
        self.scan.pos = 0;
        self.scan.waiting = false;
        self.scan.reached_recovery = false;
        self.scan.truncated = false;
        self.status()
    }

    /// Returns the collected independent rows without copying their payloads.
    pub fn finish(self) -> Result<Vec<OwnedRecovery>, Error> {
        self.status()?;
        Ok(self.rows)
    }
}

fn build(index: &mut Index, packets: &[Packet]) {
    let main = packets
        .iter()
        .find(|p| p.kind == MAIN && p.body.len() >= 12);
    let Some(set) = main
        .or_else(|| packets.iter().find(|p| p.kind == FILE_DESC))
        .map(|p| p.set)
    else {
        return;
    };
    index.set_id = Some(set);
    let packets = || packets.iter().filter(move |p| p.set == set);
    let id = |b: &[u8]| -> Option<Id> { b.get(..16)?.try_into().ok() };

    // Keep the first non-empty Unicode name per file, like the first file description.
    // A later repeat must not change the result when Reader drops duplicate packets.
    let mut at: HashMap<Id, (usize, bool)> = HashMap::new();
    for p in packets().filter(|p| p.kind == FILE_DESC) {
        let b = p.body;
        let (Some(fid), Some(hash), Some(hash_16k), Some(length)) = (
            id(b),
            b.get(16..).and_then(id),
            b.get(32..).and_then(id),
            b.get(48..56),
        ) else {
            continue;
        };
        if at.contains_key(&fid) {
            continue;
        }
        let name = String::from_utf8_lossy(b.get(56..).unwrap_or_default())
            .trim_end_matches('\0')
            .to_owned();
        let length = u64::from_le_bytes(length.try_into().expect("8-byte slice"));
        at.insert(fid, (index.files.len(), false));
        index.files.push(File {
            id: fid,
            hash,
            hash_16k,
            length,
            name,
            slices: Vec::new(),
        });
    }
    for p in packets() {
        let Some((i, named)) = id(p.body).and_then(|fid| at.get_mut(&fid)) else {
            continue;
        };
        let file = &mut index.files[*i];
        if p.kind == IFSC && file.slices.is_empty() {
            file.slices = p.body[16..]
                .as_chunks::<20>()
                .0
                .iter()
                .map(|c| Slice {
                    md5: c[..16].try_into().expect("16-byte slice"),
                    crc32: u32::from_le_bytes(c[16..].try_into().expect("4-byte slice")),
                })
                .collect();
        } else if p.kind == UNICODE_NAME && !*named {
            let units: Vec<u16> = p.body[16..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&u| u16::from_le_bytes(u))
                .collect();
            let name = String::from_utf16_lossy(&units);
            let name = name.trim_end_matches('\0');
            // An empty name still replaces the ASCII name, but a later usable name wins.
            *named = !name.is_empty();
            name.clone_into(&mut file.name);
        }
    }
    if let Some(main) = main {
        index.slice_size = u64::from_le_bytes(main.body[..8].try_into().expect("8-byte slice"));
        let order = main.body[12..].as_chunks::<16>().0;
        // Reversed so a repeated ID keeps its first position.
        let rank: HashMap<Id, usize> = order
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, id)| at.contains_key(*id))
            .map(|(i, o)| (*o, i))
            .collect();
        index
            .files
            .sort_by_key(|f| rank.get(&f.id).copied().unwrap_or(usize::MAX));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_packet(set: &Id, kind: &[u8; 16], body: &[u8]) -> Vec<u8> {
        let mut rest = [set.as_slice(), kind, body].concat();
        rest.resize(rest.len().next_multiple_of(4), 0);
        let len = 32 + rest.len() as u64;
        [
            MAGIC.as_slice(),
            &len.to_le_bytes(),
            &Md5::digest(&rest),
            &rest,
        ]
        .concat()
    }

    #[test]
    fn first_unicode_name_wins_even_when_packets_repeat() {
        let set = [1; 16];
        let desc = valid_packet(&set, FILE_DESC, &[0; 56]);
        let name = |byte| valid_packet(&set, UNICODE_NAME, &[&[0; 16][..], &[byte, 0]].concat());
        let first = name(b'a');
        let second = name(b'b');
        let mut reader = Reader::default();
        let mut wire = Vec::new();
        for packet in [&desc, &first, &second, &first] {
            wire.extend_from_slice(packet);
            reader.push(packet);
        }
        assert_eq!(read(&wire).files[0].name, "a");
        assert_eq!(reader.index().files, read(&wire).files);
    }

    #[test]
    fn later_unicode_name_replaces_an_empty_one() {
        let set = [1; 16];
        let mut desc_body = [0; 60];
        desc_body[56..].copy_from_slice(b"asci");
        let desc = valid_packet(&set, FILE_DESC, &desc_body);
        let empty = valid_packet(&set, UNICODE_NAME, &[0; 16]);
        let named = valid_packet(&set, UNICODE_NAME, &[&[0; 16][..], &[b'a', 0]].concat());
        let wire = [desc.as_slice(), &empty].concat();
        assert_eq!(read(&wire).files[0].name, "");
        let mut reader = Reader::default();
        let mut wire = Vec::new();
        for packet in [&desc, &empty, &named, &empty] {
            wire.extend_from_slice(packet);
            reader.push(packet);
        }
        assert_eq!(read(&wire).files[0].name, "a");
        assert_eq!(reader.index().files, read(&wire).files);
    }

    fn fake_header(len: u64) -> [u8; HEADER] {
        let mut h = [0u8; HEADER];
        h[..8].copy_from_slice(MAGIC);
        h[8..16].copy_from_slice(&len.to_le_bytes());
        h[48..64].copy_from_slice(MAIN);
        h
    }

    #[test]
    fn overlapping_dependent_shadow_discards_stay_within_the_rescan_budget() {
        // Dependent target headers every 68 bytes inside a stream shorter than one slice.
        // Unbounded, each one starts a discard that hashes to the end of the stream.
        const SLICE: usize = 1 << 20;
        let set = [9u8; 16];
        let pkt_len = (HEADER + 4 + SLICE) as u64;
        let mut header = [0u8; HEADER + 4];
        header[..8].copy_from_slice(MAGIC);
        header[8..16].copy_from_slice(&pkt_len.to_le_bytes());
        header[32..48].copy_from_slice(&set);
        header[48..64].copy_from_slice(RECOVERY);
        let mut input = Vec::new();
        while input.len() < 256 << 10 {
            input.extend_from_slice(&header);
        }

        let missing = [0, 1];
        let never = || false;
        let mut rank = Rank::new(&missing).expect("missing indices are sorted and in range");
        rank.add_exponent(0, &never).expect("never cancelled");
        let mut budget = RescanBudget {
            max_end: usize::MAX,
            ..RescanBudget::default()
        };
        let mut shadow = ShadowScanner::default();
        for (i, chunk) in input.chunks(RECOVERY_SCAN_CHUNK).enumerate() {
            let fed = shadow.feed(
                chunk,
                i * RECOVERY_SCAN_CHUNK,
                set,
                SLICE,
                Some(HEADER + 4 + SLICE),
                &BTreeMap::new(),
                &mut budget,
                &mut rank,
                usize::MAX,
                &never,
            );
            assert!(fed.is_ok(), "never cancelled");
        }

        let ceiling = (input.len() + HEADER + 4 + SLICE)
            .saturating_mul(FAILED_HASH_FACTOR)
            .saturating_add(FAILED_HASH_SLACK);
        assert!(budget.discard_hashed <= ceiling);
        assert!(
            shadow.discards.len() <= 5,
            "{} discards in flight",
            shadow.discards.len()
        );
    }

    #[test]
    fn repeated_fake_headers_stay_linear_and_recover_trailing_packets() {
        // 512 fake headers spaced 64 bytes apart, each claiming 64 KiB, over a 96 KiB region.
        // Without the failed-MD5 budget this hashes 512 * 64 KiB = 32 MiB.
        const FAKE_LEN: usize = 64 << 10;
        let mut buf = Vec::with_capacity(100 << 10);
        for _ in 0..512 {
            buf.extend_from_slice(&fake_header(FAKE_LEN as u64));
        }
        buf.resize((96 << 10) + 64, 0);

        let set = [7u8; 16];
        let main = valid_packet(
            &set,
            MAIN,
            &[4096u64.to_le_bytes().as_slice(), &[0; 4]].concat(),
        );
        buf.extend_from_slice(&main);

        let mut scan = Scan::default();
        let mut found = Vec::new();
        scan.run(&buf, 0, |packet| found.push(Found::new(&buf, packet)));
        let ceiling = buf
            .len()
            .saturating_mul(FAILED_HASH_FACTOR)
            .saturating_add(FAILED_HASH_SLACK);
        assert!(
            scan.budget.hashed_fail <= ceiling,
            "hashed {} bytes, above {ceiling}",
            scan.budget.hashed_fail
        );
        // Must have skipped almost all 512 fake headers rather than hashing 32 MiB.
        assert!(scan.budget.hashed_fail < 8 * FAKE_LEN);

        let index = index(&scan, &found, &buf);
        assert!(index.rescan_limited);
        assert_eq!(index.set_id, Some(set));
        assert_eq!(index.slice_size, 4096);
    }

    #[test]
    fn exhausted_budget_recovers_small_main_and_flags_skipped_large_packets() {
        // 65,536-byte buffer with five bad headers at offsets 0..=256 (lengths 65536 - offset)
        // plus one 640-byte bad header at offset 320, consuming the exact 327,680-byte budget.
        let mut base = vec![0u8; 65_536];
        for i in 0..5usize {
            let off = i * 64;
            base[off..off + HEADER].copy_from_slice(&fake_header((65_536 - off) as u64));
        }
        base[320..320 + HEADER].copy_from_slice(&fake_header(640));

        // A valid 76-byte Main packet at offset 384 (<= SMALL_PACKET) is still recovered.
        let set = [5u8; 16];
        let small_main = valid_packet(
            &set,
            MAIN,
            &[4096u64.to_le_bytes().as_slice(), &[0; 4]].concat(),
        );
        assert_eq!(small_main.len(), 76);
        let mut with_small = base.clone();
        with_small[384..384 + small_main.len()].copy_from_slice(&small_main);
        let index = read(&with_small);
        assert_eq!(index.set_id, Some(set));
        assert_eq!(index.slice_size, 4096);
        assert!(!index.rescan_limited);

        // A larger valid Main packet (> SMALL_PACKET) past the exhausted budget is skipped
        // to preserve the O(n) bound, and rescan_limited explicitly flags the skip.
        let ids: Vec<u8> = (0u8..20).flat_map(|i| [i; 16]).collect();
        let large_main = valid_packet(
            &set,
            MAIN,
            &[4096u64.to_le_bytes().as_slice(), &20u32.to_le_bytes(), &ids].concat(),
        );
        assert!(large_main.len() > SMALL_PACKET);
        let mut with_large = base;
        with_large[384..384 + large_main.len()].copy_from_slice(&large_main);
        let index = read(&with_large);
        assert!(index.rescan_limited);
        assert_eq!(index.set_id, None);
    }

    #[test]
    fn recovers_valid_packet_nested_inside_a_truncated_damaged_packet() {
        // One damaged 128 KiB header followed immediately by a valid Main packet at offset 64.
        let mut buf = fake_header(128 << 10).to_vec();
        let set = [3u8; 16];
        let main = valid_packet(
            &set,
            MAIN,
            &[8192u64.to_le_bytes().as_slice(), &[0; 4]].concat(),
        );
        buf.extend_from_slice(&main);
        buf.resize(128 << 10, 0);

        let index = read(&buf);
        assert_eq!(index.set_id, Some(set));
        assert_eq!(index.slice_size, 8192);
    }
}
