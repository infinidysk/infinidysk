use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;

/// Upper bound on one decoded article; real articles are around 1 MiB.
pub const MAX_DECODED_LEN: usize = 32 * 1024 * 1024;

static LIVE_ARTICLE_BYTES: AtomicU64 = AtomicU64::new(0);
static DECODING_ARTICLE_BYTES: AtomicU64 = AtomicU64::new(0);

/// Backing heap bytes held by all completed decoded article [`Bytes`] currently alive in
/// the process, counted once per physical buffer regardless of how many caches, readers or
/// responses hold clones.
#[must_use]
pub fn live_article_bytes() -> u64 {
    LIVE_ARTICLE_BYTES.load(Ordering::Relaxed)
}

/// Backing heap bytes currently held by in-flight yEnc decode buffers before completion.
#[must_use]
pub fn decoding_article_bytes() -> u64 {
    DECODING_ARTICLE_BYTES.load(Ordering::Relaxed)
}

#[cfg(test)]
static TRACKED_CAPACITIES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, usize>>,
> = std::sync::LazyLock::new(Default::default);

/// Returns the original `Vec::capacity()` of a buffer wrapped by [`track_article_bytes`].
#[cfg(test)]
pub(crate) fn tracked_capacity_of(bytes: &Bytes) -> Option<usize> {
    TRACKED_CAPACITIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(bytes.as_ptr() as usize))
        .copied()
}

struct TrackedArticle {
    data: Vec<u8>,
    bytes: u64,
    counter: &'static AtomicU64,
}

impl AsRef<[u8]> for TrackedArticle {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for TrackedArticle {
    fn drop(&mut self) {
        #[cfg(test)]
        {
            TRACKED_CAPACITIES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&(self.data.as_ptr() as usize));
        }
        self.counter.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// Wraps a decoded article buffer in [`Bytes`] so its backing heap capacity is counted once
/// in [`live_article_bytes`] until the last clone or slice drops.
#[must_use]
pub fn track_article_bytes(data: Vec<u8>) -> Bytes {
    track_into(data, &LIVE_ARTICLE_BYTES)
}

fn track_into(data: Vec<u8>, counter: &'static AtomicU64) -> Bytes {
    let bytes = data.capacity() as u64;
    if bytes == 0 {
        return Bytes::new();
    }
    #[cfg(test)]
    {
        TRACKED_CAPACITIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(data.as_ptr() as usize, data.capacity());
    }
    counter.fetch_add(bytes, Ordering::Relaxed);
    Bytes::from_owner(TrackedArticle {
        data,
        bytes,
        counter,
    })
}

/// In-flight decode buffer whose heap capacity is tracked in `counter` until dropped or
/// transferred to a tracked [`Bytes`] via [`Self::take_bytes`].
pub(crate) struct DecodingBuffer {
    data: Vec<u8>,
    tracked: u64,
    decoding: &'static AtomicU64,
    live: &'static AtomicU64,
}

impl Default for DecodingBuffer {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            tracked: 0,
            decoding: &DECODING_ARTICLE_BYTES,
            live: &LIVE_ARTICLE_BYTES,
        }
    }
}

