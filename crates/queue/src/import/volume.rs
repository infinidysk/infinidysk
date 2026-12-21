//! Reads from a posted file's bytes during planning, and the parts of it that back an
//! archive member.

use std::ops::Range;

use infinidysk_core::crypt::{BLOCK, Cipher, Crypt};
use infinidysk_core::{
    ByteRange, FileMeta, FilePart, Par2Proof, Segment, Segments, Slice, SlicedFile,
};
use infinidysk_nntp::{Articles, Expect};

use super::articles::fetch;
use super::{Chain, Error, Held, Job, Volume, failed, misplaced, missing};

impl Volume {
    pub(super) fn new(name: String, parts: Vec<FilePart>) -> Self {
        let starts = parts
            .iter()
            .scan(0, |start, p| {
                let at = *start;
                *start += p.data.end - p.data.start;
                Some(at)
            })
            .collect();
        Self {
            name,
            can_crop: true,
            parts,
            starts,
            crypt: None,
            slices: Vec::new(),
        }
    }

    /// The file `meta` describes, read as `name`.
    pub(super) fn of(name: String, meta: &FileMeta) -> Self {
        let (parts, crypt) = match meta {
            FileMeta::Nzb(f) => (
                vec![FilePart {
                    segments: f.segments.clone(),
                    offset: 0,
                    data: ByteRange {
                        start: 0,
                        end: f.segments.size(),
                    },
                    split_after: false,
                    proof: f.proof.clone(),
                }],
                None,
            ),
            FileMeta::Multipart(m) => (m.parts.clone(), m.crypt.clone()),
            FileMeta::Sliced(f) => return Self::sliced(name, f),
        };
        Self {
            crypt,
            ..Self::new(name, parts)
        }
    }

    /// The sliced file `f`, read as `name`.
    fn sliced(name: String, f: &SlicedFile) -> Self {
        let (mut slices, mut start, mut at) = (Vec::new(), 0, 0);
        for s in &f.slices {
            slices.push(Chain {
                start,
                at,
                crypt: s.crypt.clone(),
                skip: u64::from(s.skip),
            });
            start += s.size();
            at += s.posted();
        }
        let parts = f.slices.iter().flat_map(|s| s.parts.clone()).collect();
        Self {
            slices,
            ..Self::new(name, parts)
        }
    }

    /// Posted bytes, ciphertext when encrypted.
    pub(super) fn size(&self) -> u64 {
        self.parts.iter().map(|p| p.data.end - p.data.start).sum()
    }

    /// Bytes [`Self::read`] returns.
    pub(super) fn plain_size(&self) -> u64 {
        if let Some(last) = self.slices.last() {
            return last.start + last.crypt.size - last.skip;
        }
        self.crypt.as_ref().map_or_else(|| self.size(), |c| c.size)
    }

    /// For each part overlapping volume bytes `range`: the part and the overlap in the
    /// coordinates of its segments.
    fn overlaps(&self, range: Range<u64>) -> impl Iterator<Item = (&FilePart, Range<u64>)> {
        self.parts
            .iter()
            .zip(&self.starts)
            .filter_map(move |(p, &start)| {
                let end = start + (p.data.end - p.data.start);
                let (lo, hi) = (range.start.max(start), range.end.min(end));
                (lo < hi).then(|| (p, p.data.start + lo - start..p.data.start + hi - start))
            })
    }

    /// Bytes `offset..offset + len`, cut at the end of the file; decrypted when encrypted.
    pub(super) async fn read(&self, job: &Job, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        if !self.slices.is_empty() {
            let end = offset.saturating_add(len).min(self.plain_size());
            let mut out = Vec::new();
            for (i, s) in self.slices.iter().enumerate() {
                let next = self
                    .slices
                    .get(i + 1)
                    .map_or_else(|| self.plain_size(), |n| n.start);
                let (lo, hi) = (offset.max(s.start), end.min(next));
                if lo < hi {
                    let from = lo - s.start + s.skip;
                    out.extend(self.read_chain(job, s.at, &s.crypt, from, hi - lo).await?);
                }
            }
            return Ok(out);
        }
        let Some(crypt) = &self.crypt else {
            return self.read_raw(job, offset, len).await;
        };
        self.read_chain(job, 0, crypt, offset, len).await
    }

