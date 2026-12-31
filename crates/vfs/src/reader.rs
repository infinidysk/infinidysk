//! Seekable readers over a file's bytes: in memory, one segment run, or parts of several.

use std::io::{self, Cursor, SeekFrom};
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use infinidysk_core::crypt::{BLOCK, Chain, Chains};
use infinidysk_core::trace::Trace;
use infinidysk_core::wait::Watch;
use infinidysk_core::{BlobId, FileMeta, Par2Proof, Segments, repair::Omitted};
use infinidysk_debrid::RangeReader;
use infinidysk_nntp::{Client, Expect};
use infinidysk_stream::{
    Access, Budget, Cache, Filler, Gaps, Layout, Report, Segment, SegmentReader,
};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};

use crate::Error;

/// Per-file read-ahead in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadAhead {
    /// Keep the configured window, including for analysis and small machines.
    Fixed(u64),
    /// Allow sustained direct reads of large articles to use more of the shared budget.
    Adaptive(u64),
}

impl From<u64> for ReadAhead {
    fn from(bytes: u64) -> Self {
        Self::Fixed(bytes)
    }
}

/// [`AsyncRead`] + [`AsyncSeek`] over one file of the tree.
pub enum Reader {
    Memory(Cursor<Vec<u8>>),
    Segments(SegmentReader),
    Parts(PartsReader),
    Crypt(Box<CryptReader>),
    Live(Box<crate::live::LiveReader>),
    /// A file a debrid account serves, checked and read ahead by its own reader.
    Hosted(Box<RangeReader>),
}

impl Reader {
    #[allow(clippy::too_many_arguments)] // Source identity accompanies the existing reader options.
    pub(crate) fn new(
        meta: &FileMeta,
        source: Option<(BlobId, i64)>,
        client: &Arc<Client>,
        budget: &Budget,
        cache: Option<&Arc<Cache>>,
        read_ahead: impl Into<ReadAhead>,
        trace: Option<&Arc<Trace>>,
        report: Option<&Report>,
    ) -> Result<Self, Error> {
        let read_ahead = read_ahead.into();
        let experiment = infinidysk_core::experiment("win-floor");
        let reader = |segments: Vec<Segment>, omitted: Vec<(usize, Omitted)>| {
            let size = segments.first().map_or(1, |s| s.size.max(1));
            let (prefetch, sequential) = read_ahead.windows(
                size,
                matches!(meta, FileMeta::Nzb(_)),
                client.max_connections(),
                budget.capacity(),
                experiment,
            );
            let layout = Layout::new(segments)
                .with_omitted(omitted)
                .map_err(|_| Error::Corrupt("omitted segment identity differs from layout"))?;
            let mut reader = SegmentReader::new(Arc::clone(client), Arc::new(layout), prefetch)
                .with_sequential_prefetch(sequential)
                .with_budget(budget.clone());
            if let Some(cache) = cache {
                reader = reader.with_cache(Arc::clone(cache));
            }
            if let Some(report) = report {
                reader = reader.with_report(Arc::clone(report));
            }
            Ok::<_, Error>(match trace {
                Some(trace) => reader.with_trace(Arc::clone(trace)),
                None => reader,
            })
        };
        let (mut segments, mut omitted) = (Vec::new(), Vec::new());
        Ok(match meta {
            FileMeta::Nzb(file) => {
                append_layout(
                    &mut segments,
                    &mut omitted,
                    &file.segments,
                    0,
                    0..file.segments.size(),
                    file.proof.as_ref(),
                    source,
                )?;
                Self::Segments(reader(segments, omitted)?)
            }
            FileMeta::Multipart(file) => {
                let parts = parts_reader(file.parts.iter(), &mut segments, &mut omitted, source)?;
                let parts = parts.over(reader(segments, omitted)?);
                match &file.crypt {
                    None => Self::Parts(parts),
                    Some(crypt) => {
                        let chains = Chains::single(crypt, parts.len)
                            .map_err(|e| Error::Corrupt(e.reason()))?;
                        Self::Crypt(Box::new(CryptReader::new(parts, chains)?))
                    }
                }
            }
            FileMeta::Sliced(file) => {
                let parts = parts_reader(
                    file.slices.iter().flat_map(|s| &s.parts),
                    &mut segments,
                    &mut omitted,
                    source,
                )?;
                let parts = parts.over(reader(segments, omitted)?);
                let chains =
                    Chains::from_slices(&file.slices).map_err(|e| Error::Corrupt(e.reason()))?;
                Self::Crypt(Box::new(CryptReader::new(parts, chains)?))
            }
        })
    }
}

/// Lays out the segments of `parts` and maps file offsets onto them.
fn parts_reader<'a>(
    parts: impl Iterator<Item = &'a infinidysk_core::FilePart>,
    segments: &mut Vec<Segment>,
    omitted: &mut Vec<(usize, Omitted)>,
    source: Option<(BlobId, i64)>,
) -> Result<Spans, Error> {
    let (mut starts, mut ats) = (Vec::new(), Vec::new());
    let (mut len, mut at) = (0, 0);
    for part in parts {
        let span = part.segments.size();
        if part.data.start < part.offset
            || part
                .offset
                .checked_add(span)
                .is_none_or(|end| part.data.end > end)
        {
            return Err(Error::Corrupt("part data lies outside its segments"));
        }
        if !part.data.is_empty() {
            starts.push(len);
            ats.push(at + (part.data.start - part.offset));
            len += part.data.len();
        }
        at += span;
        append_layout(
            segments,
            omitted,
            &part.segments,
            part.offset,
            part.data.start..part.data.end,
            part.proof.as_ref(),
            source,
        )?;
    }
    Ok(Spans { starts, ats, len })
}

/// File-to-layout offsets of a [`PartsReader`], before its segment reader exists.
struct Spans {
    starts: Vec<u64>,
    ats: Vec<u64>,
    len: u64,
}

impl Spans {
    fn over(self, inner: SegmentReader) -> PartsReader {
        PartsReader {
            inner,
            starts: self.starts,
            ats: self.ats,
            len: self.len,
            pos: 0,
            inner_pos: 0,
        }
    }
}