impl DecodingBuffer {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self::with_counters(capacity, &DECODING_ARTICLE_BYTES, &LIVE_ARTICLE_BYTES)
    }

    fn with_counters(
        capacity: usize,
        decoding: &'static AtomicU64,
        live: &'static AtomicU64,
    ) -> Self {
        let mut buf = Self {
            data: Vec::with_capacity(capacity),
            tracked: 0,
            decoding,
            live,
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

    /// Moves the decoded buffer into a tracked [`Bytes`] without double-counting.
    pub(crate) fn take_bytes(&mut self) -> Bytes {
        let data = std::mem::take(&mut self.data);
        let tracked = std::mem::replace(&mut self.tracked, 0);
        if tracked != 0 {
            self.decoding.fetch_sub(tracked, Ordering::Relaxed);
        }
        track_into(data, self.live)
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
    /// Size of the whole file from `=ybegin size=`.
    pub file_size: u64,
    /// One-based part number, for multipart posts.
    pub part: Option<u32>,
    /// Number of parts the file was posted in, from `=ybegin total=`.
    pub total: Option<u32>,
    /// Bytes the yEnc headers announce: the `=ypart` span, or `=ybegin size=` for a
    /// single-part article. It can differ from `data`'s length on posts SABnzbd keeps.
    pub announced: u64,
}

/// What the caller's layout says about an article, checked against its yEnc headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Expect {
    /// Zero-based offset the article must be posted at.
    pub offset: u64,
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
            offset,
            min_len: 0,
            max_len: u32::MAX,
        }
    }

    /// Posted at `offset` with exactly `len` bytes.
    #[must_use]
    pub const fn exact(offset: u64, len: u32) -> Self {
        Self {
            offset,
            min_len: len,
            max_len: len,
        }
    }

    /// Posted at `offset` with at least `len` bytes: the last segment of a layout whose
    /// last size is a claim.
    #[must_use]
    pub const fn at_least(offset: u64, len: u32) -> Self {
        Self {
            offset,
            min_len: len,
            max_len: u32::MAX,
        }
    }

    /// Whether an article posted at `offset` holding `len` bytes is the one expected.
    #[must_use]
    pub fn admits(&self, offset: u64, len: u64) -> bool {
        offset == self.offset && (u64::from(self.min_len)..=u64::from(self.max_len)).contains(&len)
    }

    /// Whether a body is the one expected.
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
                    return Some(Self::exact(start, size));
                }
                if segment.id.is_empty() || at <= data.start || start >= data.end {
                    return None;
                }
                Some(if at >= data.end {
                    let need = u32::try_from(data.end - start).unwrap_or(size);
                    Self::at_least(start, need)
                } else {
                    Self::exact(start, size)
                })
            })
            .collect()
    }
}

/// Where a provider's copy of an article is posted, when that is not where the caller's
/// layout expects it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    /// Zero-based offset from `=ypart begin=`, or 0 for a single-part article.
    pub offset: u64,
    /// Bytes the headers announce.
    pub len: u64,
    /// Bytes that decoded, when the article was read to its end.
    pub decoded: Option<u64>,
    /// `=ybegin size=`.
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

pub fn crc_field(line: &[u8], key: &[u8]) -> Option<u32> {
    u32::from_str_radix(raw_field(line, key)?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_expects_exact_articles_except_the_end_of_untrusted_data() {
        let segment = |id: &str, size| infinidysk_core::Segment {
            id: id.into(),
            size,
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
    }

    #[test]
    fn tracked_article_counts_backing_buffer_once_across_clones_and_slices() {
        static LIVE: AtomicU64 = AtomicU64::new(0);
        let buf = Vec::with_capacity(4096);
        let expected = buf.capacity() as u64;
        let mut buf = buf;
        buf.extend_from_slice(b"hello world");

        let body = track_into(buf, &LIVE);
        assert_eq!(LIVE.load(Ordering::Relaxed), expected);

        let clone = body.clone();
        let slice = body.slice(0..5);
        assert_eq!(LIVE.load(Ordering::Relaxed), expected);

        drop(body);
        assert_eq!(LIVE.load(Ordering::Relaxed), expected);
        drop(clone);
        assert_eq!(LIVE.load(Ordering::Relaxed), expected);
        drop(slice);
        assert_eq!(LIVE.load(Ordering::Relaxed), 0);

        let empty = track_into(Vec::new(), &LIVE);
        assert!(empty.is_empty());
        assert_eq!(LIVE.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn decoding_buffer_tracks_growth_handoff_and_abandonment() {
        static DECODING: AtomicU64 = AtomicU64::new(0);
        static LIVE: AtomicU64 = AtomicU64::new(0);

        let mut buf = DecodingBuffer::with_counters(1024, &DECODING, &LIVE);
        let initial = DECODING.load(Ordering::Relaxed);
        assert!(initial >= 1024);

        buf.with(|v| v.resize(8192, 7));
        let grown = DECODING.load(Ordering::Relaxed);
        assert!(grown >= 8192);

        let bytes = buf.take_bytes();
        assert_eq!(DECODING.load(Ordering::Relaxed), 0);
        assert_eq!(LIVE.load(Ordering::Relaxed), grown);
        drop(buf);
        assert_eq!(DECODING.load(Ordering::Relaxed), 0);
        drop(bytes);
        assert_eq!(LIVE.load(Ordering::Relaxed), 0);

        // Abandoned decode buffer releases its tracked capacity on drop.
        {
            let mut abandoned = DecodingBuffer::with_counters(2048, &DECODING, &LIVE);
            abandoned.with(|v| v.extend_from_slice(&[1_u8; 4096]));
            assert!(DECODING.load(Ordering::Relaxed) >= 4096);
        }
        assert_eq!(DECODING.load(Ordering::Relaxed), 0);
    }
}
