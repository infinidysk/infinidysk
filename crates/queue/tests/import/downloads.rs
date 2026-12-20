//! Import traffic at the loopback provider. Always check before VFS readback.
use std::collections::HashMap;

use super::{
    Article, ItemId, JobStatus, LoopbackServer, fixture, noisy_mkv, nzb, nzb_segments, post,
    published, rar4_set, rar5_set, read_clip, repost_range, run, set_fixture_a_bin, setup,
    sevenzip,
};

const ARTICLE: usize = 100_000; // Longer than the head and tail kept together.
const VOLUMES: usize = 3;
const PARTS: usize = 8;
const LACKS: &str = "NZB lacks segments";

/// A cheaper layout is fine. A healthy volume cannot subsidize a scan of another one.
#[derive(Default)]
pub(super) struct Budget {
    limits: HashMap<String, usize>,
    bytes: usize,
    duplicates: usize,
}

impl Budget {
    /// Initial header followed by one pass over the NZB listing, repeats included.
    pub(super) fn measured(listed: &[Article]) -> Self {
        let mut budget = Self::default();
        budget.allow(&listed[0]);
        for a in listed {
            budget.allow(a);
        }
        budget
    }

    pub(super) fn allow(&mut self, a: &Article) {
        let n = self.limits.entry(a.message_id.clone()).or_default();
        if *n > 0 {
            self.duplicates += a.wire.len();
        }
        *n += 1;
        self.bytes += a.wire.len();
    }

    pub(super) fn check(
        &self,
        label: &str,
        server: &LoopbackServer,
        posted_bytes: usize,
        stats: usize,
    ) {
        let counts = server.body_counts();
        let bodies = server.body_commands();
        let wire = server.total_wire_bytes();
        let repeated = server.duplicate_wire_bytes();
        let stat = server.stat_commands();
        let share = 1000 * wire / posted_bytes;
        let max_bodies = self.limits.values().sum::<usize>();
        assert!(
            bodies <= max_bodies
                && counts
                    .iter()
                    .all(|(id, n)| *n <= self.limits.get(id).copied().unwrap_or(0))
                && wire <= self.bytes
                && repeated <= self.duplicates
                && stat <= stats,
            "{label}: {bodies}/{max_bodies} BODY, {stat}/{stats} STAT, {wire}/{} encoded bytes ({}.{}% of post), \
             {repeated}/{} repeated bytes, requests {counts:?}, limits {:?}",
            self.bytes,
            share / 10,
            share % 10,
            self.duplicates,
            self.limits,
        );
    }
}

#[derive(Debug, Clone, Copy)]
enum Change {
    Clean,
    UnevenMiddle,
    SmallerSize,
    LargerSize,
    ExtraPartClaimed,
    WrongNzbBytes,
    RepeatOne,
    RepeatAll,
    MissingMiddleTail,
    MissingFinalTail,
    OmittedTail,
}

#[derive(Debug, Clone, Copy)]
enum Format {
    Rar5,
    Rar4,
    SevenZip,
    Split,
}

impl Format {
    fn volumes(self, video: &[u8]) -> Vec<(String, Vec<u8>)> {
        match self {
            // Obfuscated names force identification by signature.
            Self::Rar5 => rar5_set("a.mkv", video, VOLUMES)
                .into_iter()
                .enumerate()
                .map(|(i, data)| (format!("q{i}x7k2m9p4w"), data))
                .collect(),
            Self::Rar4 => rar4_set("a.mkv", video, video.len() / VOLUMES, 0x30, false)
                .into_iter()
                .zip(["a.rar", "a.r00", "a.r01"])
                .map(|(data, name)| (name.to_owned(), data))
                .collect(),
            Self::SevenZip | Self::Split => {
                let (name, data) = if matches!(self, Self::SevenZip) {
                    ("a.7z", sevenzip(&[("a.mkv", video)]))
                } else {
                    ("a.mkv", video.to_vec())
                };
                data.chunks(data.len().div_ceil(VOLUMES))
                    .enumerate()
                    .map(|(i, part)| (format!("{name}.{:03}", i + 1), part.to_vec()))
                    .collect()
            }
        }
    }
}

/// Change one yEnc field, leaving the NZB sizes and decoded spans intact.
fn change_claim(a: &mut Article, key: &str, value: usize) {
    let end = a.wire.iter().position(|&b| b == b'\n').unwrap();
    let header = std::str::from_utf8(&a.wire[..end]).unwrap();
    let start = header.find(key).unwrap() + key.len();
    let stop = start + header[start..].find(' ').unwrap();
    a.wire.splice(start..stop, value.to_string().bytes());
}

