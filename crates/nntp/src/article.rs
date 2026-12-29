use std::num::NonZeroU32;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;

use crate::Workload;

/// Upper bound on one decoded article; real articles are around 1 MiB.
pub const MAX_DECODED_LEN: usize = 32 * 1024 * 1024;
/// Shrink a finished decode buffer before handoff whenever unused capacity reaches this
/// threshold (16x larger than `DECODE_SLACK`, so normal articles never reallocate), ensuring
/// mis-announced or dynamically grown buffers do not pin megabytes of slack in readers,
/// memory cache, or disk write-behind queues.
const SHRINK_SLACK_BYTES: usize = 64 * 1024;

/// Decode buffers of stream and queue requests.
static DECODING_ARTICLE_BYTES: AtomicU64 = AtomicU64::new(0);
/// Decode buffers of routine health checks, kept apart so they do not count as
/// foreground work.
static DECODING_HEALTH_ARTICLE_BYTES: AtomicU64 = AtomicU64::new(0);

/// Backing heap bytes currently held by in-flight yEnc decode buffers before completion.
#[must_use]
pub fn decoding_article_bytes() -> u64 {
    DECODING_ARTICLE_BYTES
        .load(Ordering::Relaxed)
        .saturating_add(DECODING_HEALTH_ARTICLE_BYTES.load(Ordering::Relaxed))
}

/// [`decoding_article_bytes`] without routine health check requests.
#[must_use]
pub fn decoding_foreground_article_bytes() -> u64 {
    DECODING_ARTICLE_BYTES.load(Ordering::Relaxed)
}

const fn decoding_counter(workload: Workload) -> &'static AtomicU64 {
    match workload {
        Workload::Health => &DECODING_HEALTH_ARTICLE_BYTES,
        Workload::Stream | Workload::Queue => &DECODING_ARTICLE_BYTES,
    }
}

/// In-flight decode buffer whose heap capacity is tracked in `decoding` until dropped or
/// handed off as a standard `Vec`-backed [`Bytes`] via [`Self::take_bytes`].
///
/// Handing off a plain `Vec`-backed [`Bytes`] (instead of `Bytes::from_owner`) preserves
/// [`Bytes::is_unique`] and [`Bytes::try_into_mut`], which archive import trimming relies on.
pub(crate) struct DecodingBuffer {
    data: Vec<u8>,
    tracked: u64,
    decoding: &'static AtomicU64,
}

impl Default for DecodingBuffer {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            tracked: 0,
            decoding: &DECODING_ARTICLE_BYTES,
        }
    }
}

impl DecodingBuffer {
    pub(crate) fn with_capacity(capacity: usize, workload: Workload) -> Self {
        Self::with_counter(capacity, decoding_counter(workload))
    }

    fn with_counter(capacity: usize, decoding: &'static AtomicU64) -> Self {
        let mut buf = Self {
            data: Vec::with_capacity(capacity),
            tracked: 0,
            decoding,
        };
        buf.sync();
        buf
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.data
    }

    /// Runs `f` on the backing `Vec`, keeping the counter synchronized even on unwind.
    pub(crate) fn with<R>(&mut self, f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
        struct SyncOnDrop<'a>(&'a mut DecodingBuffer);
        impl Drop for SyncOnDrop<'_> {
            fn drop(&mut self) {
                self.0.sync();
            }
        }
        let guard = SyncOnDrop(self);
        f(&mut guard.0.data)
    }

    /// Releases the in-flight count and returns the backing buffer as a standard [`Bytes`].
    ///
    /// Shrinks over-allocated buffers with at least [`SHRINK_SLACK_BYTES`] of unused capacity
    /// so short or mis-announced bodies do not pin excess backing heap in readers, memory
    /// cache, or disk write-behind queues.
    pub(crate) fn take_bytes(&mut self) -> Bytes {
        let mut data = std::mem::take(&mut self.data);
        let tracked = std::mem::replace(&mut self.tracked, 0);
        if tracked != 0 {
            self.decoding.fetch_sub(tracked, Ordering::Relaxed);
        }
        if data.capacity().saturating_sub(data.len()) >= SHRINK_SLACK_BYTES {
            data.shrink_to_fit();
        }
        Bytes::from(data)
    }

    fn sync(&mut self) {
        let now = self.data.capacity() as u64;
        if now == self.tracked {
            return;
        }
        if now > self.tracked {
            self.decoding
                .fetch_add(now - self.tracked, Ordering::Relaxed);
        } else {
            self.decoding
                .fetch_sub(self.tracked - now, Ordering::Relaxed);
        }
        self.tracked = now;
    }
}

