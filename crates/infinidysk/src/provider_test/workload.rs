//! The test articles a provider test downloads. The public test NZB gives the corpus:
//! unique segments of a typical declared size. A job walks one reproducible shuffled
//! order of it, so providers tested in sequence get articles no earlier provider got
//! while the corpus lasts. A set of articles is kept aside for STAT checks and is never
//! downloaded as a timed BODY.
//!
//! First use in a job does not prove that the provider's cache is cold: other users of
//! the public test NZB may have fetched the same articles.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use infinidysk_queue::nzb::Nzb;

/// SABnzbd's public 10 GB test NZB. Only this index is fetched up front: about 1.5 MB
/// for about 15,000 segments. A job requests the articles one by one as it needs them.
pub(super) const MANIFEST: &str = "https://sabnzbd.org/tests/test_download_10GB.nzb";
/// Largest test NZB accepted: 4,194,304 bytes.
pub(super) const MANIFEST_MAX: usize = 4 << 20;
/// A test article's declared size is within this many percent of the median. This
/// leaves out each file's short last segment. Library imports never use this rule.
const SIZE_SPREAD_PERCENT: u64 = 5;
/// At most this many articles are kept aside for STAT checks.
const STAT_POOL: usize = 64;

/// One test article and its declared size from the NZB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Article {
    /// Message-id without angle brackets.
    pub id: String,
    /// Declared size in bytes; at least 1, as the NZB parser drops other sizes.
    pub bytes: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CorpusError {
    #[error("the test NZB has no articles")]
    Empty,
}

/// The unique test articles of the test NZB, in NZB order.
#[derive(Debug)]
pub struct Corpus {
    articles: Box<[Article]>,
    median_bytes: u32,
}

impl Corpus {
    /// Unique segments of `nzb` with a declared size within [`SIZE_SPREAD_PERCENT`] of
    /// the median. A message-id listed twice keeps its larger declared size, so its
    /// byte reservation stays safe.
    pub fn from_nzb(nzb: Nzb) -> Result<Self, CorpusError> {
        Self::from_segments(
            nzb.files
                .into_iter()
                .flat_map(|f| f.segments)
                .map(|s| Article {
                    id: s.id,
                    bytes: s.bytes,
                }),
        )
    }

    pub(super) fn from_segments(
        segments: impl IntoIterator<Item = Article>,
    ) -> Result<Self, CorpusError> {
        let mut unique: Vec<Article> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for article in segments {
            if article.bytes == 0 || article.id.is_empty() {
                continue;
            }
            match index.entry(article.id.clone()) {
                Entry::Occupied(at) => {
                    let kept = &mut unique[*at.get()];
                    kept.bytes = kept.bytes.max(article.bytes);
                }
                Entry::Vacant(slot) => {
                    slot.insert(unique.len());
                    unique.push(article);
                }
            }
        }
        let mut sizes: Vec<u32> = unique.iter().map(|a| a.bytes).collect();
        sizes.sort_unstable();
        // The lower median, so the result never depends on averaging two sizes.
        let median_bytes = *sizes
            .get(sizes.len().saturating_sub(1) / 2)
            .ok_or(CorpusError::Empty)?;
        let median = u64::from(median_bytes);
        let articles: Box<[Article]> = unique
            .into_iter()
            .filter(|a| u64::from(a.bytes).abs_diff(median) * 100 <= median * SIZE_SPREAD_PERCENT)
            .collect();
        // The median article itself always passes the filter.
        debug_assert!(!articles.is_empty());
        Ok(Self {
            articles,
            median_bytes,
        })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.articles.len()
    }

    /// Median declared size of the unique segments, before the size filter.
    #[must_use]
    pub const fn median_bytes(&self) -> u32 {
        self.median_bytes
    }
}

/// One job's walk through the corpus: a shuffled order from `seed`, split into a small
/// STAT pool and the BODY order. The same corpus and seed always give the same walk.
#[derive(Debug)]
pub struct Workload {
    corpus: Arc<Corpus>,
    seed: u64,
    /// Indexes into the corpus.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the speed engine runs STAT checks once the worker API lands"
        )
    )]
    stat: Box<[usize]>,
    body: Box<[usize]>,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the speed engine runs STAT checks once the worker API lands"
        )
    )]
    next_stat: AtomicU64,
    next_body: AtomicU64,
}

impl Workload {
    #[must_use]
    pub fn new(corpus: Arc<Corpus>, seed: u64) -> Self {
        let mut order: Vec<usize> = (0..corpus.len()).collect();
        let mut rng = SplitMix64(seed);
        for i in (1..order.len()).rev() {
            order.swap(i, rng.below(i + 1));
        }
        // A quarter of a small corpus at most, so the BODY order is never empty.
        let body = order.split_off(STAT_POOL.min(order.len() / 4));
        Self {
            corpus,
            seed,
            stat: order.into_boxed_slice(),
            body: body.into_boxed_slice(),
            next_stat: AtomicU64::new(0),
            next_body: AtomicU64::new(0),
        }
    }