impl ReadAhead {
    /// Ordinary and sustained windows, in segments. Completed articles behind a slow
    /// head still occupy positions. Allow one extra position per connection for them.
    fn windows(
        self,
        size: u64,
        direct: bool,
        connections: usize,
        budget: usize,
        experiment: bool,
    ) -> (usize, usize) {
        let (Self::Fixed(bytes) | Self::Adaptive(bytes)) = self;
        let base = usize::try_from(bytes / size).unwrap_or(usize::MAX).max(2);
        if bytes == 0 || size < 2_097_152 {
            return (base, base);
        }
        let target = connections.saturating_mul(2);
        if experiment {
            // The opt-in win-floor experiment also widens bounded and archive reads.
            return (base.max(target), base.max(target));
        }
        if !direct || matches!(self, Self::Fixed(_)) {
            return (base, base);
        }
        // Bound the extra work even for very large pools. The shared budget still
        // governs actual leases across all readers.
        let limit = bytes.saturating_mul(3).min(budget as u64);
        let cap = usize::try_from(limit / size).unwrap_or(usize::MAX);
        (base, base.max(target.min(cap)))
    }
}

/// Stream segments; `offset` is where the first starts in its posted file and `data` is
/// the posted bytes read from them, so each segment knows where its article is posted.
fn append_layout(
    layout: &mut Vec<Segment>,
    omitted: &mut Vec<(usize, Omitted)>,
    segments: &Segments,
    mut at: u64,
    data: Range<u64>,
    proof: Option<&Par2Proof>,
    source: Option<(BlobId, i64)>,
) -> Result<(), Error> {
    let expects = Expect::for_run(segments, at, data);
    for (s, expect) in segments.items.iter().zip(expects) {
        let end = at
            .checked_add(u64::from(s.size))
            .ok_or(Error::Corrupt("segment range overflow"))?;
        let begin = segments.sizes_trusted.then_some(at);
        if let Some(key) = Omitted::for_segment(source, s, begin, proof)
            .map_err(|_| Error::Corrupt("invalid omitted article layout"))?
        {
            omitted.push((layout.len(), key));
        }
        layout.push(Segment {
            message_id: s.id.clone(),
            size: u64::from(s.size),
            expect,
            trusted: segments.sizes_trusted,
        });
        at = end;
    }
    Ok(())
}

impl Reader {
    /// Fills unavailable segments of the file `name` with its container's filler.
    #[must_use]
    pub(crate) fn with_filler(self, meta: &FileMeta, name: &str) -> Self {
        match (self, meta) {
            // Untrusted sizes may put layout offsets off the file's packet grid.
            (Self::Segments(r), FileMeta::Nzb(file)) if file.segments.sizes_trusted => {
                Self::Segments(r.with_filler(Filler::for_name(name)))
            }
            // ponytail: archive members get zeros, since their layout offsets are volume
            // offsets; map gaps to member offsets to fill a stored `.ts` too.
            (reader, _) => reader,
        }
    }

    pub(crate) fn with_access(self, access: Access) -> Self {
        match self {
            Self::Memory(_) | Self::Live(_) | Self::Hosted(_) => self,
            Self::Segments(r) => Self::Segments(r.with_access(access)),
            Self::Parts(mut r) => {
                r.inner = r.inner.with_access(access);
                Self::Parts(r)
            }
            Self::Crypt(mut r) => {
                r.inner.inner = r.inner.inner.with_access(access);
                Self::Crypt(r)
            }
        }
    }

    /// Shares `gaps` with the file's other readers; analysis readers stay without.
    #[must_use]
    pub(crate) fn with_gaps(self, gaps: Arc<Gaps>) -> Self {
        match self {
            Self::Memory(_) | Self::Live(_) | Self::Hosted(_) => self,
            Self::Segments(r) => Self::Segments(r.with_gaps(gaps)),
            Self::Parts(mut r) => {
                r.inner = r.inner.with_gaps(gaps);
                Self::Parts(r)
            }
            Self::Crypt(mut r) => {
                r.inner.inner = r.inner.inner.with_gaps(gaps);
                Self::Crypt(r)
            }
        }
    }

    /// Names the library item read in warnings.
    #[must_use]
    pub(crate) fn with_item(self, item: impl std::fmt::Display + Copy) -> Self {
        match self {
            Self::Memory(_) | Self::Live(_) | Self::Hosted(_) => self,
            Self::Segments(r) => Self::Segments(r.with_item(item)),
            Self::Parts(mut r) => {
                r.inner = r.inner.with_item(item);
                Self::Parts(r)
            }
            Self::Crypt(mut r) => {
                r.inner.inner = r.inner.inner.with_item(item);
                Self::Crypt(r)
            }
        }
    }

    /// Keeps `watch` up to date with what the reader is blocked on.
    #[must_use]
    pub(crate) fn with_watch(self, watch: Arc<Watch>) -> Self {
        match self {
            Self::Memory(_) | Self::Live(_) | Self::Hosted(_) => self,
            Self::Segments(r) => Self::Segments(r.with_watch(watch)),
            Self::Parts(mut r) => {
                r.inner = r.inner.with_watch(watch);
                Self::Parts(r)
            }
            Self::Crypt(mut r) => {
                r.inner.inner = r.inner.inner.with_watch(watch);
                Self::Crypt(r)
            }
        }
    }

    /// Fails reads instead of serving bytes that are not exactly as posted.
    #[must_use]
    pub(crate) fn into_strict(self) -> Self {
        match self {
            Self::Memory(_) | Self::Live(_) | Self::Hosted(_) => self,
            Self::Segments(r) => Self::Segments(r.with_strict()),
            Self::Parts(mut r) => {
                r.inner = r.inner.with_strict();
                Self::Parts(r)
            }
            Self::Crypt(mut r) => {
                r.inner.inner = r.inner.inner.with_strict();
                Self::Crypt(r)
            }
        }
    }

    /// Waits for each article to finish decoding and validate any posted CRC before serving
    /// any bytes.
    #[must_use]
    pub(crate) fn with_whole_articles(self) -> Self {
        match self {
            Self::Memory(_) | Self::Live(_) | Self::Hosted(_) => self,
            Self::Segments(r) => Self::Segments(r.with_whole_articles()),
            Self::Parts(mut r) => {
                r.inner = r.inner.with_whole_articles();
                Self::Parts(r)
            }
            Self::Crypt(mut r) => {
                r.inner.inner = r.inner.inner.with_whole_articles();
                Self::Crypt(r)
            }
        }
    }