    /// Plaintext `offset..offset + len` of the CBC chain whose ciphertext starts at
    /// posted offset `at`, cut at the chain's end.
    async fn read_chain(
        &self,
        job: &Job,
        at: u64,
        crypt: &Crypt,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, Error> {
        let end = offset.saturating_add(len).min(crypt.size);
        if offset >= end {
            return Ok(Vec::new());
        }
        // CBC: the block before the first one wanted is its IV.
        let block = offset - offset % BLOCK as u64;
        let from = block.saturating_sub(BLOCK as u64);
        let to = end.next_multiple_of(BLOCK as u64);
        let mut data = self.read_raw(job, at + from, to - from).await?;
        if (data.len() as u64) < to - from {
            return Err(Error::Missing(format!(
                "{}: archive volumes end before the encrypted file",
                self.name
            )));
        }
        let mut iv = crypt.iv;
        if block > 0 {
            iv.copy_from_slice(&data[..BLOCK]);
            data.drain(..BLOCK);
        }
        Cipher::new(&crypt.key).decrypt(&mut iv, &mut data);
        let within = usize::try_from(offset - block).expect("less than a block");
        let n = usize::try_from(end - offset).expect("read into memory");
        data.truncate(within + n);
        data.drain(..within);
        Ok(data)
    }

    /// Posted bytes `offset..offset + len`, cut at the end of the volume.
    async fn read_raw(&self, job: &Job, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        let end = offset.saturating_add(len).min(self.size());
        let mut out = Vec::new();
        for (part, range) in self.overlaps(offset..end) {
            let mut at = part.offset;
            for (i, segment) in part.segments.items.iter().enumerate() {
                let next = at
                    .checked_add(u64::from(segment.size))
                    .ok_or_else(|| failed("segment range overflow"))?;
                if next > range.start && at < range.end {
                    let from = range.start.max(at) - at;
                    let to = range.end.min(next) - at;
                    let mut expect = Expect::exact(at, segment.size);
                    if part.segments.sizes_trusted {
                        expect = expect.numbered(
                            i,
                            part.segments.items.len(),
                            part.offset,
                            part.segments.size(),
                            part.proof.as_ref(),
                        );
                    }
                    out.extend(
                        self.segment(job, segment, expect, part.proof.as_ref(), from..to)
                            .await?,
                    );
                }
                if next >= range.end {
                    break;
                }
                at = next;
            }
        }
        Ok(out)
    }

    /// Bytes `range` of one segment's body posted at `at`, fetched once per job.
    async fn segment(
        &self,
        job: &Job,
        segment: &Segment,
        required: Expect,
        proof: Option<&Par2Proof>,
        range: Range<u64>,
    ) -> Result<Vec<u8>, Error> {
        let slice = |data: &[u8]| {
            let r = usize::try_from(range.start).expect("within a segment in memory")
                ..usize::try_from(range.end).expect("within a segment in memory");
            data[r].to_vec()
        };
        // A body posted elsewhere is never the bytes this place needs, trusted sizes or
        // not: an id listed twice can name another part on another provider in each place.
        let at = required.offset;
        let expect = Some(required);
        if !segment.id.is_empty()
            && let Some((part, len)) = job.held(&segment.id, required, range.clone())
            && len == u64::from(segment.size)
        {
            return Ok(part);
        }
        let cached = !segment.id.is_empty()
            && job
                .bodies()
                .entries
                .get_mut(&segment.id)
                .is_some_and(|held| {
                    held.offset == at
                        && held.len == u64::from(segment.size)
                        && held.data().is_some()
                        && held.fits(required)
                });
        let (data, inferred) = if job.inspected() && !cached && !segment.id.is_empty() {
            let body = fetch(job, &segment.id, expect)
                .await?
                .ok_or_else(|| missing(&self.name))?;
            (body.data, body.inferred)
        } else {
            if segment.id.is_empty() {
                job.read(segment, expect, proof).await.map(|d| (d, None))
            } else {
                job.load(&segment.id, expect).await
            }
            .map_err(|error| match error {
                infinidysk_nntp::Error::NotFound => {
                    job.missed(&segment.id);
                    missing(&self.name)
                }
                infinidysk_nntp::Error::CrcMismatch { .. }
                | infinidysk_nntp::Error::Yenc(_)
                | infinidysk_nntp::Error::TooLarge
                | infinidysk_nntp::Error::InvalidArgument(_) => missing(&self.name),
                // Every copy is posted at another place: the layout or the NZB is
                // wrong, not the providers.
                infinidysk_nntp::Error::Placement(placement) => {
                    tracing::debug!(
                        target: "infinidysk_queue::import",
                        file = %self.name,
                        expected_offset = at,
                        offset = placement.offset,
                        len = placement.len,
                        "no copy of a segment is posted where the layout puts it"
                    );
                    misplaced(&self.name)
                }
                infinidysk_nntp::Error::Unresolved | infinidysk_nntp::Error::NoRange(_) => {
                    Error::Unresolved
                }
                error => Error::Retry(error),
            })?
        };
        if data.len() as u64 != u64::from(segment.size) {
            return Err(failed(format!(
                "{}: segment sizes disagree with the yEnc headers",
                self.name
            )));
        }
        let out = slice(&data);
        if !segment.id.is_empty() {
            // A read between the kept ends of a cut article keeps it cut. A body held for
            // the other place of an id listed twice stays: later steps read that one.
            let held = job
                .bodies()
                .entries
                .get(&segment.id)
                .map(|held| (held.offset, held.dropped()));
            match held {
                Some((offset, _)) if offset != at => {}
                held => {
                    let cut = held.map_or(0..0, |(_, cut)| cut);
                    job.hold(
                        segment.id.clone(),
                        Held {
                            inferred,
                            ..Held::cut(at, data, cut.start, cut.end)
                        },
                    );
                }
            }
        }
        Ok(out)
    }

    /// Plaintext `range` of this encrypted volume as a slice: its ciphertext from the
    /// block holding `range.start`, seeded by the block before it. `None` when empty.
    pub(super) async fn slice(&self, job: &Job, range: Range<u64>) -> Result<Option<Slice>, Error> {
        let Some(crypt) = &self.crypt else {
            return Err(failed(format!(
                "{}: the volume is not encrypted",
                self.name
            )));
        };
        if range.start >= range.end {
            return Ok(None);
        }
        if range.end > crypt.size {
            return Err(Error::Missing(format!(
                "{}: archive headers point past the end of the volume",
                self.name
            )));
        }
        let block = BLOCK as u64;
        let start = range.start - range.start % block;
        let iv = if start == 0 {
            crypt.iv
        } else {
            let seed = self.read_raw(job, start - block, block).await?;
            seed.try_into().map_err(|_| {
                Error::Missing(format!(
                    "{}: archive volumes end before the encrypted file",
                    self.name
                ))
            })?
        };
        let parts = self.part(start..range.end.next_multiple_of(block), false)?;
        Ok(Some(Slice {
            parts,
            crypt: Crypt {
                key: crypt.key.clone(),
                iv,
                size: range.end - start,
            },
            skip: u8::try_from(range.start - start).expect("less than one block"),
        }))
    }

    /// The parts covering volume bytes `range`, each cut to the segments it needs.
    pub(super) fn part(
        &self,
        range: Range<u64>,
        split_after: bool,
    ) -> Result<Vec<FilePart>, Error> {
        if range.end > self.size() {
            return Err(Error::Missing(format!(
                "{}: archive headers point past the end of the volume",
                self.name
            )));
        }
        let pieces: Vec<_> = self.overlaps(range).collect();
        let count = pieces.len();
        pieces
            .into_iter()
            .enumerate()
            .map(|(i, (part, range))| {
                let mut at = part.offset;
                let (mut first, mut offset, mut last) = (None, 0, 0);
                for (s, segment) in part.segments.items.iter().enumerate() {
                    let next = at + u64::from(segment.size);
                    if first.is_none() && next > range.start {
                        (first, offset) = (Some(s), at);
                    }
                    last = s;
                    if next >= range.end {
                        break;
                    }
                    at = next;
                }
                // ponytail: arbitrary crops of uneven numbered posts need original
                // part coordinates in a future metadata version.
                if !self.can_crop && (first != Some(0) || last + 1 != part.segments.items.len()) {
                    return Err(Error::Unresolved);
                }
                Ok(FilePart {
                    segments: Segments {
                        items: part.segments.items[first.unwrap_or(last)..=last].to_vec(),
                        sizes_trusted: part.segments.sizes_trusted,
                        missing: Vec::new(),
                        corrupt: Vec::new(),
                    },
                    offset,
                    data: ByteRange {
                        start: range.start,
                        end: range.end,
                    },
                    split_after: split_after || i + 1 < count,
                    proof: part.proof.clone(),
                })
            })
            .collect()
    }
}
