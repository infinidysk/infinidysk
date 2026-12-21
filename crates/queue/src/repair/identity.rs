use infinidysk_nntp::Body;
use infinidysk_par2::{File, Slice, hash_16k};

use super::{Budget, Error, PREFIX};

pub(super) struct Identity<'a> {
    sources: &'a [File],
    size: usize,
    length: Option<u64>,
    prefix: Vec<u8>,
    prefix_done: bool,
    proven: Option<usize>,
    matched: Vec<bool>,
    slice: Vec<u8>,
    next: u64,
    start: u64,
    checks: Vec<(usize, Slice)>,
}

impl<'a> Identity<'a> {
    pub fn proven(&self) -> Option<usize> {
        self.proven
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
            prefix: Vec::new(),
            prefix_done: false,
            proven: None,
            matched: vec![false; sources.len()],
            slice: Vec::new(),
            next: 0,
            start: 0,
            checks,
        })
    }

    pub fn feed(&mut self, body: &Body, budget: &mut Budget) -> Result<(), Error> {
        if self.proven.is_some() {
            return self.slices(body, budget);
        }
        let length = *self.length.get_or_insert(body.file_size);
        let prefix_len =
            usize::try_from(length.min(PREFIX as u64)).expect("prefix bounded by 16384");
        if !self.prefix_done && body.offset == self.prefix.len() as u64 {
            let n = (prefix_len - self.prefix.len()).min(body.data.len());
            self.prefix
                .try_reserve_exact(n)
                .map_err(|_| Error::Allocation)?;
            self.prefix.extend_from_slice(&body.data[..n]);
            if self.prefix.len() == prefix_len {
                self.prefix_done = true;
                let hash = hash_16k(&self.prefix);
                for (i, source) in self.sources.iter().enumerate() {
                    budget.comparison()?;
                    if source.length == length && source.hash_16k == hash {
                        if self.proven.is_some() {
                            return Err(Error::Ambiguous(
                                "multiple sources share the observed prefix",
                            ));
                        }
                        self.proven = Some(i);
                    }
                }
            }
        }
        self.slices(body, budget)
    }

    fn slices(&mut self, body: &Body, budget: &mut Budget) -> Result<(), Error> {
        let length = body.file_size;
        // Only a source of this length with slice checksums can use the observations.
        let checksummed = match self.proven {
            Some(source) => !self.sources[source].slices.is_empty(),
            None => self
                .sources
                .iter()
                .any(|source| source.length == length && !source.slices.is_empty()),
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
            let want = usize::try_from((length - self.start).min(size))
                .expect("slice bounded by usize size");
            let n = (want - self.slice.len()).min(bytes.len());
            self.slice.extend_from_slice(&bytes[..n]);
            offset += n as u64;
            bytes = &bytes[n..];
            self.next = offset;
            if self.slice.len() == want {
                let checksum = Slice::checksum(size, &self.slice).expect("buffer fits slice size");
                let index =
                    usize::try_from(self.start / size).map_err(|_| Error::Limit("slice index"))?;
                if self.checks.len() == self.checks.capacity() {
                    return Err(Error::Limit("slice observations"));
                }
                self.checks.push((index, checksum));
                for (i, source) in self
                    .sources
                    .iter()
                    .enumerate()
                    .filter(|_| self.proven.is_none())
                {
                    budget.comparison()?;
                    if source.length == length && source.slices.get(index) == Some(&checksum) {
                        self.matched[i] = true;
                    }
                }
                self.slice.clear();
            }
        }
        Ok(())
    }

    /// `stored`: the source an exact stored proof names; it settles a tie it is part of.
    /// A slice only one candidate matches disproves the others.
    pub fn finish(
        self,
        stored: Option<usize>,
        budget: &mut Budget,
    ) -> Result<Option<(usize, Vec<bool>)>, Error> {
        let candidates: Vec<usize> = (0..self.matched.len())
            .filter(|&i| self.matched[i])
            .collect();
        let mut first = self.proven.or_else(|| candidates.first().copied());
        if self.proven.is_none() && candidates.len() > 1 {
            let mut distinct = None;
            let mut contested = false;
            for &(index, checksum) in &self.checks {
                let mut only = None;
                let mut count = 0;
                for &i in &candidates {
                    budget.comparison()?;
                    if self.sources[i].slices.get(index) == Some(&checksum) {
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
            provider: None,
            inferred: None,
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
}