    /// A seed for a new job. Record it with the job's results.
    #[must_use]
    pub fn random_seed() -> u64 {
        uuid::Uuid::new_v4().as_u64_pair().0
    }

    #[must_use]
    pub const fn seed(&self) -> u64 {
        self.seed
    }

    /// A cursor for one provider. All cursors of a job share one position, so each
    /// provider continues where the last one stopped.
    #[must_use]
    pub fn cursor(self: &Arc<Self>) -> Cursor {
        Cursor {
            workload: Arc::clone(self),
            drawn: AtomicU64::new(0),
            repeats: AtomicU64::new(0),
        }
    }

    /// The article at draw `n` of `order`, and the number of full passes before it.
    fn at(&self, order: &[usize], n: u64) -> (&Article, u64) {
        // `order` is a slice, so its length fits in a u64. The BODY order is never
        // empty; the STAT order is checked by the caller.
        let len = order.len() as u64;
        let index = usize::try_from(n % len).expect("less than a slice length");
        (&self.corpus.articles[order[index]], n / len)
    }
}

/// One provider's draws from a job's [`Workload`]. Safe to share between the provider's
/// workers.
#[derive(Debug)]
pub struct Cursor {
    workload: Arc<Workload>,
    drawn: AtomicU64,
    repeats: AtomicU64,
}

/// A BODY article from a [`Cursor`].
#[derive(Debug, Clone, Copy)]
pub struct Draw<'a> {
    pub article: &'a Article,
    /// The job already handed this article out, to this provider or an earlier one. The
    /// provider may answer it from a cache.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the comparison stops on a repeat once it lands")
    )]
    pub repeat: bool,
}

/// How many BODY articles a provider drew, and how many of them were repeats.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Exposure {
    pub drawn: u64,
    pub repeats: u64,
}

impl Cursor {
    /// The next article for a STAT check, never one of the BODY order. `None` when the
    /// corpus is too small for a STAT pool. Wraps around the pool: a STAT downloads no
    /// article.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the speed engine runs STAT checks once the worker API lands"
        )
    )]
    pub fn next_stat(&self) -> Option<&Article> {
        let workload = &*self.workload;
        if workload.stat.is_empty() {
            return None;
        }
        let n = workload.next_stat.fetch_add(1, Ordering::Relaxed);
        Some(workload.at(&workload.stat, n).0)
    }

    /// The next article to download. After the BODY order runs out it starts over, and
    /// every later draw counts as a repeat.
    pub fn next_body(&self) -> Draw<'_> {
        let workload = &*self.workload;
        let n = workload.next_body.fetch_add(1, Ordering::Relaxed);
        let (article, laps) = workload.at(&workload.body, n);
        let repeat = laps > 0;
        self.drawn.fetch_add(1, Ordering::Relaxed);
        if repeat {
            self.repeats.fetch_add(1, Ordering::Relaxed);
        }
        Draw { article, repeat }
    }

    #[must_use]
    pub fn exposure(&self) -> Exposure {
        Exposure {
            drawn: self.drawn.load(Ordering::Relaxed),
            repeats: self.repeats.load(Ordering::Relaxed),
        }
    }
}

/// `SplitMix64`: a small generator whose output never changes between releases, so a
/// recorded seed always gives the same order.
struct SplitMix64(u64);