impl Drop for DecodingBuffer {
    fn drop(&mut self) {
        if self.tracked != 0 {
            self.decoding.fetch_sub(self.tracked, Ordering::Relaxed);
        }
    }
}

/// A decoded yEnc article body.
#[derive(Debug, Clone)]
pub struct Body {
    pub data: Bytes,
    /// Zero-based offset of `data` within the file.
    pub offset: u64,
    /// Size of the whole file from `=ybegin size=`, or `0` when absent.
    pub file_size: u64,
    /// One-based part number, for multipart posts.
    pub part: Option<u32>,
    /// Number of parts the file was posted in, from `=ybegin total=`.
    pub total: Option<u32>,
    /// Bytes the yEnc headers announce: the `=ypart` span, or `=ybegin size=` for a
    /// single-part article (`0` when `=ybegin size=` is absent). It can differ from
    /// `data`'s length on posts SABnzbd keeps.
    pub announced: u64,
}

/// What the caller's layout says about an article, checked against its yEnc headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Expect {
    /// Required source offset, absent when retrying an untrusted layout as posted.
    pub offset: Option<u64>,
    /// Original NZB segment number, used only to prefer a provider copy.
    pub number: Option<NonZeroU32>,
    /// A conflict already searched to exhaustion by this playback session.
    previous: Option<NonZeroU32>,
    /// Fewest bytes the article may hold.
    pub min_len: u32,
    /// Most bytes the article may hold.
    pub max_len: u32,
}

impl Expect {
    /// Posted at `offset`, any length.
    #[must_use]
    pub const fn at(offset: u64) -> Self {
        Self {
            offset: Some(offset),
            number: None,
            previous: None,
            min_len: 0,
            max_len: u32::MAX,
        }
    }

    /// Posted at `offset` with exactly `len` bytes.
    #[must_use]
    pub const fn exact(offset: u64, len: u32) -> Self {
        Self {
            offset: Some(offset),
            number: None,
            previous: None,
            min_len: len,
            max_len: len,
        }
    }

    /// Posted at `offset` with at least `len` bytes: the last segment of a layout whose
    /// last size is a claim.
    #[must_use]
    pub const fn at_least(offset: u64, len: u32) -> Self {
        Self {
            offset: Some(offset),
            number: None,
            previous: None,
            min_len: len,
            max_len: u32::MAX,
        }
    }

    #[must_use]
    pub const fn with_number(mut self, number: Option<NonZeroU32>) -> Self {
        self.number = number;
        self
    }

    /// Retain the number preference when the byte range was only a guess.
    #[must_use]
    pub fn as_posted(self) -> Option<Self> {
        Some(Self {
            offset: None,
            number: Some(self.number?),
            // A bounded search may have passed over a match posted elsewhere.
            previous: self.previous.filter(|_| self.offset.is_none()),
            min_len: 0,
            max_len: u32::MAX,
        })
    }

    #[must_use]
    pub fn after_search(mut self, part: NonZeroU32) -> Self {
        self.previous = Some(part);
        self
    }

    #[must_use]
    pub fn searched(self, part: Option<u32>) -> bool {
        self.previous.is_some_and(|p| Some(p.get()) == part)
    }

    /// An absent or unusable part leaves the decision to byte placement.
    #[must_use]
    pub fn conflicts(self, part: Option<u32>) -> bool {
        matches!((self.number, part.and_then(NonZeroU32::new)), (Some(a), Some(b)) if a != b)
    }

    /// Whether an article posted at `offset` holding `len` bytes is the one expected.
    #[must_use]
    pub fn admits(&self, offset: u64, len: u64) -> bool {
        self.offset.is_none_or(|expected| expected == offset)
            && (u64::from(self.min_len)..=u64::from(self.max_len)).contains(&len)
    }

    /// Check byte placement alone. Verified local repairs take priority over posted numbers.
    #[must_use]
    pub fn admits_body(&self, body: &Body) -> bool {
        self.admits(body.offset, body.data.len() as u64)
    }

    /// What each segment of a run posted from `offset` expects of its article, when a
    /// reader needs the posted bytes `data` of it.
    ///
    /// Trusted sizes are measured, so every article must be exactly where they put it.
    /// Untrusted sizes are claims: the expectation is the best guess and a caller only
    /// prefers a copy that fits it. There the segment holding the end of `data` needs
    /// only the bytes up to it, since the importer leaves the last size inexact. A
    /// segment outside `data`, or an omitted article, expects nothing.
    #[must_use]
    pub fn for_run(
        segments: &infinidysk_core::Segments,
        offset: u64,
        data: std::ops::Range<u64>,
    ) -> Vec<Option<Self>> {
        let mut at = offset;
        segments
            .items
            .iter()
            .map(|segment| {
                let (start, size) = (at, segment.size);
                at = at.saturating_add(u64::from(size));
                if segments.sizes_trusted {
                    return Some(Self::exact(start, size).with_number(segment.number));
                }
                if segment.id.is_empty() || at <= data.start || start >= data.end {
                    return None;
                }
                let bounds = if at >= data.end {
                    let need = u32::try_from(data.end - start).unwrap_or(size);
                    Self::at_least(start, need)
                } else {
                    Self::exact(start, size)
                };
                Some(bounds.with_number(segment.number))
            })
            .collect()
    }
}

