use infinidysk_nntp::Body;
use infinidysk_par2::{File, Slice, hash_16k};

use super::{Budget, Error, PREFIX};

pub(super) struct Identity<'a> {
    sources: &'a [File],
    size: usize,
    length: Option<u64>,
    /// `length` came from the source a unique prefix match proved, not from a posted size.
    inferred_length: bool,
    observed_end: u64,
    prefix: Vec<u8>,
    prefix_done: bool,
    proven: Option<usize>,
    matched: Vec<bool>,
    slice: Vec<u8>,
    next: u64,
    start: u64,
    checks: Vec<(usize, Slice)>,
    /// The short last slice of a posting without a size: where it ends, its index and its
    /// checksum. It counts only for a source of exactly that length, and only while no
    /// observed byte lies past it.
    tail: Option<(u64, usize, Slice)>,
    /// Some of `checks` were collected while no posted size had settled the length. An
    /// overflow is then nonfatal, even after a posted size arrives, so this posting cannot
    /// stop the resolution.
    unsettled: bool,
}

impl<'a> Identity<'a> {
    pub fn proven(&self) -> Option<usize> {
        self.proven
    }

    /// Whether a posted `file_size` disproves a source proven only by its prefix.
    ///
    /// A prefix proof without a posted size is unique among sources of at least
    /// [`PREFIX`] bytes, so no other source of a contradicting size can share it: the
    /// posting belongs to no protected source.
    pub fn disproved_by(&self, file_size: u64) -> bool {
        self.inferred_length && file_size != 0 && self.length != Some(file_size)
    }

    /// Whether observed bytes are checked against slice checksums, which needs a slice buffer.
    pub fn checks_slices(&self) -> bool {
        self.checks.capacity() > 0
    }

    pub fn new(sources: &'a [File], size: usize, budget: &mut Budget) -> Result<Self, Error> {
        let count = sources
            .iter()
            .map(|source| source.slices.len())
            .max()
            .unwrap_or(0);
        budget.metadata(
            count
                .checked_mul(size_of::<(usize, Slice)>())
                .ok_or(Error::Limit("slice observations"))?,
        )?;
        let mut checks = Vec::new();
        checks
            .try_reserve_exact(count)
            .map_err(|_| Error::Allocation)?;
        Ok(Self {
            sources,
            size,
            length: None,
            inferred_length: false,
            observed_end: 0,
            prefix: Vec::new(),
            prefix_done: false,
            proven: None,
            matched: vec![false; sources.len()],
            slice: Vec::new(),
            next: 0,
            start: 0,
            checks,
            tail: None,
            unsettled: false,
        })
    }

    pub fn feed(&mut self, body: &Body, budget: &mut Budget) -> Result<(), Error> {
        self.observed_end = self
            .observed_end
            .max(body.offset.saturating_add(body.data.len() as u64));
        if body.file_size != 0 {
            self.length.get_or_insert(body.file_size);
        }
        if self.proven.is_some() {
            return self.slices(body, budget);
        }
        let target = self.length.map_or(PREFIX, |length| {
            usize::try_from(length.min(PREFIX as u64)).expect("prefix bounded by 16384")
        });
        let prev_prefix_len = self.prefix.len();
        if !self.prefix_done
            && body.offset == self.prefix.len() as u64
            && self.prefix.len() < target
        {
            let n = (target - self.prefix.len()).min(body.data.len());
            self.prefix
                .try_reserve_exact(n)
                .map_err(|_| Error::Allocation)?;
            self.prefix.extend_from_slice(&body.data[..n]);
        }
        let just_filled = prev_prefix_len < target && self.prefix.len() >= target;
        if !self.prefix_done
            && self.prefix.len() >= target
            && (self.length.is_some() || just_filled)
        {
            let hash = hash_16k(&self.prefix[..target]);
            let mut matched = None;
            let mut multiple = false;
            for (i, source) in self.sources.iter().enumerate() {
                budget.comparison()?;
                let length_ok = self
                    .length
                    .map_or(source.length >= PREFIX as u64, |length| {
                        source.length == length
                    });
                if length_ok && source.hash_16k == hash {
                    if matched.is_some() {
                        if self.length.is_some() {
                            return Err(Error::Ambiguous(
                                "multiple sources share the observed prefix",
                            ));
                        }
                        multiple = true;
                        break;
                    }
                    matched = Some(i);
                }
            }
            if !multiple && let Some(i) = matched {
                self.proven = Some(i);
                if self.length.is_none() {
                    self.length = Some(self.sources[i].length);
                    self.inferred_length = true;
                }
                self.prefix_done = true;
            } else if self.length.is_some() {
                self.prefix_done = true;
            }
        }
        self.slices(body, budget)
    }

