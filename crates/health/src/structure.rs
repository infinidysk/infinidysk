//! Container structure checks on verified article bytes (§5.7): the top-level box chain
//! of an MP4-family file must add up to the file's length.

use infinidysk_core::crypt::{BLOCK, Chains, Crypt, Key};
use infinidysk_core::{FileMeta, Par2Proof, Segment, Segments};
use infinidysk_db::Defect;
use infinidysk_nntp::{Articles, Expect};

/// Classifier version for unencrypted layouts whose walk rules have not changed since v2,
/// so existing NZB and plain multipart evidence stays valid across upgrades.
const CLASSIFIER_PLAIN: u8 = 2;
/// Bumped whenever a rule changes, so evidence from older rules needs a fresh sighting.
const CLASSIFIER: u8 = 3;
/// Top-level boxes walked before giving up; a plain MP4 has a handful.
const MAX_BOXES: usize = 32;
const MP4: &[&str] = &["mp4", "m4v", "mov"];

#[derive(Debug, PartialEq, Eq)]
pub enum Structure {
    Sound,
    /// Not a container these rules cover, or a layout they cannot map.
    Unrecognized,
    /// The box header at `offset` claims `size` bytes, which cannot fit.
    Damaged {
        offset: u64,
        size: u64,
    },
    /// The bytes could not be read or walked to the end; proves nothing.
    Inconclusive(String),
}

/// What one box header says about the chain.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Next(u64),
    End,
    Damaged(u64),
    Unrecognized,
}

/// Reads the box header at `pos` from `header` (16 bytes, fewer only at the end of a
/// `len`-byte file).
fn step(header: &[u8], pos: u64, len: u64, first: bool) -> Step {
    let Some(head) = header.get(..8) else {
        return Step::Unrecognized;
    };
    let kind = &head[4..8];
    if (first && kind != b"ftyp") || !kind.iter().all(|b| (0x20..0x7f).contains(b)) {
        return Step::Unrecognized;
    }
    let (size, header_len) = match u32::from_be_bytes([head[0], head[1], head[2], head[3]]) {
        // Runs to the end of the file.
        0 => return Step::End,
        1 => match header.get(8..16) {
            Some(b) => (
                u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                16,
            ),
            None => return Step::Damaged(1),
        },
        s => (u64::from(s), 8),
    };
    if size < header_len || size > len - pos {
        return Step::Damaged(size);
    }
    if pos + size == len {
        Step::End
    } else {
        Step::Next(pos + size)
    }
}

/// Walks the top-level boxes of `meta` (file `name`), reading only box headers. `head` is
/// the first segment when the caller already has it.
pub async fn walk(
    articles: &dyn Articles,
    meta: &FileMeta,
    name: &str,
    head: Option<Vec<u8>>,
) -> Structure {
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    if !MP4.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        return Structure::Unrecognized;
    }
    let Some(mut bytes) = Bytes::new(articles, meta) else {
        return Structure::Unrecognized;
    };
    if let Some(head) = head
        && bytes
            .spans
            .first()
            .filter(|s| s.base == 0)
            .and_then(|s| s.segments.items.first())
            .is_some_and(|s| head.len() == s.size as usize)
    {
        bytes.held = Some((0, head));
    }
    let mut pos = 0;
    for n in 0..MAX_BOXES {
        let header = match bytes.read(pos, 16).await {
            Ok(header) => header,
            Err(reason) => return Structure::Inconclusive(reason),
        };
        match step(&header, pos, bytes.len, n == 0) {
            Step::Next(next) => pos = next,
            Step::End => return Structure::Sound,
            Step::Damaged(size) => return Structure::Damaged { offset: pos, size },
            Step::Unrecognized if n == 0 => return Structure::Unrecognized,
            Step::Unrecognized => {
                return Structure::Inconclusive(format!("unrecognized box at byte {pos}"));
            }
        }
    }
    Structure::Inconclusive(format!("more than {MAX_BOXES} top-level boxes"))
}

/// One run of the logical file, served by a run of posted segments.
struct Span<'a> {
    /// Logical offset where the run starts.
    start: u64,
    len: u64,
    segments: &'a Segments,
    /// Posted offset of the run's first byte.
    at: u64,
    /// Posted offset of the first segment.
    offset: u64,
    /// Flat index of the first segment.
    base: usize,
    proof: Option<&'a Par2Proof>,
}

/// Logical bytes of a file from CRC-verified bodies; never zero-filled.
struct Bytes<'a> {
    articles: &'a dyn Articles,
    spans: Vec<Span<'a>>,
    /// Plaintext length.
    len: u64,
    /// Posted (ciphertext) length of the spans.
    raw_len: u64,
    /// `Some` when encrypted; chains are in file order, covering `0..len` without gaps.
    chains: Option<Chains>,
    /// The last segment read, by flat index.
    held: Option<(usize, Vec<u8>)>,
}

impl<'a> Bytes<'a> {
    /// `None` unless every segment size is trusted and the layout is valid, so offsets
    /// map exactly.
    fn new(articles: &'a dyn Articles, meta: &'a FileMeta) -> Option<Self> {
        let mut spans = Vec::new();
        let (mut raw_len, mut base) = (0u64, 0usize);
        let mut push = |segments: &'a Segments,
                        offset: u64,
                        start: u64,
                        end: u64,
                        proof: Option<&'a Par2Proof>|
         -> Option<()> {
            let seg_len = segments
                .items
                .iter()
                .try_fold(0u64, |acc, s| acc.checked_add(u64::from(s.size)))?;
            let limit = offset.checked_add(seg_len)?;
            if !segments.sizes_trusted || end < start || start < offset || end > limit {
                return None;
            }
            let len = end - start;
            if len > 0 {
                let next_raw = raw_len.checked_add(len)?;
                spans.push(Span {
                    start: raw_len,
                    len,
                    segments,
                    at: start,
                    offset,
                    base,
                    proof,
                });
                raw_len = next_raw;
            }
            base = base.checked_add(segments.items.len())?;
            Some(())
        };

        let chains = match meta {
            FileMeta::Nzb(file) => {
                let size = file
                    .segments
                    .items
                    .iter()
                    .try_fold(0u64, |acc, s| acc.checked_add(u64::from(s.size)))?;
                push(&file.segments, 0, 0, size, file.proof.as_ref())?;
                None
            }
            FileMeta::Multipart(file) => {
                for part in &file.parts {
                    push(
                        &part.segments,
                        part.offset,
                        part.data.start,
                        part.data.end,
                        part.proof.as_ref(),
                    )?;
                }
                match &file.crypt {
                    None => None,
                    Some(crypt) => Some(Chains::single(crypt, raw_len).ok()?),
                }
            }
            FileMeta::Sliced(file) => {
                for slice in &file.slices {
                    for part in &slice.parts {
                        push(
                            &part.segments,
                            part.offset,
                            part.data.start,
                            part.data.end,
                            part.proof.as_ref(),
                        )?;
                    }
                }
                Some(Chains::from_slices(&file.slices).ok()?)
            }
        };

        let len = chains.as_ref().map_or(raw_len, |c| c.size);
        (len > 0).then_some(Self {
            articles,
            spans,
            len,
            raw_len,
            chains,
            held: None,
        })
    }