/// Where a provider's copy of an article is posted, when that is not where the caller's
/// layout expects it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    /// Zero-based offset from `=ypart` (or 0 for a single-part article).
    pub offset: u64,
    /// Bytes the headers announce.
    pub len: u64,
    /// Bytes that decoded, when the article was read to its end.
    pub decoded: Option<u64>,
    /// `=ybegin size=`, or `0` when absent.
    pub file_size: u64,
    pub part: Option<u32>,
    pub total: Option<u32>,
    /// The provider that served the copy these fields describe, as in
    /// [`crate::ProviderStats::id`].
    pub provider: u16,
    /// Providers whose copy disagreed with the layout.
    pub providers: u16,
    /// Every disagreeing copy was posted at the same place with the same length.
    pub agree: bool,
}

/// Value of `key=` in a `=y…` header line. Stops at `name=`, which is always last and
/// may contain spaces.
fn raw_field<'a>(line: &'a [u8], key: &[u8]) -> Option<&'a str> {
    let value = line
        .trim_ascii_end()
        .split(|&b| b == b' ')
        .take_while(|token| !token.starts_with(b"name="))
        .find_map(|token| token.strip_prefix(key)?.strip_prefix(b"="))?;
    std::str::from_utf8(value).ok()
}

pub fn field<T: FromStr>(line: &[u8], key: &[u8]) -> Option<T> {
    raw_field(line, key)?.parse().ok()
}

