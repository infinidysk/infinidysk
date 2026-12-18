//! Incremental repair over verified slices. All I/O belongs to the caller.

use md5::{Digest, Md5};

use crate::field::FIELD;
use crate::{HEADER, Id, MAGIC, RECOVERY, Slice};

// ponytail: cap implicit zero hashing at 256 MiB until callers admit a padding-work budget.
pub(super) const MAX_PADDING_BYTES: u64 = 256 * 1024 * 1024;
/// Stripe width for in-place matrix multiplication in [`Repair::finish`]. Must be a positive
/// multiple of four so every stripe stays aligned to GF(2^16) words and PAR2 slices.
const FINISH_STRIPE: usize = 65_536;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("invalid PAR2 input: {0}")]
    Invalid(&'static str),
    #[error("repair needs {required} workspace bytes, limit is {limit}")]
    Memory { required: usize, limit: usize },
    #[error("repair allocation failed")]
    Allocation,
    #[error("repair cancelled")]
    Cancelled,
    #[error("slice {index}: {reason}")]
    Slice { index: usize, reason: &'static str },
    #[error("not enough independent recovery slices")]
    InsufficientRecovery,
    #[error("{remaining} present slices have not been verified")]
    Incomplete { remaining: usize },
    #[error("file length mismatch: expected {expected} bytes, received {actual} bytes")]
    Length { expected: u64, actual: u64 },
    #[error("file checksum mismatch")]
    FileChecksum,
}

#[derive(Clone, Copy, Debug)]
pub struct Input {
    /// Original bytes in this slice, excluding final zero padding.
    pub length: usize,
    pub checksum: Slice,
}

/// Borrowed recovery data whose packet identity, length, and MD5 have been checked.
#[derive(Clone, Copy, Debug)]
pub struct Recovery<'a> {
    set: Id,
    pub(super) exponent: u32,
    pub(super) data: &'a [u8],
}

impl<'a> Recovery<'a> {
    /// Verify one complete recovery packet without copying its data.
    pub fn read(packet: &'a [u8], set: Id, slice_size: usize) -> Result<Self, Error> {
        let row = Self::scanned(packet, set, slice_size)?;
        if <[u8; 16]>::from(Md5::digest(&packet[32..])) != packet[16..32] {
            return Err(Error::Invalid("recovery packet length or checksum"));
        }
        Ok(row)
    }

    /// [`Self::read`] for a packet whose MD5 the scanner already checked.
    pub(crate) fn scanned(packet: &'a [u8], set: Id, slice_size: usize) -> Result<Self, Error> {
        if slice_size == 0 || !slice_size.is_multiple_of(4) {
            return Err(Error::Invalid(
                "slice size must be a positive multiple of four",
            ));
        }
        if slice_size.checked_add(HEADER + 4) != Some(packet.len())
            || &packet[..8] != MAGIC
            || packet[32..48] != set
            || &packet[48..64] != RECOVERY
        {
            return Err(Error::Invalid("recovery packet identity or length"));
        }
        let length = u64::from_le_bytes(packet[8..16].try_into().expect("checked packet header"));
        if usize::try_from(length) != Ok(packet.len()) {
            return Err(Error::Invalid("recovery packet length or checksum"));
        }
        Ok(Self {
            set,
            exponent: u32::from_le_bytes(
                packet[64..68].try_into().expect("checked exponent length"),
            ),
            data: &packet[68..],
        })
    }
}

/// Owned recovery data whose packet identity, length, and MD5 have been checked.
#[derive(Debug)]
pub struct OwnedRecovery {
    pub(crate) set: Id,
    pub(crate) exponent: u32,
    pub(crate) data: Vec<u8>,
}

impl OwnedRecovery {
    /// Verifies one complete recovery packet of `(set, slice_size)` and keeps its
    /// payload in the packet's own buffer, without copying it to a new allocation.
    pub fn from_packet(mut packet: Vec<u8>, set: Id, slice_size: usize) -> Result<Self, Error> {
        let exponent = Recovery::read(&packet, set, slice_size)?.exponent;
        packet.drain(..HEADER + 4);
        Ok(Self {
            set,
            exponent,
            data: packet,
        })
    }