    /// The caller reads no further than `end`, so read-ahead stops there.
    pub fn set_end(&mut self, end: u64) {
        match self {
            Self::Memory(_) => {}
            Self::Live(r) => r.set_end(end),
            Self::Hosted(r) => r.set_end(end),
            Self::Segments(r) => r.set_end(end),
            Self::Parts(r) => r.set_end(end),
            Self::Crypt(r) => r.set_end(end),
        }
    }

    /// Reads up to `max` bytes as a [`Bytes`] chunk (zero-copy for segment and archive
    /// reads). Returns `Ok(None)` at EOF.
    pub fn poll_chunk(
        &mut self,
        cx: &mut Context<'_>,
        max: usize,
    ) -> Poll<io::Result<Option<Bytes>>> {
        match self {
            Self::Memory(cursor) => {
                let pos = usize::try_from(cursor.position()).unwrap_or(usize::MAX);
                let data = cursor.get_ref();
                if pos >= data.len() || max == 0 {
                    return Poll::Ready(Ok(None));
                }
                let n = max.min(data.len() - pos);
                let bytes = Bytes::copy_from_slice(&data[pos..pos + n]);
                cursor.set_position((pos + n) as u64);
                Poll::Ready(Ok(Some(bytes)))
            }
            Self::Segments(r) => r.poll_chunk(cx, max),
            Self::Parts(r) => r.poll_chunk(cx, max),
            Self::Crypt(r) => r.poll_chunk(cx, max),
            Self::Live(r) => r.poll_chunk(cx, max),
            Self::Hosted(r) => r.poll_chunk(cx, max),
        }
    }

    /// Async wrapper around [`poll_chunk`](Self::poll_chunk).
    pub async fn read_chunk(&mut self, max: usize) -> io::Result<Option<Bytes>> {
        std::future::poll_fn(|cx| self.poll_chunk(cx, max)).await
    }
}

impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Memory(r) => Pin::new(r).poll_read(cx, buf),
            Self::Segments(r) => Pin::new(r).poll_read(cx, buf),
            Self::Parts(r) => Pin::new(r).poll_read(cx, buf),
            Self::Crypt(r) => Pin::new(r).poll_read(cx, buf),
            Self::Live(r) => Pin::new(r).poll_read(cx, buf),
            Self::Hosted(r) => Pin::new(r).poll_read(cx, buf),
        }
    }
}

impl AsyncSeek for Reader {
    fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        match self.get_mut() {
            Self::Memory(r) => Pin::new(r).start_seek(position),
            Self::Segments(r) => Pin::new(r).start_seek(position),
            Self::Parts(r) => Pin::new(r).start_seek(position),
            Self::Crypt(r) => Pin::new(r).start_seek(position),
            Self::Live(r) => Pin::new(r).start_seek(position),
            Self::Hosted(r) => Pin::new(r).start_seek(position),
        }
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        match self.get_mut() {
            Self::Memory(r) => Pin::new(r).poll_complete(cx),
            Self::Segments(r) => Pin::new(r).poll_complete(cx),
            Self::Parts(r) => Pin::new(r).poll_complete(cx),
            Self::Crypt(r) => Pin::new(r).poll_complete(cx),
            Self::Live(r) => Pin::new(r).poll_complete(cx),
            Self::Hosted(r) => Pin::new(r).poll_complete(cx),
        }
    }
}

/// Byte ranges of one segment run read as a single file. All parts share one
/// [`SegmentReader`], so prefetch runs on across part boundaries.
pub struct PartsReader {
    inner: SegmentReader,
    /// File offset where each span starts.
    starts: Vec<u64>,
    /// Offset of each span in `inner`.
    ats: Vec<u64>,
    len: u64,
    pos: u64,
    inner_pos: u64,
}

impl AsyncRead for PartsReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().read_into(cx, buf)
    }
}

impl PartsReader {
    fn set_end(&mut self, end: u64) {
        self.set_end_bounded(end, end < self.len);
    }

    fn set_end_bounded(&mut self, end: u64, bounded: bool) {
        let end = end.min(self.len);
        let inner_end = match end.checked_sub(1) {
            Some(last) => {
                let span = self.starts.partition_point(|&s| s <= last) - 1;
                self.ats[span] + (last - self.starts[span]) + 1
            }
            None => 0,
        };
        self.inner.set_end_bounded(inner_end, bounded);
    }

    fn read_into(&mut self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.pos >= self.len || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let span = self.starts.partition_point(|&s| s <= self.pos) - 1;
        let at = self.ats[span] + (self.pos - self.starts[span]);
        let end = self.starts.get(span + 1).copied().unwrap_or(self.len);
        if self.inner_pos != at {
            Pin::new(&mut self.inner).start_seek(SeekFrom::Start(at))?;
            self.inner_pos = ready!(Pin::new(&mut self.inner).poll_complete(cx))?;
        }
        let remaining = buf.remaining();
        let want = usize::try_from(end - self.pos).map_or(remaining, |left| left.min(remaining));
        let before = buf.filled().len();
        ready!(self.inner.poll_read_capped(cx, buf, want))?;
        let n = buf.filled().len() - before;
        if n == 0 {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "segments end before the part they hold",
            )));
        }
        self.pos += n as u64;
        self.inner_pos += n as u64;
        Poll::Ready(Ok(()))
    }

    fn poll_chunk(&mut self, cx: &mut Context<'_>, max: usize) -> Poll<io::Result<Option<Bytes>>> {
        if self.pos >= self.len || max == 0 {
            return Poll::Ready(Ok(None));
        }
        let span = self.starts.partition_point(|&s| s <= self.pos) - 1;
        let at = self.ats[span] + (self.pos - self.starts[span]);
        let end = self.starts.get(span + 1).copied().unwrap_or(self.len);
        if self.inner_pos != at {
            Pin::new(&mut self.inner).start_seek(SeekFrom::Start(at))?;
            self.inner_pos = ready!(Pin::new(&mut self.inner).poll_complete(cx))?;
        }
        let want = usize::try_from(end - self.pos).map_or(max, |left| left.min(max));
        let Some(bytes) = ready!(self.inner.poll_chunk(cx, want))? else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "segments end before the part they hold",
            )));
        };
        let n = bytes.len() as u64;
        self.pos += n;
        self.inner_pos += n;
        Poll::Ready(Ok(Some(bytes)))
    }
}

