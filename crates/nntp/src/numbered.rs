//! Placement of multipart posts without an explicit yEnc byte range.
//! A decoded candidate has no offset. Only a verified range can turn it into a Body.

use crate::{Body, Error, Expect, MAX_DECODED_LEN};
use bytes::Bytes;
use infinidysk_core::{Par2Proof, Segments};
use infinidysk_par2::Slice;

#[derive(Clone)]
pub struct Numbered {
    pub data: Bytes,
    pub file_size: u64,
    pub part: u32,
    pub total: Option<u32>,
    pub provider: u16,
    pub(crate) crc: u32,
    pub(crate) stall: Option<crate::stall::StallAttempt>,
}

impl std::fmt::Debug for Numbered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Numbered")
            .field("part", &self.part)
            .field("len", &self.data.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SliceCheck {
    size: u32,
    md5: [u8; 16],
    crc32: u32,
}

impl SliceCheck {
    pub fn matches(self, data: &[u8]) -> bool {
        Slice {
            md5: self.md5,
            crc32: self.crc32,
        }
        .matches(self.size.into(), data)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Inferred {
    pub file_size: u64,
    pub check: Option<SliceCheck>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Rule {
    Explicit,
    Discover,
    DiscoverAt,
    Measure {
        part: u32,
        count: u32,
        file_size: Option<u64>,
        early_tail: bool,
    },
    Header,
    Compatibility,
    Slice {
        file_size: u64,
        check: SliceCheck,
    },
    Run {
        index: u32,
        count: u32,
        end: u64,
        from_start: bool,
        complete: bool,
        uniform: bool,
        tail_check: Option<SliceCheck>,
    },
}

impl Expect {
    #[must_use]
    pub const fn discovery() -> Self {
        Self {
            rule: Rule::Discover,
            ..Self::at(0)
        }
    }
    /// Keep the known span for explicit replies while repair checks numbered
    /// candidates against all the remaining source descriptions.
    #[must_use]
    pub const fn discover_at(self) -> Self {
        Self {
            rule: Rule::DiscoverAt,
            ..self
        }
    }

    #[must_use]
    pub const fn header() -> Self {
        Self {
            rule: Rule::Header,
            ..Self::at(0)
        }
    }
    #[must_use]
    pub const fn compatibility() -> Self {
        Self {
            rule: Rule::Compatibility,
            ..Self::at(0)
        }
    }
    pub const fn is_compatibility(self) -> bool {
        matches!(self.rule, Rule::Compatibility)
    }
    pub(crate) const fn any_offset(self) -> bool {
        matches!(
            self.rule,
            Rule::Discover
                | Rule::Compatibility
                | Rule::Measure {
                    early_tail: true,
                    ..
                }
        )
    }
    /// During measurement, check the numbering on every alternate before
    /// accepting discovery bytes. The tail can precede the interior reads.
    pub fn measuring(
        self,
        index: usize,
        count: usize,
        file_size: Option<u64>,
        early_tail: bool,
    ) -> Option<Self> {
        let part = u32::try_from(index).ok()?.checked_add(1)?;
        let count = u32::try_from(count).ok()?;
        Some(Self {
            rule: Rule::Measure {
                part,
                count,
                file_size,
                early_tail,
            },
            ..self
        })
    }

    fn measured(
        self,
        start: Option<u64>,
        len: u64,
        file: u64,
        number: Option<u32>,
        total: Option<u32>,
    ) -> bool {
        let Rule::Measure {
            part,
            count,
            file_size,
            early_tail,
        } = self.rule
        else {
            return true;
        };
        // A rejected first copy cannot fix the size for its replacement.
        if file_size.is_some_and(|size| size != file)
            || number.is_some_and(|p| p != part)
            || total.is_some_and(|n| n != count)
            || len == 0
            || part > count
        {
            return false;
        }
        if early_tail {
            // There must be room for at least a byte per interior part.
            return file.checked_sub(len).is_some_and(|at| {
                start.is_none_or(|a| a == at)
                    && at.saturating_sub(self.offset) >= u64::from(count.saturating_sub(2))
                    && at >= self.offset
            });
        }
        start.is_none_or(|at| at == self.offset)
            && self.offset.checked_add(len).is_some_and(|end| {
                if part == count {
                    end == file
                } else {
                    file.saturating_sub(end) >= u64::from(count - part)
                }
            })
    }

    pub fn measures_body(self, b: &Body) -> bool {
        self.measured(
            Some(b.offset),
            b.data.len() as u64,
            b.file_size,
            b.part,
            b.total,
        )
    }

    pub fn measures_numbered(self, b: &Numbered) -> bool {
        self.measured(
            None,
            b.data.len() as u64,
            b.file_size,
            Some(b.part),
            b.total,
        )
    }

    // Only called after payload begins. Before that, a split explicit range can
    // still override the part number, including an incorrect one.
    pub(crate) fn allows_number(
        self,
        part: Option<u32>,
        total: Option<u32>,
        file: u64,
        len: usize,
    ) -> bool {
        if len > self.max_len as usize {
            return false;
        }
        match self.rule {
            Rule::Explicit => false,
            Rule::Slice { file_size, check } => {
                file_size == file
                    && part.map(u64::from) == Some(self.offset / u64::from(check.size) + 1)
                    && total.is_none_or(|n| u64::from(n) == file.div_ceil(u64::from(check.size)))
            }
            Rule::Run {
                end,
                from_start,
                index,
                complete,
                ..
            } => {
                end <= file
                    && (!complete || file == end)
                    && (!from_start || index.checked_add(1) == part)
            }
            _ => true,
        }
    }

    pub const fn check(self) -> Option<SliceCheck> {
        match self.rule {
            Rule::Slice { check, .. } => Some(check),
            Rule::Run { tail_check, .. } => tail_check,
            _ => None,
        }
    }
    #[must_use]
    pub const fn explicit_only(self) -> Self {
        Self {
            rule: Rule::Explicit,
            ..self
        }
    }

    /// Bind a whole, independently identified PAR2 slice, including a padded tail.
    #[must_use]
    pub fn slice(self, proof: &Par2Proof) -> Option<Self> {
        proof.set_id?;
        let size = u64::from(proof.slice_size);
        let file_size = proof.file_length;
        if size == 0
            || size > MAX_DECODED_LEN as u64
            || !self.offset.is_multiple_of(size)
            || self.offset >= file_size
            || file_size.div_ceil(size) != proof.slice_md5.len() as u64
            || proof.slice_md5.len() != proof.slice_crc32.len()
        {
            return None;
        }
        let index = usize::try_from(self.offset / size).ok()?;
        let len = (file_size - self.offset).min(size);
        if !self.admits(self.offset, len) {
            return None;
        }
        let check = SliceCheck {
            size: proof.slice_size,
            md5: *proof.slice_md5.get(index)?,
            crc32: *proof.slice_crc32.get(index)?,
        };
        Some(Self {
            rule: Rule::Slice { file_size, check },
            ..Self::exact(self.offset, u32::try_from(len).ok()?)
        })
    }

    /// Also accept a numbered copy that is exactly the PAR2 slice at this offset.
    /// Explicit copies keep the lengths this expectation already allows.
    #[must_use]
    pub fn or_slice(self, proof: &Par2Proof) -> Self {
        self.slice(proof).map_or(self, |slice| Self {
            min_len: self.min_len,
            max_len: self.max_len,
            ..slice
        })
    }

    /// One aligned article in a source already selected from a repair set.
    pub fn source(self, file: &infinidysk_par2::File, size: usize) -> Option<Self> {
        let width = u64::try_from(size).ok()?;
        if size == 0
            || size > MAX_DECODED_LEN
            || !self.offset.is_multiple_of(width)
            || self.offset >= file.length
            || file.length.div_ceil(width) != file.slices.len() as u64
        {
            return None;
        }
        let slice = file
            .slices
            .get(usize::try_from(self.offset / width).ok()?)?;
        let len = width.min(file.length - self.offset);
        if !self.admits(self.offset, len) {
            return None;
        }
        let check = SliceCheck {
            size: u32::try_from(size).ok()?,
            md5: slice.md5,
            crc32: slice.crc32,
        };
        Some(Self {
            rule: Rule::Slice {
                file_size: file.length,
                check,
            },
            ..Self::exact(self.offset, u32::try_from(len).ok()?)
        })
    }

    /// The retained run may omit either end of an archive volume.
    #[must_use]
    pub fn numbered(
        self,
        index: usize,
        count: usize,
        base: u64,
        length: u64,
        proof: Option<&Par2Proof>,
    ) -> Self {
        let (Ok(index), Ok(count), Some(end)) = (
            u32::try_from(index),
            u32::try_from(count),
            base.checked_add(length),
        ) else {
            return self;
        };
        // A final article can occupy exactly the last slice even when
        // earlier articles split the file differently. Check the whole
        // retained run before interpreting a part number as a slice number.
        let mut tail_check = None;
        if let Some(p) = proof
            && let Some(bound) = self.slice(p)
        {
            let width = u64::from(p.slice_size);
            if base.is_multiple_of(width)
                && self.offset.checked_sub(base) == Some(u64::from(index) * width)
                && length.div_ceil(width) == u64::from(count)
                && end <= p.file_length
                && (end == p.file_length || end.is_multiple_of(width))
            {
                if base == 0 || count != 1 || end != p.file_length {
                    return bound;
                }
                // A member containing only the last article has no earlier
                // widths. Keep the checksum and check the posted split below.
                tail_check = bound.check();
            }
        }
        Self {
            rule: Rule::Run {
                index,
                count,
                end,
                from_start: base == 0,
                complete: tail_check.is_some(),
                uniform: false,
                tail_check,
            },
            ..self
        }
    }

    /// A plain file cannot be a prefix of a larger volume.
    #[must_use]
    pub fn complete(mut self) -> Self {
        if let Rule::Run { complete, .. } = &mut self.rule {
            *complete = true;
        }
        self
    }

    pub fn for_layout(
        segments: &Segments,
        offset: u64,
        data: std::ops::Range<u64>,
        proof: Option<&Par2Proof>,
        complete: bool,
    ) -> Vec<Option<Self>> {
        let mut spans = Self::for_run(segments, offset, data);
        if segments.sizes_trusted {
            let length = segments.size();
            for (i, e) in spans.iter_mut().enumerate() {
                *e = e.map(|x| {
                    let placed = x.numbered(i, segments.items.len(), offset, length, proof);
                    if complete { placed.complete() } else { placed }
                });
            }
        }
        spans
    }

    fn accepts_slice(self, file_size: u64, check: SliceCheck) -> bool {
        let Rule::Run {
            index,
            count,
            end,
            from_start,
            ..
        } = self.rule
        else {
            return false;
        };
        let width = u64::from(check.size);
        let slot = self.offset / width;
        let remaining = file_size.div_ceil(width).saturating_sub(slot);
        let after = u64::from(count.saturating_sub(index));
        self.accepts_inferred(file_size)
            && self.check().is_none_or(|c| c == check)
            && (if from_start {
                slot == u64::from(index)
            } else {
                slot >= u64::from(index)
            })
            && (if end == file_size {
                remaining == after
            } else {
                remaining >= after
            })
    }

    /// Intersection of owners' placement requirements for a shared pin.
    pub fn shared_rule(mut self, other: Self) -> Option<Self> {
        self.rule = match (self.rule, other.rule) {
            (a, b) if a == b => a,
            (Rule::Explicit, _) | (_, Rule::Explicit) => Rule::Explicit,
            (Rule::Slice { file_size, check }, Rule::Run { .. })
                if other.accepts_slice(file_size, check) =>
            {
                self.rule
            }
            (Rule::Run { .. }, Rule::Slice { file_size, check })
                if self.accepts_slice(file_size, check) =>
            {
                other.rule
            }
            (Rule::Run { .. }, Rule::Run { .. })
                if self.complete().rule == other.complete().rule =>
            {
                self.complete().rule
            }
            // Two members can retain opposite ends of the same volume.
            // Keep both bounds and require the uniform crop check even if
            // their union happens to span the file.
            (
                Rule::Run {
                    index: a,
                    count: na,
                    end: ea,
                    from_start: fa,
                    complete: ca,
                    tail_check: ta,
                    ..
                },
                Rule::Run {
                    index: b,
                    count: nb,
                    end: eb,
                    from_start: fb,
                    complete: cb,
                    tail_check: tb,
                    ..
                },
            ) => {
                let index = a.max(b);
                let left = na.checked_sub(a)?;
                let right = nb.checked_sub(b)?;
                let end = ea.max(eb);
                if (ta.is_some() && tb.is_some() && ta != tb)
                    || (fa && a != index)
                    || (fb && b != index)
                    || (ca && (ea != end || left < right))
                    || (cb && (eb != end || right < left))
                {
                    return None;
                }
                Rule::Run {
                    index,
                    count: index.checked_add(left.max(right))?,
                    end,
                    from_start: fa || fb,
                    complete: ca || cb,
                    uniform: true,
                    tail_check: ta.or(tb),
                }
            }
            _ => return None,
        };
        Some(self)
    }

    pub fn accepts_inferred(self, file_size: u64) -> bool {
        match self.rule {
            Rule::Slice { file_size: f, .. } => f == file_size,
            Rule::Run { end, complete, .. } => end <= file_size && (!complete || file_size == end),
            _ => false,
        }
    }

    pub fn accepts_evidence(self, evidence: Option<Inferred>) -> bool {
        evidence.is_none_or(|e| {
            self.accepts_inferred(e.file_size) && self.check().is_none_or(|c| Some(c) == e.check)
        })
    }
}

impl Numbered {
    /// A missing range is eligible for a single-slice check only when
    /// the claimed part count and its actual length fit this description.
    pub fn slot(&self, proof: &Par2Proof) -> Option<Expect> {
        let offset =
            u64::from(self.part.checked_sub(1)?).checked_mul(u64::from(proof.slice_size))?;
        let e = Expect::exact(offset, u32::try_from(self.data.len()).ok()?).slice(proof)?;
        (self.file_size == proof.file_length
            && self
                .total
                .is_none_or(|n| n as usize == proof.slice_md5.len()))
        .then_some(e)
    }

    /// Stored starts are independent evidence. Uniformity is only used to check
    /// a clipped span, never to compute the order of an uneven file.
    fn fits(&self, e: Expect) -> bool {
        let len = self.data.len() as u64;
        let start = e.offset;
        let f = self.file_size;
        let p = u64::from(self.part);
        if !e.admits(start, len) || start.checked_add(len).is_none_or(|end| end > f) {
            return false;
        }
        if let Rule::Run {
            tail_check: Some(check),
            count,
            end,
            ..
        } = e.rule
        {
            if f != end || !check.matches(&self.data) {
                return false;
            }
            // With a known slice number the header can omit the total.
            // Otherwise the uniform crop check still needs the posted total.
            if count == 1 && self.total.is_none() {
                return start / u64::from(check.size) + 1 == p;
            }
        }
        match e.rule {
            Rule::Slice { file_size, check } => {
                let width = u64::from(check.size);
                file_size == f
                    && len == width.min(f - start)
                    && start / width + 1 == p
                    && self.total.is_none_or(|n| u64::from(n) == f.div_ceil(width))
                    && (len != width || self.crc == check.crc32)
                    && check.matches(&self.data)
            }
            Rule::Run {
                index,
                count,
                end,
                from_start,
                uniform: false,
                ..
            } if end == f && from_start => {
                index.checked_add(1) == Some(self.part) && self.total.is_none_or(|n| n == count)
            }
            Rule::Run {
                index,
                count,
                end,
                from_start,
                complete,
                ..
            } if !complete || end == f => {
                let Some(total) = self.total else {
                    return false;
                };
                if end > f
                    || index >= count
                    || index >= self.part
                    || total < self.part
                    || (from_start && index + 1 != self.part)
                    || (from_start && end == f && count != total)
                    || count - index > total - self.part + 1
                {
                    return false;
                }
                let n = u64::from(total);
                if p == n {
                    p > 1
                        && start + len == f
                        && start.is_multiple_of(n - 1)
                        && start / (n - 1) >= len
                } else {
                    (p - 1) * len == start && (n - 1) * len < f && f <= n * len
                }
            }
            _ => false,
        }
    }

    fn accepted(&self) {
        if let Some(stall) = &self.stall {
            stall.finish(crate::stall::StallOutcome::PromptSuccess);
        }
    }

    /// Only the initiating legacy reader can accept unplaced bytes.
    /// They must stay out of shared playback and cache entries.
    #[must_use]
    pub fn compatibility_bytes(&self) -> Bytes {
        self.accepted();
        self.data.clone()
    }

    pub fn place(self, e: Expect) -> Result<Body, Error> {
        if !self.fits(e) {
            return Err(Error::Unresolved);
        }
        self.accepted();
        Ok(Body {
            provider: Some(self.provider),
            offset: e.offset,
            data: self.data,
            part: Some(self.part),
            total: self.total,
            file_size: self.file_size,
            announced: self.file_size,
            inferred: Some(Inferred {
                file_size: self.file_size,
                check: e.check(),
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_takes_any_ranged_length_but_only_the_whole_slice_without_one() {
        // Slice two ends in zeros, so PAR2's padding also matches a cut copy.
        let slice = |data: &[u8]| Slice::checksum(8, data).unwrap();
        let checks = [
            slice(&[1; 8]),
            slice(&[2, 2, 2, 2, 0, 0, 0, 0]),
            slice(&[3]),
        ];
        let proof = Par2Proof {
            set_id: Some([7; 16]),
            file_id: [1; 16],
            file_length: 17,
            slice_size: 8,
            slice_md5: checks.iter().map(|s| s.md5).collect(),
            slice_crc32: checks.iter().map(|s| s.crc32).collect(),
            file_md5: [0; 16],
            md5_16k: [0; 16],
        };
        let probe = Expect::at(8).or_slice(&proof);
        for len in [1, 5, 9] {
            assert!(probe.admits(8, len));
        }
        assert!(!probe.admits(0, 8));
        let numbered = |part, data: &[u8]| Numbered {
            data: Bytes::copy_from_slice(data),
            file_size: 17,
            part,
            total: Some(3),
            provider: 0,
            crc: slice(data).crc32,
            stall: None,
        };
        let whole = [2, 2, 2, 2, 0, 0, 0, 0];
        assert!(numbered(2, &whole).place(probe).is_ok());
        assert!(numbered(2, &whole[..5]).place(probe).is_err());
        assert!(numbered(3, &whole).place(probe).is_err());
        assert!(numbered(2, &[1; 8]).place(probe).is_err());
        // Off a slice boundary a copy without a range proves nothing.
        assert_eq!(Expect::at(4).or_slice(&proof), Expect::at(4));
    }
}
