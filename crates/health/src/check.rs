//! One check of one file: STAT a sample, BODY a few segments, and on a confirmed miss
//! census every segment and classify the damage.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::BuildHasher as _;

use bytes::Bytes;
use futures_util::{StreamExt as _, stream};
use infinidysk_core::media::{self, Exceeded};
use infinidysk_core::{BlobId, FileMeta, Par2Proof, Segment, repair::Omitted};
use infinidysk_nntp::{ArticleFuture, Articles, Client, Error as NntpError, Expect, Workload};

const MP4: &[&str] = &["mp4", "m4v", "mov"];
/// Random sampled segments decoded besides the first.
const RANDOM_BODIES: usize = 2;

pub enum Outcome {
    Healthy,
    /// Damage within the caps; the message describes it.
    Degraded(String),
    Missing(String),
    Inconclusive(NntpError),
}

pub struct Options {
    /// Share of segments probed, 1 to 100.
    pub percent: u8,
    pub tolerant: bool,
    pub concurrency: usize,
    /// Every segment answered STAT moments ago: only the BODY reads remain, and damage
    /// needs no census.
    pub proven: bool,
}

/// A routine check's own requests, outside any import's budget.
pub struct Direct<'a> {
    pub client: &'a Client,
    pub source: Option<(BlobId, i64)>,
    pub meter: Option<&'a infinidysk_core::trace::Probe>,
}

impl Articles for Direct<'_> {
    fn stat<'a>(&'a self, id: &'a str) -> ArticleFuture<'a, ()> {
        Box::pin(self.client.stat(id, Workload::Health, None))
    }

    fn body<'a>(&'a self, id: &'a str, expect: Option<Expect>) -> ArticleFuture<'a, Bytes> {
        Box::pin(async move {
            let body = self
                .client
                .body_with(id, Workload::Health, self.meter, None, expect)
                .await?;
            Ok(body.data)
        })
    }

    fn repair_source(&self) -> Option<(BlobId, i64)> {
        self.source
    }

    fn omitted<'a>(&'a self, key: &'a Omitted) -> ArticleFuture<'a, Bytes> {
        Box::pin(async move {
            if self.source != Some((key.nzb, key.generation)) {
                return Err(NntpError::NotFound);
            }
            self.client
                .repaired_omitted(key)
                .await?
                .map(|body| body.data)
                .ok_or(NntpError::NotFound)
        })
    }
}

#[derive(Debug)]
pub(super) enum Probe {
    Present,
    Missing,
    Corrupt,
    Misplaced,
    Inconclusive(NntpError),
}

impl Probe {
    const fn damaged(&self) -> bool {
        matches!(self, Self::Missing | Self::Corrupt | Self::Misplaced)
    }
}

/// Checks `meta` (of file `name`) and updates its missing/corrupt sets; `true` with the
/// outcome when the sets changed and the blob needs rewriting, and the decoded first
/// segment when it was read.
pub async fn run(
    articles: &dyn Articles,
    meta: &mut FileMeta,
    name: &str,
    opts: &Options,
) -> (Outcome, bool, Option<Vec<u8>>) {
    let (outcome, changed, head, _) = check_placement(articles, meta, name, opts).await;
    (outcome, changed, head)
}