    /// Up to `n` bytes at `pos`; fewer only at the end of the file.
    async fn read(&mut self, pos: u64, n: usize) -> Result<Vec<u8>, String> {
        if self.chains.is_none() {
            return self.raw(pos, n).await;
        }
        let want = usize::try_from(self.len.saturating_sub(pos)).map_or(n, |left| left.min(n));
        if want == 0 {
            return Ok(Vec::new());
        }
        let block_len = BLOCK as u64;
        let mut out = Vec::with_capacity(want);
        while out.len() < want {
            let cursor = pos + out.len() as u64;
            let chain = {
                let chains = self.chains.as_ref().expect("checked encrypted above");
                chains.chains[chains.chain_of(cursor)]
            };
            let in_chain = cursor - chain.start + chain.skip;
            let take = usize::try_from(chain.size - in_chain)
                .map_or(want - out.len(), |left| left.min(want - out.len()));
            // CBC: the block before the first one wanted is its IV.
            let block = in_chain - in_chain % block_len;
            let from = block.saturating_sub(block_len);
            let end = (in_chain + take as u64).next_multiple_of(block_len);
            let raw_want = usize::try_from(end - from).map_err(|_| "read too large".to_owned())?;
            let mut data = self.raw(chain.at + from, raw_want).await?;
            if data.len() < raw_want {
                return Err("ciphertext ends before the file".to_owned());
            }
            let mut iv = chain.iv;
            if block > 0 {
                iv.copy_from_slice(&data[..BLOCK]);
                data.drain(..BLOCK);
            }
            self.chains
                .as_ref()
                .expect("checked encrypted above")
                .ciphers[chain.cipher]
                .decrypt(&mut iv, &mut data);
            let within = usize::try_from(in_chain - block).expect("less than a block");
            out.extend_from_slice(&data[within..within + take]);
        }
        Ok(out)
    }

    /// Up to `n` posted bytes at `pos`; fewer only at the end of the spans.
    async fn raw(&mut self, pos: u64, n: usize) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(n);
        loop {
            let Some(at) = pos.checked_add(out.len() as u64) else {
                return Ok(out);
            };
            if out.len() == n || at >= self.raw_len {
                return Ok(out);
            }
            let span = &self.spans[self.spans.partition_point(|s| s.start <= at) - 1];
            let posted = span.at + (at - span.start);
            let span_end = span.at + span.len;
            let mut start = span.offset;
            let mut found = None;
            for (k, segment) in span.segments.items.iter().enumerate() {
                let end = start + u64::from(segment.size);
                if posted < end {
                    found = Some((span.base + k, segment, start));
                    break;
                }
                start = end;
            }
            let Some((flat, segment, begin)) = found else {
                return Err("layout ends before the file".to_owned());
            };
            let segment = segment.clone();
            let proof = span.proof;
            let data = self.segment(flat, &segment, begin, proof).await?;
            let within = usize::try_from(posted - begin).unwrap_or(usize::MAX);
            let left = usize::try_from(span_end - posted).unwrap_or(usize::MAX);
            let take = (n - out.len()).min(data.len() - within).min(left);
            out.extend_from_slice(&data[within..within + take]);
        }
    }

    async fn segment(
        &mut self,
        flat: usize,
        segment: &Segment,
        begin: u64,
        proof: Option<&Par2Proof>,
    ) -> Result<&[u8], String> {
        if self.held.as_ref().is_none_or(|(held, _)| *held != flat) {
            self.held = Some((flat, fetch(self.articles, segment, begin, proof).await?));
        }
        Ok(&self.held.as_ref().expect("held set above").1)
    }
}

/// The body of `segment` exactly as posted at `begin`.
async fn fetch(
    articles: &dyn Articles,
    segment: &Segment,
    begin: u64,
    proof: Option<&Par2Proof>,
) -> Result<Vec<u8>, String> {
    let bounds = if segment.number.is_some() {
        Expect::exact(begin, segment.size).with_number(segment.number)
    } else {
        Expect::at(begin)
    };
    let error = match articles.read(segment, Some(bounds), proof).await {
        Ok(data) if data.len() == segment.size as usize => return Ok(data.into()),
        Ok(_) => "decoded size differs from the layout".to_owned(),
        Err(e) => e.to_string(),
    };
    Err(format!("a segment could not be read ({error})"))
}