impl SplitMix64 {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number below `bound`, by multiply and shift. The bias is below `bound / 2^64`,
    /// far too small to matter for an order of at most a few million articles.
    fn below(&mut self, bound: usize) -> usize {
        let wide = u128::from(self.next()) * bound as u128;
        usize::try_from(wide >> 64).expect("less than bound, which is a usize")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use infinidysk_queue::nzb::{File, Segment};

    use super::*;

    fn article(id: &str, bytes: u32) -> Article {
        Article {
            id: id.to_owned(),
            bytes,
        }
    }

    fn corpus(count: usize) -> Arc<Corpus> {
        Arc::new(
            Corpus::from_segments((0..count).map(|i| article(&format!("a{i}@test"), 700_000)))
                .expect("a nonempty corpus"),
        )
    }

    #[test]
    fn the_corpus_drops_duplicates_and_untypical_sizes() {
        let segment = |id: &str, bytes, number| Segment {
            id: id.to_owned(),
            bytes,
            number,
        };
        let file = |segments| File {
            subject: String::new(),
            date: None,
            segments,
            gap: false,
        };
        let nzb = Nzb {
            meta: Vec::new(),
            files: vec![
                file(vec![
                    segment("a@x", 700_000, 1),
                    segment("b@x", 700_000, 2),
                    // A short last segment.
                    segment("c@x", 120_000, 3),
                ]),
                file(vec![
                    // Listed again with a larger size: the larger one is kept.
                    segment("a@x", 720_000, 1),
                    // 5% over the median still counts; just over it does not.
                    segment("d@x", 735_000, 2),
                    segment("e@x", 735_001, 3),
                    segment("f@x", 665_000, 4),
                    segment("g@x", 664_999, 5),
                ]),
            ],
        };
        let corpus = Corpus::from_nzb(nzb).expect("the corpus has articles");
        assert_eq!(corpus.median_bytes(), 700_000);
        assert_eq!(
            &*corpus.articles,
            &[
                article("a@x", 720_000),
                article("b@x", 700_000),
                article("d@x", 735_000),
                article("f@x", 665_000),
            ]
        );
    }

    #[test]
    fn a_corpus_without_articles_is_an_error() {
        assert_eq!(
            Corpus::from_segments([article("a@x", 0), article("", 700_000)]).err(),
            Some(CorpusError::Empty)
        );
    }

    #[test]
    fn the_generator_matches_published_splitmix64_output() {
        let mut rng = SplitMix64(0);
        assert_eq!(
            [rng.next(), rng.next(), rng.next()],
            [
                0xE220_A839_7B1D_CDAF,
                0x6E78_9E6A_A1B9_65F4,
                0x06C4_5D18_8009_454F
            ]
        );
    }

    fn walk(workload: &Arc<Workload>, draws: usize) -> Vec<String> {
        let cursor = workload.cursor();
        (0..draws)
            .map(|_| cursor.next_body().article.id.clone())
            .collect()
    }

    #[test]
    fn the_same_seed_gives_the_same_shuffled_order() {
        let corpus = corpus(1_000);
        let first = walk(&Arc::new(Workload::new(Arc::clone(&corpus), 7)), 936);
        assert_eq!(
            first,
            walk(&Arc::new(Workload::new(Arc::clone(&corpus), 7)), 936)
        );
        assert_ne!(
            first,
            walk(&Arc::new(Workload::new(Arc::clone(&corpus), 8)), 936)
        );
        let in_nzb_order: Vec<String> = corpus.articles[..936]
            .iter()
            .map(|a| a.id.clone())
            .collect();
        assert_ne!(first, in_nzb_order, "the order is shuffled");
    }

    #[test]
    fn stat_checks_and_providers_get_disjoint_articles() {
        let workload = Arc::new(Workload::new(corpus(1_000), 1025));
        let first = workload.cursor();
        let stat: HashSet<String> = (0..STAT_POOL)
            .map(|_| {
                first
                    .next_stat()
                    .expect("the corpus has a STAT pool")
                    .id
                    .clone()
            })
            .collect();
        assert_eq!(stat.len(), STAT_POOL);
        let mut bodies = HashSet::new();
        for _ in 0..500 {
            bodies.insert(first.next_body().article.id.clone());
        }
        // The next provider continues the same order.
        let second = workload.cursor();
        for _ in 0..436 {
            let draw = second.next_body();
            assert!(!draw.repeat);
            assert!(bodies.insert(draw.article.id.clone()), "a fresh article");
        }
        assert_eq!(bodies.len(), 936, "every BODY article once");
        assert!(bodies.is_disjoint(&stat), "no STAT article is downloaded");
        assert_eq!(
            (first.exposure(), second.exposure()),
            (
                Exposure {
                    drawn: 500,
                    repeats: 0
                },
                Exposure {
                    drawn: 436,
                    repeats: 0
                }
            )
        );
    }

    #[test]
    fn a_cursor_wraps_around_and_counts_the_repeats() {
        let workload = Arc::new(Workload::new(corpus(8), 3));
        let cursor = workload.cursor();
        // A quarter of 8 articles is kept for STAT checks.
        let first: Vec<_> = (0..6).map(|_| cursor.next_body()).collect();
        assert!(first.iter().all(|d| !d.repeat));
        let again = cursor.next_body();
        assert!(again.repeat);
        assert_eq!(again.article, first[0].article);
        assert_eq!(
            cursor.exposure(),
            Exposure {
                drawn: 7,
                repeats: 1
            }
        );
    }

    #[test]
    fn a_tiny_corpus_has_no_stat_pool_and_still_downloads() {
        let workload = Arc::new(Workload::new(corpus(1), 0));
        let cursor = workload.cursor();
        assert!(cursor.next_stat().is_none());
        assert_eq!(cursor.next_body().article.id, "a0@test");
        assert!(cursor.next_body().repeat);
    }
}