/// Playback reports flat indices. Re-read them here against the current generation
/// before asking PAR2 to verify a conflict in a trusted layout.
pub(super) async fn check_placement(
    articles: &dyn Articles,
    meta: &mut FileMeta,
    name: &str,
    opts: &Options,
) -> (Outcome, bool, Option<Vec<u8>>, bool) {
    let (segments, old_missing, old_corrupt) = flatten(meta);
    let n = segments.len();
    let sample = media::sample(n, opts.percent);
    // Known holes are re-probed with BODY so a recovery is noticed.
    let mut bodies: BTreeSet<usize> = old_missing.union(&old_corrupt).copied().collect();
    bodies.extend(
        segments
            .iter()
            .enumerate()
            .filter_map(|(i, (s, _, _, _))| s.id.is_empty().then_some(i)),
    );
    if n > 0 {
        bodies.insert(0);
        for _ in 0..RANDOM_BODIES {
            let pick = random_below(sample.len() as u64);
            bodies.insert(sample[usize::try_from(pick).unwrap_or(0)]);
        }
    }
    let stats: Vec<usize> = sample
        .into_iter()
        .filter(|i| !opts.proven && !bodies.contains(i))
        .collect();
    let jobs: Vec<_> = bodies
        .iter()
        .map(|&i| (i, true))
        .chain(stats.into_iter().map(|i| (i, false)))
        .collect();
    let (mut results, head) = probe(articles, &segments, jobs, opts.concurrency).await;

    if !opts.proven && results.values().any(Probe::damaged) {
        let rest: Vec<_> = (0..n)
            .filter(|i| !results.contains_key(i))
            .map(|i| (i, false))
            .collect();
        results.extend(probe(articles, &segments, rest, opts.concurrency).await.0);
    }
    // Holes whose re-probe proved nothing stay recorded.
    let keep = |old: &BTreeSet<usize>, hit: fn(&Probe) -> bool| -> BTreeSet<usize> {
        results
            .iter()
            .filter(|(i, p)| hit(p) || (old.contains(i) && matches!(p, Probe::Inconclusive(_))))
            .map(|(&i, _)| i)
            .collect()
    };
    let missing = keep(&old_missing, |p| matches!(p, Probe::Missing));
    let misplaced = results.values().any(|p| matches!(p, Probe::Misplaced));
    let corrupt = keep(&old_corrupt, |p| {
        matches!(p, Probe::Corrupt | Probe::Misplaced)
    });
    let changed = missing != old_missing || corrupt != old_corrupt;
    let damaged: Vec<usize> = results
        .iter()
        .filter(|(_, p)| p.damaged())
        .map(|(&i, _)| i)
        .collect();
    let inconclusive = results.into_values().find_map(|p| match p {
        Probe::Inconclusive(e) => Some(e),
        _ => None,
    });
    if changed {
        store(meta, &missing, &corrupt);
    }
    let outcome = if !damaged.is_empty() {
        match classify(meta, name, opts.tolerant, &damaged, head.as_deref()) {
            Ok(message) => Outcome::Degraded(message),
            Err(message) => Outcome::Missing(message),
        }
    } else if let Some(error) = inconclusive {
        Outcome::Inconclusive(error)
    } else {
        Outcome::Healthy
    };
    (outcome, changed, head, misplaced)
}

/// Adds flat `missing`/`corrupt` indices to `meta`'s sets; `true` when they changed.
pub fn mark(meta: &mut FileMeta, missing: &[usize], corrupt: &[usize]) -> bool {
    let (_, mut all_missing, mut all_corrupt) = flatten(meta);
    let before = all_missing.len() + all_corrupt.len();
    all_missing.extend(missing);
    all_corrupt.extend(corrupt);
    let changed = all_missing.len() + all_corrupt.len() != before;
    if changed {
        store(meta, &all_missing, &all_corrupt);
    }
    changed
}

/// A segment, where its layout puts the article, whether its sizes are trusted, and its
/// file's PAR2 entry.
pub(super) type Placed<'a> = (&'a Segment, Option<Expect>, bool, Option<&'a Par2Proof>);

/// Every segment in file order, with the recorded missing and corrupt flat indices.
pub(super) fn flatten(meta: &FileMeta) -> (Vec<Placed<'_>>, BTreeSet<usize>, BTreeSet<usize>) {
    let (mut all, mut missing, mut corrupt) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    for run in meta.runs() {
        let (part, start, data, proof) = (run.segments, run.offset, run.data, run.proof);
        let base = all.len();
        // An index past its own run would name another run's article, or none.
        let flat = |i: &u32| part.holds(*i).then(|| base + *i as usize);
        missing.extend(part.missing.iter().filter_map(flat));
        corrupt.extend(part.corrupt.iter().filter_map(flat));
        // Invalid posted offsets are kept for the read to reject.
        let expects =
            Expect::for_layout(part, start, data, proof, matches!(meta, FileMeta::Nzb(_)));
        all.extend(
            part.items
                .iter()
                .zip(expects)
                .map(|(s, expect)| (s, expect, part.sizes_trusted, proof)),
        );
    }
    (all, missing, corrupt)
}

/// Writes flat `missing`/`corrupt` indices back into each part's own sets.
fn store(meta: &mut FileMeta, missing: &BTreeSet<usize>, corrupt: &BTreeSet<usize>) {
    let mut base = 0;
    for part in meta.segment_lists_mut() {
        let end = base + part.items.len();
        let local = |set: &BTreeSet<usize>| -> Vec<u32> {
            set.range(base..end)
                .filter_map(|i| u32::try_from(i - base).ok())
                .collect()
        };
        part.missing = local(missing);
        part.corrupt = local(corrupt);
        base = end;
    }
}