async fn check(format: Format, parts: usize, change: Change, failure: Option<&str>) {
    let label = format!("{format:?} {change:?} ({parts} articles per volume)");
    // Leave room for archive headers in the last article of each volume.
    let video = noisy_mkv(1025, VOLUMES * (parts * ARTICLE - 5000));
    let files = format.volumes(&video);
    assert_eq!(files.len(), VOLUMES);
    let mut posted_bytes = 0;
    let mut posted = Vec::new();
    for (i, (name, data)) in files.iter().enumerate() {
        let mut articles = post(&format!("v{i}"), name, data, ARTICLE);
        assert_eq!(articles.len(), parts);
        if i == 1 && matches!(change, Change::UnevenMiddle) {
            // Move just one boundary. Both ends of the volume still fit a uniform split.
            let boundary = 3 * ARTICLE + 2000;
            repost_range(&mut articles, data, 2, 2 * ARTICLE..boundary);
            repost_range(&mut articles, data, 3, boundary..4 * ARTICLE);
        }
        // Keep the complete original post as the denominator, even on a miss.
        let mut sizes: Vec<_> = articles.iter().map(|a| a.wire.len()).collect();
        posted_bytes += sizes.iter().sum::<usize>();
        if matches!(change, Change::WrongNzbBytes) {
            sizes.fill(1);
        }
        for a in &mut articles {
            match change {
                Change::SmallerSize => change_claim(a, "size=", data.len() - 1),
                Change::LargerSize => change_claim(a, "size=", data.len() + 1),
                Change::ExtraPartClaimed => change_claim(a, "total=", parts + 1),
                _ => {}
            }
        }
        posted.push((name.as_str(), articles, sizes));
    }

    let mut budget = Budget::default();
    let mut served = Vec::new();
    let mut listing = Vec::new();
    for (i, (name, articles, sizes)) in posted.iter().enumerate() {
        let last = i + 1 == VOLUMES;
        let mut entries: Vec<_> = articles.iter().zip(sizes.iter().copied()).collect();
        let repeat =
            matches!(change, Change::RepeatAll) || (i == 1 && matches!(change, Change::RepeatOne));
        if repeat {
            entries.push(*entries.last().unwrap());
        }
        if i == 1 && matches!(change, Change::OmittedTail) {
            entries.pop();
        }
        let tail = entries.last().unwrap().0;
        let missing = (i == 1 && matches!(change, Change::MissingMiddleTail))
            || (last && matches!(change, Change::MissingFinalTail));
        served.extend(articles[..parts - usize::from(missing)].iter().cloned());

        budget.allow(&articles[0]);
        if i == 1 && matches!(change, Change::UnevenMiddle) {
            budget.allow(&articles[2]);
            budget.allow(&articles[3]);
        }
        if missing {
            // A 430 costs one command and no payload.
            budget.limits.insert(tail.message_id.clone(), 1);
        } else if !repeat || matches!(format, Format::Rar4 | Format::Rar5) {
            budget.allow(tail);
        }
        // Current ceiling: measure reads every listed entry again. Tighten when
        // it can reuse the first article and the layout probe.
        if repeat
            || matches!(change, Change::LargerSize)
            || (matches!(change, Change::SmallerSize) && matches!(format, Format::SevenZip))
        {
            for &(a, _) in &entries {
                budget.allow(a);
            }
            // RAR4 scans all closing headers. RAR5 and 7z need only the last one.
            if repeat && (last || matches!(format, Format::Rar4)) {
                budget.allow(tail);
            }
        }
        listing.push((*name, entries));
    }
    let xml = nzb_segments(listing);
    let (server, queue) = setup(served).await;
    let stats = if matches!(change, Change::MissingMiddleTail) {
        // The default sample skips the middle volume's tail after a split member.
        queue.update_rules(|r| r.check_percent = 100);
        VOLUMES * parts
    } else if failure.is_some() {
        0
    } else {
        5
    };
    let db = queue.db();
    let history = run(&queue, db, &xml).await;
    budget.check(&label, &server, posted_bytes, stats);
    if let Some(reason) = failure {
        assert_eq!(history.status, JobStatus::Failed, "{label}");
        assert!(
            history
                .fail_message
                .as_deref()
                .is_some_and(|s| s.contains(reason)),
            "{label}: {:?}",
            history.fail_message
        );
        assert!(
            db.children(ItemId::CONTENT).await.unwrap().is_empty(),
            "{label}"
        );
    } else {
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{label}: {:?}",
            history.fail_message
        );
        let (bytes, filled) = read_clip(&server, db).await;
        assert!(
            filled.is_empty() && bytes == video,
            "{label}: incorrect member or gaps"
        );
    }
}

