//! Canonical copies of verified packets, kept so a set stays repairable after its
//! posted PAR2 volumes expire.

use std::collections::HashMap;
use std::ops::Range;

use crate::plan::{membership, metadata};
use crate::repair::{filled, reserved};
use crate::{Error, FILE_DESC, HEADER, IFSC, Id, MAIN, RECOVERY, Reader};

/// Recovery packets worth keeping per set: the eight-slice repair limit plus eight spare
/// rows for dependent rows or later loss.
pub const MAX_ARCHIVED_RECOVERY: usize = 16;

/// The complete critical packets of one recovery set: its Main packet, then each
/// recoverable file's `FileDesc` and `IFSC` packets in Main order. Each packet appears
/// once, exactly as posted, with nothing between or after them. Repairs need slice
/// checksums, so a set without IFSC packets for every file has no critical set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CriticalSet {
    set: Id,
    slice_size: usize,
    sources: usize,
    bytes: Vec<u8>,
}

impl CriticalSet {
    pub const fn set(&self) -> Id {
        self.set
    }

    pub const fn slice_size(&self) -> usize {
        self.slice_size
    }

    /// Recoverable files in the set.
    pub const fn sources(&self) -> usize {
        self.sources
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Checks a stored copy of `set`'s critical packets. Accepts only the exact bytes
    /// [`Reader::critical_set`] writes: no other set, packet kind, repeat, reordering,
    /// gap or trailing byte.
    pub fn parse(bytes: &[u8], set: Id) -> Result<Self, Error> {
        let mut reader = Reader::default();
        reader.push(bytes);
        reader.end_volume();
        if let Some(error) = reader.memory_error() {
            return Err(error);
        }
        if reader.sets() != [set] {
            return Err(Error::Invalid("critical packets of another set"));
        }
        let canonical = reader.critical_set(set, bytes.len())?;
        if canonical.bytes != bytes {
            return Err(Error::Invalid("critical packets are not canonical"));
        }
        Ok(canonical)
    }
}

pub(crate) fn critical_set(
    reader: &Reader,
    set: Id,
    byte_limit: usize,
) -> Result<CriticalSet, Error> {
    // Rejects missing, incomplete or conflicting metadata and sets without slice checksums.
    let (slice_size, index) = metadata(reader, set, false)?;
    let kept = &reader.kept;
    let raw = |body: &Range<usize>| body.start - HEADER..body.end;
    let packets = || kept.meta_found.iter().filter(|found| found.set == set);
    let main = packets()
        .find(|found| &found.kind == MAIN)
        .ok_or(Error::Invalid("Main packet is missing"))?;
    let (_, positions) = membership(&kept.meta_bytes[main.body.clone()])?;
    let mut ranges: Vec<Option<Range<usize>>> = filled(positions.len() * 2, None)?;
    for found in packets() {
        let slot = if &found.kind == FILE_DESC {
            0
        } else if &found.kind == IFSC {
            1
        } else {
            continue;
        };
        let Some(&position) = kept.meta_bytes[found.body.clone()]
            .get(..16)
            .and_then(|id| <Id>::try_from(id).ok())
            .and_then(|id| positions.get(&id))
        else {
            continue;
        };
        // `metadata` refused conflicting repeats, so the first packet is the only one.
        ranges[position * 2 + slot].get_or_insert_with(|| raw(&found.body));
    }
    let main = raw(&main.body);
    let total = ranges
        .iter()
        .flatten()
        .chain([&main])
        .try_fold(0usize, |total, range| total.checked_add(range.len()))
        .ok_or(Error::Invalid("critical packet length"))?;
    if total > byte_limit {
        return Err(Error::Memory {
            required: total,
            limit: byte_limit,
        });
    }
    let mut bytes = reserved(total)?;
    bytes.extend_from_slice(&kept.meta_bytes[main]);
    for range in ranges {
        let range = range.ok_or(Error::Invalid("source description is missing"))?;
        bytes.extend_from_slice(&kept.meta_bytes[range]);
    }
    Ok(CriticalSet {
        set,
        slice_size,
        sources: index.files.len(),
        bytes,
    })
}

pub(crate) fn recovery_packets(
    reader: &Reader,
    set: Id,
    slice_size: usize,
) -> Result<Vec<&[u8]>, Error> {
    if slice_size == 0 || !slice_size.is_multiple_of(4) {
        return Err(Error::Invalid(
            "slice size must be a positive multiple of four",
        ));
    }
    if reader.recovery_conflict(set, slice_size) {
        return Err(Error::Invalid("conflicting recovery slices"));
    }
    let mut packets: Vec<&[u8]> = reserved(0)?;
    let mut exponents: HashMap<u32, usize> = HashMap::new();
    for packet in &reader.kept.recovery_packets {
        if packet[32..48] != set
            || &packet[48..64] != RECOVERY
            || packet.len().checked_sub(HEADER + 4) != Some(slice_size)
        {
            continue;
        }
        let exponent = u32::from_le_bytes(
            packet[HEADER..HEADER + 4]
                .try_into()
                .expect("checked recovery packet length"),
        ) % 65_535;
        if let Some(&i) = exponents.get(&exponent) {
            if packets[i][HEADER + 4..] != packet[HEADER + 4..] {
                return Err(Error::Invalid("conflicting recovery slices"));
            }
            continue;
        }
        packets.try_reserve(1).map_err(|_| Error::Allocation)?;
        exponents.try_reserve(1).map_err(|_| Error::Allocation)?;
        exponents.insert(exponent, packets.len());
        packets.push(packet);
    }
    Ok(packets)
}