/// Runs `(index, body?)` probes; returns each result and the decoded first segment.
async fn probe(
    articles: &dyn Articles,
    segments: &[Placed<'_>],
    jobs: Vec<(usize, bool)>,
    concurrency: usize,
) -> (BTreeMap<usize, Probe>, Option<Vec<u8>>) {
    let mut runs = stream::iter(jobs)
        .map(|(i, body)| async move {
            let (segment, expect, trusted, proof) = segments[i];
            if body || segment.id.is_empty() {
                let (probe, data) = fetch(articles, segment, expect, trusted, proof).await;
                (i, probe, data.filter(|_| i == 0).map(|data| data.to_vec()))
            } else {
                (i, stat(articles, segment).await, None)
            }
        })
        .buffer_unordered(concurrency.max(1));
    let (mut results, mut head) = (BTreeMap::new(), None);
    while let Some((i, probe, data)) = runs.next().await {
        head = head.or(data);
        results.insert(i, probe);
    }
    (results, head)
}

pub(super) async fn stat(articles: &dyn Articles, segment: &Segment) -> Probe {
    match articles.stat(&segment.id).await {
        Ok(()) => Probe::Present,
        Err(NntpError::NotFound) => Probe::Missing,
        Err(e) => Probe::Inconclusive(e),
    }
}

/// BODY-reads `segment` as playback does: a copy posted where `expect` says is preferred.
/// With `trusted` sizes it is required, so a copy that fits nowhere is corrupt; without,
/// the provider's copy is what playback serves, so it is what the check judges.
pub(super) async fn fetch(
    articles: &dyn Articles,
    segment: &Segment,
    expect: Option<Expect>,
    trusted: bool,
    proof: Option<&Par2Proof>,
) -> (Probe, Option<Bytes>) {
    // An untrusted layout's guess is only a preference. Playback plays a copy, or a local
    // repair, that fits nowhere, so the check reads it again without the guess.
    let read = match articles.read(segment, expect, proof).await {
        Err(NntpError::Placement(_) | NntpError::Repair(_) | NntpError::Unresolved)
            if !trusted && expect.and_then(Expect::check).is_none() =>
        {
            match articles
                .read(segment, Some(Expect::compatibility()), proof)
                .await
            {
                Err(NntpError::NoRange(p)) => Ok(p.data),
                read => read,
            }
        }
        read => read,
    };
    let probe = match read {
        Ok(data) if trusted && data.len() != segment.size as usize => Probe::Corrupt,
        Ok(data) => return (Probe::Present, Some(data)),
        Err(NntpError::NotFound) => Probe::Missing,
        Err(NntpError::Placement(p))
            if trusted && p.agree && expect.is_some_and(|e| e.offset != p.offset) =>
        {
            Probe::Misplaced
        }
        Err(
            NntpError::CrcMismatch { .. }
            | NntpError::Yenc(_)
            | NntpError::TooLarge
            | NntpError::Placement(_),
        ) => Probe::Corrupt,
        Err(e) => Probe::Inconclusive(e),
    };
    (probe, None)
}

/// Whether confirmed damage at the sorted flat indices `damaged` is playable: `Ok` with a
/// description if so (`degraded`), `Err` with the reason it is not (`missing`).
fn classify(
    meta: &FileMeta,
    name: &str,
    tolerant: bool,
    damaged: &[usize],
    head: Option<&[u8]>,
) -> Result<String, String> {
    let total: usize = meta.segment_lists().iter().map(|p| p.items.len()).sum();
    let summary = format!("{} of {total} segments missing or corrupt", damaged.len());
    let FileMeta::Nzb(file) = meta else {
        return Err(format!("{summary} in a file stored inside archive volumes"));
    };
    if !tolerant {
        return Err(summary);
    }
    if !media::is_gap_tolerant(name) {
        return Err(format!("{summary}; this container cannot play past gaps"));
    }
    let items = &file.segments.items;
    let sizes: Vec<u64> = items.iter().map(|s| u64::from(s.size)).collect();
    match media::within_caps(damaged, &sizes) {
        Ok(()) => {}
        Err(Exceeded::First) => return Err(format!("{summary}, including the first")),
        Err(Exceeded::Run(run)) => return Err(format!("{summary}, {run} in a row")),
        Err(Exceeded::Count) => return Err(summary),
        Err(Exceeded::Bytes) => return Err(format!("{summary}, more than 2 % of the file")),
    }
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    let mut starts = Vec::with_capacity(items.len());
    let mut size = 0u64;
    for s in &sizes {
        starts.push(size);
        size += s;
    }
    let span = |i: usize| (starts[i], starts[i] + sizes[i]);
    if MP4.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        let Some((start, end)) = head.and_then(|h| mp4_index(h, size)) else {
            return Err(format!("{summary}; the MP4 index could not be located"));
        };
        if damaged
            .iter()
            .any(|&i| span(i).0 < end && span(i).1 > start)
        {
            return Err(format!("{summary}, including the MP4 index"));
        }
    }
    Ok(summary)
}

