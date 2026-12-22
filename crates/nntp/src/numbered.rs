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
        /// The whole PAR2 slice where a copy must start: its start, the
        /// file size and the check.
        slice: Option<(u64, u64, SliceCheck)>,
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
        uniform: bool,
        /// Known for a complete run and from PAR2. Otherwise at least `end`.
        file_size: Option<u64>,
        /// The PAR2 slice the article holds exactly.
        check: Option<SliceCheck>,
        /// With `check`, a copy numbered by slice fits too: a provider can hold
        /// the same data split along the slices.
        by_slice: bool,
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
    /// A copy that is a whole PAR2 slice where it must start must match it.
    pub fn measuring(
        self,
        index: usize,
        count: usize,
        file_size: Option<u64>,
        early_tail: bool,
        proof: Option<&Par2Proof>,
    ) -> Option<Self> {
        let part = u32::try_from(index).ok()?.checked_add(1)?;
        let count = u32::try_from(count).ok()?;
        let slice = proof
            .filter(|p| file_size.is_none_or(|f| f == p.file_length))
            .and_then(|p| {
                // A tail measured early can only be whole at the last slice.
                let width = u64::from(p.slice_size);
                let at = if early_tail {
                    p.file_length.checked_sub(1)?.checked_div(width)? * width
                } else {
                    self.offset
                };
                match Self::at(at).slice(p)?.rule {
                    Rule::Slice { file_size, check } => Some((at, file_size, check)),
                    _ => None,
                }
            });
        Some(Self {
            rule: Rule::Measure {
                part,
                count,
                file_size,
                early_tail,
                slice,
            },
            ..self
        })
    }

    /// The PAR2 slice a measured copy holds whole at its start.
    fn staged(self, len: u64, file: u64) -> Option<Self> {
        let Rule::Measure {
            slice: Some((at, file_size, check)),
            ..
        } = self.rule
        else {
            return None;
        };
        if file != file_size || len != u64::from(check.size).min(file_size - at) {
            return None;
        }
        Some(Self {
            rule: Rule::Slice { file_size, check },
            ..Self::exact(at, u32::try_from(len).ok()?)
        })
    }

    /// Whether a measured copy is the PAR2 slice at its start, numbered
    /// along the slices instead of the run.
    pub fn measures_slice(self, b: &Numbered) -> bool {
        self.staged(b.data.len() as u64, b.file_size)
            .is_some_and(|slice| b.fits(slice))
    }

    /// [`Self::measures_slice`] for a placed copy: proven by the check it was
    /// placed with, or by its bytes when its range was posted.
    pub fn measures_slice_body(self, b: &Body) -> bool {
        self.staged(b.data.len() as u64, b.file_size)
            .is_some_and(|slice| slice.holds_body(b))
    }

    /// Whether a placed copy is exactly the checked slice this expects,
    /// numbered along the slices.
    pub(crate) fn holds_body(self, b: &Body) -> bool {
        self.admits_body(b)
            && self.accepts_inferred(b.file_size)
            && self.slice_number(b.part, b.total, b.file_size)
            && self.check().is_some_and(|check| match b.inferred {
                Some(inferred) => inferred.check == Some(check),
                None => check.matches(&b.data),
            })
    }

    /// Whether a copy is exactly what this expects, whatever its numbering,
    /// with the slice's checksums when it has one. A ranged copy is checked
    /// by its bytes.
    #[must_use]
    pub fn checks_body(self, b: &Body) -> bool {
        self.admits_body(b)
            && self.check().is_none_or(|check| match b.inferred {
                Some(inferred) => inferred.check == Some(check),
                None => check.matches(&b.data),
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
            ..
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

    /// Like [`Self::measures_numbered`], a placed copy numbered along the
    /// slices fits only when it is the PAR2 slice at its start. Check the run
    /// numbering first: the checksums are needed only when it does not fit.
    pub fn measures_body(self, b: &Body) -> bool {
        let measured = |by_slice: bool| {
            self.measured(
                Some(b.offset),
                b.data.len() as u64,
                b.file_size,
                b.part.filter(|_| !by_slice),
                b.total.filter(|_| !by_slice),
            )
        };
        measured(false) || (self.measures_slice_body(b) && measured(true))
    }

    pub fn measures_numbered(self, b: &Numbered) -> bool {
        // Check the bytes once: a staged slice must hold, and then
        // [`Self::measures_slice`] only depends on its numbering.
        let by_slice = match self.staged(b.data.len() as u64, b.file_size) {
            Some(slice) if !b.holds(slice) => return false,
            Some(slice) => slice.slice_number(Some(b.part), b.total, b.file_size),
            None => false,
        };
        self.measured(
            None,
            b.data.len() as u64,
            b.file_size,
            (!by_slice).then_some(b.part),
            b.total.filter(|_| !by_slice),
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
            Rule::Slice { .. } => {
                self.accepts_inferred(file) && self.slice_number(part, total, file)
            }
            Rule::Run {
                from_start, index, ..
            } => {
                self.accepts_inferred(file)
                    && (!from_start
                        || index.checked_add(1) == part
                        || self.slice_number(part, total, file))
            }
            _ => true,
        }
    }

    /// Whether the numbering is that of a post split along the PAR2 slices, and
    /// this expectation takes one.
    fn slice_number(self, part: Option<u32>, total: Option<u32>, file: u64) -> bool {
        let (Rule::Slice { check, .. }
        | Rule::Run {
            check: Some(check),
            by_slice: true,
            ..
        }) = self.rule
        else {
            return false;
        };
        let width = u64::from(check.size);
        part.map(u64::from) == Some(self.offset / width + 1)
            && total.is_none_or(|n| u64::from(n) == file.div_ceil(width))
    }

    /// The slice every copy without a range must match, whatever its numbering.
    pub const fn check(self) -> Option<SliceCheck> {
        match self.rule {
            Rule::Slice { check, .. } => Some(check),
            Rule::Run { check, .. } => check,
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
        // A longer run is not the file this proof describes.
        let whole = proof
            .filter(|p| self.min_len == self.max_len && end <= p.file_length)
            .and_then(|p| Some((p, self.slice(p)?)));
        if let Some((p, bound)) = whole {
            let width = u64::from(p.slice_size);
            // The whole retained run must follow the slices before their numbers
            // are the only ones. A final article can hold exactly the last slice
            // when earlier articles split the file differently, and a member
            // containing only that article does not show their widths.
            if base.is_multiple_of(width)
                && self.offset.checked_sub(base) == Some(u64::from(index) * width)
                && length.div_ceil(width) == u64::from(count)
                && (end == p.file_length || end.is_multiple_of(width))
                && (base == 0 || count != 1 || end != p.file_length)
            {
                return bound;
            }
        }
        Self {
            rule: Rule::Run {
                index,
                count,
                end,
                from_start: base == 0,
                uniform: false,
                file_size: whole.map(|(p, _)| p.file_length),
                check: whole.and_then(|(_, bound)| bound.check()),
                by_slice: whole.is_some(),
            },
            ..self
        }
    }

    /// A plain file cannot be a prefix of a larger volume.
    #[must_use]
    pub fn complete(mut self) -> Self {
        if let Rule::Run { end, file_size, .. } = &mut self.rule
            && *file_size.get_or_insert(*end) != *end
        {
            // The proof gives the file another size.
            return self.explicit_only();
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
            by_slice,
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
            && (by_slice
                || (if from_start {
                    slot == u64::from(index)
                } else {
                    slot >= u64::from(index)
                }) && (if end == file_size {
                    remaining == after
                } else {
                    remaining >= after
                }))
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
            // Two members can retain opposite ends of the same volume.
            // Keep both bounds and require the uniform crop check even if
            // their union happens to span the file. A slice known to one owner
            // is required of both, but its numbering must fit both.
            (
                Rule::Run {
                    index: a,
                    count: na,
                    end: ea,
                    from_start: fa,
                    uniform: ua,
                    file_size: sa,
                    check: ca,
                    ..
                },
                Rule::Run {
                    index: b,
                    count: nb,
                    end: eb,
                    from_start: fb,
                    uniform: ub,
                    file_size: sb,
                    check: cb,
                    ..
                },
            ) => {
                // Both owners must take the checked slice before either
                // numbering is shared, whichever pins first.
                let checked = sa
                    .zip(ca)
                    .or_else(|| sb.zip(cb))
                    .filter(|&(file_size, check)| {
                        self.accepts_slice(file_size, check)
                            && other.accepts_slice(file_size, check)
                    });
                let run = || {
                    let index = a.max(b);
                    let left = na.checked_sub(a)?;
                    let right = nb.checked_sub(b)?;
                    let end = ea.max(eb);
                    let file_size = sa.or(sb);
                    if differ(sa, sb)
                        || differ(ca, cb)
                        || (fa && a != index)
                        || (fb && b != index)
                        || (sa == Some(ea) && left < right)
                        || (sb == Some(eb) && right < left)
                        || file_size.is_some_and(|size| end > size)
                    {
                        return None;
                    }
                    Some(Rule::Run {
                        index,
                        count: index.checked_add(left.max(right))?,
                        end,
                        from_start: fa || fb,
                        uniform: ua || ub || (a, na, ea, fa) != (b, nb, eb, fb),
                        file_size,
                        check: ca.or(cb),
                        by_slice: checked.is_some(),
                    })
                };
                // Runs that split the file differently can still both take the
                // exact checked slice, as each does with an aligned owner.
                let slice = || checked.map(|(file_size, check)| Rule::Slice { file_size, check });
                run().or_else(slice)?
            }
            _ => return None,
        };
        Some(self)
    }

    pub fn accepts_inferred(self, file_size: u64) -> bool {
        match self.rule {
            Rule::Slice { file_size: f, .. } => f == file_size,
            Rule::Run {
                end, file_size: f, ..
            } => end <= file_size && f.is_none_or(|f| f == file_size),
            _ => false,
        }
    }

    pub fn accepts_evidence(self, evidence: Option<Inferred>) -> bool {
        evidence.is_none_or(|e| {
            self.accepts_inferred(e.file_size) && self.check().is_none_or(|c| Some(c) == e.check)
        })
    }
}

/// Whether two owners know different values.
fn differ<T: PartialEq>(a: Option<T>, b: Option<T>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a != b)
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
        if !e.admits(start, len)
            || start.checked_add(len).is_none_or(|end| end > f)
            || !e.accepts_inferred(f)
        {
            return false;
        }
        if !self.holds(e) {
            return false;
        }
        if e.slice_number(Some(self.part), self.total, f) {
            return true;
        }
        match e.rule {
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
                ..
            } => {
                let Some(total) = self.total else {
                    return false;
                };
                if index >= count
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

    /// Whether the copy is exactly the slice the expectation checks, if any.
    fn holds(&self, e: Expect) -> bool {
        e.check().is_none_or(|check| {
            // PAR2 pads the last slice, so its checksums do not prove the length.
            let len = self.data.len() as u64;
            let width = u64::from(check.size);
            len == width.min(self.file_size.saturating_sub(e.offset))
                && (len != width || self.crc == check.crc32)
                && check.matches(&self.data)
        })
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

    #[test]
    fn an_uneven_run_takes_its_own_number_or_the_whole_checked_slice() {
        // Articles of 8, 4, 4, 8 and 3 bytes over slices of 8, 8, 8 and 3.
        let slice = |data: &[u8]| Slice::checksum(8, data).unwrap();
        let checks = [&[1; 8][..], &[2; 8], &[3; 8], &[4; 3]].map(slice);
        let proof = Par2Proof {
            set_id: Some([7; 16]),
            file_id: [1; 16],
            file_length: 27,
            slice_size: 8,
            slice_md5: checks.iter().map(|s| s.md5).collect(),
            slice_crc32: checks.iter().map(|s| s.crc32).collect(),
            file_md5: [0; 16],
            md5_16k: [0; 16],
        };
        let place = |e: Expect, part, total, file_size, data: &[u8]| {
            let len = data.len();
            let placed = Numbered {
                data: Bytes::copy_from_slice(data),
                file_size,
                part,
                total,
                provider: 0,
                crc: slice(data).crc32,
                stall: None,
            }
            .place(e);
            // The early check on the headers never rejects a copy that fits.
            assert!(placed.is_err() || e.allows_number(Some(part), total, file_size, len));
            placed.ok().map(|b| b.inferred.unwrap().check.is_some())
        };
        let (checked, unchecked) = (Some(true), Some(false));
        let (good, bad) = ([3; 8], [9; 8]);
        let at = Expect::exact(16, 8);
        let whole = at.numbered(3, 5, 0, 27, Some(&proof));
        // Either numbering, with or without a total, only for the slice's bytes.
        for (part, total) in [(4, Some(5)), (4, None), (3, Some(4)), (3, None)] {
            assert_eq!(place(whole, part, total, 27, &good), checked);
            assert_eq!(place(whole, part, total, 27, &bad), None);
        }
        for (part, total, size, data) in [
            (3, Some(5), 27, good),
            (4, Some(4), 27, good),
            (2, Some(4), 27, good),
            (3, Some(4), 28, good),
            (4, Some(5), 28, good),
        ] {
            assert_eq!(place(whole, part, total, size, &data), None);
        }
        let plain = at.numbered(3, 5, 0, 27, None).complete();
        assert_eq!(place(plain, 3, Some(4), 27, &good), None);
        assert_eq!(place(plain, 4, Some(5), 27, &bad), unchecked);
        // Half a slice offers no other number.
        let half = Expect::exact(8, 4).numbered(1, 5, 0, 27, Some(&proof));
        assert_eq!(half, Expect::exact(8, 4).numbered(1, 5, 0, 27, None));

        // Members that keep opposite ends share the slice numbering, not the uneven one.
        let left = at.numbered(3, 4, 0, 24, Some(&proof));
        let right = at.numbered(0, 2, 16, 11, Some(&proof));
        let aligned = at.slice(&proof).unwrap();
        for (a, b) in [(left, right), (whole, right), (whole, aligned)] {
            for shared in [a.shared_rule(b).unwrap(), b.shared_rule(a).unwrap()] {
                assert_eq!(place(shared, 3, Some(4), 27, &good), checked);
                assert_eq!(place(shared, 4, Some(5), 27, &good), None);
            }
        }
        // An owner without the proof keeps the check, but not the slice numbering.
        for shared in [whole.shared_rule(plain), plain.shared_rule(whole)] {
            let shared = shared.unwrap();
            assert_eq!(shared.check(), whole.check());
            assert_eq!(place(shared, 4, Some(5), 27, &good), checked);
            assert_eq!(place(shared, 4, None, 27, &bad), None);
            assert_eq!(place(shared, 3, Some(4), 27, &good), None);
        }
        // Owners that split the file differently still share the checked slice,
        // whichever pins first, as when an aligned owner pins before them.
        let plain_aligned = at.numbered(2, 4, 0, 27, None).complete();
        assert_eq!(place(plain_aligned, 3, Some(4), 27, &bad), unchecked);
        for shared in [
            whole.shared_rule(plain_aligned),
            plain_aligned.shared_rule(whole),
            whole
                .shared_rule(aligned)
                .and_then(|s| s.shared_rule(plain_aligned)),
            plain_aligned
                .shared_rule(aligned)
                .and_then(|s| s.shared_rule(whole)),
            whole
                .shared_rule(plain_aligned)
                .and_then(|s| s.shared_rule(aligned)),
        ] {
            assert_eq!(shared, Some(aligned));
        }
        assert_eq!(place(aligned, 3, Some(4), 27, &good), checked);
        assert_eq!(place(aligned, 3, Some(4), 27, &bad), None);
        assert_eq!(place(aligned, 4, Some(5), 27, &good), None);
        // An owner of the far end without the proof takes the checked slice
        // too, so the slice numbering stays, whichever pins first.
        let tail_plain = at.numbered(0, 2, 16, 11, None);
        for shared in [
            whole.shared_rule(tail_plain),
            tail_plain.shared_rule(whole),
            whole
                .shared_rule(tail_plain)
                .and_then(|s| s.shared_rule(aligned)),
            whole
                .shared_rule(aligned)
                .and_then(|s| s.shared_rule(tail_plain)),
        ] {
            let shared = shared.unwrap();
            assert_eq!(place(shared, 3, Some(4), 27, &good), checked);
            assert_eq!(place(shared, 3, Some(4), 27, &bad), None);
        }
        // Owners proven by different PAR2 sets cannot share a copy.
        let mut other = proof.clone();
        other.slice_md5[2] = [0; 16];
        let foreign = at.numbered(3, 5, 0, 27, Some(&other));
        assert_eq!(whole.shared_rule(foreign), None);
        // The last article alone has to match, by either owner's slice numbering.
        let end = Expect::exact(24, 3);
        let last = end.numbered(4, 5, 0, 27, Some(&proof));
        let alone = end.numbered(0, 1, 24, 3, Some(&proof));
        let plain_alone = end.numbered(0, 1, 24, 3, None);
        for shared in [
            last.shared_rule(alone),
            alone.shared_rule(last),
            last.shared_rule(plain_alone),
            plain_alone.shared_rule(last),
        ] {
            let shared = shared.unwrap();
            assert!(shared.check().is_some());
            assert_eq!(place(shared, 4, Some(4), 27, &[4; 3]), checked);
            assert_eq!(place(shared, 4, Some(4), 27, &[5; 3]), None);
        }
    }
}