    /// The exact recovery packet this row was read from. A recovery packet has no
    /// optional fields, so its set, exponent and payload determine every byte.
    pub fn to_packet(&self) -> Result<Vec<u8>, Error> {
        let length = HEADER + 4 + self.data.len();
        let mut packet = reserved(length)?;
        packet.extend_from_slice(MAGIC);
        packet.extend_from_slice(&(length as u64).to_le_bytes());
        packet.extend_from_slice(&[0; 16]);
        packet.extend_from_slice(&self.set);
        packet.extend_from_slice(RECOVERY);
        packet.extend_from_slice(&self.exponent.to_le_bytes());
        packet.extend_from_slice(&self.data);
        let digest: Id = Md5::digest(&packet[32..]).into();
        packet[16..32].copy_from_slice(&digest);
        Ok(packet)
    }

    /// Borrows this row for [`Rank::add`] or [`Repair::new`].
    pub fn as_recovery(&self) -> Recovery<'_> {
        Recovery {
            set: self.set,
            exponent: self.exponent,
            data: &self.data,
        }
    }

    pub const fn exponent(&self) -> u32 {
        self.exponent
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Heap bytes owned by this slice's data buffer.
    pub fn capacity(&self) -> usize {
        self.data.capacity()
    }
}

impl Recovery<'_> {
    pub const fn set(&self) -> Id {
        self.set
    }

    /// The exponent as posted; rows with equal exponents mod 65535 are equal rows.
    pub const fn exponent(&self) -> u32 {
        self.exponent
    }

    /// Copy this verified recovery row into an exact-sized owned buffer.
    pub fn to_owned_row(&self) -> Result<OwnedRecovery, Error> {
        let mut data = reserved(self.data.len())?;
        data.extend_from_slice(self.data);
        Ok(OwnedRecovery {
            set: self.set,
            exponent: self.exponent,
            data,
        })
    }
}

#[derive(Debug)]
pub struct Recovered {
    pub index: usize,
    /// Original data only; final slice padding is removed.
    pub data: Vec<u8>,
}

/// A single recovery set, fed in any order without retaining source data.
///
/// `missing` must be sorted and unique. The caller supplies inputs in main-packet
/// order and admits their metadata and borrowed packet buffers separately.
/// `workspace_bytes` bounds requested solver heap storage, including output and
/// matrix workspace, but excludes shared field tables and allocator overhead.
pub struct Repair<'a> {
    size: usize,
    inputs: &'a [Input],
    missing: &'a [usize],
    exponents: Vec<u32>,
    rows: Vec<Vec<u8>>,
    inverse: Vec<u16>,
    seen: Vec<bool>,
    remaining: usize,
    cancelled: bool,
    workspace_bytes: usize,
}