/// FNV-1a 64-bit hasher, stable across builds.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn crypt(&mut self, crypt: &Crypt) {
        match &crypt.key {
            Key::Aes128(k) => {
                self.write(&[1]);
                self.write(k);
            }
            Key::Aes256(k) => {
                self.write(&[2]);
                self.write(k);
            }
        }
        self.write(&crypt.iv);
        self.write(&crypt.size.to_le_bytes());
    }

    fn part_v2(
        &mut self,
        segments: &Segments,
        offset: u64,
        start: u64,
        end: u64,
        proof: Option<&Par2Proof>,
    ) {
        if let Some(proof) = proof
            && let Some(set) = proof.set_id
        {
            self.write(&[1]);
            self.write(&set);
            self.write(&proof.file_id);
            self.write(&proof.file_md5);
        } else {
            self.write(&[0]);
        }
        for v in [offset, start, end] {
            self.write(&v.to_le_bytes());
        }
        for s in &segments.items {
            self.write(&s.size.to_le_bytes());
            self.write(s.id.as_bytes());
            self.write(&[0]);
            // Preserve the previous identity for unnumbered layouts. A number
            // can change the provider copy whose container headers we walk.
            if let Some(number) = s.number {
                self.write(&[2]);
                self.write(&number.get().to_le_bytes());
            } else {
                self.write(&[1]);
            }
        }
    }

    fn part_v3(
        &mut self,
        segments: &Segments,
        offset: u64,
        start: u64,
        end: u64,
        proof: Option<&Par2Proof>,
    ) {
        self.write(&[u8::from(segments.sizes_trusted)]);
        self.write(&(segments.items.len() as u64).to_le_bytes());
        self.part_v2(segments, offset, start, end, proof);
    }
}

/// Identity of `meta`'s article layout, decryption layout, and of these rules, so
/// evidence follows neither a replaced file nor changed rules. FNV-1a, stable across
/// builds.
///
/// Unencrypted `Nzb` and `Multipart` files keep the v2 hash input because their walk
/// rules did not change; encrypted `Multipart` and `Sliced` files use v3 and include
/// encryption and slice metadata.
pub fn source(meta: &FileMeta) -> i64 {
    let mut hasher = Fnv::new();
    match meta {
        FileMeta::Nzb(_)
        | FileMeta::Multipart(infinidysk_core::MultipartFile { crypt: None, .. }) => {
            hasher.write(&[CLASSIFIER_PLAIN]);
            for r in meta.runs() {
                hasher.part_v2(r.segments, r.offset, r.data.start, r.data.end, r.proof);
            }
        }
        FileMeta::Multipart(infinidysk_core::MultipartFile {
            parts,
            crypt: Some(c),
        }) => {
            hasher.write(&[CLASSIFIER, 1]);
            hasher.crypt(c);
            hasher.write(&(parts.len() as u64).to_le_bytes());
            for p in parts {
                hasher.part_v3(
                    &p.segments,
                    p.offset,
                    p.data.start,
                    p.data.end,
                    p.proof.as_ref(),
                );
            }
        }
        FileMeta::Sliced(f) => {
            hasher.write(&[CLASSIFIER, 2]);
            hasher.write(&(f.slices.len() as u64).to_le_bytes());
            for slice in &f.slices {
                hasher.write(&[slice.skip]);
                hasher.crypt(&slice.crypt);
                hasher.write(&(slice.parts.len() as u64).to_le_bytes());
                for p in &slice.parts {
                    hasher.part_v3(
                        &p.segments,
                        p.offset,
                        p.data.start,
                        p.data.end,
                        p.proof.as_ref(),
                    );
                }
            }
        }
    }
    hasher.0.cast_signed()
}

/// How a walk changes a file's stored evidence.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// No evidence before or now.
    Nothing,
    /// The defect is gone or its evidence no longer applies.
    Clear,
    /// A new defect: first sighting.
    First(Defect),
    /// The same defect again, too early to confirm it.
    Wait(Defect),
    /// The walk proved nothing; keep the evidence.
    Keep(Defect),
    /// The same defect on the same source, long enough after the first sighting.
    Confirm(Defect),
}

