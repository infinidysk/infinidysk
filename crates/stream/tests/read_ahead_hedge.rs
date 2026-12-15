//! Each fault holds a known primary and an independently controlled duplicate.
#![allow(clippy::unwrap_used)] // Test helpers use panics as assertions.

use std::io::SeekFrom;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use infinidysk_core::trace::{Event, Rescue, Step, Trace};
use infinidysk_core::wait::Watch;
use infinidysk_nntp::{Client, Downloads, Endpoint, Expect, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_stream::{Access, Budget, Cache, Fault, Layout, Segment, SegmentReader};
use infinidysk_testkit::{Corpus, LoopbackServer};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

const SIZE: usize = 64_000;
const COUNT: usize = 5;
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum Case {
    Reply,
    Midway,
    Miss,
    BadCrc,
    Misplaced,
    Cache,
}

struct Fixture {
    corpus: Corpus,
    server: LoopbackServer,
    target: usize,
    reader: SegmentReader,
    client: Arc<Client>,
    layout: Arc<Layout>,
    cache: Arc<Cache>,
    trace: Arc<Trace>,
    watch: Arc<Watch>,
    budget: Budget,
    downloads: Arc<Downloads>,
    primary: oneshot::Sender<()>,
    reports: Arc<Mutex<Vec<(usize, Fault)>>>,
}

impl Fixture {
    async fn start(target: usize, case: Case, slots: usize, capacity: usize) -> Self {
        Self::gated(target, case, slots, capacity, None).await
    }

    async fn gated(
        target: usize,
        case: Case,
        slots: usize,
        capacity: usize,
        access: Option<Access>,
    ) -> Self {
        let corpus = Corpus::generate(1025, COUNT, SIZE);
        let mut articles = corpus.articles.clone();
        let id = &corpus.articles[target].message_id;
        match case {
            Case::Miss => {
                articles.remove(target);
            }
            Case::BadCrc => {
                let wire = &mut articles[target].wire;
                let at = wire.windows(7).position(|s| s == b"pcrc32=").unwrap() + 7;
                wire[at] = if wire[at] == b'0' { b'1' } else { b'0' };
            }
            _ => {}
        }
        let server = LoopbackServer::start(articles).await.unwrap();
        let (seen, primary) = if matches!(case, Case::Midway) {
            server.drop_midway(id)
        } else {
            server.hold_article(id)
        };
        let downloads = Downloads::new(slots);
        let pool = Pool::new(
            Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(30),
            )
            .unwrap(),
            PoolConfig {
                max_connections: COUNT,
                pipeline_depth: 1,
                idle_timeout: Duration::from_secs(30),
                min_connections: 0,
            },
            Arc::clone(&downloads),
        )
        .unwrap();
        pool.prewarm(COUNT).await;
        let client = Arc::new(Client::new([Provider {
            pool,
            key: "p0".into(),
            name: "p0".into(),
            priority: 0,
            backbone: None,
        }]));
        let layout = Arc::new(Layout::new(
            corpus
                .articles
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    let at = i * SIZE + usize::from(i == target && matches!(case, Case::Misplaced));
                    Segment {
                        message_id: a.message_id.clone(),
                        size: SIZE as u64,
                        expect: Some(Expect::exact(at as u64, u32::try_from(SIZE).unwrap())),
                        trusted: true,
                    }
                })
                .collect(),
        ));
        let cache = Arc::new(Cache::new(true, (COUNT * SIZE) as u64));
        let proof = if matches!(case, Case::Cache) {
            for a in &corpus.articles[target + 1..] {
                let body = client
                    .provider_hedge(&a.message_id, None, None)
                    .await
                    .unwrap();
                cache.insert(&a.message_id, &body);
            }
            None
        } else {
            Some(server.hold_article(&corpus.articles[target + 1].message_id))
        };
        let trace = Arc::new(Trace::new(4096));
        let budget = Budget::new(capacity);
        let watch = Arc::new(Watch::default());
        let reports = Arc::new(Mutex::new(Vec::new()));
        let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), COUNT)
            .with_prewarm(false)
            .with_cache(Arc::clone(&cache))
            .with_trace(Arc::clone(&trace))
            .with_budget(budget.clone())
            .with_watch(Arc::clone(&watch))
            .with_report(Arc::new({
                let reports = Arc::clone(&reports);
                move |index, fault| reports.lock().unwrap().push((index, fault))
            }));
        if let Some(access) = access {
            reader = reader.with_access(access);
        }
        reader.read_exact(&mut [0]).await.unwrap();
        timeout(LIMIT, seen).await.unwrap().unwrap();
        if let Some((arrived, release)) = proof {
            timeout(LIMIT, arrived).await.unwrap().unwrap();
            release.send(()).unwrap();
            // The later fetch must finish on the wire before it can prove the target silent.
            let later = u32::try_from(target + 1).unwrap();
            timeout(LIMIT, async {
                while !trace.records().0.iter().any(|r| {
                    matches!(r.event,
                        Event::Segment { segment, step: Step::Done { .. }, .. } if segment == later)
                }) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the later segment finished on the wire");
        }
        // No polling during the silence. A later success is never a timer by itself.
        sleep(Duration::from_millis(1550)).await;
        assert_eq!(server.body_counts()[id], 1);
        Self {
            corpus,
            server,
            target,
            reader,
            client,
            layout,
            cache,
            trace,
            watch,
            budget,
            downloads,
            primary,
            reports,
        }
    }

    fn has(&self, outcome: Rescue) -> bool {
        self.trace.records().0.iter().any(|r| {
            matches!(r.event,
            Event::Rescue {outcome: got, ..} if got == outcome)
        })
    }

    async fn step(&mut self) {
        let bytes = std::future::poll_fn(|cx| self.reader.poll_chunk(cx, 1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes[..], self.corpus.data[1..2]);
    }

    async fn join_primary(&self) -> tokio::task::JoinHandle<u8> {
        let watch = Arc::new(Watch::default());
        let mut other = SegmentReader::new(Arc::clone(&self.client), Arc::clone(&self.layout), 1)
            .with_cache(Arc::clone(&self.cache))
            .with_watch(Arc::clone(&watch))
            .with_prewarm(false);
        other
            .seek(SeekFrom::Start((self.target * SIZE) as u64))
            .await
            .unwrap();
        let read = tokio::spawn(async move { other.read_u8().await.unwrap() });
        timeout(LIMIT, async {
            while !matches!(watch.head(), Some((_, Some(view))) if view.joined) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the second reader joined the primary");
        read
    }
}

#[tokio::test]
async fn the_next_segment_can_be_rescued_while_the_head_is_still_streaming() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    // Allow segment 1 to take its ordered lease. Hold the second access check
    // until segment 2 is silent, so the head itself is a fresh transfer.
    let allow = Arc::new(Notify::new());
    let access: Access = Arc::new({
        let allow = Arc::clone(&allow);
        let first = AtomicBool::new(true);
        let id = Corpus::generate(1025, COUNT, SIZE).articles[1]
            .message_id
            .clone();
        move |article| {
            let gate = (article == id && !first.swap(false, Ordering::Relaxed))
                .then(|| Arc::clone(&allow));
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                Ok(())
            })
        }
    });
    let mut f = Fixture::gated(2, Case::Reply, COUNT, SIZE * (COUNT + 1), Some(access)).await;
    let (seen, trailer) = f.server.hold_trailer(&f.corpus.articles[1].message_id);
    let mut rest = vec![0; SIZE - 1];
    f.reader.read_exact(&mut rest).await.unwrap();
    assert_eq!(f.trace.summary().hedges, 0);
    allow.notify_one();
    timeout(LIMIT, seen).await.unwrap().unwrap();
    let mut byte = [0];
    timeout(LIMIT, f.reader.read_exact(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(byte[0], f.corpus.data[SIZE]);
    assert!(
        f.trace
            .records()
            .0
            .iter()
            .any(|r| matches!(r.event, Event::Partial { segment: 1 }))
    );
    assert!(f.has(Rescue::Sent));
    trailer.send(()).unwrap();
    rest.clear();
    timeout(LIMIT, f.reader.read_to_end(&mut rest))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rest, f.corpus.data[SIZE + 1..]);
    assert!(f.has(Rescue::Won));
    drop(f.reader);
    released(&f.budget, &f.watch, &f.downloads).await;
}

#[tokio::test]
async fn a_blocking_follower_prevents_speculation_by_the_leader() {
    let mut f = Fixture::start(1, Case::Reply, COUNT, SIZE * (COUNT + 1)).await;
    let read = f.join_primary().await;
    f.step().await;
    assert_eq!(f.trace.summary().hedges, 0);
    f.primary.send(()).unwrap();
    assert_eq!(
        timeout(LIMIT, read).await.unwrap().unwrap(),
        f.corpus.data[SIZE]
    );
    assert_eq!(f.cache.stats().joined, 1);
    assert_eq!(f.server.body_commands(), COUNT);
    drop(f.reader);
    released(&f.budget, &f.watch, &f.downloads).await;
}

#[tokio::test]
async fn recovering_primary_cancels_the_held_duplicate() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut f = Fixture::start(1, Case::Reply, COUNT, SIZE * (COUNT + 1)).await;
    let drained = Arc::new(AtomicBool::new(false));
    f.client.set_sink(Box::new({
        let drained = Arc::clone(&drained);
        move |_, _, _, left| {
            drained.fetch_or(left, Ordering::Relaxed);
        }
    }));
    let (seen, release) = f.server.hold_article(&f.corpus.articles[1].message_id);
    f.step().await;
    timeout(LIMIT, seen).await.unwrap().unwrap();
    f.primary.send(()).unwrap();
    let mut rest = Vec::new();
    timeout(LIMIT, f.reader.read_to_end(&mut rest))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rest, f.corpus.data[2..]);
    assert!(f.trace.records().0.iter().any(|r| matches!(
        r.event,
        Event::Rescue {
            outcome: Rescue::Cancelled,
            ..
        }
    )));
    assert_eq!(f.trace.summary().hedges_won, 0);
    drop(f.reader);
    // Wait for the aborted task to drop its receiver before the reply arrives.
    timeout(LIMIT, async {
        while f.budget.held() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    released(&f.budget, &f.watch, &f.downloads).await;
    assert_eq!(f.trace.summary().drained_bytes, SIZE as u64);
    assert!(
        !drained.load(Ordering::Relaxed),
        "an unchecked duplicate reached the cache sink"
    );
}

#[tokio::test]
async fn two_silent_sockets_leave_the_head_free_to_retry_after_expiry() {
    let mut f = Fixture::start(1, Case::Reply, COUNT, SIZE * (COUNT + 1)).await;
    let id = &f.corpus.articles[1].message_id;
    let (seen, _release) = f.server.hold_article(id);
    f.step().await;
    timeout(LIMIT, seen).await.unwrap().unwrap();
    f.reader.seek(SeekFrom::Start(SIZE as u64)).await.unwrap();
    let mut rest = Vec::new();
    timeout(LIMIT, f.reader.read_to_end(&mut rest))
        .await
        .unwrap()
        .unwrap();
    assert!(f.has(Rescue::Expired));
    assert_eq!(rest, f.corpus.data[SIZE..]);
    assert_eq!(f.server.body_counts()[&f.corpus.articles[1].message_id], 3);
    assert_eq!(f.trace.summary().hedges, 2);
    assert_eq!(f.trace.summary().hedges_won, 1);
    drop(f.reader);
    released(&f.budget, &f.watch, &f.downloads).await;
}

#[tokio::test]
async fn shrinking_the_range_or_dropping_the_reader_releases_both_tickets() {
    for shrink in [true, false] {
        let mut f = Fixture::start(1, Case::Reply, COUNT, SIZE * (COUNT + 1)).await;
        let (seen, release) = f.server.hold_article(&f.corpus.articles[1].message_id);
        f.step().await;
        timeout(LIMIT, seen).await.unwrap().unwrap();
        if shrink {
            f.reader.set_end(SIZE as u64);
            assert!(f.has(Rescue::Cancelled));
        }
        drop(f.reader);
        release.send(()).unwrap();
        f.primary.send(()).unwrap();
        released(&f.budget, &f.watch, &f.downloads).await;
        assert_eq!(f.server.body_commands(), COUNT + 1);
    }
}

async fn released(budget: &Budget, watch: &Watch, downloads: &Downloads) {
    timeout(LIMIT, async {
        while budget.held() != 0
            || watch.budget() != 0
            || downloads.available_permits() != downloads.total_permits()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("budget and transport tickets released after drain");
}

#[tokio::test]
async fn next_whole_body_is_rescued_while_its_predecessor_is_still_being_read() {
    let mut f = Fixture::start(1, Case::Midway, COUNT, SIZE * (COUNT + 1)).await;
    f.step().await;
    assert!(f.has(Rescue::Sent));
    let mut pos = 2;
    timeout(LIMIT, async {
        while !f.has(Rescue::Won) {
            tokio::task::yield_now().await;
            let mut byte = [0];
            f.reader.read_exact(&mut byte).await.unwrap();
            assert_eq!(byte[0], f.corpus.data[pos]);
            pos += 1;
        }
    })
    .await
    .unwrap();
    assert!(pos < SIZE);
    let mut out = Vec::new();
    f.reader.read_to_end(&mut out).await.unwrap();
    assert_eq!(out.as_slice(), &f.corpus.data[pos..]);
    let trace = f.trace.summary();
    assert_eq!((trace.hedges, trace.hedges_won), (1, 1));
    assert_eq!(f.server.body_commands(), COUNT + 1);
    let complete: usize = f.corpus.articles.iter().map(|a| a.wire.len()).sum();
    assert_eq!(
        f.server.total_wire_bytes(),
        complete + f.corpus.articles[1].wire.len() / 2
    );
    assert_eq!(
        f.server.duplicate_wire_bytes(),
        f.corpus.articles[1].wire.len()
    );
    drop(f.reader);
    released(&f.budget, &f.watch, &f.downloads).await;
}

#[tokio::test]
async fn demand_inherits_the_running_duplicate_and_its_lease() {
    let mut f = Fixture::start(2, Case::Reply, COUNT, SIZE * (COUNT + 1)).await;
    let (seen, release) = f
        .server
        .hold_article(&f.corpus.articles[f.target].message_id);
    f.reader.read_exact(&mut [0]).await.unwrap();
    timeout(LIMIT, seen).await.unwrap().unwrap();
    assert_eq!(f.budget.held(), SIZE * (COUNT + 1));
    assert_eq!(f.watch.budget(), f.budget.held() as u64);
    // A follower that joins after admission keeps its interest in the primary.
    let follower = f.join_primary().await;
    let mut prefix = vec![0; SIZE * 2 - 2];
    f.reader.read_exact(&mut prefix).await.unwrap();
    assert_eq!(prefix, f.corpus.data[2..SIZE * 2]);
    let mut chunk = Box::pin(std::future::poll_fn(|cx| f.reader.poll_chunk(cx, SIZE)));
    assert!(
        timeout(Duration::from_millis(20), &mut chunk)
            .await
            .is_err()
    );
    release.send(()).unwrap();
    let data = timeout(LIMIT, chunk).await.unwrap().unwrap().unwrap();
    assert_eq!(data[..], f.corpus.data[2 * SIZE..3 * SIZE]);
    assert!(f.has(Rescue::Won));
    assert_eq!(f.trace.summary().hedges, 1);
    assert!(!follower.is_finished());
    f.primary.send(()).unwrap();
    assert_eq!(
        timeout(LIMIT, follower).await.unwrap().unwrap(),
        f.corpus.data[2 * SIZE]
    );
    assert_eq!(f.cache.stats().joined, 1);
    assert_eq!(f.server.body_commands(), COUNT + 1);
    drop(f.reader);
    released(&f.budget, &f.watch, &f.downloads).await;
}

#[tokio::test]
async fn seek_to_eof_cancels_the_duplicate_without_losing_the_original() {
    let mut f = Fixture::start(1, Case::Reply, COUNT, SIZE * (COUNT + 1)).await;
    let (seen, release) = f.server.hold_article(&f.corpus.articles[1].message_id);
    f.step().await;
    timeout(LIMIT, seen).await.unwrap().unwrap();
    f.reader.seek(SeekFrom::End(0)).await.unwrap();
    assert!(f.has(Rescue::Cancelled));
    f.primary.send(()).unwrap();
    release.send(()).unwrap();
    timeout(LIMIT, async {
        while f.downloads.available_permits() != COUNT {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.reader.seek(SeekFrom::Start(SIZE as u64)).await.unwrap();
    let mut out = Vec::new();
    f.reader.read_to_end(&mut out).await.unwrap();
    assert_eq!(out.as_slice(), &f.corpus.data[SIZE..]);
    drop(f.reader);
    released(&f.budget, &f.watch, &f.downloads).await;
}

#[tokio::test]
async fn cache_hits_and_insufficient_headroom_never_issue_duplicates() {
    for (case, slots, capacity, reason) in [
        (Case::Cache, COUNT, COUNT + 1, None),
        (Case::Reply, COUNT, COUNT, Some(Rescue::NoBudget)),
        (Case::Reply, 2, COUNT + 1, Some(Rescue::NoCapacity)),
    ] {
        let mut f = Fixture::start(1, case, slots, SIZE * capacity).await;
        f.step().await;
        if let Some(reason) = reason {
            assert!(f.has(reason));
        }
        assert_eq!(f.trace.summary().hedges, 0);
        assert_eq!(f.server.body_commands(), COUNT);
        drop(f.reader);
        f.primary.send(()).unwrap();
        released(&f.budget, &f.watch, &f.downloads).await;
    }
}

#[tokio::test]
async fn only_the_primary_reports_a_gap_when_both_copies_fail() {
    for (case, fault) in [
        (Case::Miss, Fault::Missing),
        (Case::BadCrc, Fault::Corrupt),
        (Case::Misplaced, Fault::Corrupt),
    ] {
        let mut f = Fixture::start(1, case, COUNT, SIZE * (COUNT + 1)).await;
        let (seen, release) = f.server.hold_article(&f.corpus.articles[1].message_id);
        f.step().await;
        timeout(LIMIT, seen).await.unwrap().unwrap();
        // Let the primary finish CRC and give up its lease before demand.
        // Otherwise a legal streamed prefix can arrive before the failure.
        assert_eq!(f.budget.held(), SIZE * (COUNT + 1));
        f.primary.send(()).unwrap();
        timeout(LIMIT, async {
            while f.budget.held() > SIZE * COUNT {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        f.reader.seek(SeekFrom::Start(SIZE as u64)).await.unwrap();
        let mut data = vec![1; SIZE];
        let mut read = Box::pin(f.reader.read_exact(&mut data));
        assert!(timeout(Duration::from_millis(50), &mut read).await.is_err());
        assert!(f.reports.lock().unwrap().is_empty());
        release.send(()).unwrap();
        timeout(LIMIT, read).await.unwrap().unwrap();
        assert!(data.iter().all(|&x| x == 0));
        assert_eq!(*f.reports.lock().unwrap(), vec![(1, fault)]);
        assert_eq!(f.trace.summary().hedges_won, 0);
        assert_eq!(f.server.body_commands(), COUNT + 1);
        drop(f.reader);
        released(&f.budget, &f.watch, &f.downloads).await;
    }
}