impl AsyncSeek for PartsReader {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let pos = match position {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
        };
        self.pos = pos.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek before start of file")
        })?;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(self.pos))
    }
}

/// AES-CBC plaintext over a [`PartsReader`] of ciphertext, in one or more chains laid end
/// to end. A seek costs one extra block: the ciphertext block before the target is its
/// IV. All chains share the one segment reader, so read-ahead runs across them.
pub struct CryptReader {
    inner: PartsReader,
    chains: Chains,
    pos: u64,
    /// Decrypted bytes of chain `plain_chain`, starting at its offset `plain_at`.
    plain: Vec<u8>,
    plain_at: u64,
    plain_chain: usize,
    /// The chain `chain_at`, `seed`, `iv` and `pending` belong to.
    chain: usize,
    /// Chain offset `pending` starts at. `None` until the first read positions it.
    chain_at: Option<u64>,
    /// `pending` starts with the block that seeds `iv`, not with data.
    seed: bool,
    /// The ciphertext block before the next one to decrypt.
    iv: [u8; BLOCK],
    /// Ciphertext bytes carried across chunks (always `< BLOCK`).
    tail: [u8; BLOCK],
    tail_len: usize,
}

impl CryptReader {
    /// Reads further than the caller asks so small reads still decrypt in batches.
    const MIN_READ: usize = 64 * 1024;

    fn new(inner: PartsReader, chains: Chains) -> Result<Self, Error> {
        let mut size = 0u64;
        for chain in &chains.chains {
            let cipher_end = chain
                .size
                .checked_next_multiple_of(BLOCK as u64)
                .and_then(|end| chain.at.checked_add(end));
            if chain.start != size
                || chain.skip >= chain.size
                || chain.cipher >= chains.ciphers.len()
            {
                return Err(Error::Corrupt("an encrypted chain holds no plaintext"));
            }
            if cipher_end.is_none_or(|end| end > inner.len) {
                return Err(Error::Corrupt("ciphertext is shorter than the file"));
            }
            size = chain
                .start
                .checked_add(chain.size - chain.skip)
                .ok_or(Error::Corrupt("file size overflows"))?;
        }
        Ok(Self {
            inner,
            chains,
            pos: 0,
            plain: Vec::new(),
            plain_at: 0,
            plain_chain: usize::MAX,
            chain: usize::MAX,
            chain_at: None,
            seed: false,
            iv: [0; BLOCK],
            tail: [0; BLOCK],
            tail_len: 0,
        })
    }

    fn set_end(&mut self, end: u64) {
        let bounded = end < self.chains.size;
        let end = end.min(self.chains.size);
        let inner_end = match end.checked_sub(1) {
            Some(last) => {
                let c = self.chains.chains[self.chains.chain_of(last)];
                c.at + (last - c.start + c.skip + 1).next_multiple_of(BLOCK as u64)
            }
            None => 0,
        };
        self.inner.set_end_bounded(inner_end, bounded);
    }

    fn fill_plain(
        &mut self,
        cx: &mut Context<'_>,
        want_min: usize,
    ) -> Poll<io::Result<(Chain, u64, usize)>> {
        let block_len = BLOCK as u64;
        loop {
            let index = self.chains.chain_of(self.pos);
            let chain = self.chains.chains[index];
            // The chain offset of `pos`.
            let at = self.pos - chain.start + chain.skip;
            if self.plain_chain == index
                && let Some(within) = at.checked_sub(self.plain_at)
                && let Ok(within) = usize::try_from(within)
                && within < self.plain.len()
            {
                return Poll::Ready(Ok((chain, at, within)));
            }
            let block = at - at % block_len;
            let next = self
                .chain_at
                .filter(|_| self.chain == index)
                .map(|at| at + if self.seed { block_len } else { 0 });
            if next != Some(block) {
                // Restart the chain: at 0 from its IV, else one block early to seed it.
                self.tail_len = 0;
                self.seed = block > 0;
                let from = block.saturating_sub(block_len);
                if !self.seed {
                    self.iv = chain.iv;
                }
                self.chain = index;
                self.chain_at = Some(from);
                Pin::new(&mut self.inner).start_seek(SeekFrom::Start(chain.at + from))?;
            }
            // Never read into the next chain: its bytes are not this chain's ciphertext.
            let read_at = self.chain_at.unwrap_or(0) + self.tail_len as u64;
            let left = chain
                .size
                .next_multiple_of(block_len)
                .saturating_sub(read_at);
            // Cap first so rounding up to a whole block cannot overflow.
            let want = want_min
                .clamp(Self::MIN_READ, usize::MAX / BLOCK * BLOCK)
                .next_multiple_of(BLOCK)
                .min(usize::try_from(left).unwrap_or(usize::MAX));
            if want == 0 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "ciphertext ends before the file",
                )));
            }
            let Some(chunk) = ready!(self.inner.poll_chunk(cx, want))? else {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "ciphertext ends before the file",
                )));
            };
            let mut src: &[u8] = &chunk;
            let mut chain_at = self.chain_at.unwrap_or(0);
            if self.seed {
                let need = BLOCK - self.tail_len;
                let take = need.min(src.len());
                self.tail[self.tail_len..self.tail_len + take].copy_from_slice(&src[..take]);
                self.tail_len += take;
                src = &src[take..];
                if self.tail_len == BLOCK {
                    self.iv = self.tail;
                    self.tail_len = 0;
                    self.seed = false;
                    chain_at += block_len;
                }
            }
            if !self.seed {
                let avail = self.tail_len + src.len();
                let whole = avail - avail % BLOCK;
                if whole > 0 {
                    self.plain.clear();
                    self.plain.reserve(whole);
                    self.plain.extend_from_slice(&self.tail[..self.tail_len]);
                    let from_src = whole - self.tail_len;
                    self.plain.extend_from_slice(&src[..from_src]);
                    src = &src[from_src..];
                    self.tail_len = 0;
                    self.chains.ciphers[chain.cipher].decrypt(&mut self.iv, &mut self.plain);
                    self.plain_at = chain_at;
                    self.plain_chain = index;
                    chain_at += whole as u64;
                }
                if !src.is_empty() {
                    self.tail[self.tail_len..self.tail_len + src.len()].copy_from_slice(src);
                    self.tail_len += src.len();
                }
            }
            self.chain_at = Some(chain_at);
        }
    }

    fn read_into(&mut self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.pos >= self.chains.size || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let (chain, at, within) = ready!(self.fill_plain(cx, buf.remaining()))?;
        let left = usize::try_from(chain.size - at).unwrap_or(usize::MAX);
        let n = (self.plain.len() - within).min(buf.remaining()).min(left);
        buf.put_slice(&self.plain[within..within + n]);
        self.pos += n as u64;
        Poll::Ready(Ok(()))
    }

    fn poll_chunk(&mut self, cx: &mut Context<'_>, max: usize) -> Poll<io::Result<Option<Bytes>>> {
        if self.pos >= self.chains.size || max == 0 {
            return Poll::Ready(Ok(None));
        }
        let (chain, at, within) = ready!(self.fill_plain(cx, max))?;
        let left = usize::try_from(chain.size - at).unwrap_or(usize::MAX);
        let n = (self.plain.len() - within).min(max).min(left);
        self.pos += n as u64;
        let bytes = if within == 0 && n == self.plain.len() {
            self.plain_chain = usize::MAX;
            Bytes::from(std::mem::take(&mut self.plain))
        } else {
            Bytes::copy_from_slice(&self.plain[within..within + n])
        };
        Poll::Ready(Ok(Some(bytes)))
    }
}