/// The byte range of an MP4's index (`moov`), from the file's first bytes `head`: the
/// `moov` box itself, or everything after `mdat` when the index trails the media.
fn mp4_index(head: &[u8], len: u64) -> Option<(u64, u64)> {
    let mut pos = 0u64;
    loop {
        let at = usize::try_from(pos).ok()?;
        let header = head.get(at..at.checked_add(8)?)?;
        let kind = &header[4..8];
        let size = match u32::from_be_bytes(header[..4].try_into().ok()?) {
            0 => len.checked_sub(pos)?,
            1 => u64::from_be_bytes(head.get(at + 8..at.checked_add(16)?)?.try_into().ok()?),
            s => u64::from(s),
        };
        if size < 8 {
            return None;
        }
        let end = pos.checked_add(size)?;
        match kind {
            b"moov" => return Some((pos, end)),
            b"mdat" => return Some((end.min(len), len)),
            _ => pos = end,
        }
    }
}

/// A random value in `0..bound`, for sampling and jitter.
pub fn random_below(bound: u64) -> u64 {
    std::hash::RandomState::new().hash_one(()) % bound.max(1)
}

#[cfg(test)]
mod tests {
    use infinidysk_core::NzbFile;

    use super::*;
    use infinidysk_core::Segments;

    /// A provider whose only copy of every article is another post's.
    struct Misplaced;

