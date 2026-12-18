//! A fixed-budget negative lookup for message IDs with a stored repair.
//!
//! The filter never forgets an inserted ID, so "no" is exact and "maybe" asks SQL.

use std::hash::{BuildHasher, RandomState};

/// Bits a filter starts with: 64 KiB, enough for 32k IDs. Tests start tiny so growth runs.
pub(super) const MIN_BITS: usize = if cfg!(test) { 64 } else { 1 << 19 };
/// Memory ceiling: 16 MiB, about 0.06% false positives at 8.4M distinct IDs.
pub(super) const MAX_BITS: usize = 1 << 27;
/// Below `MAX_BITS`, a filter grows before it holds fewer bits than this per ID.
const BITS_PER_ID: usize = 16;
/// Bit probes per ID.
const PROBES: u64 = 8;

/// A Bloom filter over message IDs, hashed with per-filter random keys.
pub(super) struct Filter {
    words: Box<[u64]>,
    ids: usize,
    hasher: RandomState,
}

impl Filter {
    /// `bits` is rounded up to a power of two in `MIN_BITS..=MAX_BITS`.
    pub(super) fn new(bits: usize) -> Self {
        let bits = bits.clamp(MIN_BITS, MAX_BITS).next_power_of_two();
        Self {
            words: vec![0; bits / 64].into_boxed_slice(),
            ids: 0,
            hasher: RandomState::new(),
        }
    }

    pub(super) fn bits(&self) -> usize {
        self.words.len() * 64
    }

    pub(super) fn insert(&mut self, id: &str) {
        self.ids += 1;
        for bit in self.probes(id) {
            self.words[bit / 64] |= 1 << (bit % 64);
        }
    }

    /// False only when `id` was never inserted.
    pub(super) fn may_contain(&self, id: &str) -> bool {
        self.probes(id)
            .all(|bit| self.words[bit / 64] & (1 << (bit % 64)) != 0)
    }

    /// The filter holds more IDs than its budget and may still grow. At the ceiling it
    /// keeps every ID and only loses precision.
    /// ponytail: past 8.4M IDs the false positive rate rises (about 5% at 20M); each
    /// one costs a SQL lookup, never a miss. Raise `MAX_BITS` if catalogs get there.
    pub(super) fn overfull(&self) -> bool {
        self.bits() < MAX_BITS && self.ids.saturating_mul(BITS_PER_ID) > self.bits()
    }

    /// Empties the filter and doubles its size. Frees the old bits first.
    pub(super) fn grow(&mut self) {
        let bits = self.bits() * 2;
        self.words = Box::default();
        *self = Self::new(bits);
    }

    /// Double hashing over one 64-bit hash: 32 bits suffice below 2^32 filter bits.
    fn probes(&self, id: &str) -> impl Iterator<Item = usize> + use<> {
        const { assert!(MAX_BITS <= 1 << 32) };
        let hash = self.hasher.hash_one(id);
        let (start, step) = (hash & 0xFFFF_FFFF, (hash >> 32) | 1);
        let mask = u64::try_from(self.bits() - 1).expect("MAX_BITS fits u64");
        (0..PROBES).map(move |i| {
            let bit = start.wrapping_add(i.wrapping_mul(step)) & mask;
            usize::try_from(bit).expect("a masked bit index is below the filter size")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_by_restarting_and_keeps_every_id_at_its_ceiling() {
        let mut filter = Filter::new(MIN_BITS);
        for n in 0..=MIN_BITS / BITS_PER_ID {
            assert!(!filter.overfull());
            filter.insert(&format!("{n}@loopback"));
        }
        assert!(filter.overfull());
        filter.grow();
        assert_eq!((filter.bits(), filter.ids), (MIN_BITS * 2, 0));
        assert!(
            !filter.may_contain("0@loopback"),
            "growth starts an empty rebuild"
        );

        let mut filter = Filter::new(MAX_BITS);
        // The ceiling never asks for growth; it only loses precision.
        filter.ids = MAX_BITS;
        for n in 0..10_000 {
            filter.insert(&format!("{n}@loopback"));
        }
        assert!(!filter.overfull());
        assert!((0..10_000).all(|n| filter.may_contain(&format!("{n}@loopback"))));
        let unrelated = (0..10_000)
            .filter(|n| filter.may_contain(&format!("unrelated-{n}@loopback")))
            .count();
        assert!(unrelated < 10, "{unrelated} false positives");
    }
}