    fn slices(&mut self, body: &Body, budget: &mut Budget) -> Result<(), Error> {
        let max_len = match self.length {
            Some(length) => length,
            None => self
                .sources
                .iter()
                .filter(|source| !source.slices.is_empty())
                .map(|source| source.length)
                .max()
                .unwrap_or(0),
        };
        // Only a source of this length with slice checksums can use the observations.
        let checksummed = match (self.proven, self.length) {
            (Some(source), _) => !self.sources[source].slices.is_empty(),
            (None, Some(length)) => self
                .sources
                .iter()
                .any(|source| source.length == length && !source.slices.is_empty()),
            (None, None) => max_len > 0,
        };
        if self.checks.capacity() == 0 || !checksummed {
            return Ok(());
        }
        let size = self.size as u64;
        let mut offset = body.offset;
        let mut bytes = body.data.as_ref();
        if self.next != offset {
            self.slice.clear();
        }
        while !bytes.is_empty() {
            budget.check()?;
            if self.slice.is_empty() {
                let skip = usize::try_from((size - offset % size) % size)
                    .map_err(|_| Error::Limit("slice size"))?
                    .min(bytes.len());
                bytes = &bytes[skip..];
                offset += skip as u64;
                if bytes.is_empty() {
                    break;
                }
                self.start = offset;
                if self.slice.capacity() < self.size {
                    budget.scratch(self.size)?;
                    self.slice
                        .try_reserve_exact(self.size)
                        .map_err(|_| Error::Allocation)?;
                }
            }
            let want = if let Some(length) = self.length {
                if self.start >= length {
                    self.slice.clear();
                    break;
                }
                usize::try_from((length - self.start).min(size))
                    .expect("slice bounded by usize size")
            } else {
                if self.start >= max_len {
                    self.slice.clear();
                    break;
                }
                self.size
            };
            if self.slice.len() >= want {
                self.slice.clear();
                break;
            }
            let n = (want - self.slice.len()).min(bytes.len());
            self.slice.extend_from_slice(&bytes[..n]);
            offset += n as u64;
            bytes = &bytes[n..];
            self.next = offset;
            if self.slice.len() < want {
                self.short_tail(body, budget)?;
            } else if self.length.is_none() && self.start.saturating_add(size) > max_len {
                // No checksummed source has a full slice here.
                self.slice.clear();
            } else {
                let checksum = Slice::checksum(size, &self.slice).expect("buffer fits slice size");
                let index =
                    usize::try_from(self.start / size).map_err(|_| Error::Limit("slice index"))?;
                if self.checks.len() == self.checks.capacity() {
                    if self.unsettled {
                        self.slice.clear();
                        return Ok(());
                    }
                    return Err(Error::Limit("slice observations"));
                }
                self.unsettled |= self.length.is_none() || self.inferred_length;
                self.checks.push((index, checksum));
                for (i, source) in self
                    .sources
                    .iter()
                    .enumerate()
                    .filter(|_| self.proven.is_none())
                {
                    budget.comparison()?;
                    let length_ok = self.length.map_or_else(
                        || source.length >= self.start.saturating_add(size),
                        |length| source.length == length,
                    );
                    if length_ok && source.slices.get(index) == Some(&checksum) {
                        self.matched[i] = true;
                    }
                }
                self.slice.clear();
            }
        }
        Ok(())
    }

    /// Keep the short last slice of a posting whose length is unknown. Only the article that
    /// its header numbers as the last one ends the file, and a source must end there too.
    fn short_tail(&mut self, body: &Body, budget: &mut Budget) -> Result<(), Error> {
        let end = self.next;
        if self.length.is_some()
            || end != self.observed_end
            || body.part.is_none()
            || body.part != body.total
        {
            return Ok(());
        }
        let size = self.size as u64;
        let index = usize::try_from(self.start / size).map_err(|_| Error::Limit("slice index"))?;
        for source in self.sources {
            budget.comparison()?;
            if source.length == end && source.slices.len() > index {
                let checksum = Slice::checksum(size, &self.slice).expect("buffer fits slice size");
                self.tail = Some((end, index, checksum));
                break;
            }
        }
        Ok(())
    }