#[tokio::test]
async fn more_articles_per_volume_do_not_cost_more_bodies() {
    for format in [Format::Rar5, Format::SevenZip, Format::Rar4, Format::Split] {
        for parts in [4, 16] {
            check(format, parts, Change::Clean, None).await;
        }
    }
}

#[tokio::test]
async fn uneven_middle_articles_read_back_even_when_both_ends_fit() {
    for format in [Format::SevenZip, Format::Rar5, Format::Rar4, Format::Split] {
        check(format, PARTS, Change::UnevenMiddle, None).await;
    }
}

#[tokio::test]
async fn repeated_tails_only_affect_the_volumes_that_list_them() {
    for format in [Format::Rar5, Format::SevenZip, Format::Rar4] {
        for change in [Change::RepeatOne, Change::RepeatAll] {
            check(format, PARTS, change, None).await;
        }
    }
}

#[tokio::test]
async fn wrong_size_and_part_count_are_independent() {
    check(Format::Rar5, PARTS, Change::WrongNzbBytes, None).await;
    check(Format::Rar5, PARTS, Change::SmallerSize, None).await;
    check(Format::Rar5, PARTS, Change::ExtraPartClaimed, None).await;
    check(Format::Rar5, PARTS, Change::LargerSize, Some(LACKS)).await;
    check(Format::SevenZip, PARTS, Change::SmallerSize, Some(LACKS)).await;
    check(Format::SevenZip, PARTS, Change::LargerSize, Some(LACKS)).await;
}

#[tokio::test]
async fn missing_and_omitted_rar5_tails_fail_without_a_full_read() {
    for change in [Change::MissingMiddleTail, Change::MissingFinalTail] {
        check(Format::Rar5, PARTS, change, Some("Missing articles")).await;
    }
    check(Format::Rar5, PARTS, Change::OmittedTail, Some(LACKS)).await;
}

#[tokio::test]
async fn a_split_par2_index_does_not_pull_in_recovery_data() {
    let data = set_fixture_a_bin();
    let index = fixture("par2/tests/fixtures/set.par2");
    let recovery = fixture("par2/tests/fixtures/set.vol0+3.par2");
    let source = post("a", "0123abcdef", &data, 20_000);
    let metadata = post("p", "a.par2", &index, 200);
    let parity = post("r", "a.vol0+3.par2", &recovery, 2000);
    let xml = nzb(&[
        ("0123abcdef", &source, data.len(), 20_000),
        ("a.par2", &metadata, index.len(), 200),
        ("a.vol0+3.par2", &parity, recovery.len(), 2000),
    ]);
    let mut budget = Budget::default();
    budget.allow(&source[0]);
    budget.allow(source.last().unwrap());
    for a in &metadata {
        budget.allow(a);
    }
    budget.allow(&parity[0]);
    let served: Vec<_> = source.into_iter().chain(metadata).chain(parity).collect();
    let posted = served.iter().map(|a| a.wire.len()).sum();
    let (server, queue) = setup(served).await;
    let history = run(&queue, queue.db(), &xml).await;
    budget.check("PAR2 index", &server, posted, 5);
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    assert_eq!(published(queue.db()).await, [("a.bin".to_owned(), 100_000)]);
}

#[tokio::test]
async fn nested_rar5_reads_only_outer_articles_containing_headers() {
    let video = noisy_mkv(1025, VOLUMES * (PARTS * ARTICLE - 5000));
    let inner = rar5_set("a.mkv", &video, VOLUMES);
    let outer = sevenzip(&[
        ("a.part01.rar", &inner[0]),
        ("a.part02.rar", &inner[1]),
        ("a.part03.rar", &inner[2]),
    ]);
    let articles = post("o", "a.7z", &outer, ARTICLE);
    let xml = nzb(&[("a.7z", &articles, outer.len(), ARTICLE)]);
    let mut budget = Budget::default();
    // Stored volumes follow the 32-byte 7z signature header back to back.
    let mut offset = 32;
    for volume in &inner {
        budget.allow(&articles[offset / ARTICLE]);
        offset += volume.len();
    }
    budget.allow(articles.last().unwrap());
    let posted = articles.iter().map(|a| a.wire.len()).sum();
    let (server, queue) = setup(articles).await;
    let history = run(&queue, queue.db(), &xml).await;
    budget.check("nested RAR5", &server, posted, 5);
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let (bytes, filled) = read_clip(&server, queue.db()).await;
    assert!(filled.is_empty() && bytes == video);
}