/// Parses a hexadecimal CRC-32 field from a `=yend` trailer line.
///
/// Accepts up to 64-bit hex values (1–16 hex digits, plus arbitrary leading zeros) and
/// keeps the low 32 bits so wide CRCs emitted by some posters are still verified, matching
/// SABnzbd's 64-bit truncation. Unparseable or >64-bit values return `None` (treated by
/// framing as no posted CRC).
#[must_use]
pub fn crc_field(line: &[u8], key: &[u8]) -> Option<u32> {
    #[allow(clippy::cast_possible_truncation)] // Keeps the low 32 bits of up to 64-bit CRCs.
    u64::from_str_radix(raw_field(line, key)?, 16)
        .ok()
        .map(|value| value as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_decodes_are_not_foreground_decodes() {
        let health = decoding_counter(Workload::Health);
        assert!(std::ptr::eq(
            health,
            &raw const DECODING_HEALTH_ARTICLE_BYTES
        ));
        for workload in [Workload::Stream, Workload::Queue] {
            assert!(std::ptr::eq(
                decoding_counter(workload),
                &raw const DECODING_ARTICLE_BYTES
            ));
        }
    }

    #[test]
    fn a_run_expects_exact_articles_except_the_end_of_untrusted_data() {
        let segment = |id: &str, size| infinidysk_core::Segment {
            id: id.into(),
            size,
            number: None,
            fallbacks: Vec::new(),
        };
        let mut run = infinidysk_core::Segments {
            items: vec![
                segment("a", 10),
                segment("", 10),
                segment("c", 10),
                segment("d", 10),
            ],
            sizes_trusted: true,
            ..Default::default()
        };
        let exact = |at| Some(Expect::exact(at, 10));
        assert_eq!(
            Expect::for_run(&run, 100, 105..125),
            [exact(100), exact(110), exact(120), exact(130)]
        );
        run.sizes_trusted = false;
        assert_eq!(
            Expect::for_run(&run, 100, 105..125),
            [exact(100), None, Some(Expect::at_least(120, 5)), None],
            "an omitted article and the segments past the data expect nothing"
        );
        assert_eq!(
            Expect::for_run(&run, 0, 0..40)[3],
            Some(Expect::at_least(30, 10))
        );
    }

    #[test]
    fn fields_stop_at_name() {
        let line = b"=ybegin part=2 line=128 size=15 name=a size=9 b.bin\r\n";
        assert_eq!(field::<u64>(line, b"size"), Some(15));
        assert_eq!(field::<u32>(line, b"part"), Some(2));
        assert_eq!(
            crc_field(b"end size=5 pcrc32=0aBc\r\n", b"pcrc32"),
            Some(0xabc)
        );
        assert_eq!(crc_field(b"end size=5 pcrc32=0aBc\r\n", b"crc32"), None);
        // 9-to-16-digit hex CRCs (including sign-extended 64-bit values and leading zeros)
        // keep their low 32 bits, matching SABnzbd.
        assert_eq!(
            crc_field(b"end size=5 pcrc32=ffffffffdeadbeef\r\n", b"pcrc32"),
            Some(0xdead_beef)
        );
        assert_eq!(
            crc_field(b"end size=5 crc32=100000001\r\n", b"crc32"),
            Some(0x0000_0001)
        );
        assert_eq!(
            crc_field(
                b"end size=5 pcrc32=000000000000000000deadbeef\r\n",
                b"pcrc32"
            ),
            Some(0xdead_beef)
        );
        // Empty, non-hex, and >64-bit non-zero values return None; leading `+` still parses
        // like `u32::from_str_radix` so signed tokens do not silently disable CRC checking.
        assert_eq!(crc_field(b"end size=5 pcrc32=\r\n", b"pcrc32"), None);
        assert_eq!(
            crc_field(b"end size=5 pcrc32=+deadbeef\r\n", b"pcrc32"),
            Some(0xdead_beef)
        );
        assert_eq!(
            crc_field(b"end size=5 pcrc32=0xdeadbeef\r\n", b"pcrc32"),
            None
        );
        assert_eq!(
            crc_field(b"end size=5 pcrc32=10000000000000000\r\n", b"pcrc32"),
            None
        );
    }

    #[test]
    fn decoding_buffer_tracks_growth_handoff_and_abandonment() {
        static DECODING: AtomicU64 = AtomicU64::new(0);

        let mut buf = DecodingBuffer::with_counter(1024, &DECODING);
        let initial = DECODING.load(Ordering::Relaxed);
        assert!(initial >= 1024);

        buf.with(|v| v.resize(8192, 7));
        let grown = DECODING.load(Ordering::Relaxed);
        assert!(grown >= 8192);

        let bytes = buf.take_bytes();
        assert_eq!(DECODING.load(Ordering::Relaxed), 0);
        assert!(bytes.is_unique(), "handoff must preserve Bytes::is_unique");
        assert_eq!(bytes.try_into_mut().unwrap().capacity() as u64, grown);
        drop(buf);
        assert_eq!(DECODING.load(Ordering::Relaxed), 0);

        // Abandoned decode buffer releases its tracked capacity on drop.
        {
            let mut abandoned = DecodingBuffer::with_counter(2048, &DECODING);
            abandoned.with(|v| v.extend_from_slice(&[1_u8; 4096]));
            assert!(DECODING.load(Ordering::Relaxed) >= 4096);
        }
        assert_eq!(DECODING.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn decoding_buffer_shrinks_oversized_short_body_without_reallocating_normal_parts() {
        static DECODING: AtomicU64 = AtomicU64::new(0);
        const PART_LEN: usize = 786_432;
        const SLACK: usize = 4096;

        // Short body inside a 1 MiB pre-allocation shrinks before handoff.
        let mut short = DecodingBuffer::with_counter(1024 * 1024, &DECODING);
        short.with(|v| v.extend_from_slice(&[5_u8; 1024]));
        let bytes = short.take_bytes();
        assert_eq!(DECODING.load(Ordering::Relaxed), 0);
        assert_eq!(bytes.len(), 1024);
        assert!(bytes.is_unique(), "shrunk handoff must preserve is_unique");
        let shrunk_cap = bytes.try_into_mut().unwrap().capacity();
        assert!(
            shrunk_cap < 64 * 1024,
            "expected short body to release 1 MiB preallocation, got capacity {shrunk_cap}"
        );

        // Half-full (51%) buffer inside a 4 MiB pre-allocation also shrinks instead of
        // retaining ~2x backing capacity in memory cache or disk write queues.
        let half_len = 2 * 1024 * 1024 + 4096;
        let mut half = DecodingBuffer::with_counter(4 * 1024 * 1024, &DECODING);
        half.with(|v| v.resize(half_len, 6));
        let half_bytes = half.take_bytes();
        let half_cap = half_bytes.try_into_mut().unwrap().capacity();
        assert!(
            half_cap - half_len < SHRINK_SLACK_BYTES,
            "expected >50%-full buffer to release ~2 MiB slack, got capacity {half_cap}"
        );

        // Normal full-sized part with small slack keeps its exact allocation (no copy).
        let mut normal = DecodingBuffer::with_counter(PART_LEN + SLACK, &DECODING);
        normal.with(|v| v.resize(PART_LEN, 9));
        let normal_bytes = normal.take_bytes();
        assert_eq!(
            normal_bytes.try_into_mut().unwrap().capacity(),
            PART_LEN + SLACK
        );
    }
}