impl<'a> Repair<'a> {
    pub fn new(
        slice_size: usize,
        inputs: &'a [Input],
        missing: &'a [usize],
        recovery: &[Recovery<'_>],
        workspace_bytes: usize,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self, Error> {
        check_cancel(&cancelled)?;
        let required = validate_inputs(slice_size, inputs, missing, workspace_bytes)?;
        if recovery
            .iter()
            .any(|r| r.data.len() != slice_size || r.set != recovery[0].set)
        {
            return Err(Error::Invalid("mixed recovery sets or slice sizes"));
        }
        let count = missing.len();
        if recovery.len() < count {
            return Err(Error::InsufficientRecovery);
        }
        let selected = select_exponents(missing, recovery.iter().map(|r| r.exponent), &cancelled)?;
        let inverse = invert_exponents(
            missing,
            selected.iter().map(|&index| recovery[index].exponent),
            &cancelled,
        )?;
        let mut rows = reserved(count)?;
        let mut exponents = reserved(count)?;
        for index in selected {
            check_cancel(&cancelled)?;
            let mut row = reserved(slice_size)?;
            for chunk in recovery[index].data.chunks(64 * 1024) {
                check_cancel(&cancelled)?;
                row.extend_from_slice(chunk);
            }
            rows.push(row);
            exponents.push(recovery[index].exponent);
        }
        let seen = filled(inputs.len(), false)?;
        check_cancel(&cancelled)?;
        Ok(Self {
            size: slice_size,
            inputs,
            missing,
            exponents,
            rows,
            inverse,
            seen,
            remaining: inputs.len() - count,
            cancelled: false,
            workspace_bytes: required,
        })
    }

    /// Like [`Self::new`], moving owned verified recovery rows directly into solver rows
    /// without copying their slice payloads. `workspace_bytes` still bounds the total solver
    /// workspace including those moved rows.
    pub fn from_owned(
        slice_size: usize,
        inputs: &'a [Input],
        missing: &'a [usize],
        recovery: Vec<OwnedRecovery>,
        workspace_bytes: usize,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self, Error> {
        check_cancel(&cancelled)?;
        let required = validate_inputs(slice_size, inputs, missing, workspace_bytes)?;
        if recovery
            .iter()
            .any(|r| r.data.len() != slice_size || r.set != recovery[0].set)
        {
            return Err(Error::Invalid("mixed recovery sets or slice sizes"));
        }
        let count = missing.len();
        if recovery.len() < count {
            return Err(Error::InsufficientRecovery);
        }
        let selected = select_exponents(missing, recovery.iter().map(|r| r.exponent), &cancelled)?;
        let inverse = invert_exponents(
            missing,
            selected.iter().map(|&index| recovery[index].exponent),
            &cancelled,
        )?;
        let mut slots: Vec<Option<OwnedRecovery>> = recovery.into_iter().map(Some).collect();
        let mut rows = reserved(count)?;
        let mut exponents = reserved(count)?;
        for index in selected {
            check_cancel(&cancelled)?;
            let row = slots[index]
                .take()
                .expect("selected recovery indices are unique");
            rows.push(row.data);
            exponents.push(row.exponent);
        }
        drop(slots);
        let seen = filled(inputs.len(), false)?;
        check_cancel(&cancelled)?;
        Ok(Self {
            size: slice_size,
            inputs,
            missing,
            exponents,
            rows,
            inverse,
            seen,
            remaining: inputs.len() - count,
            cancelled: false,
            workspace_bytes: required,
        })
    }

    /// [`Self::workspace_bytes`] of a repair of `count` missing slices among `inputs`,
    /// known before its rows are read.
    pub fn workspace_for(slice_size: usize, inputs: usize, count: usize) -> Option<usize> {
        let stripe = slice_size.min(FINISH_STRIPE);
        // Covers the `count` row buffers, the in-place `finish` stripe scratch, selection/inversion
        // matrices, and per-row/per-input bookkeeping.
        count
            .checked_mul(slice_size)
            .and_then(|n| count.checked_mul(stripe).and_then(|s| n.checked_add(s)))
            .and_then(|n| {
                count
                    .checked_mul(count)
                    .and_then(|m| m.checked_mul(8))
                    .and_then(|m| n.checked_add(m))
            })
            .and_then(|n| {
                count
                    .checked_mul(
                        2 * size_of::<usize>()
                            + size_of::<u32>()
                            + 2 * size_of::<Vec<u8>>()
                            + size_of::<Recovered>()
                            + size_of::<u16>(),
                    )
                    .and_then(|m| n.checked_add(m))
            })
            .and_then(|n| n.checked_add(inputs))
    }

    /// Conservative admitted storage, including simultaneous recovery output.
    pub const fn workspace_bytes(&self) -> usize {
        self.workspace_bytes
    }

    /// Verify one present slice before folding it. Cancellation makes this repair unusable.
    pub fn feed(
        &mut self,
        index: usize,
        data: &[u8],
        cancelled: impl Fn() -> bool,
    ) -> Result<(), Error> {
        if self.cancelled || cancelled() {
            self.cancelled = true;
            return Err(Error::Cancelled);
        }
        let invalid = |reason| Error::Slice { index, reason };
        let input = self
            .inputs
            .get(index)
            .ok_or_else(|| invalid("index outside recovery set"))?;
        if self.missing.binary_search(&index).is_ok() || self.seen[index] {
            return Err(invalid("missing or already verified"));
        }
        if data.len() != input.length {
            return Err(invalid("length or checksum mismatch"));
        }
        // A cancelled operation or panicking callback must never leave resumable partial rows.
        self.cancelled = true;
        if !input
            .checksum
            .matches_cancellable(self.size as u64, data, &cancelled)?
        {
            self.cancelled = false;
            return Err(invalid("length or checksum mismatch"));
        }
        for (row, &exponent) in self.rows.iter_mut().zip(&self.exponents) {
            let coefficient = FIELD.pow(FIELD.constants[index], exponent);
            add_scaled(row, data, coefficient, &cancelled)?;
        }
        self.seen[index] = true;
        self.remaining -= 1;
        self.cancelled = false;
        Ok(())
    }

    /// Return only fully reconstructed and checksum-verified slices, in missing-index order.
    pub fn finish(mut self, cancelled: impl Fn() -> bool) -> Result<Vec<Recovered>, Error> {
        if self.cancelled {
            return Err(Error::Cancelled);
        }
        check_cancel(&cancelled)?;
        if self.remaining != 0 {
            return Err(Error::Incomplete {
                remaining: self.remaining,
            });
        }
        let count = self.missing.len();
        if count == 0 {
            return Ok(Vec::new());
        }
        let stripe = self.size.min(FINISH_STRIPE);
        let mut scratch = reserved(count)?;
        for _ in 0..count {
            scratch.push(filled(stripe, 0)?);
        }
        // Every 2-byte GF(2^16) word offset is independent across the `count` rows, so
        // multiplying one stripe at a time transforms `self.rows` in-place with O(count) scratch.
        for offset in (0..self.size).step_by(stripe) {
            check_cancel(&cancelled)?;
            let end = (offset + stripe).min(self.size);
            let len = end - offset;
            for (position, dest) in scratch.iter_mut().enumerate() {
                let dest = &mut dest[..len];
                dest.fill(0);
                for (row, &coefficient) in self
                    .rows
                    .iter()
                    .zip(&self.inverse[position * count..(position + 1) * count])
                {
                    add_scaled(dest, &row[offset..end], coefficient, &cancelled)?;
                }
            }
            for (row, src) in self.rows.iter_mut().zip(&scratch) {
                row[offset..end].copy_from_slice(&src[..len]);
            }
        }
        drop(scratch);
        let mut output = reserved(count)?;
        for (mut data, &index) in self.rows.into_iter().zip(self.missing) {
            check_cancel(&cancelled)?;
            let length = self.inputs[index].length;
            // PAR2 zero-pads a short final slice; anything else there is not this input.
            if data[length..].iter().any(|&b| b != 0)
                || !self.inputs[index].checksum.matches_cancellable(
                    self.size as u64,
                    &data[..length],
                    &cancelled,
                )?
            {
                return Err(Error::Slice {
                    index,
                    reason: "reconstructed checksum mismatch",
                });
            }
            data.truncate(length);
            output.push(Recovered { index, data });
        }
        Ok(output)
    }
}

pub(super) fn reserved<T>(count: usize) -> Result<Vec<T>, Error> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(count)
        .map_err(|_| Error::Allocation)?;
    Ok(output)
}

pub(super) fn filled<T: Clone>(count: usize, value: T) -> Result<Vec<T>, Error> {
    let mut output = reserved(count)?;
    output.resize(count, value);
    Ok(output)
}

fn check_cancel(cancelled: &impl Fn() -> bool) -> Result<(), Error> {
    if cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

fn add_scaled(
    destination: &mut [u8],
    source: &[u8],
    coefficient: u16,
    cancelled: &impl Fn() -> bool,
) -> Result<(), Error> {
    check_cancel(cancelled)?;
    if coefficient == 0 {
        return Ok(());
    }
    for (out, input) in destination.chunks_mut(4096).zip(source.chunks(4096)) {
        check_cancel(cancelled)?;
        if coefficient == 1 {
            for (out, &byte) in out.iter_mut().zip(input) {
                *out ^= byte;
            }
        } else {
            for (out, input) in out.as_chunks_mut::<2>().0.iter_mut().zip(input.chunks(2)) {
                let word = u16::from_le_bytes([input[0], input.get(1).copied().unwrap_or(0)]);
                let product = FIELD.mul(word, coefficient).to_le_bytes();
                out[0] ^= product[0];
                out[1] ^= product[1];
            }
        }
    }
    Ok(())
}

fn validate_inputs(
    slice_size: usize,
    inputs: &[Input],
    missing: &[usize],
    workspace_bytes: usize,
) -> Result<usize, Error> {
    if slice_size == 0 || !slice_size.is_multiple_of(4) || inputs.len() > 32_768 {
        return Err(Error::Invalid("slice size or input count"));
    }
    if inputs
        .iter()
        .any(|i| i.length == 0 || i.length > slice_size)
        || missing.windows(2).any(|w| w[0] >= w[1])
        || missing.last().is_some_and(|&i| i >= inputs.len())
    {
        return Err(Error::Invalid("input lengths or missing indices"));
    }
    let mut padding_left = MAX_PADDING_BYTES;
    for input in inputs {
        padding_left = padding_left
            .checked_sub((slice_size - input.length) as u64)
            .ok_or(Error::Invalid("checksum padding exceeds limit"))?;
    }
    let required = Repair::workspace_for(slice_size, inputs.len(), missing.len())
        .ok_or(Error::Invalid("workspace size overflow"))?;
    if required > workspace_bytes {
        return Err(Error::Memory {
            required,
            limit: workspace_bytes,
        });
    }
    Ok(required)
}

/// Choose linearly independent rows, including spares after a dependent row.
fn select_exponents(
    missing: &[usize],
    exponents: impl IntoIterator<Item = u32>,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<usize>, Error> {
    let mut selected = reserved(missing.len())?;
    if missing.is_empty() {
        return Ok(selected);
    }
    let mut rank = Rank::new(missing)?;
    for (index, exponent) in exponents.into_iter().enumerate() {
        check_cancel(cancelled)?;
        if rank.add_exponent(exponent, cancelled)? {
            selected.push(index);
            if rank.full() {
                return Ok(selected);
            }
        }
    }
    Err(Error::InsufficientRecovery)
}

/// The independent recovery rows seen so far, over the `missing` inputs.
pub struct Rank<'a> {
    missing: &'a [usize],
    basis: Vec<u16>,
    scratch: Vec<u16>,
    pivots: Vec<usize>,
}

impl<'a> Rank<'a> {
    /// `missing` must be sorted, unique input indices.
    pub fn new(missing: &'a [usize]) -> Result<Self, Error> {
        let count = missing.len();
        if missing.windows(2).any(|w| w[0] >= w[1])
            || missing.last().is_some_and(|&i| i >= FIELD.constants.len())
        {
            return Err(Error::Invalid("missing indices"));
        }
        Ok(Self {
            missing,
            basis: filled(count.checked_mul(count).ok_or(Error::Allocation)?, 0)?,
            scratch: filled(count, 0)?,
            pivots: reserved(count)?,
        })
    }

    /// Heap bytes [`Self::new`] allocates for `count` missing inputs.
    pub fn bytes(count: usize) -> Option<usize> {
        count
            .checked_mul(count)?
            .checked_add(count)?
            .checked_mul(size_of::<u16>())?
            .checked_add(count.checked_mul(size_of::<usize>())?)
    }

    /// Whether the rows seen so far can rebuild every missing input.
    pub fn full(&self) -> bool {
        self.pivots.len() == self.missing.len()
    }

    /// `true` when a row with `exponent` would be independent of the rows seen so far.
    /// Leaves the rank unchanged, so a caller can check a row before it reads it.
    pub fn adds(&mut self, exponent: u32) -> bool {
        self.is_independent(exponent, &|| false)
            .expect("an uncancellable rank check cannot fail")
    }

    /// `true` when `row` is independent of the rows seen so far.
    pub fn add(&mut self, row: &Recovery<'_>) -> bool {
        self.add_exponent(row.exponent, &|| false)
            .expect("an uncancellable rank update cannot fail")
    }

    /// `true` when `exponent` is linearly independent of the rows already added, without
    /// modifying the basis.
    pub(crate) fn is_independent(
        &mut self,
        exponent: u32,
        cancelled: &impl Fn() -> bool,
    ) -> Result<bool, Error> {
        Ok(self.reduce(exponent, cancelled)?.is_some())
    }

    /// `true` when `exponent` is linearly independent of `self` plus `extra` exponents,
    /// without modifying `self`. The caller admits each pending row only if independent
    /// of the basis and all preceding pending rows. Stores only the reduced `extra` rows, never a copy of the
    /// basis, and refuses with [`Error::Memory`] when they need more than `limit` bytes.
    /// An exponent already dependent on the basis, or equal (mod 65535) to an `extra`
    /// exponent, is reported dependent before the memory check, without allocating.
    pub(crate) fn is_independent_with(
        &mut self,
        extra: impl ExactSizeIterator<Item = u32> + Clone,
        exponent: u32,
        limit: usize,
        cancelled: &impl Fn() -> bool,
    ) -> Result<bool, Error> {
        // `is_independent` is `false` once the basis is full.
        let independent_of_basis = self.is_independent(exponent, cancelled)?;
        if extra.len() == 0 || !independent_of_basis {
            return Ok(independent_of_basis);
        }
        // `FIELD.pow(c, e)` depends only on `e % 65535`, so equal residues give equal rows.
        if extra.clone().any(|e| e % 65_535 == exponent % 65_535) {
            return Ok(false);
        }
        let count = self.missing.len();
        // Pending rows already span the missing inputs. Still track the payload
        // digest in the caller, but no preview space is needed to reject this row.
        if extra.len() == count - self.pivots.len() {
            return Ok(false);
        }
        let rows = extra.len().min(count - self.pivots.len());
        let required = Self::preview_bytes(count, rows).ok_or(Error::Memory {
            required: usize::MAX,
            limit,
        })?;
        if required > limit {
            return Err(Error::Memory { required, limit });
        }
        // `preview_bytes` checked `rows * count`, and at most `rows` rows are pushed below.
        let mut extra_basis: Vec<u16> = reserved(rows * count)?;
        let mut extra_pivots: Vec<usize> = reserved(rows)?;
        for e in extra {
            if self.pivots.len() + extra_pivots.len() == count {
                return Ok(false);
            }
            if let Some(pivot) = self.reduce_past(&extra_basis, &extra_pivots, e, cancelled)? {
                let inverse = FIELD.inverse(self.scratch[pivot]);
                extra_basis.extend(self.scratch.iter().map(|&value| FIELD.mul(value, inverse)));
                extra_pivots.push(pivot);
            }
        }
        if self.pivots.len() + extra_pivots.len() == count {
            return Ok(false);
        }
        Ok(self
            .reduce_past(&extra_basis, &extra_pivots, exponent, cancelled)?
            .is_some())
    }

    /// Heap bytes [`Self::is_independent_with`] allocates for `rows` extra rows.
    fn preview_bytes(count: usize, rows: usize) -> Option<usize> {
        rows.checked_mul(count)?
            .checked_mul(size_of::<u16>())?
            .checked_add(rows.checked_mul(size_of::<usize>())?)
    }

    /// Loads `exponent` into `scratch` and reduces it against the basis.
    fn load_and_eliminate(
        &mut self,
        exponent: u32,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), Error> {
        for (entry, &input) in self.scratch.iter_mut().zip(self.missing) {
            *entry = FIELD.pow(FIELD.constants[input], exponent);
        }
        eliminate(&mut self.scratch, &self.basis, &self.pivots, cancelled)
    }

    /// Like [`Self::reduce`], then also against `extra_basis` rows, which must already be
    /// reduced against the basis and against each earlier extra row.
    fn reduce_past(
        &mut self,
        extra_basis: &[u16],
        extra_pivots: &[usize],
        exponent: u32,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<usize>, Error> {
        self.load_and_eliminate(exponent, cancelled)?;
        eliminate(&mut self.scratch, extra_basis, extra_pivots, cancelled)?;
        Ok(self.scratch.iter().position(|&value| value != 0))
    }

    fn reduce(
        &mut self,
        exponent: u32,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<usize>, Error> {
        if self.full() {
            return Ok(None);
        }
        self.load_and_eliminate(exponent, cancelled)?;
        Ok(self.scratch.iter().position(|&value| value != 0))
    }

    pub(crate) fn add_exponent(
        &mut self,
        exponent: u32,
        cancelled: &impl Fn() -> bool,
    ) -> Result<bool, Error> {
        let Some(pivot) = self.reduce(exponent, cancelled)? else {
            return Ok(false);
        };
        let count = self.missing.len();
        let inverse = FIELD.inverse(self.scratch[pivot]);
        for entry in &mut self.scratch {
            *entry = FIELD.mul(*entry, inverse);
        }
        let start = self.pivots.len() * count;
        self.basis[start..start + count].copy_from_slice(&self.scratch);
        self.pivots.push(pivot);
        Ok(true)
    }
}

/// Reduces `scratch` against echelon rows `basis` with first nonzero columns `pivots`.
fn eliminate(
    scratch: &mut [u16],
    basis: &[u16],
    pivots: &[usize],
    cancelled: &impl Fn() -> bool,
) -> Result<(), Error> {
    let count = scratch.len();
    for (row, &pivot) in pivots.iter().enumerate() {
        check_cancel(cancelled)?;
        let coefficient = scratch[pivot];
        for column in pivot..count {
            scratch[column] ^= FIELD.mul(coefficient, basis[row * count + column]);
        }
    }
    Ok(())
}

fn invert_exponents(
    missing: &[usize],
    selected_exponents: impl IntoIterator<Item = u32>,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<u16>, Error> {
    let count = missing.len();
    let width = count * 2;
    let mut matrix = filled(count * width, 0)?;
    for (row, exponent) in selected_exponents.into_iter().enumerate() {
        check_cancel(cancelled)?;
        for (column, &input) in missing.iter().enumerate() {
            matrix[row * width + column] = FIELD.pow(FIELD.constants[input], exponent);
        }
        matrix[row * width + count + row] = 1;
    }
    for column in 0..count {
        check_cancel(cancelled)?;
        let pivot = (column..count)
            .find(|&row| matrix[row * width + column] != 0)
            .ok_or(Error::InsufficientRecovery)?;
        for entry in 0..width {
            matrix.swap(column * width + entry, pivot * width + entry);
        }
        let factor = FIELD.inverse(matrix[column * width + column]);
        for entry in 0..width {
            matrix[column * width + entry] = FIELD.mul(matrix[column * width + entry], factor);
        }
        for row in 0..count {
            check_cancel(cancelled)?;
            if row == column {
                continue;
            }
            let factor = matrix[row * width + column];
            for entry in 0..width {
                matrix[row * width + entry] ^= FIELD.mul(factor, matrix[column * width + entry]);
            }
        }
    }
    let mut inverse = filled(count * count, 0)?;
    for row in 0..count {
        inverse[row * count..(row + 1) * count]
            .copy_from_slice(&matrix[row * width + count..(row + 1) * width]);
    }
    Ok(inverse)
}

#[cfg(test)]
mod tests {
    use super::Rank;

    #[test]
    fn rank_ignores_distinct_but_dependent_exponents() {
        // Constants 0 and 5 are 2^1 and 2^11; multiples of 13107 raise both to one value.
        let missing = [0, 5];
        let mut rank = Rank::new(&missing).expect("missing indices are sorted and in range");
        let never = || false;
        let added: Vec<bool> = [0, 13_107, 26_214, 39_321]
            .into_iter()
            .map(|exponent| {
                rank.add_exponent(exponent, &never)
                    .expect("never cancelled")
            })
            .collect();
        assert_eq!(added, [true, false, false, false]);
        assert!(!rank.full());
        assert!(rank.add_exponent(1, &never).expect("never cancelled"));
        assert!(rank.full());
    }

    #[test]
    fn independence_preview_matches_a_rank_with_the_extra_rows_added() {
        let missing = [0, 1, 5, 7];
        let never = || false;
        let extras: &[&[u32]] = &[&[1], &[1, 13_107], &[1, 2], &[1, 2, 3]];
        for &extra in extras {
            let mut rank = Rank::new(&missing).expect("missing indices are sorted and in range");
            rank.add_exponent(0, &never).expect("never cancelled");
            for exponent in 0..64 {
                let mut expected =
                    Rank::new(&missing).expect("missing indices are sorted and in range");
                expected.add_exponent(0, &never).expect("never cancelled");
                for &e in extra {
                    expected.add_exponent(e, &never).expect("never cancelled");
                }
                let want = expected
                    .is_independent(exponent, &never)
                    .expect("never cancelled");
                let got = rank
                    .is_independent_with(extra.iter().copied(), exponent, usize::MAX, &never)
                    .expect("unlimited preview");
                assert_eq!(got, want, "extra {extra:?}, exponent {exponent}");
            }
            assert_eq!(
                rank.pivots.len(),
                1,
                "the preview leaves the basis unchanged"
            );
        }
    }

    #[test]
    fn independence_preview_refuses_rows_over_the_limit() {
        let missing = [0, 1, 5, 7];
        let never = || false;
        let mut rank = Rank::new(&missing).expect("missing indices are sorted and in range");
        rank.add_exponent(0, &never).expect("never cancelled");
        let required = Rank::preview_bytes(missing.len(), 2).expect("small preview");
        assert_eq!(
            rank.is_independent_with([1, 2].into_iter(), 3, required - 1, &never),
            Err(super::Error::Memory {
                required,
                limit: required - 1,
            })
        );
        assert_eq!(
            rank.is_independent_with([1, 2].into_iter(), 3, required, &never),
            Ok(true)
        );
        assert_eq!(
            rank.is_independent_with([].into_iter(), 1, 0, &never),
            Ok(true)
        );
    }

    #[test]
    fn independence_preview_reports_plainly_dependent_rows_without_memory() {
        let missing = [0, 1, 5, 7];
        let never = || false;
        let mut rank = Rank::new(&missing).expect("missing indices are sorted and in range");
        rank.add_exponent(0, &never).expect("never cancelled");
        // Same exponent as a pending row, also via the 65535 wrap.
        assert_eq!(
            rank.is_independent_with([1, 2].into_iter(), 2, 0, &never),
            Ok(false)
        );
        assert_eq!(
            rank.is_independent_with([1, 2].into_iter(), 65_536, 0, &never),
            Ok(false)
        );
        // Dependent on the basis alone.
        assert_eq!(
            rank.is_independent_with([1, 2].into_iter(), 65_535, 0, &never),
            Ok(false)
        );
        assert_eq!(
            rank.is_independent_with([1, 2, 3].into_iter(), 4, 0, &never),
            Ok(false)
        );
        // A row that needs the reduced extra rows still asks for memory.
        assert!(matches!(
            rank.is_independent_with([1, 2].into_iter(), 3, 0, &never),
            Err(super::Error::Memory { .. })
        ));
    }
}