/// Combines `stored` evidence with what a walk of source `source` `found` at `now`;
/// confirmation needs `apart` milliseconds between sightings.
pub fn judge(
    stored: Option<Defect>,
    found: &Structure,
    source: i64,
    now: i64,
    apart: i64,
) -> Verdict {
    match (found, stored) {
        (&Structure::Damaged { offset, size }, stored) => match stored {
            Some(d) if d.source == source && d.offset == offset && d.size == size => {
                if now - d.seen_at >= apart {
                    Verdict::Confirm(d)
                } else {
                    Verdict::Wait(d)
                }
            }
            _ => Verdict::First(Defect {
                offset,
                size,
                seen_at: now,
                source,
            }),
        },
        (_, None) => Verdict::Nothing,
        (Structure::Sound, Some(_)) => Verdict::Clear,
        (Structure::Unrecognized, Some(d)) if d.source != source => Verdict::Clear,
        // A failed walk keeps the hold even on a new source; a later sighting there
        // starts over, so the old evidence never confirms anything.
        (Structure::Unrecognized | Structure::Inconclusive(_), Some(d)) => Verdict::Keep(d),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use aes::cipher::{Array, BlockCipherEncrypt, KeyInit};
    use bytes::Bytes as RawBytes;
    use infinidysk_core::{ByteRange, FilePart, MultipartFile, Segment, Slice, SlicedFile};
    use infinidysk_nntp::{ArticleFuture, Error as NntpError};

    use super::*;

    type SliceEdit = (&'static str, fn(&mut SlicedFile));

    #[tokio::test]
    async fn container_and_spot_checks_read_the_matching_part() {
        use crate::check::{self, Direct, Probe};
        use infinidysk_nntp::{Client, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_testkit::{LoopbackServer, placed};
        use std::time::Duration;

        let segment = Segment {
            id: "check@loopback".into(),
            size: 4,
            number: std::num::NonZeroU32::new(3),
            fallbacks: Vec::new(),
        };
        let first = LoopbackServer::start([placed(&segment.id, 4, 5, 20, 8, b"nope")])
            .await
            .unwrap();
        let second = LoopbackServer::start([placed(&segment.id, 3, 5, 20, 8, b"good")])
            .await
            .unwrap();
        let provider = |server: &LoopbackServer, priority| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            let config = PoolConfig {
                max_connections: 1,
                min_connections: 0,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(5),
            };
            Provider {
                pool: Pool::with_own_downloads(endpoint, config).unwrap(),
                key: format!("p{priority}"),
                name: String::new(),
                priority,
                backbone: None,
            }
        };
        let client = Client::new([provider(&first, 0), provider(&second, 1)]);
        let direct = Direct {
            client: &client,
            source: None,
            meter: None,
        };
        assert_eq!(fetch(&direct, &segment, 8, None).await.unwrap(), b"good");
        let expect = Expect::exact(8, 4).with_number(segment.number);
        let (probe, data) = check::fetch(&direct, &segment, Some(expect), true, None).await;
        assert!(matches!(probe, Probe::Present));
        assert_eq!(data.unwrap(), "good");
        assert_eq!((first.body_commands(), second.body_commands()), (2, 2));
        let client = Client::new([provider(&first, 0)]);
        let direct = Direct {
            client: &client,
            ..direct
        };
        let (probe, data) = check::fetch(&direct, &segment, Some(expect), false, None).await;
        assert!(matches!(probe, Probe::Present));
        assert_eq!(data.unwrap(), "nope");
        assert_eq!(first.body_commands(), 3);
    }

    fn encrypt_cbc(key: &Key, iv: [u8; BLOCK], plain: &[u8]) -> Vec<u8> {
        let mut data = plain.to_vec();
        let padded = data.len().next_multiple_of(BLOCK);
        data.resize(padded, 0xAA);
        let mut prev = iv;
        for block in data.chunks_mut(BLOCK) {
            for (x, p) in block.iter_mut().zip(prev) {
                *x ^= p;
            }
            let b: &mut Array<u8, aes::cipher::consts::U16> =
                block.try_into().expect("whole block");
            match key {
                Key::Aes128(k) => aes::Aes128::new(&Array(*k)).encrypt_block(b),
                Key::Aes256(k) => aes::Aes256::new(&Array(*k)).encrypt_block(b),
            }
            prev.copy_from_slice(block);
        }
        data
    }

    struct TestArticles {
        bodies: HashMap<String, (u64, Vec<u8>)>,
        reads: Mutex<Vec<String>>,
    }

    impl TestArticles {
        fn new() -> Self {
            Self {
                bodies: HashMap::new(),
                reads: Mutex::new(Vec::new()),
            }
        }

        fn insert(&mut self, id: impl Into<String>, begin: u64, data: Vec<u8>) {
            self.bodies.insert(id.into(), (begin, data));
        }

        fn reads(&self) -> Vec<String> {
            self.reads.lock().unwrap().clone()
        }

        fn clear_reads(&self) {
            self.reads.lock().unwrap().clear();
        }
    }

    impl Articles for TestArticles {
        fn stat<'a>(&'a self, id: &'a str) -> ArticleFuture<'a, ()> {
            let ok = self.bodies.contains_key(id);
            Box::pin(async move { if ok { Ok(()) } else { Err(NntpError::NotFound) } })
        }

        fn body<'a>(&'a self, id: &'a str, expect: Option<Expect>) -> ArticleFuture<'a, RawBytes> {
            let entry = self.bodies.get(id).cloned();
            self.reads.lock().unwrap().push(id.to_owned());
            Box::pin(async move {
                let Some((begin, data)) = entry else {
                    return Err(NntpError::NotFound);
                };
                if let Some(expect) = expect {
                    assert_eq!(
                        expect.offset,
                        Some(begin),
                        "article {id} requested at wrong posted offset"
                    );
                }
                Ok(RawBytes::from(data))
            })
        }
    }

    fn make_part(
        store: &mut TestArticles,
        prefix: &str,
        offset: u64,
        volume_bytes: &[u8],
        seg_sizes: &[usize],
        data: ByteRange,
    ) -> FilePart {
        let mut items = Vec::with_capacity(seg_sizes.len());
        let mut at = 0usize;
        for (i, &size) in seg_sizes.iter().enumerate() {
            let id = format!("{prefix}-{i}");
            let begin = offset + at as u64;
            store.insert(id.clone(), begin, volume_bytes[at..at + size].to_vec());
            items.push(Segment {
                id,
                size: u32::try_from(size).unwrap(),
                number: None,
                fallbacks: vec![],
            });
            at += size;
        }
        assert_eq!(at, volume_bytes.len());
        FilePart {
            segments: Segments {
                items,
                sizes_trusted: true,
                ..Segments::default()
            },
            offset,
            data,
            split_after: false,
            proof: None,
        }
    }

    fn mp4_bytes(mdat_size: u32) -> Vec<u8> {
        let mut plain = vec![0x11u8; 144];
        plain[0..8].copy_from_slice(&boxes(&[(24, b"ftyp")]));
        plain[24..32].copy_from_slice(&boxes(&[(40, b"free")]));
        // 16-byte extended header at offset 64..80 (crosses slice 0 -> slice 1 -> slice 2).
        plain[64..72].copy_from_slice(&boxes(&[(1, b"moov")]));
        plain[72..80].copy_from_slice(&48u64.to_be_bytes());
        plain[112..120].copy_from_slice(&boxes(&[(mdat_size, b"mdat")]));
        plain
    }

    /// Splits a 144-byte plaintext across three encrypted slices with non-zero skips,
    /// mixed AES-256 / AES-128 / repeated keys, non-zero volume offsets, extra trailing
    /// ciphertext, and an off-block-grid part split inside slice 2.
    fn sliced_mp4_fixture(plain: &[u8]) -> (TestArticles, FileMeta, Vec<u8>) {
        assert_eq!(plain.len(), 144);
        let mut store = TestArticles::new();

        let key0 = Key::Aes256([1; 32]);
        let iv0 = [11; BLOCK];
        let mut p0 = vec![0x55; 5];
        p0.extend_from_slice(&plain[0..70]);
        let mut c0 = encrypt_cbc(&key0, iv0, &p0);
        // Trailing ciphertext beyond `crypt.size.next_multiple_of(BLOCK)` (80 -> 96).
        c0.extend_from_slice(&[0xCC; 16]);
        let mut vol0 = vec![0x22; 32];
        vol0.extend_from_slice(&c0);
        // Two 64-byte segments starting at volume offset 100; ciphertext lives at 132..228.
        let seg0_body = vol0[0..64].to_vec();
        let part0 = make_part(
            &mut store,
            "s0",
            100,
            &vol0,
            &[64, 64],
            ByteRange {
                start: 132,
                end: 228,
            },
        );

        let key1 = Key::Aes128([2; 16]);
        let iv1 = [22; BLOCK];
        let mut p1 = vec![0x66; 11];
        p1.extend_from_slice(&plain[70..74]);
        let c1 = encrypt_cbc(&key1, iv1, &p1);
        assert_eq!(c1.len(), 16);
        let part1 = make_part(
            &mut store,
            "s1",
            0,
            &c1,
            &[16],
            ByteRange { start: 0, end: 16 },
        );

        let iv2 = [33; BLOCK];
        let mut p2 = vec![0x77; 3];
        p2.extend_from_slice(&plain[74..144]);
        let c2 = encrypt_cbc(&key0, iv2, &p2);
        assert_eq!(c2.len(), 80);
        // Split slice 2's ciphertext across two parts off the 16-byte block grid.
        let mut vol2a = vec![0x33; 7];
        vol2a.extend_from_slice(&c2[..29]);
        let part2a = make_part(
            &mut store,
            "s2a",
            0,
            &vol2a,
            &[36],
            ByteRange { start: 7, end: 36 },
        );
        let mut vol2b = c2[29..].to_vec();
        vol2b.extend_from_slice(&[0x44; 9]);
        let part2b = make_part(
            &mut store,
            "s2b",
            50,
            &vol2b,
            &[30, 30],
            ByteRange {
                start: 50,
                end: 101,
            },
        );

        let meta = FileMeta::Sliced(SlicedFile {
            slices: vec![
                Slice {
                    parts: vec![part0],
                    crypt: Crypt {
                        key: key0.clone(),
                        iv: iv0,
                        size: 75,
                    },
                    skip: 5,
                },
                Slice {
                    parts: vec![part1],
                    crypt: Crypt {
                        key: key1,
                        iv: iv1,
                        size: 15,
                    },
                    skip: 11,
                },
                Slice {
                    parts: vec![part2a, part2b],
                    crypt: Crypt {
                        key: key0,
                        iv: iv2,
                        size: 73,
                    },
                    skip: 3,
                },
            ],
        });
        (store, meta, seg0_body)
    }

    #[tokio::test]
    async fn sliced_sound_mp4_walks_across_slices_skips_and_boundary_headers() {
        let (store, meta, seg0_body) = sliced_mp4_fixture(&mp4_bytes(32));
        assert_eq!(meta.size(), 144);

        for name in ["clip.mp4", "clip.M4V", "clip.mov"] {
            store.clear_reads();
            assert_eq!(
                walk(&store, &meta, name, None).await,
                Structure::Sound,
                "{name}"
            );
            assert!(
                store.reads().iter().any(|id| id == "s0-0"),
                "without head, segment 0 is fetched"
            );
        }
        assert_eq!(
            walk(&store, &meta, "clip.mkv", None).await,
            Structure::Unrecognized
        );

        // Pre-seeded `head` reuses flat segment 0 without re-fetching it.
        store.clear_reads();
        assert_eq!(
            walk(&store, &meta, "clip.mp4", Some(seg0_body.clone())).await,
            Structure::Sound
        );
        let reads = store.reads();
        assert!(
            !reads.iter().any(|id| id == "s0-0"),
            "head prevented fetching flat segment 0: {reads:?}"
        );
        assert!(
            reads.iter().any(|id| id == "s1-0") && reads.iter().any(|id| id == "s2b-1"),
            "later slices were still fetched: {reads:?}"
        );

        // A wrong-length `head` is ignored and segment 0 is fetched normally.
        store.clear_reads();
        assert_eq!(
            walk(&store, &meta, "clip.mp4", Some(vec![0; 3])).await,
            Structure::Sound
        );
        assert!(store.reads().iter().any(|id| id == "s0-0"));

        // A leading empty-data part shifts `spans[0].base` to 1; `head` belongs to flat
        // segment 0 and must not be reused as flat segment 1 even when their sizes match.
        let mut shifted = meta.clone();
        let FileMeta::Sliced(file) = &mut shifted else {
            unreachable!()
        };
        file.slices[0].parts.insert(
            0,
            FilePart {
                segments: Segments {
                    items: vec![Segment {
                        id: "empty-0".to_owned(),
                        size: 64,
                        number: None,
                        fallbacks: vec![],
                    }],
                    sizes_trusted: true,
                    ..Segments::default()
                },
                offset: 0,
                data: ByteRange { start: 0, end: 0 },
                split_after: false,
                proof: None,
            },
        );
        store.clear_reads();
        assert_eq!(
            walk(&store, &shifted, "clip.mp4", Some(vec![0xFF; 64])).await,
            Structure::Sound
        );
        assert!(
            store.reads().iter().any(|id| id == "s0-0"),
            "shifted base=1 span must fetch its own first segment"
        );
    }

    #[tokio::test]
    async fn sliced_damaged_mp4_in_later_slice_confirms_and_clears_evidence() {
        // Bad box size in slice 2 (offset 112 claims 999 bytes past EOF).
        let (store, damaged, _) = sliced_mp4_fixture(&mp4_bytes(999));
        let found = walk(&store, &damaged, "clip.mp4", None).await;
        assert_eq!(
            found,
            Structure::Damaged {
                offset: 112,
                size: 999,
            }
        );

        let src = source(&damaged);
        let Verdict::First(defect) = judge(None, &found, src, 100, 50) else {
            panic!("expected first sighting");
        };
        assert_eq!(defect.source, src);
        assert_eq!(defect.offset, 112);
        assert_eq!(defect.size, 999);
        assert_eq!(
            judge(Some(defect), &found, src, 149, 50),
            Verdict::Wait(defect)
        );
        assert_eq!(
            judge(Some(defect), &found, src, 150, 50),
            Verdict::Confirm(defect)
        );

        // Replacement with a sound sliced file clears stored evidence.
        let (sound_store, sound, _) = sliced_mp4_fixture(&mp4_bytes(32));
        let sound_found = walk(&sound_store, &sound, "clip.mp4", None).await;
        assert_eq!(sound_found, Structure::Sound);
        assert_eq!(
            judge(Some(defect), &sound_found, source(&sound), 200, 50),
            Verdict::Clear
        );

        // Truncated 64-bit extended header spanning across a slice boundary at EOF.
        let mut trunc_store = TestArticles::new();
        let mut header_tail = [0x11; 36];
        header_tail[0..8].copy_from_slice(&boxes(&[(24, b"ftyp")]));
        // 12-byte truncated extended header at offset 24..36 (6 bytes in slice 0, 6 in slice 1).
        header_tail[24..32].copy_from_slice(&boxes(&[(1, b"mdat")]));
        header_tail[32..36].copy_from_slice(&[0, 0, 0, 1]);
        let key = Key::Aes256([8; 32]);
        let iv_a = [1; BLOCK];
        let mut a_plain = vec![0x99; 2];
        a_plain.extend_from_slice(&header_tail[0..30]);
        let a_cipher = encrypt_cbc(&key, iv_a, &a_plain);
        let a_part = make_part(
            &mut trunc_store,
            "ta",
            0,
            &a_cipher,
            &[32],
            ByteRange { start: 0, end: 32 },
        );
        let iv_b = [2; BLOCK];
        let mut b_plain = vec![0x88; 7];
        b_plain.extend_from_slice(&header_tail[30..36]);
        let b_cipher = encrypt_cbc(&key, iv_b, &b_plain);
        let b_part = make_part(
            &mut trunc_store,
            "tb",
            0,
            &b_cipher,
            &[16],
            ByteRange { start: 0, end: 16 },
        );
        let trunc_meta = FileMeta::Sliced(SlicedFile {
            slices: vec![
                Slice {
                    parts: vec![a_part],
                    crypt: Crypt {
                        key: key.clone(),
                        iv: iv_a,
                        size: 32,
                    },
                    skip: 2,
                },
                Slice {
                    parts: vec![b_part],
                    crypt: Crypt {
                        key,
                        iv: iv_b,
                        size: 13,
                    },
                    skip: 7,
                },
            ],
        });
        assert_eq!(
            walk(&trunc_store, &trunc_meta, "clip.mp4", None).await,
            Structure::Damaged {
                offset: 24,
                size: 1,
            }
        );
    }

    #[tokio::test]
    async fn invalid_or_untrusted_sliced_layouts_are_unrecognized() {
        let (store, base, _) = sliced_mp4_fixture(&mp4_bytes(32));

        let empty = FileMeta::Sliced(SlicedFile { slices: vec![] });
        assert!(Bytes::new(&store, &empty).is_none());
        assert_eq!(
            walk(&store, &empty, "clip.mp4", None).await,
            Structure::Unrecognized
        );

        let mutations: [SliceEdit; 10] = [
            ("untrusted later slice", |f| {
                f.slices[2].parts[1].segments.sizes_trusted = false;
            }),
            ("skip equals BLOCK", |f| f.slices[0].skip = 16),
            ("empty slice (crypt.size == skip)", |f| {
                f.slices[1].crypt.size = u64::from(f.slices[1].skip);
            }),
            ("skip exceeds crypt.size", |f| {
                f.slices[1].crypt.size = u64::from(f.slices[1].skip) - 1;
            }),
            ("ciphertext shorter than padded crypt.size", |f| {
                f.slices[1].crypt.size = 17;
            }),
            ("data.start before part.offset", |f| {
                f.slices[0].parts[0].data.start = f.slices[0].parts[0].offset - 1;
            }),
            ("inverted data range", |f| {
                let p = &mut f.slices[0].parts[0];
                p.data.end = p.data.start - 1;
            }),
            ("data.end past segment span", |f| {
                f.slices[2].parts[1].data.end = 111;
            }),
            ("part offset overflow", |f| {
                let p = &mut f.slices[2].parts[0];
                p.offset = u64::MAX - 4;
                p.data = ByteRange {
                    start: u64::MAX - 4,
                    end: u64::MAX,
                };
            }),
            ("crypt.size next_multiple_of overflow", |f| {
                f.slices[0].crypt.size = u64::MAX;
            }),
        ];
        for (label, mutate) in mutations {
            let mut bad = base.clone();
            let FileMeta::Sliced(file) = &mut bad else {
                unreachable!()
            };
            mutate(file);
            assert!(Bytes::new(&store, &bad).is_none(), "{label}");
            assert_eq!(
                walk(&store, &bad, "clip.mp4", None).await,
                Structure::Unrecognized,
                "{label}"
            );
        }

        // Multipart edge cases: zero plaintext and next_multiple_of overflow.
        let part = base.file_parts()[0].clone();
        for bad_size in [0, u64::MAX] {
            let multi = FileMeta::Multipart(MultipartFile {
                parts: vec![part.clone()],
                crypt: Some(Crypt {
                    key: Key::Aes256([1; 32]),
                    iv: [0; BLOCK],
                    size: bad_size,
                }),
            });
            assert!(Bytes::new(&store, &multi).is_none(), "multipart {bad_size}");
        }
    }

    #[test]
    fn source_invalidates_on_classifier_and_layout_or_crypt_changes() {
        assert_eq!(CLASSIFIER, 3);
        let (_, base, _) = sliced_mp4_fixture(&mp4_bytes(32));
        let base_source = source(&base);

        // Same posted runs as plain or single-chain Multipart produce distinct sources.
        let plain_parts: Vec<FilePart> = base.file_parts().into_iter().cloned().collect();
        let plain_multi = FileMeta::Multipart(MultipartFile {
            parts: plain_parts.clone(),
            crypt: None,
        });
        let crypt_multi = FileMeta::Multipart(MultipartFile {
            parts: plain_parts,
            crypt: Some(Crypt {
                key: Key::Aes256([1; 32]),
                iv: [11; BLOCK],
                size: 144,
            }),
        });
        assert_ne!(source(&plain_multi), base_source);
        assert_ne!(source(&crypt_multi), base_source);
        assert_ne!(source(&plain_multi), source(&crypt_multi));

        // Unencrypted Nzb and Multipart layouts keep the v2 FNV-1a hash so upgrading
        // does not reset their stored evidence.
        let v2_source = |meta: &FileMeta| -> i64 {
            let mut h = Fnv::new();
            h.write(&[2]);
            for r in meta.runs() {
                h.part_v2(r.segments, r.offset, r.data.start, r.data.end, r.proof);
            }
            h.0.cast_signed()
        };
        let nzb = FileMeta::Nzb(infinidysk_core::NzbFile {
            segments: plain_multi.segment_lists()[0].clone(),
            proof: None,
        });
        assert_eq!(source(&plain_multi), v2_source(&plain_multi));
        assert_eq!(source(&nzb), v2_source(&nzb));
        assert_ne!(source(&base), v2_source(&base));

        let changes: [SliceEdit; 8] = [
            ("source number changed", |f| {
                f.slices[0].parts[0].segments.items[0].number = std::num::NonZeroU32::new(3);
            }),
            ("skip changed", |f| f.slices[0].skip += 1),
            ("iv changed", |f| f.slices[1].crypt.iv[0] ^= 1),
            ("key bytes changed", |f| {
                f.slices[0].crypt.key = Key::Aes256([9; 32]);
            }),
            ("key algorithm changed", |f| {
                f.slices[0].crypt.key = Key::Aes128([1; 16]);
            }),
            ("crypt size changed", |f| f.slices[2].crypt.size -= 1),
            ("slice boundary changed", |f| {
                let moved = f.slices[2].parts.remove(0);
                f.slices[1].parts.push(moved);
            }),
            ("sizes_trusted changed", |f| {
                f.slices[0].parts[0].segments.sizes_trusted = false;
            }),
        ];
        for (label, mutate) in changes {
            let mut altered = base.clone();
            let FileMeta::Sliced(file) = &mut altered else {
                unreachable!()
            };
            mutate(file);
            assert_ne!(source(&altered), base_source, "{label}");
        }

        // Recording missing/corrupt segment indices must not invalidate `source`.
        let mut probed = base;
        let FileMeta::Sliced(file) = &mut probed else {
            unreachable!()
        };
        file.slices[0].parts[0].segments.missing.push(0);
        file.slices[2].parts[1].segments.corrupt.push(1);
        assert_eq!(source(&probed), base_source);

        // Evidence from an older classifier / source does not confirm and clears on
        // Unrecognized.
        let old = Defect {
            source: base_source.wrapping_add(1),
            offset: 112,
            size: 999,
            seen_at: 0,
        };
        assert!(matches!(
            judge(
                Some(old),
                &Structure::Damaged {
                    offset: 112,
                    size: 999,
                },
                base_source,
                100,
                50,
            ),
            Verdict::First(d) if d.source == base_source
        ));
        assert_eq!(
            judge(Some(old), &Structure::Unrecognized, base_source, 100, 50),
            Verdict::Clear
        );
    }

    #[tokio::test]
    async fn omitted_container_headers_use_posted_identity_and_do_not_reuse_old_evidence() {
        use infinidysk_core::BlobId;
        use infinidysk_nntp::{Body, Client, RepairKey};
        let nzb = BlobId::new();
        let mut first = boxes(&[(16, b"ftyp")]);
        first.resize(16, 0);
        let mut second = boxes(&[(16, b"moov")]);
        second.resize(16, 0);
        let key = Key::Aes256([5; 32]);
        let iv = [6; BLOCK];
        let mut sliced_plain = vec![0x42; 3];
        sliced_plain.extend_from_slice(&boxes(&[(16, b"ftyp")]));
        sliced_plain.resize(19, 0);
        sliced_plain.extend_from_slice(&boxes(&[(11, b"moov")]));
        sliced_plain.resize(30, 0);
        let sliced_cipher = encrypt_cbc(&key, iv, &sliced_plain);
        assert_eq!(sliced_cipher.len(), 32);
        let client = Client::new([]);
        client.set_repairs(Box::new(move |key| {
            let RepairKey::Omitted(key) = key else {
                return None;
            };
            if key.nzb != nzb
                || key.generation != 0
                || key.set != [7; 16]
                || key.range
                    != (ByteRange {
                        start: 100,
                        end: 116,
                    })
            {
                return None;
            }
            let data = if key.file == [1; 16] {
                first.clone()
            } else if key.file == [2; 16] {
                second.clone()
            } else if key.file == [3; 16] {
                sliced_cipher[..16].to_vec()
            } else if key.file == [4; 16] {
                sliced_cipher[16..32].to_vec()
            } else {
                return None;
            };
            Some(Box::pin(async move {
                Ok(Some(Body {
                    announced: data.len() as u64,
                    data: data.into(),
                    offset: 100,
                    file_size: 200,
                    part: Some(2),
                    total: Some(3),
                }))
            }))
        }));
        let articles = crate::check::Direct {
            client: &client,
            source: Some((nzb, 0)),
            meter: None,
        };
        let part = |file: u8| FilePart {
            segments: Segments {
                items: vec![Segment {
                    id: String::new(),
                    size: 16,
                    number: None,
                    fallbacks: vec![],
                }],
                sizes_trusted: true,
                ..Segments::default()
            },
            offset: 100,
            data: ByteRange {
                start: 100,
                end: 116,
            },
            split_after: true,
            proof: Some(Par2Proof {
                set_id: Some([7; 16]),
                file_id: [file; 16],
                file_length: 200,
                slice_size: 4,
                slice_md5: vec![],
                slice_crc32: vec![],
                file_md5: [3; 16],
                md5_16k: [4; 16],
            }),
        };
        let mut meta = FileMeta::Multipart(MultipartFile {
            parts: vec![part(1), part(2)],
            crypt: None,
        });
        assert_eq!(
            walk(&articles, &meta, "source.mp4", None).await,
            Structure::Sound
        );
        let check = crate::first_check(&articles, &meta, "source.mp4", None, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(check.status.state, infinidysk_db::HealthState::Healthy);

        // Omitted segments inside a sliced encrypted file also resolve by PAR2 identity
        // and pass both structure walk and first_check.
        let sliced = FileMeta::Sliced(SlicedFile {
            slices: vec![Slice {
                parts: vec![part(3), part(4)],
                crypt: Crypt {
                    key: key.clone(),
                    iv,
                    size: 30,
                },
                skip: 3,
            }],
        });
        assert_eq!(
            walk(&articles, &sliced, "source.mp4", None).await,
            Structure::Sound
        );
        let sliced_check = crate::first_check(&articles, &sliced, "source.mp4", None, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sliced_check.status.state,
            infinidysk_db::HealthState::Healthy
        );
        let same_runs_sliced = FileMeta::Sliced(SlicedFile {
            slices: vec![Slice {
                parts: vec![part(1), part(2)],
                crypt: Crypt { key, iv, size: 30 },
                skip: 3,
            }],
        });
        assert_ne!(
            source(&same_runs_sliced),
            source(&meta),
            "encryption and slicing are part of the source identity"
        );
        let prior = source(&meta);
        let FileMeta::Multipart(file) = &mut meta else {
            unreachable!()
        };
        file.parts[1].proof.as_mut().unwrap().file_id = [9; 16];
        assert_ne!(source(&meta), prior);
        let old = Defect {
            source: prior,
            offset: 16,
            size: 4,
            seen_at: 0,
        };
        assert_eq!(
            judge(
                Some(old),
                &Structure::Inconclusive(String::new()),
                source(&meta),
                100,
                50
            ),
            Verdict::Keep(old)
        );
        assert!(matches!(
            judge(
                Some(old),
                &Structure::Damaged {
                    offset: 16,
                    size: 4
                },
                source(&meta),
                100,
                50
            ),
            Verdict::First(_)
        ));
        let FileMeta::Multipart(file) = &mut meta else {
            unreachable!()
        };
        file.parts[1].proof.as_mut().unwrap().file_id = [2; 16];
        file.parts[0].offset = u64::MAX - 4;
        file.parts[0].data = ByteRange {
            start: u64::MAX - 4,
            end: u64::MAX,
        };
        assert!(Bytes::new(&articles, &meta).is_none());
        let opts = crate::check::Options {
            percent: 100,
            tolerant: false,
            concurrency: 2,
            proven: false,
        };
        assert!(matches!(
            crate::check::run(&articles, &mut meta, "source.mp4", &opts)
                .await
                .0,
            crate::check::Outcome::Inconclusive(infinidysk_nntp::Error::Repair(_))
        ));
    }

    fn boxes(list: &[(u32, &[u8; 4])]) -> Vec<u8> {
        list.iter()
            .flat_map(|(size, kind)| size.to_be_bytes().into_iter().chain(kind.iter().copied()))
            .collect()
    }

    #[test]
    fn box_sizes_must_fit_the_file() {
        let ftyp = boxes(&[(24, b"ftyp")]);
        assert_eq!(step(&ftyp, 0, 100, true), Step::Next(24));
        assert_eq!(step(&ftyp, 0, 24, true), Step::End);
        assert_eq!(
            step(&boxes(&[(0, b"mdat")]), 24, 100, false),
            Step::End,
            "runs to EOF"
        );
        assert_eq!(
            step(&boxes(&[(4, b"moov")]), 24, 100, false),
            Step::Damaged(4),
            "under its header"
        );
        assert_eq!(
            step(&boxes(&[(77, b"moov")]), 24, 100, false),
            Step::Damaged(77),
            "past EOF"
        );
        assert_eq!(step(&boxes(&[(76, b"moov")]), 24, 100, false), Step::End);
        assert_eq!(
            step(&boxes(&[(24, b"moov")]), 0, 100, true),
            Step::Unrecognized,
            "no ftyp"
        );
        assert_eq!(
            step(&[0, 0, 0, 9, 0, 1, 2, 3], 24, 100, false),
            Step::Unrecognized,
            "binary kind"
        );
        assert_eq!(
            step(&[0, 0], 98, 100, false),
            Step::Unrecognized,
            "trailing bytes"
        );
        let mut large = boxes(&[(1, b"mdat")]);
        large.extend_from_slice(&(1u64 << 40).to_be_bytes());
        assert_eq!(step(&large, 24, 1 << 41, false), Step::Next(24 + (1 << 40)));
        assert_eq!(step(&large, 24, 1 << 30, false), Step::Damaged(1 << 40));
        assert_eq!(
            step(&large[..12], 24, 36, false),
            Step::Damaged(1),
            "cut extended size"
        );
        large[8..].copy_from_slice(&8u64.to_be_bytes());
        assert_eq!(
            step(&large, 24, 100, false),
            Step::Damaged(8),
            "under its extended header"
        );
    }

    #[test]
    fn confirms_only_the_same_defect_after_the_interval() {
        let found = Structure::Damaged { offset: 8, size: 4 };
        let first = Defect {
            offset: 8,
            size: 4,
            seen_at: 100,
            source: 1,
        };
        assert_eq!(judge(None, &found, 1, 100, 50), Verdict::First(first));
        assert_eq!(judge(Some(first), &found, 1, 149, 50), Verdict::Wait(first));
        assert_eq!(
            judge(Some(first), &found, 1, 150, 50),
            Verdict::Confirm(first)
        );
        let moved = Structure::Damaged { offset: 9, size: 4 };
        assert!(
            matches!(judge(Some(first), &moved, 1, 500, 50), Verdict::First(_)),
            "another defect"
        );
        assert!(
            matches!(judge(Some(first), &found, 2, 500, 50), Verdict::First(_)),
            "another source"
        );
        let failed = Structure::Inconclusive(String::new());
        assert_eq!(
            judge(Some(first), &failed, 1, 500, 50),
            Verdict::Keep(first)
        );
        assert_eq!(
            judge(Some(first), &Structure::Sound, 1, 500, 50),
            Verdict::Clear
        );
        assert_eq!(
            judge(Some(first), &Structure::Unrecognized, 2, 500, 50),
            Verdict::Clear
        );
        assert_eq!(judge(None, &failed, 1, 500, 50), Verdict::Nothing);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn mp4_step_makes_forward_progress_without_overflow(
            header in prop::collection::vec(any::<u8>(), 0..=24),
            len in any::<u64>(),
            offset_frac in any::<u64>(),
            first in any::<bool>(),
        ) {
            let pos = if len == 0 { 0 } else { offset_frac % (len.saturating_add(1).max(1)) }.min(len);
            let outcome = step(&header, pos, len, first);
            if header.len() < 8 {
                prop_assert_eq!(outcome, Step::Unrecognized);
            } else if first && &header[4..8] != b"ftyp" {
                prop_assert_eq!(outcome, Step::Unrecognized);
            } else if let Step::Next(next) = outcome {
                prop_assert!(next > pos && next < len);
            }
        }
    }
}