impl AsyncRead for CryptReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().read_into(cx, buf)
    }
}

impl AsyncSeek for CryptReader {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let pos = match position {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(delta) => self.chains.size.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
        };
        self.pos = pos.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek before start of file")
        })?;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(self.pos))
    }
}

/// Articles and revision captured together under the playback read lease.
pub struct PinLayout {
    pub generation: i64,
    pub version: Option<crate::ReadVersion>,
    pub articles: Vec<infinidysk_stream::PinArticle>,
}

/// Use the same volume offsets as playback. Synthetic holes have no cache
/// key. A separate repair can change, so it cannot stand in for a disk pin.
impl crate::Vfs {
    pub async fn pin_layout(&self, item: &infinidysk_db::Item) -> Result<Option<PinLayout>, Error> {
        let opening = self.opening(item).await?;
        let mut articles = Vec::new();
        for run in opening.meta.runs() {
            if !run.segments.missing.is_empty() || !run.segments.corrupt.is_empty() {
                return Ok(None);
            }
            let expects = Expect::for_run(run.segments, run.offset, run.data.clone());
            let mut at = run.offset;
            for (segment, expected) in run.segments.items.iter().zip(expects) {
                let start = at;
                at = at.saturating_add(u64::from(segment.size));
                // Playback never reads an article outside the file's data, even
                // when a trusted run gives it a placement.
                if at <= run.data.start || start >= run.data.end {
                    continue;
                }
                let Some(placement) = expected else {
                    return Ok(None);
                };
                if segment.id.is_empty()
                    || segment.size == 0
                    || segment.size as usize > infinidysk_nntp::MAX_DECODED_LEN
                {
                    return Ok(None);
                }
                articles.push(infinidysk_stream::PinArticle {
                    id: Arc::from(segment.id.as_str()),
                    expect: placement,
                });
            }
        }
        Ok((!articles.is_empty()).then_some(PinLayout {
            generation: opening.generation,
            version: opening.version,
            articles,
        }))
    }

    /// Keep the shared gap state registered for readers that outlive a pin.
    pub fn pin_ready(&self, id: infinidysk_core::ItemId) {
        if let Some((version, gaps)) = self
            .gaps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            && version.as_ref().is_none_or(crate::ReadVersion::is_current)
        {
            gaps.clear_playback_gaps();
        }
    }
}

#[cfg(test)]
#[allow(clippy::significant_drop_tightening)] // Readers stay open to the end of a test.
mod tests {
    use std::process::Command;
    use std::time::Duration;

    use infinidysk_core::crypt::Cipher;
    use infinidysk_core::trace::{Event, Step};
    use infinidysk_core::{NzbFile, Segment as MetaSegment};
    use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
    use infinidysk_testkit::{Corpus, LoopbackServer};
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    use super::*;

    #[test]
    fn adaptive_read_ahead_only_widens_sustained_large_direct_reads() {
        let adaptive = ReadAhead::Adaptive(60_000_000);
        let fixed = ReadAhead::Fixed(60_000_000);
        let windows =
            |size, connections| adaptive.windows(size, true, connections, 600_000_000, false);
        assert_eq!(windows(3_840_000, 20), (15, 40));
        assert_eq!(windows(4_194_304, 20), (14, 40));
        assert_eq!(windows(716_800, 20), (83, 83));
        assert_eq!(windows(2_097_151, 20), (28, 28));
        assert_eq!(windows(2_097_152, 20), (28, 40));
        assert_eq!(windows(3_840_000, 6), (15, 15));
        assert_eq!(windows(3_840_000, usize::MAX), (15, 46));
        assert_eq!(
            adaptive.windows(3_840_000, true, 20, 80_000_000, false),
            (15, 20)
        );
        assert_eq!(
            adaptive.windows(3_840_000, false, 20, 600_000_000, false),
            (15, 15)
        );
        assert_eq!(
            fixed.windows(3_840_000, true, 20, 600_000_000, false),
            (15, 15)
        );
        assert_eq!(
            fixed.windows(3_840_000, true, 20, 600_000_000, true),
            (40, 40)
        );
        assert_eq!(
            fixed.windows(768_000, true, 20, 600_000_000, true),
            (78, 78)
        );
        assert_eq!(
            ReadAhead::Fixed(0).windows(3_840_000, true, 20, 600_000_000, true),
            (2, 2)
        );
    }