    /// `stored`: the source an exact stored proof names; it settles a tie it is part of.
    /// A slice only one candidate matches disproves the others.
    pub fn finish(
        mut self,
        stored: Option<usize>,
        budget: &mut Budget,
    ) -> Result<Option<(usize, Vec<bool>)>, Error> {
        if self.proven.is_none()
            && self.length.is_none()
            && !self.prefix.is_empty()
            && self.prefix.len() < PREFIX
            && self.observed_end == self.prefix.len() as u64
        {
            let hash = hash_16k(&self.prefix);
            let observed = self.prefix.len() as u64;
            for (i, source) in self.sources.iter().enumerate() {
                budget.comparison()?;
                if source.length == observed && source.hash_16k == hash {
                    if self.proven.is_some() {
                        return Err(Error::Ambiguous(
                            "multiple sources share the observed prefix",
                        ));
                    }
                    self.proven = Some(i);
                }
            }
        }
        let sources = self.sources;
        let tail = self.tail.filter(|&(end, ..)| end == self.observed_end);
        let holds_tail = |i: usize| {
            tail.is_some_and(|(end, index, checksum)| {
                sources[i].length == end && sources[i].slices.get(index) == Some(&checksum)
            })
        };
        for (i, matched) in self.matched.iter_mut().enumerate() {
            *matched |= holds_tail(i);
        }
        let candidates: Vec<usize> = (0..self.matched.len())
            .filter(|&i| {
                self.matched[i]
                    && self
                        .length
                        .is_none_or(|length| self.sources[i].length == length)
            })
            .collect();
        let mut first = self.proven.or_else(|| candidates.first().copied());
        if self.proven.is_none() && candidates.len() > 1 {
            let mut distinct = None;
            let mut contested = false;
            for check in self.checks.iter().map(Some).chain([None]) {
                let mut only = None;
                let mut count = 0;
                for &i in &candidates {
                    budget.comparison()?;
                    // `None` stands for the short last slice.
                    if check.map_or_else(
                        || holds_tail(i),
                        |(index, checksum)| sources[i].slices.get(*index) == Some(checksum),
                    ) {
                        only = Some(i);
                        count += 1;
                    }
                }
                if count == 1
                    && let Some(only) = only
                {
                    contested |= distinct.is_some_and(|d| d != only);
                    distinct = Some(only);
                }
            }
            match distinct.filter(|_| !contested).or_else(|| {
                stored.filter(|&source| !contested && self.matched.get(source) == Some(&true))
            }) {
                Some(source) => first = Some(source),
                None if self.length.is_none() => return Ok(None),
                None => {
                    return Err(Error::Ambiguous(
                        "slice evidence matches multiple protected sources",
                    ));
                }
            }
        }
        Ok(first.map(|source| {
            let mut checked = vec![false; self.sources[source].slices.len()];
            for (index, checksum) in self.checks {
                if self.sources[source].slices.get(index) == Some(&checksum) {
                    checked[index] = true;
                }
            }
            if let Some((_, index, _)) = tail.filter(|_| holds_tail(source)) {
                checked[index] = true;
            }
            (source, checked)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice(bytes: &[u8]) -> Slice {
        Slice::checksum(4, bytes).expect("4 bytes fit a 4-byte slice")
    }

    fn budget() -> Budget {
        Budget {
            limits: crate::repair::Limits {
                requests: 0,
                decoded_bytes: 0,
                memory_bytes: 1_000_000,
                comparisons: 1_000,
                retained_bytes: 0,
            },
            scratch: 0,
            cancel: tokio_util::sync::CancellationToken::new(),
            network_bytes: 0,
            source: None,
            candidates: None,
            probe: None,
            progress: None,
            run: None,
            legacy_ids: std::collections::BTreeSet::new(),
            legacy_bytes: 0,
        }
    }

    fn body(data: &'static [u8]) -> Body {
        Body {
            announced: data.len() as u64,
            data: data.into(),
            offset: 0,
            file_size: data.len() as u64,
            part: None,
            total: None,
        }
    }

    fn file(length: u64, slices: &[&[u8]]) -> File {
        File {
            id: [0; 16],
            hash: [0; 16],
            hash_16k: [0; 16],
            length,
            name: String::new(),
            slices: slices.iter().map(|bytes| slice(bytes)).collect(),
        }
    }

    #[test]
    fn shared_slice_evidence_needs_a_distinguishing_slice_or_a_stored_proof() {
        let sources = [
            file(8, &[b"same", b"aaaa"]),
            file(8, &[b"same", b"bbbb"]),
            file(8, &[b"othr", b"cccc"]),
        ];
        let b = &mut budget();
        let observe = |data: &'static [u8], b: &mut Budget| {
            let mut identity = Identity::new(&sources, 4, b).unwrap();
            identity.feed(&body(data), b).unwrap();
            identity
        };
        // `same` matches the first two sources only; `zzzz` matches none.
        assert!(matches!(
            observe(b"samezzzz", b).finish(None, b),
            Err(Error::Ambiguous(_))
        ));
        assert!(matches!(
            observe(b"samezzzz", b).finish(Some(1), b),
            Ok(Some((1, _)))
        ));
        assert!(matches!(
            observe(b"samezzzz", b).finish(Some(2), b),
            Err(Error::Ambiguous(_))
        ));
        // A unique match is returned as is; the caller rejects a stored proof it contradicts.
        assert!(matches!(
            observe(b"zzzzaaaa", b).finish(Some(2), b),
            Ok(Some((0, _)))
        ));
        assert!(matches!(
            observe(b"sameaaaa", b).finish(None, b),
            Ok(Some((0, checked))) if checked == [true, true]
        ));
    }

    #[test]
    fn lengths_without_slice_checksums_collect_no_observations() {
        // The longer file has no IFSC packet; the shorter one reserves two observations.
        let sources = [file(16, &[]), file(8, &[b"aaaa", b"bbbb"])];
        let b = &mut budget();
        let mut identity = Identity::new(&sources, 4, b).unwrap();
        identity
            .feed(&body(b"0123456789abcdef"), b)
            .expect("valid bytes of an unchecked length are not slice evidence");
        assert!(matches!(identity.finish(None, b), Ok(None)));
    }

    #[test]
    fn later_posted_size_disproves_a_prefix_inferred_length() {
        let prefix: Vec<u8> = (0..PREFIX)
            .map(|i| u8::try_from(i % 251).expect("mod 251 fits in u8"))
            .collect();
        let source = |length: u64, hash_16k: [u8; 16]| File {
            id: [0; 16],
            hash: [0; 16],
            hash_16k,
            length,
            name: String::new(),
            slices: Vec::new(),
        };
        // Same prefix as the posting at 32768 bytes; a different prefix at 49152 bytes.
        let sources = [source(32_768, hash_16k(&prefix)), source(49_152, [9; 16])];
        let first = |file_size: u64| Body {
            announced: PREFIX as u64,
            data: prefix.clone().into(),
            offset: 0,
            file_size,
            part: Some(1),
            total: Some(3),
        };

        let b = &mut budget();
        let mut identity = Identity::new(&sources, 4096, b).unwrap();
        identity.feed(&first(0), b).unwrap();
        assert_eq!(identity.proven(), Some(0));
        assert!(identity.disproved_by(49_152));
        assert!(!identity.disproved_by(32_768));
        assert!(!identity.disproved_by(0));

        // A posted size that settled the length is never contradicted by inference.
        let mut identity = Identity::new(&sources, 4096, b).unwrap();
        identity.feed(&first(32_768), b).unwrap();
        assert_eq!(identity.proven(), Some(0));
        assert!(!identity.disproved_by(49_152));
    }

    #[test]
    fn missing_ybegin_size_still_identifies_source_by_prefix_and_checks_slices() {
        let mut data = vec![0u8; 32 * 1024];
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = u8::try_from(i % 251).expect("mod 251 fits in u8");
        }
        let slice_size = 4096usize;
        let slices: Vec<Slice> = data
            .chunks(slice_size)
            .map(|chunk| Slice::checksum(slice_size as u64, chunk).expect("chunk fits slice"))
            .collect();
        let source = File {
            id: [1; 16],
            hash: [2; 16],
            hash_16k: hash_16k(&data[..PREFIX]),
            length: data.len() as u64,
            name: String::new(),
            slices,
        };
        let sources = [source];

        // First article omits `size=`, second reports it; and both articles omit `size=`.
        for (first_size, second_size) in [(0, data.len() as u64), (0, 0)] {
            let b = &mut budget();
            let mut identity = Identity::new(&sources, slice_size, b).unwrap();
            let first = Body {
                announced: 16_384,
                data: data[..16_384].to_vec().into(),
                offset: 0,
                file_size: first_size,
                part: Some(1),
                total: Some(2),
            };
            let second = Body {
                announced: 16_384,
                data: data[16_384..].to_vec().into(),
                offset: 16_384,
                file_size: second_size,
                part: Some(2),
                total: Some(2),
            };
            identity.feed(&first, b).unwrap();
            identity.feed(&second, b).unwrap();
            let (matched, checked) = identity.finish(None, b).unwrap().expect("source matched");
            assert_eq!(matched, 0);
            assert_eq!(checked, vec![true; 8]);
        }

        // Sub-16 KiB articles (8 KiB) with all sizes missing still check all 8 slices.
        let b = &mut budget();
        let mut identity = Identity::new(&sources, slice_size, b).unwrap();
        for (i, chunk) in data.chunks(8192).enumerate() {
            identity
                .feed(
                    &Body {
                        announced: 8192,
                        data: chunk.to_vec().into(),
                        offset: (i * 8192) as u64,
                        file_size: 0,
                        part: Some(u32::try_from(i + 1).unwrap()),
                        total: Some(4),
                    },
                    b,
                )
                .unwrap();
        }
        let (matched, checked) = identity.finish(None, b).unwrap().expect("source matched");
        assert_eq!(matched, 0);
        assert_eq!(checked, vec![true; 8]);

        // Missing article 0 with all surviving articles omitting `size=` identifies via slices.
        let b = &mut budget();
        let mut identity = Identity::new(&sources, slice_size, b).unwrap();
        identity
            .feed(
                &Body {
                    announced: 16_384,
                    data: data[16_384..].to_vec().into(),
                    offset: 16_384,
                    file_size: 0,
                    part: Some(2),
                    total: Some(2),
                },
                b,
            )
            .unwrap();
        let (matched, checked) = identity.finish(None, b).unwrap().expect("slice match");
        assert_eq!(matched, 0);
        assert_eq!(
            checked,
            vec![false, false, false, false, true, true, true, true]
        );

        // Small (< 16 KiB) source with `file_size == 0` is identified at finish().
        let small = vec![0x7au8; 8192];
        let small_sources = [File {
            id: [3; 16],
            hash: [4; 16],
            hash_16k: hash_16k(&small),
            length: small.len() as u64,
            name: String::new(),
            slices: Vec::new(),
        }];
        let b = &mut budget();
        let mut identity = Identity::new(&small_sources, slice_size, b).unwrap();
        identity
            .feed(
                &Body {
                    announced: 0,
                    data: small.into(),
                    offset: 0,
                    file_size: 0,
                    part: None,
                    total: None,
                },
                b,
            )
            .unwrap();
        let (matched, _) = identity.finish(None, b).unwrap().expect("small match");
        assert_eq!(matched, 0);

        // Two sources of different lengths sharing the first 16 KiB do not abort when
        // article 0 omits `size=`; a later article's size or slice settles it.
        let mut a = vec![0x42u8; 40_960];
        let mut b_data = vec![0x42u8; 49_152];
        a[16_384..].fill(0x11);
        b_data[16_384..].fill(0x22);
        let shared_sources = [
            File {
                id: [5; 16],
                hash: [6; 16],
                hash_16k: hash_16k(&a[..PREFIX]),
                length: a.len() as u64,
                name: String::new(),
                slices: a
                    .chunks(slice_size)
                    .map(|c| Slice::checksum(slice_size as u64, c).unwrap())
                    .collect(),
            },
            File {
                id: [7; 16],
                hash: [8; 16],
                hash_16k: hash_16k(&b_data[..PREFIX]),
                length: b_data.len() as u64,
                name: String::new(),
                slices: b_data
                    .chunks(slice_size)
                    .map(|c| Slice::checksum(slice_size as u64, c).unwrap())
                    .collect(),
            },
        ];
        let b = &mut budget();
        let mut identity = Identity::new(&shared_sources, slice_size, b).unwrap();
        identity
            .feed(
                &Body {
                    announced: 16_384,
                    data: b_data[..16_384].to_vec().into(),
                    offset: 0,
                    file_size: 0,
                    part: Some(1),
                    total: Some(3),
                },
                b,
            )
            .unwrap();
        identity
            .feed(
                &Body {
                    announced: 16_384,
                    data: b_data[16_384..32_768].to_vec().into(),
                    offset: 16_384,
                    file_size: b_data.len() as u64,
                    part: Some(2),
                    total: Some(3),
                },
                b,
            )
            .unwrap();
        let (matched, _) = identity.finish(None, b).unwrap().expect("disambiguated");
        assert_eq!(matched, 1);

        // Repeated offset-0 size-less articles stop collecting slice observations
        // gracefully instead of aborting repair with `Error::Limit`.
        let b = &mut budget();
        let mut identity = Identity::new(&shared_sources, slice_size, b).unwrap();
        let filler = vec![0x99u8; slice_size * 4];
        for part in 1..=10u32 {
            identity
                .feed(
                    &Body {
                        announced: 0,
                        data: filler.clone().into(),
                        offset: 0,
                        file_size: 0,
                        part: Some(part),
                        total: Some(10),
                    },
                    b,
                )
                .expect("unknown-length overflow must not return fatal Limit");
        }
        // A posted size after the overflow keeps the overflow nonfatal.
        identity
            .feed(
                &Body {
                    announced: 0,
                    data: filler.into(),
                    offset: 0,
                    file_size: b_data.len() as u64,
                    part: Some(10),
                    total: Some(10),
                },
                b,
            )
            .expect("a size after unknown-length overflow must not return fatal Limit");
        assert!(matches!(identity.finish(None, b), Ok(None)));

        // The same holds when the observations without a size fill the buffer exactly, or
        // only part of it, before the size arrives.
        let repeat = |file_size: u64| Body {
            announced: 0,
            data: vec![0x99u8; slice_size].into(),
            offset: 0,
            file_size,
            part: None,
            total: None,
        };
        for unsized_slices in [12, 11, 1] {
            let b = &mut budget();
            let mut identity = Identity::new(&shared_sources, slice_size, b).unwrap();
            assert_eq!(identity.checks.capacity(), 12);
            for _ in 0..unsized_slices {
                identity.feed(&repeat(0), b).unwrap();
            }
            assert_eq!(identity.checks.len(), unsized_slices);
            for _ in 0..13 {
                identity
                    .feed(&repeat(b_data.len() as u64), b)
                    .expect("observations without a size keep the overflow nonfatal");
            }
            assert_eq!(identity.checks.len(), 12);
            assert!(matches!(identity.finish(None, b), Ok(None)));
        }

        // With the size posted from the start, the limit stays fatal.
        let b = &mut budget();
        let mut identity = Identity::new(&shared_sources, slice_size, b).unwrap();
        for _ in 0..12 {
            identity.feed(&repeat(b_data.len() as u64), b).unwrap();
        }
        assert!(matches!(
            identity.feed(&repeat(b_data.len() as u64), b),
            Err(Error::Limit("slice observations"))
        ));

        // An overflow is also nonfatal when the repeated bytes are a source's unique prefix,
        // which infers the length. `Slots` rejects the overlapping ranges afterwards.
        let b = &mut budget();
        let mut identity = Identity::new(&sources, slice_size, b).unwrap();
        for part in 1..=10u32 {
            identity
                .feed(
                    &Body {
                        announced: 16_384,
                        data: data[..16_384].to_vec().into(),
                        offset: 0,
                        file_size: 0,
                        part: Some(part),
                        total: Some(10),
                    },
                    b,
                )
                .expect("inferred-length overflow must not return fatal Limit");
        }
        assert_eq!(identity.proven(), Some(0));
        assert_eq!(identity.checks.len(), sources[0].slices.len());

        // An unprotected size-less post matching only a shared slice returns `Ok(None)`
        // rather than aborting repair with `Error::Ambiguous`, while a later known
        // `file_size` narrows candidates to the matching source length.
        let b = &mut budget();
        let mut identity = Identity::new(&shared_sources, slice_size, b).unwrap();
        identity
            .feed(
                &Body {
                    announced: 4096,
                    data: a[4096..8192].to_vec().into(),
                    offset: 4096,
                    file_size: 0,
                    part: Some(2),
                    total: Some(10),
                },
                b,
            )
            .unwrap();
        assert!(matches!(identity.finish(None, b), Ok(None)));

        let b = &mut budget();
        let mut identity = Identity::new(&shared_sources, slice_size, b).unwrap();
        identity
            .feed(
                &Body {
                    announced: 4096,
                    data: b_data[4096..8192].to_vec().into(),
                    offset: 4096,
                    file_size: 0,
                    part: Some(2),
                    total: Some(12),
                },
                b,
            )
            .unwrap();
        identity
            .feed(
                &Body {
                    announced: 4096,
                    data: b_data[8192..12_288].to_vec().into(),
                    offset: 8192,
                    file_size: b_data.len() as u64,
                    part: Some(3),
                    total: Some(12),
                },
                b,
            )
            .unwrap();
        let (matched, _) = identity
            .finish(None, b)
            .unwrap()
            .expect("length filters out shorter source");
        assert_eq!(matched, 1);

        // Bytes observed past `prefix.len()` prevent a false `< 16 KiB` small-source match.
        let combined_sources = [
            File {
                id: [9; 16],
                hash: [10; 16],
                hash_16k: hash_16k(&a[..8192]),
                length: 8192,
                name: String::new(),
                slices: Vec::new(),
            },
            shared_sources[0].clone(),
        ];
        let b = &mut budget();
        let mut identity = Identity::new(&combined_sources, slice_size, b).unwrap();
        identity
            .feed(
                &Body {
                    announced: 8192,
                    data: a[..8192].to_vec().into(),
                    offset: 0,
                    file_size: 0,
                    part: Some(1),
                    total: Some(5),
                },
                b,
            )
            .unwrap();
        identity
            .feed(
                &Body {
                    announced: 8192,
                    data: a[16_384..24_576].to_vec().into(),
                    offset: 16_384,
                    file_size: 0,
                    part: Some(3),
                    total: Some(5),
                },
                b,
            )
            .unwrap();
        let (matched, _) = identity
            .finish(None, b)
            .unwrap()
            .expect("larger source matched via slice");
        assert_eq!(matched, 1);
    }

    #[test]
    fn a_short_last_slice_without_a_posted_size_identifies_its_source() {
        let data: Vec<u8> = (0..40_000u32)
            .map(|i| u8::try_from(i % 251).expect("mod 251 fits in u8"))
            .collect();
        let source = |length: usize| File {
            id: [0; 16],
            hash: [0; 16],
            hash_16k: hash_16k(&data[..PREFIX]),
            length: length as u64,
            name: String::new(),
            slices: data[..length]
                .chunks(4096)
                .map(|chunk| Slice::checksum(4096, chunk).expect("chunk fits slice"))
                .collect(),
        };
        let body = |range: std::ops::Range<usize>, part, total| Body {
            announced: 0,
            data: data[range.clone()].to_vec().into(),
            offset: range.start as u64,
            file_size: 0,
            part: Some(part),
            total: Some(total),
        };
        let finish = |sources: &[File], bodies: &[Body]| {
            let b = &mut budget();
            let mut identity = Identity::new(sources, 4096, b).unwrap();
            for body in bodies {
                identity.feed(body, b).unwrap();
            }
            identity.finish(None, b).unwrap()
        };
        let tail = Some((0, vec![false, false, false, false, true]));

        // Part 1 is missing and part 2 holds only the source's short last slice.
        let one = [source(20_000)];
        assert_eq!(finish(&one, &[body(16_384..20_000, 2, 2)]), tail);
        // The slice can also span the last two articles.
        let spanning = [body(16_384..18_000, 2, 3), body(18_000..20_000, 3, 3)];
        assert_eq!(finish(&one, &spanning), tail);
        // Other bytes, or another end, are not that slice.
        assert_eq!(finish(&one, &[body(16_384..19_999, 2, 2)]), None);
        let mut wrong = body(16_384..20_000, 2, 2);
        wrong.data = vec![0; 3616].into();
        assert_eq!(finish(&one, &[wrong]), None);

        // A longer source opens with the same bytes. Only the last article ends the file.
        let nested = [source(20_000), source(40_000)];
        assert_eq!(finish(&nested, &[body(16_384..20_000, 2, 2)]), tail);
        assert_eq!(finish(&nested, &[body(16_384..20_000, 2, 3)]), None);
        // A later byte disproves the shorter source even when a wrong `total=` hid it.
        let (matched, checked) = finish(
            &nested,
            &[body(16_384..20_000, 2, 2), body(20_000..40_000, 3, 3)],
        )
        .expect("the longer source matches");
        assert_eq!(matched, 1);
        assert_eq!(checked, [vec![false; 4], vec![true; 6]].concat());
    }
}