    impl Articles for Misplaced {
        fn stat<'a>(&'a self, _: &'a str) -> ArticleFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn body<'a>(&'a self, _: &'a str, expect: Option<Expect>) -> ArticleFuture<'a, Bytes> {
            Box::pin(async move {
                match expect.filter(|e| !e.is_compatibility()) {
                    Some(_) => Err(NntpError::Placement(Box::new(infinidysk_nntp::Placement {
                        offset: 0,
                        len: 900,
                        decoded: None,
                        file_size: 9000,
                        part: Some(1),
                        total: Some(9),
                        provider: 0,
                        providers: 1,
                        agree: true,
                    }))),
                    None => Ok(Bytes::from_static(&[1; 900])),
                }
            })
        }
    }

    #[tokio::test]
    async fn a_copy_that_fits_nowhere_is_corrupt_only_on_a_trusted_layout() {
        let segment = Segment {
            id: "a".into(),
            size: 1000,
            fallbacks: Vec::new(),
        };
        let expect = Some(Expect::exact(0, 1000));
        let (probe, _) = fetch(&Misplaced, &segment, expect, true, None).await;
        assert!(matches!(probe, Probe::Corrupt));
        let (probe, _) = fetch(
            &Misplaced,
            &segment,
            Some(Expect::exact(1000, 1000)),
            true,
            None,
        )
        .await;
        assert!(matches!(probe, Probe::Misplaced));
        // Playback serves the provider's copy of an untrusted layout, so the check does.
        let (probe, data) = fetch(&Misplaced, &segment, expect, false, None).await;
        assert!(matches!(probe, Probe::Present));
        assert_eq!(data.unwrap().len(), 900);
    }

    /// A local repair that is shorter than the layout's guess, and no provider copy.
    struct ShortRepair;

    impl Articles for ShortRepair {
        fn stat<'a>(&'a self, _: &'a str) -> ArticleFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }

        fn body<'a>(&'a self, _: &'a str, expect: Option<Expect>) -> ArticleFuture<'a, Bytes> {
            Box::pin(async move {
                match expect.filter(|e| !e.is_compatibility()) {
                    Some(_) => Err(NntpError::Repair(
                        "posted range differs from the requested article",
                    )),
                    None => Ok(Bytes::from_static(&[1; 900])),
                }
            })
        }
    }

    #[tokio::test]
    async fn a_repair_that_misses_an_untrusted_guess_is_still_checked() {
        let segment = Segment {
            id: "a".into(),
            size: 1000,
            fallbacks: Vec::new(),
        };
        let expect = Some(Expect::exact(0, 1000));
        let (probe, _) = fetch(&ShortRepair, &segment, expect, true, None).await;
        assert!(matches!(probe, Probe::Inconclusive(NntpError::Repair(_))));
        // Playback reads an untrusted layout's repair without the guess, so the check does.
        let (probe, data) = fetch(&ShortRepair, &segment, expect, false, None).await;
        assert!(matches!(probe, Probe::Present));
        assert_eq!(data.unwrap().len(), 900);
    }

    #[test]
    fn damage_indices_past_their_run_are_ignored() {
        let run = |missing| infinidysk_core::FilePart {
            segments: Segments {
                items: (0..2)
                    .map(|i| Segment {
                        id: format!("{missing:?}{i}"),
                        size: 1000,
                        fallbacks: Vec::new(),
                    })
                    .collect(),
                missing,
                ..Segments::default()
            },
            offset: 0,
            data: infinidysk_core::ByteRange {
                start: 0,
                end: 2000,
            },
            split_after: false,
            proof: None,
        };
        // Index 2 of the first run must not become the second run's first segment.
        let meta = FileMeta::Multipart(infinidysk_core::MultipartFile {
            parts: vec![run(vec![2, u32::MAX]), run(vec![0])],
            crypt: None,
        });
        let (all, missing, _) = flatten(&meta);
        assert_eq!(all.len(), 4);
        assert_eq!(missing.into_iter().collect::<Vec<_>>(), [2]);
    }

    fn file(n: usize) -> FileMeta {
        let items = (0..n)
            .map(|i| Segment {
                id: i.to_string(),
                size: 1000,
                fallbacks: Vec::new(),
            })
            .collect();
        FileMeta::Nzb(NzbFile {
            segments: Segments {
                items,
                ..Segments::default()
            },
            proof: None,
        })
    }

    #[test]
    fn classifies_damage_against_the_caps() {
        let f = file(1000);
        assert!(classify(&f, "a.mkv", true, &[5, 6, 7, 8], None).is_ok());
        assert!(
            classify(&f, "a.mkv", true, &[5, 6, 7, 8, 9], None).is_err(),
            "run of 5"
        );
        assert!(
            classify(&f, "a.mkv", true, &[0], None).is_err(),
            "first segment"
        );
        assert!(
            classify(&f, "a.avi", true, &[5], None).is_err(),
            "intolerant container"
        );
        assert!(
            classify(&f, "a.mkv", false, &[5], None).is_err(),
            "tolerance off"
        );
        let spread: Vec<usize> = (1..=21).map(|i| i * 40).collect();
        assert!(
            classify(&f, "a.mkv", true, &spread, None).is_err(),
            "over 2 %"
        );
        // moov box at bytes 32..2032 covers segments 0..=2.
        let mut head = vec![0, 0, 0, 32, b'f', b't', b'y', b'p'];
        head.resize(32, 0);
        head.extend_from_slice(&[0, 0, 0x07, 0xd0, b'm', b'o', b'o', b'v']);
        assert!(
            classify(&f, "a.mp4", true, &[2], Some(&head)).is_err(),
            "moov hit"
        );
        assert!(classify(&f, "a.mp4", true, &[3], Some(&head)).is_ok());
        assert!(
            classify(&f, "a.mp4", true, &[3], None).is_err(),
            "layout unknown"
        );
    }

    #[test]
    fn an_mp4_box_ending_past_the_offset_range_is_no_index() {
        let mut head = vec![0, 0, 0, 16, b'f', b't', b'y', b'p'];
        head.resize(16, 0);
        head.extend_from_slice(&[0, 0, 0, 1, b'm', b'o', b'o', b'v']);
        head.extend_from_slice(&u64::MAX.to_be_bytes());
        assert_eq!(mp4_index(&head, 1000), None);
    }

    #[test]
    fn stores_flat_holes_per_part() {
        let mut meta = file(10);
        store(&mut meta, &BTreeSet::from([2, 4]), &BTreeSet::from([7]));
        let (_, missing, corrupt) = flatten(&meta);
        assert_eq!(
            (missing, corrupt),
            (BTreeSet::from([2, 4]), BTreeSet::from([7]))
        );
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    fn mp4_head() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            prop::collection::vec(any::<u8>(), 0..=128),
            (prop::collection::vec(
                (
                    prop_oneof![Just(0u32), Just(1u32), 8u32..48u32],
                    prop_oneof![
                        Just(*b"ftyp"),
                        Just(*b"free"),
                        Just(*b"moov"),
                        Just(*b"mdat")
                    ],
                    prop::collection::vec(any::<u8>(), 0..=32),
                ),
                1..=6
            ),)
                .prop_map(|(boxes,)| {
                    let mut out = Vec::new();
                    for (size, kind, body) in boxes {
                        out.extend_from_slice(&size.to_be_bytes());
                        out.extend_from_slice(&kind);
                        out.extend_from_slice(&body);
                    }
                    out
                }),
        ]
    }

    proptest! {
        #[test]
        fn mp4_index_returns_ordered_range_without_panicking(
            head in mp4_head(),
            len in any::<u64>(),
        ) {
            if let Some((start, end)) = mp4_index(&head, len) {
                prop_assert!(start <= end);
            }
        }
    }
}