    fn queued(trace: &Trace) -> Vec<u32> {
        trace
            .records()
            .0
            .into_iter()
            .filter_map(|record| match record.event {
                Event::Segment {
                    segment,
                    step: Step::Queued,
                    hedge: false,
                } => Some(segment),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn win_floor_preserves_large_reader_lifecycle() {
        const CHILD: &str = "INFINIDYSK_WF_TEST_CHILD";
        const ARTICLE: usize = 2_097_152;
        const PERMITS: usize = 32;
        if std::env::var_os(CHILD).is_none() {
            tokio::task::spawn_blocking(|| {
                for flags in ["", "win-floor"] {
                    let output = Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "reader::tests::win_floor_preserves_large_reader_lifecycle",
                            "--nocapture",
                        ])
                        .env(CHILD, flags)
                        .env("INFINIDYSK_EXPERIMENTS", flags)
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "flags={flags:?}\n{}\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr),
                    );
                }
            })
            .await
            .unwrap();
            return;
        }
        let enabled = std::env::var(CHILD).unwrap() == "win-floor";
        assert_eq!(infinidysk_core::experiment("win-floor"), enabled);

        let corpus = Corpus::generate(1025, 32, ARTICLE);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let pool = Pool::new(
            endpoint,
            PoolConfig {
                max_connections: 8,
                pipeline_depth: 4,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            },
            Downloads::new(PERMITS),
        )
        .unwrap();
        let client = Arc::new(Client::new([Provider {
            pool,
            key: String::new(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]));
        let meta = FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: corpus
                    .articles
                    .iter()
                    .map(|article| MetaSegment {
                        id: article.message_id.clone(),
                        size: u32::try_from(ARTICLE).unwrap(),
                        fallbacks: Vec::new(),
                    })
                    .collect(),
                ..Segments::default()
            },
            proof: None,
        });
        let capacity = 4 * ARTICLE;
        let budget = Budget::new(capacity);
        let open = |read_ahead, trace: &Arc<Trace>| {
            Reader::new(
                &meta,
                None,
                &client,
                &budget,
                None,
                read_ahead,
                Some(trace),
                None,
            )
            .unwrap()
        };
        let released = || async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while budget.available() != capacity || client.free_permits() != Some(PERMITS) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("dropped readers release their byte budget and download permits");
        };
        let trace = Arc::new(Trace::new(10_000));
        let read_ahead = u64::try_from(8 * ARTICLE).unwrap();
        let mut reader = open(read_ahead, &trace);
        std::future::poll_fn(|context| {
            let mut first = [0; 1];
            let mut buffer = ReadBuf::new(&mut first);
            assert!(
                Pin::new(&mut reader)
                    .poll_read(context, &mut buffer)
                    .is_pending()
            );
            Poll::Ready(())
        })
        .await;
        assert_eq!(queued(&trace), (0..8).collect::<Vec<_>>(), "opening window");

        let mut head = vec![0; 7 * ARTICLE];
        reader.read_exact(&mut head).await.unwrap();
        assert_eq!(head, corpus.data[..head.len()]);
        let window = if enabled { 16 } else { 8 };
        let count = queued(&trace).len();
        assert!(
            (6 + window..=7 + window).contains(&count),
            "ramped window after 7 segments: {count} (expected {}..={})",
            6 + window,
            7 + window
        );

        for offset in [28 * ARTICLE + 13, 3 * ARTICLE + 11] {
            let before = queued(&trace).len();
            reader.seek(SeekFrom::Start(offset as u64)).await.unwrap();
            let mut bytes = [0; 64];
            reader.read_exact(&mut bytes).await.unwrap();
            assert_eq!(bytes, corpus.data[offset..offset + bytes.len()]);
            assert_eq!(
                queued(&trace)[before],
                u32::try_from(offset / ARTICLE).unwrap()
            );
        }

        let bounded_trace = Arc::new(Trace::new(10_000));
        let mut bounded = open(read_ahead, &bounded_trace);
        let start = 8 * ARTICLE + 7;
        let mut bytes = [0; 9];
        bounded.set_end((start + bytes.len()) as u64);
        bounded.seek(SeekFrom::Start(start as u64)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), bounded.read_exact(&mut bytes))
            .await
            .expect("a reader holding the shared budget does not freeze another")
            .unwrap();
        assert_eq!(bytes, corpus.data[start..start + bytes.len()]);
        assert_eq!(
            queued(&bounded_trace),
            [8],
            "a bounded read queues only its requested segment"
        );
        drop(bounded);
        drop(reader);
        released().await;

        let analysis_trace = Arc::new(Trace::new(10_000));
        let mut analysis = open(0, &analysis_trace).into_strict();
        analysis.set_end((10 * ARTICLE) as u64);
        let mut first = [0; 1];
        analysis.read_exact(&mut first).await.unwrap();
        assert_eq!(first, corpus.data[..1]);
        assert_eq!(
            queued(&analysis_trace),
            [0, 1, 2],
            "analysis keeps a small window"
        );
        drop(analysis);
        released().await;
    }

    const SLICED: usize = 4096;

    /// One posted volume: its articles, its bytes, and the ciphertext range it holds.
    struct Posted {
        articles: Vec<infinidysk_testkit::Article>,
        len: usize,
        cipher: Range<usize>,
    }

    /// Posts `bytes` as a volume of [`SLICED`]-byte articles.
    fn posted(name: &str, bytes: &[u8], cipher: Range<usize>) -> Posted {
        Posted {
            articles: infinidysk_testkit::post(name, name, bytes, SLICED),
            len: bytes.len(),
            cipher,
        }
    }

    fn volume_segments(v: &Posted) -> Segments {
        Segments {
            items: v
                .articles
                .iter()
                .enumerate()
                .map(|(i, a)| MetaSegment {
                    id: a.message_id.clone(),
                    size: u32::try_from(SLICED.min(v.len - i * SLICED)).unwrap(),
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: true,
            ..Segments::default()
        }
    }

    /// The slice for plaintext `s..e` of a member whose ciphertext `cipher` is spread
    /// over `vols`, cut the way the importer cuts it.
    fn slice_of(
        key: &infinidysk_core::crypt::Key,
        iv: [u8; BLOCK],
        cipher: &[u8],
        vols: &[&Posted],
        s: usize,
        e: usize,
    ) -> infinidysk_core::Slice {
        let b = s - s % BLOCK;
        let end = e.next_multiple_of(BLOCK);
        let iv = if b == 0 {
            iv
        } else {
            cipher[b - BLOCK..b].try_into().unwrap()
        };
        let (mut parts, mut at) = (Vec::new(), 0);
        for v in vols {
            let len = v.cipher.len();
            let (lo, hi) = (b.max(at), end.min(at + len));
            if lo < hi {
                parts.push(infinidysk_core::FilePart {
                    segments: volume_segments(v),
                    offset: 0,
                    data: infinidysk_core::ByteRange {
                        start: (v.cipher.start + lo - at) as u64,
                        end: (v.cipher.start + hi - at) as u64,
                    },
                    split_after: false,
                    proof: None,
                });
            }
            at += len;
        }
        infinidysk_core::Slice {
            parts,
            crypt: infinidysk_core::crypt::Crypt {
                key: key.clone(),
                iv,
                size: (e - b) as u64,
            },
            skip: u8::try_from(s - b).unwrap(),
        }
    }

    struct SlicedFixture {
        meta: FileMeta,
        expected: Vec<u8>,
        articles: Vec<infinidysk_testkit::Article>,
        /// File offset where each slice starts.
        starts: Vec<usize>,
        /// Layout index of each slice's first segment.
        first_segments: Vec<u32>,
    }

    /// Three members with their own IVs and two keys. Their plaintext slices start at
    /// 37 (seeded from the ciphertext), 5 (the member IV) and 16 (block aligned); the
    /// second member crosses a volume boundary off the block grid. The ciphertext is
    /// random, so the expected plaintext is what it decrypts to.
    fn sliced_fixture() -> SlicedFixture {
        use infinidysk_core::crypt::Key;
        let random = |seed, len: usize| {
            Corpus::generate(seed, len.div_ceil(SLICED), SLICED).data[..len].to_vec()
        };
        let keys = [
            Key::Aes256([1; 32]),
            Key::Aes256([2; 32]),
            Key::Aes256([1; 32]),
        ];
        let ivs = [[7; BLOCK], [8; BLOCK], [9; BLOCK]];
        let ciphers = [
            random(11, 12 * SLICED),
            random(12, 3 * SLICED + 160),
            random(13, 2 * SLICED),
        ];
        // (start, end) of the file's bytes in each member's plaintext.
        let spans = [
            (37, 12 * SLICED - 40),
            (5, 3 * SLICED + 157),
            (16, 2 * SLICED - 9),
        ];

        let c0 = &ciphers[0];
        let v0 = posted(
            "v0",
            &[random(20, 50), c0.clone(), random(21, 30)].concat(),
            50..50 + c0.len(),
        );
        let c1 = &ciphers[1];
        let cut = 5007;
        let v1a = posted(
            "v1a",
            &[random(22, 11), c1[..cut].to_vec()].concat(),
            11..11 + cut,
        );
        let v1b = posted(
            "v1b",
            &[c1[cut..].to_vec(), random(23, 20)].concat(),
            0..c1.len() - cut,
        );
        let v2 = posted("v2", &ciphers[2], 0..ciphers[2].len());
        let vols: [Vec<&Posted>; 3] = [vec![&v0], vec![&v1a, &v1b], vec![&v2]];

        let (mut slices, mut expected, mut starts, mut first_segments) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut segments = 0;
        for i in 0..3 {
            let (s, e) = spans[i];
            let mut plain = ciphers[i].clone();
            Cipher::new(&keys[i]).decrypt(&mut ivs[i].clone(), &mut plain);
            starts.push(expected.len());
            expected.extend_from_slice(&plain[s..e]);
            first_segments.push(segments);
            for v in &vols[i] {
                segments += u32::try_from(v.articles.len()).unwrap();
            }
            slices.push(slice_of(&keys[i], ivs[i], &ciphers[i], &vols[i], s, e));
        }
        let articles = [v0, v1a, v1b, v2]
            .into_iter()
            .flat_map(|v| v.articles)
            .collect();
        SlicedFixture {
            meta: FileMeta::Sliced(infinidysk_core::SlicedFile { slices }),
            expected,
            articles,
            starts,
            first_segments,
        }
    }

    async fn loopback(articles: Vec<infinidysk_testkit::Article>) -> (LoopbackServer, Arc<Client>) {
        let server = LoopbackServer::start(articles).await.unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let pool = Pool::new(
            endpoint,
            PoolConfig {
                max_connections: 4,
                pipeline_depth: 4,
                idle_timeout: Duration::from_secs(5),
                min_connections: 0,
            },
            Downloads::new(32),
        )
        .unwrap();
        let client = Arc::new(Client::new([Provider {
            pool,
            key: String::new(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]));
        (server, client)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sliced_files_read_the_plaintext_of_every_chain() {
        let fx = sliced_fixture();
        let (_server, client) = loopback(fx.articles.clone()).await;
        let budget = Budget::new(1 << 20);
        let open = || {
            Reader::new(
                &fx.meta,
                None,
                &client,
                &budget,
                None,
                8 * SLICED as u64,
                None,
                None,
            )
            .unwrap()
        };
        let len = fx.expected.len();
        assert_eq!(fx.meta.size(), len as u64);

        let mut all = Vec::new();
        open().read_to_end(&mut all).await.unwrap();
        assert!(all == fx.expected, "sequential read");

        // Odd read sizes from starts around every chain boundary.
        let (b1, b2) = (fx.starts[1], fx.starts[2]);
        for start in [
            0,
            1,
            4095,
            b1 - 1,
            b1,
            b1 + 3,
            b1 + 5000,
            b2 - 17,
            b2,
            len - 1,
            len,
        ] {
            let mut reader = open();
            reader.seek(SeekFrom::Start(start as u64)).await.unwrap();
            let mut got = Vec::new();
            for size in [1, 7, 4095, 16, 4097, 33, 15].into_iter().cycle() {
                let mut buf = vec![0; size];
                let n = reader.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            assert!(got == fx.expected[start..], "odd reads from {start}");
        }

        // Seeks forward and back on one handle, and single reads across boundaries.
        let mut reader = open();
        for (at, n) in [
            (b2 + 100, 64),
            (10, 64),
            (b1 - 7, 30),
            (b2 - 1, 2),
            (b1 + 1, 9),
            (b1 - 20, 40),
        ] {
            reader.seek(SeekFrom::Start(at as u64)).await.unwrap();
            let mut buf = vec![0; n];
            reader.read_exact(&mut buf).await.unwrap();
            assert!(buf == fx.expected[at..at + n], "read {n} at {at}");
        }
        reader.seek(SeekFrom::End(-3)).await.unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, fx.expected[len - 3..]);
        assert_eq!(reader.read(&mut [0; 8]).await.unwrap(), 0, "EOF");

        // A bounded reader still serves a read across the boundary it ends past.
        let mut bounded = open();
        bounded.set_end((b1 + 10) as u64);
        bounded
            .seek(SeekFrom::Start((b1 - 10) as u64))
            .await
            .unwrap();
        let mut buf = [0; 20];
        bounded.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, fx.expected[b1 - 10..b1 + 10]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_ahead_runs_into_the_next_slice_before_the_read_does() {
        let fx = sliced_fixture();
        let (_server, client) = loopback(fx.articles.clone()).await;
        let budget = Budget::new(1 << 20);
        let trace = Arc::new(Trace::new(10_000));
        let mut reader = Reader::new(
            &fx.meta,
            None,
            &client,
            &budget,
            None,
            4 * SLICED as u64,
            Some(&trace),
            None,
        )
        .unwrap();
        let next = fx.first_segments[1];
        // Stop one byte before the second slice; no cache, so a queued segment is a fetch.
        let mut head = vec![0; fx.starts[1] - 1];
        reader.read_exact(&mut head).await.unwrap();
        assert!(head == fx.expected[..head.len()]);
        let queued = queued(&trace);
        assert!(
            queued.contains(&next),
            "segment {next} of the next slice is queued before the read reaches it: {queued:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_encrypted_file_opens_and_reads_nothing() {
        let (_server, client) = loopback(Vec::new()).await;
        let budget = Budget::new(1 << 20);
        let meta = FileMeta::Multipart(infinidysk_core::MultipartFile {
            parts: Vec::new(),
            crypt: Some(infinidysk_core::crypt::Crypt {
                key: infinidysk_core::crypt::Key::Aes256([1; 32]),
                iv: [2; BLOCK],
                size: 0,
            }),
        });
        let mut reader = Reader::new(&meta, None, &client, &budget, None, 0, None, None).unwrap();
        reader.set_end(10);
        let mut all = Vec::new();
        reader.read_to_end(&mut all).await.unwrap();
        assert_eq!(all, Vec::<u8>::new());
        reader.seek(SeekFrom::Start(5)).await.unwrap();
        assert_eq!(reader.read(&mut [0; 4]).await.unwrap(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crypt_read_chunk_with_usize_max_reads_full_plaintext() {
        let fx = sliced_fixture();
        let (_server, client) = loopback(fx.articles.clone()).await;
        let budget = Budget::new(1 << 20);
        let mut reader =
            Reader::new(&fx.meta, None, &client, &budget, None, 0, None, None).unwrap();
        let mut all = Vec::new();
        while let Some(chunk) = reader.read_chunk(usize::MAX).await.unwrap() {
            assert!(!chunk.is_empty());
            all.extend_from_slice(&chunk);
        }
        assert_eq!(all, fx.expected);
    }

    #[tokio::test]
    async fn open_ended_archive_set_end_preserves_progressive_ramp() {
        const SEG: usize = 750_000;
        const SEG_COUNT: usize = 100;
        let corpus = Corpus::generate(1025, SEG_COUNT, SEG);
        let (_server, client) = loopback(corpus.articles.clone()).await;
        let volume_len = u64::try_from(SEG_COUNT * SEG).unwrap();
        // Simulate a stored archive member with a 128-byte header and a 512-byte trailer
        // inside the volume, so `inner_end < layout.len()` even on an open-ended GET.
        let file_len = volume_len - 640;
        let meta = FileMeta::Multipart(infinidysk_core::MultipartFile {
            parts: vec![infinidysk_core::FilePart {
                segments: Segments {
                    items: corpus
                        .articles
                        .iter()
                        .map(|article| MetaSegment {
                            id: article.message_id.clone(),
                            size: u32::try_from(SEG).unwrap(),
                            fallbacks: Vec::new(),
                        })
                        .collect(),
                    ..Segments::default()
                },
                offset: 0,
                data: infinidysk_core::ByteRange {
                    start: 128,
                    end: volume_len - 512,
                },
                split_after: false,
                proof: None,
            }],
            crypt: None,
        });
        let budget = Budget::new(128 * 1024 * 1024);

        // Open-ended WebDAV GET calls `set_end(file_len)`: must keep `bounded = false`
        // so the progressive ramp opens at 8.0 MB (11 segments), not full 60 MB (80).
        let open_trace = Arc::new(Trace::new(10_000));
        let mut open = Reader::new(
            &meta,
            None,
            &client,
            &budget,
            None,
            60_000_000,
            Some(&open_trace),
            None,
        )
        .unwrap()
        .with_whole_articles();
        open.set_end(file_len);
        open.read_exact(&mut [0; 1]).await.unwrap();
        assert_eq!(
            queued(&open_trace).into_iter().max().unwrap(),
            11,
            "open-ended archive read with set_end(file_len) must stay on progressive ramp"
        );
        drop(open);

        // Bounded range (`end < file_len`) must bypass the ramp and open full prefetch (80).
        let bounded_trace = Arc::new(Trace::new(10_000));
        let mut bounded = Reader::new(
            &meta,
            None,
            &client,
            &budget,
            None,
            60_000_000,
            Some(&bounded_trace),
            None,
        )
        .unwrap()
        .with_whole_articles();
        bounded.set_end(file_len - 1);
        bounded.read_exact(&mut [0; 1]).await.unwrap();
        assert_eq!(
            queued(&bounded_trace).into_iter().max().unwrap(),
            80,
            "bounded archive read with set_end(end < file_len) must open full prefetch"
        );
    }
}
