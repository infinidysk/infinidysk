#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::io::SeekFrom;
use std::sync::Arc;
use std::time::Duration;

use infinidysk_core::trace::{Event, Step, Trace};
use infinidysk_core::wait::{Stage, Watch};
use infinidysk_nntp::{
    Client, DiagnosticRequest, DiagnosticTarget, Downloads, Endpoint, Expect, Pool, PoolConfig,
    Provider, Reserve, TlsMode, Usage,
};
use infinidysk_stream::{
    Budget, Cache, CacheConfig, DiskConfig, Fault, Filler, Gaps, Layout, Report, Segment,
    SegmentReader,
};
use infinidysk_testkit::{Corpus, Impairment, LoopbackServer};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::sync::CancellationToken;

const ARTICLE_SIZE: usize = 16 * 1024;
const MISSING: usize = 5;
#[tokio::test]
async fn waiting_segment_admission_leaves_memory_for_other_readers() {
    let client = Arc::new(Client::new([]));
    let cache = Arc::new(Cache::new(true, 1024));
    cache.insert(
        "admission@test",
        &kept(0, bytes::Bytes::from_static(b"new")),
    );
    let budget = Budget::new(3);
    let layout = Arc::new(Layout::new(vec![Segment {
        message_id: "admission@test".into(),
        size: 3,
        expect: None,
        trusted: false,
    }]));
    let make_reader = || {
        SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 1)
            .with_cache(Arc::clone(&cache))
            .with_budget(budget.clone())
    };
    let entered = Arc::new(tokio::sync::Notify::new());
    let (release, waiting) = tokio::sync::watch::channel(false);
    let mut blocked = make_reader().with_access(Arc::new({
        let entered = Arc::clone(&entered);
        move |_| {
            let (entered, mut waiting) = (Arc::clone(&entered), waiting.clone());
            Box::pin(async move {
                entered.notify_one();
                while !*waiting.borrow_and_update() {
                    waiting.changed().await.map_err(std::io::Error::other)?;
                }
                Ok(())
            })
        }
    }));
    let blocked = tokio::spawn(async move {
        let mut bytes = Vec::new();
        blocked.read_to_end(&mut bytes).await.unwrap();
        bytes
    });
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .unwrap();
    assert_eq!(budget.available(), 3, "a waiting reader holds no memory");
    {
        let mut free = make_reader();
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), free.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"new");
    }
    release.send_replace(true);
    assert_eq!(blocked.await.unwrap(), b"new");
}

#[tokio::test]
async fn segment_admission_covers_cache_hits_and_known_hole_filler() {
    for known_hole in [false, true] {
        let client = Arc::new(Client::new([]));
        let cache = Arc::new(Cache::new(true, 1024));
        cache.insert(
            "admission@test",
            &kept(0, bytes::Bytes::from_static(b"old")),
        );
        let gaps = Arc::new(Gaps::default());
        if known_hole {
            gaps.refresh([0].into_iter().collect(), false);
        }
        let mut reader = SegmentReader::new(
            client,
            Arc::new(Layout::new(vec![Segment {
                message_id: "admission@test".into(),
                size: 3,
                expect: None,
                trusted: false,
            }])),
            1,
        )
        .with_cache(cache)
        .with_gaps(gaps)
        .with_access(Arc::new(|id| {
            Box::pin(async move {
                assert_eq!(id, "admission@test");
                Err(std::io::Error::other("publication blocks old bytes"))
            })
        }));
        let mut bytes = Vec::new();
        let error = reader.read_to_end(&mut bytes).await.unwrap_err();
        assert!(error.to_string().contains("publication blocks old bytes"));
        assert_eq!(bytes, [] as [u8; 0]);
    }
}

#[tokio::test]
async fn omitted_articles_keep_separate_source_keys_and_never_use_an_empty_id_cache_entry() {
    use infinidysk_core::{BlobId, ByteRange, repair::Omitted};
    use infinidysk_nntp::{Body, RepairKey};
    let first = Omitted {
        nzb: BlobId::new(),
        generation: 0,
        set: [1; 16],
        file: [2; 16],
        range: ByteRange {
            start: 100,
            end: 103,
        },
        file_length: 200,
    };
    let second = Omitted {
        set: [3; 16],
        ..first
    };
    let missing = Omitted {
        nzb: BlobId::new(),
        ..first
    };
    let client = Arc::new(Client::new([]));
    client.set_repairs(Box::new(move |key| {
        let RepairKey::Omitted(key) = key else {
            return None;
        };
        let data = if *key == first {
            b"abc"
        } else if *key == second {
            b"def"
        } else {
            return None;
        };
        Some(Box::pin(async {
            Ok(Some(Body {
                provider: None,
                inferred: None,
                announced: data.len() as u64,
                data: bytes::Bytes::from_static(data),
                offset: 100,
                file_size: 200,
                part: Some(2),
                total: Some(3),
            }))
        }))
    }));
    let layout = Arc::new(
        Layout::new(
            (0..3)
                .map(|_| Segment {
                    message_id: String::new(),
                    size: 3,
                    expect: Some(Expect::at(100)),
                    trusted: true,
                })
                .collect(),
        )
        .with_omitted([(0, first), (1, second), (2, missing)])
        .unwrap(),
    );
    let cache = Arc::new(Cache::new(true, 1_000_000));
    cache.insert("", &kept(0, bytes::Bytes::from_static(b"bad")));
    for known in [false, true] {
        let gaps = Arc::new(Gaps::default());
        if known {
            gaps.refresh([0, 1, 2].into_iter().collect(), false);
        }
        let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 3)
            .with_cache(Arc::clone(&cache))
            .with_gaps(gaps);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"abcdef\0\0\0");
    }
    let mut reader = SegmentReader::new(client, layout, 3)
        .with_cache(cache)
        .with_strict();
    let mut bytes = Vec::new();
    assert!(reader.read_to_end(&mut bytes).await.is_err());
    assert_eq!(bytes, b"abcdef");
}

#[tokio::test]
async fn a_repaired_article_is_never_padded_to_fit_stale_layout_sizes() {
    // A provider that lacks the article: an outage would be transient, not a bad repair.
    let server = LoopbackServer::start([]).await.unwrap();
    let (client, _) = setup(&Corpus::generate(1025, 1, ARTICLE_SIZE), &server);
    client.set_repairs(Box::new(|_| {
        Some(Box::pin(async {
            Ok(Some(infinidysk_nntp::Body {
                provider: None,
                inferred: None,
                announced: 3,
                data: bytes::Bytes::from_static(b"abc"),
                offset: 0,
                file_size: 3,
                part: None,
                total: None,
            }))
        }))
    }));
    let layout = Arc::new(Layout::new(vec![Segment {
        message_id: "repair@loopback".into(),
        size: 4,
        expect: Some(Expect::at(0)),
        trusted: true,
    }]));
    for cached in [false, true] {
        let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 1);
        if cached {
            reader = reader.with_cache(Arc::new(Cache::new(true, 1_000_000)));
        }
        let error = reader.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
}

#[tokio::test]
async fn repaired_articles_beat_cached_bytes_and_known_holes_in_order() {
    for (cached, known, strict, disk) in [
        (false, false, false, false),
        (true, false, false, false),
        (true, true, false, false),
        (false, true, true, false),
        (true, false, false, true),
    ] {
        let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
        let served = corpus
            .articles
            .iter()
            .enumerate()
            .filter_map(|(i, a)| (i != MISSING).then_some(a.clone()));
        let server = LoopbackServer::start(served).await.unwrap();
        let (client, layout) = setup(&corpus, &server);
        let id = corpus.articles[MISSING].message_id.clone();
        let body = infinidysk_nntp::Body {
            provider: None,
            inferred: None,
            announced: ARTICLE_SIZE as u64,
            data: bytes::Bytes::copy_from_slice(
                &corpus.data[MISSING * ARTICLE_SIZE..(MISSING + 1) * ARTICLE_SIZE],
            ),
            offset: (MISSING * ARTICLE_SIZE) as u64,
            file_size: corpus.data.len() as u64,
            part: Some(6),
            total: Some(12),
        };
        let repaired_id = id.clone();
        client.set_repairs(Box::new(move |id| {
            if !matches!(id, infinidysk_nntp::RepairKey::Article(id) if id == repaired_id) {
                return None;
            }
            let body = body.clone();
            Some(Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(Some(body))
            }))
        }));
        let cache = Arc::new(Cache::new(!disk, 1_000_000));
        let dir = std::env::temp_dir().join(format!(
            "infinidysk-repair-cache-{}",
            infinidysk_core::ItemId::new()
        ));
        if disk {
            cache
                .configure(&CacheConfig {
                    memory_enabled: false,
                    memory_bytes: 1_000_000,
                    disk: Some(DiskConfig {
                        dir: dir.clone(),
                        max_bytes: 1_000_000,
                        max_age: Duration::from_secs(3600),
                    }),
                })
                .await;
        }
        cache.insert(&id, &kept(0, bytes::Bytes::from(vec![9; ARTICLE_SIZE])));
        if disk {
            tokio::time::timeout(Duration::from_secs(5), async {
                while cache.stats().disk.is_none_or(|s| s.items != 1) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        let gaps = Arc::new(Gaps::default());
        if known {
            gaps.refresh([MISSING].into_iter().collect(), true);
        }
        let mut reader = SegmentReader::new(client, layout, 8)
            .with_gaps(gaps)
            .with_budget(Budget::new(4 * ARTICLE_SIZE));
        if cached {
            reader = reader.with_cache(Arc::clone(&cache));
        }
        if strict {
            reader = reader.with_strict();
        }
        let mut actual = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut actual))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actual, corpus.data);
        assert_eq!(server.body_commands(), 11);
        if disk {
            drop(reader);
            tokio::time::timeout(Duration::from_secs(5), async {
                while cache.stats().disk.is_none_or(|s| s.items != 12) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            drop(cache);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[tokio::test]
async fn reads_and_seeks_across_segments_zero_filling_missing_ones() {
    let corpus = Corpus::generate(1025, 24, ARTICLE_SIZE);
    let mut served = corpus.articles.clone();
    served.remove(MISSING);
    let server = LoopbackServer::start(served).await.unwrap();
    let (client, layout) = setup(&corpus, &server);
    let mut expected = corpus.data.clone();
    expected[MISSING * ARTICLE_SIZE..(MISSING + 1) * ARTICLE_SIZE].fill(0);

    let mut reader = SegmentReader::new(client, layout, 8);
    let mut all = Vec::new();
    reader.read_to_end(&mut all).await.unwrap();
    assert!(all == expected, "sequential read");

    // Backwards out of the window, forwards inside it, far forwards, from the end.
    for (seek, len) in [
        (
            SeekFrom::Start(2 * ARTICLE_SIZE as u64 + 7),
            3 * ARTICLE_SIZE,
        ),
        (SeekFrom::Current(i64::try_from(ARTICLE_SIZE).unwrap()), 100),
        (SeekFrom::Start(20 * ARTICLE_SIZE as u64 - 1), 2),
        (SeekFrom::End(-100), 100),
    ] {
        let pos = usize::try_from(reader.seek(seek).await.unwrap()).unwrap();
        let mut buf = vec![0; len];
        reader.read_exact(&mut buf).await.unwrap();
        assert!(buf == expected[pos..pos + len], "read at {pos}");
    }
    assert_eq!(reader.read(&mut [0; 8]).await.unwrap(), 0, "end of file");

    let (client, layout) = setup(&corpus, &server);
    let mut strict = SegmentReader::new(client, layout, 8).with_strict();
    let mut head = vec![0; MISSING * ARTICLE_SIZE];
    strict.read_exact(&mut head).await.unwrap();
    assert_eq!(head, corpus.data[..head.len()]);
    assert!(
        strict.read(&mut [0; 8]).await.is_err(),
        "strict reads fail instead of zero-filling"
    );

    let (client, layout) = setup(&corpus, &server);
    let mut ts = SegmentReader::new(client, layout, 8).with_filler(Filler::Ts188);
    let mut all = Vec::new();
    ts.read_to_end(&mut all).await.unwrap();
    let gap = MISSING * ARTICLE_SIZE;
    assert_eq!(
        all[gap..gap + ARTICLE_SIZE],
        Filler::Ts188.fill(gap as u64, ARTICLE_SIZE),
        "null packets on the file's packet grid"
    );
    assert_eq!(all[..gap], corpus.data[..gap]);
}

#[tokio::test]
async fn known_holes_skip_providers_and_too_many_in_a_row_fail() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let gaps = Arc::new(Gaps::default());
    gaps.refresh([3, 4].into(), false);
    let (client, layout) = setup(&corpus, &server);
    let mut reader = SegmentReader::new(client, layout, 8).with_gaps(Arc::clone(&gaps));
    let mut all = Vec::new();
    reader.read_to_end(&mut all).await.unwrap();
    assert_eq!(server.body_commands(), 10, "known holes are not requested");
    assert!(
        all[3 * ARTICLE_SIZE..5 * ARTICLE_SIZE]
            .iter()
            .all(|&b| b == 0)
    );

    gaps.refresh([3, 4, 5].into(), false);
    let (client, layout) = setup(&corpus, &server);
    let mut reader = SegmentReader::new(client, layout, 8).with_gaps(gaps);
    assert!(reader.read_to_end(&mut Vec::new()).await.is_err());
}

#[tokio::test]
async fn reading_back_into_the_previous_segment_fetches_nothing_again() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let mut reader = SegmentReader::new(client, layout, 1);
    let mut buf = vec![0; 2 * ARTICLE_SIZE];
    reader.read_exact(&mut buf).await.unwrap();
    let fetched = server.body_commands();

    reader.seek(SeekFrom::Start(10)).await.unwrap();
    let mut back = vec![0; 100];
    reader.read_exact(&mut back).await.unwrap();
    assert_eq!(back, corpus.data[10..110]);
    assert_eq!(server.body_commands(), fetched);
}

#[tokio::test]
async fn bounded_reads_fetch_beyond_the_hint_only_on_demand() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    for (end, start) in [
        (0, 0),
        (ARTICLE_SIZE, ARTICLE_SIZE - 1),
        (3 * ARTICLE_SIZE + 7, 3 * ARTICLE_SIZE + 2),
    ] {
        let (client, layout) = setup(&corpus, &server);
        let trace = Arc::new(Trace::new(10_000));
        let mut reader = SegmentReader::new(client, layout, 8)
            .with_trace(Arc::clone(&trace))
            .with_strict();
        reader.set_end(end as u64);
        reader.seek(SeekFrom::Start(start as u64)).await.unwrap();
        let mut byte = [0; 1];
        reader.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte[0], corpus.data[start]);
        let index = u32::try_from(start / ARTICLE_SIZE).unwrap();
        assert_eq!(
            last_queued(&trace),
            index,
            "no speculative fetch past the hint"
        );

        let next = (start / ARTICLE_SIZE + 1) * ARTICLE_SIZE;
        reader.seek(SeekFrom::Start(next as u64)).await.unwrap();
        reader.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte[0], corpus.data[next]);
        assert_eq!(
            last_queued(&trace),
            index + 1,
            "an explicit read still works"
        );
    }
}

#[tokio::test]
async fn the_window_opens_fully_once_the_first_segment_is_read() {
    let corpus = Corpus::generate(1025, 64, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let mut reader = SegmentReader::new(client, layout, 32);
    reader.read_exact(&mut [0; 1]).await.unwrap();

    // The read segment plus a full window, without further reads.
    for _ in 0..200 {
        if server.body_commands() >= 33 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(server.body_commands(), 33);
}

#[tokio::test]
async fn the_window_opens_fully_when_the_reader_keeps_up_with_streaming_bodies() {
    const SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(1025, 96, SIZE);
    // Slow enough that reads are served from bodies still arriving, fast enough to stream
    // past the progressive ramp threshold in milliseconds.
    let impairment = Impairment {
        bandwidth: Some(16 * 1024 * 1024),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let trace = Arc::new(Trace::new(10_000));
    let mut reader = SegmentReader::new(client, layout, 48).with_trace(Arc::clone(&trace));
    reader.read_exact(&mut [0; 10]).await.unwrap();
    reader.seek(SeekFrom::Start(SIZE as u64)).await.unwrap();
    reader.read_exact(&mut [0; 10]).await.unwrap();
    // Forward skip must not inflate consumed bytes: 8.0 MB / 256 KiB = 31 segments ahead of 1.
    assert_eq!(
        last_queued(&trace),
        31,
        "forward skip stays at initial byte floor"
    );

    // Once delivered bytes cross 5.1 MB (2.5x = 12.75 MB >= 48 * 256 KiB), full prefetch opens.
    let mut streamed = vec![0; 21 * SIZE];
    reader.read_exact(&mut streamed).await.unwrap();
    assert!(
        last_queued(&trace) >= 22 + 47,
        "streaming past the ramp threshold opens the full 48-segment window: {}",
        last_queued(&trace)
    );
}

#[tokio::test]
async fn large_articles_ramp_the_window_up_instead_of_queueing_it_at_once() {
    const SIZE: usize = 1024 * 1024;
    let corpus = Corpus::generate(1025, 40, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let trace = Arc::new(Trace::new(10_000));
    let mut reader = SegmentReader::new(client, layout, 32).with_trace(Arc::clone(&trace));
    reader.read_exact(&mut [0; 1]).await.unwrap();
    // At most one segment read: 8 or 16 queued, not the full 32.
    let queued = last_queued(&trace);
    assert!(queued <= 16, "queued up to segment {queued}");
}

fn last_queued(trace: &Trace) -> u32 {
    trace
        .records()
        .0
        .iter()
        .filter_map(|r| match r.event {
            Event::Segment {
                segment,
                step: Step::Queued,
                hedge: false,
            } => Some(segment),
            _ => None,
        })
        .max()
        .unwrap()
}

#[tokio::test]
async fn readers_sharing_a_budget_smaller_than_a_segment_still_finish() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let budget = Budget::new(ARTICLE_SIZE / 2);

    let read = |offset: u64| {
        let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 8)
            .with_budget(budget.clone());
        async move {
            reader.seek(SeekFrom::Start(offset)).await.unwrap();
            let mut all = Vec::new();
            reader.read_to_end(&mut all).await.unwrap();
            all
        }
    };
    let half = corpus.data.len() / 2;
    let (a, b) = tokio::join!(read(0), read(half as u64));
    assert!(a == corpus.data, "first reader");
    assert!(b == corpus.data[half..], "second reader");
    assert_eq!(budget.available(), ARTICLE_SIZE / 2, "budget returned");
}

#[tokio::test]
async fn an_idle_reader_holding_the_budget_does_not_freeze_another() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let budget = Budget::new(4 * ARTICLE_SIZE);
    let reader = || {
        SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 8).with_budget(budget.clone())
    };
    // Its window takes the whole budget and queues more; it never reads again.
    let mut idle = reader();
    idle.read_exact(&mut [0; 1]).await.unwrap();

    let mut all = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), reader().read_to_end(&mut all))
        .await
        .expect("the second reader finishes")
        .unwrap();
    assert!(all == corpus.data, "second reader");
}

#[tokio::test]
async fn playback_does_not_join_analysis_waiting_for_a_maintenance_lease() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let cache = Arc::new(Cache::new(true, ARTICLE_SIZE as u64 * 64));
    let lease = client
        .diagnose(DiagnosticRequest {
            target: DiagnosticTarget::Enabled {
                key: "p0".to_owned(),
                reserve: Reserve::Primary,
            },
            siblings: Vec::new(),
            depth: 1,
            meter: Arc::new(Usage::default()),
            uncapped: false,
            wait: Duration::from_secs(5),
            cancel: CancellationToken::new(),
        })
        .await
        .unwrap();
    let mut analysis = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 1)
        .with_cache(Arc::clone(&cache))
        .with_strict();
    let analyzing = tokio::spawn(async move {
        let mut bytes = Vec::new();
        analysis.read_to_end(&mut bytes).await.unwrap();
        bytes
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while cache.stats().misses == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(server.body_commands(), 0, "analysis waits behind the lease");

    let trace = Arc::new(Trace::new(1000));
    let mut playback = SegmentReader::new(client, layout, 1)
        .with_cache(cache)
        .with_trace(Arc::clone(&trace));
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), playback.read_to_end(&mut bytes))
        .await
        .expect("playback must bypass the blocked analysis fetch")
        .unwrap();
    assert_eq!(bytes, corpus.data);
    drop(lease);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), analyzing)
            .await
            .unwrap()
            .unwrap(),
        corpus.data
    );
    assert!(
        trace.records().0.iter().all(|record| !matches!(
            record.event,
            Event::Segment {
                step: Step::Joined { .. },
                ..
            }
        )),
        "playback starts its own priority fetch"
    );
}

#[tokio::test]
async fn readers_share_fetches_and_reread_from_the_cache() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let cache = Arc::new(Cache::new(true, 64 * ARTICLE_SIZE as u64));

    let read = || {
        let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 8)
            .with_cache(Arc::clone(&cache));
        async move {
            let mut all = Vec::new();
            reader.read_to_end(&mut all).await.unwrap();
            all
        }
    };
    let (a, b) = tokio::join!(read(), read());
    assert!(a == corpus.data && b == corpus.data, "concurrent readers");
    assert_eq!(server.body_commands(), 12, "one request per segment");
    assert!(read().await == corpus.data, "cached reread");
    assert_eq!(server.body_commands(), 12, "reread from memory");
    let stats = cache.stats();
    assert_eq!((stats.misses, stats.memory_hits + stats.joined), (12, 24));
}

#[tokio::test]
async fn a_prefetch_that_failed_while_the_reader_paused_is_fetched_again() {
    let corpus = Corpus::generate(1025, 8, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    // Shorter than the hedge delay, so the head is fetched again on demand, not hedged.
    let (client, layout) = setup_timed(&corpus, &[&server], Duration::from_millis(200));
    let cache = Arc::new(Cache::new(true, 64 * ARTICLE_SIZE as u64));
    let id = &corpus.articles[2].message_id;

    // The read-ahead stall fails while the reader pauses; the demand fetch works.
    server.stall_article(id, 1, Duration::from_secs(2));
    let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 8)
        .with_cache(Arc::clone(&cache));
    let mut all = vec![0; ARTICLE_SIZE];
    reader.read_exact(&mut all).await.unwrap();
    paused_until_failed(&server, id).await;
    reader.read_to_end(&mut all).await.unwrap();
    assert!(all == corpus.data, "the paused read continues intact");
    assert_eq!(server.stalled(id), 1);

    // A demand fetch that fails too is the read's error, not a third request.
    server.stall_article(id, usize::MAX, Duration::from_secs(2));
    let cache = Arc::new(Cache::new(true, 64 * ARTICLE_SIZE as u64));
    let mut reader = SegmentReader::new(client, layout, 8).with_cache(cache);
    let mut head = vec![0; ARTICLE_SIZE];
    reader.read_exact(&mut head).await.unwrap();
    paused_until_failed(&server, id).await;
    assert!(reader.read_to_end(&mut Vec::new()).await.is_err());
    assert_eq!(server.stalled(id), 2);
}

#[tokio::test]
async fn whole_articles_keeps_partial_off_after_failed_prefetch() {
    let corpus = Corpus::generate(1025, 4, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    // Shorter than the hedge delay, so the head is fetched again on demand, not hedged.
    let (client, layout) = setup_timed(&corpus, &[&server], Duration::from_millis(200));
    let cache = Arc::new(Cache::new(true, 64 * ARTICLE_SIZE as u64));
    let id = &corpus.articles[2].message_id;

    server.stall_article(id, 1, Duration::from_secs(2));
    let trace = Arc::new(Trace::new(1024));
    let mut reader = SegmentReader::new(client, layout, 8)
        .with_cache(cache)
        .with_whole_articles()
        .with_trace(Arc::clone(&trace));
    let mut all = vec![0; 2 * ARTICLE_SIZE];
    reader.read_exact(&mut all).await.unwrap();
    paused_until_failed(&server, id).await;

    // Hold the demand retry's `=yend` trailer after all data lines are sent: if
    // `refetch_head` re-armed partial streaming, the small read below would return early.
    let (arrived, release) = server.hold_trailer(id);
    let mut chunk = vec![0; 1024];
    {
        let mut read = std::pin::pin!(reader.read(&mut chunk));
        tokio::select! {
            result = &mut read => panic!("read returned before trailer was released: {result:?}"),
            arrived = tokio::time::timeout(Duration::from_secs(5), arrived) => {
                arrived.expect("refetch_head sent data lines").unwrap();
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut read)
                .await
                .is_err(),
            "whole_articles must wait for the trailer after refetch_head"
        );
        let _ = release.send(());
        let n = tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("read finishes once trailer is released")
            .unwrap();
        assert!(n > 0);
        all.extend_from_slice(&chunk[..n]);
    }
    reader.read_to_end(&mut all).await.unwrap();
    assert_eq!(all, corpus.data);
    assert_eq!(server.stalled(id), 1);
    assert!(
        !trace
            .records()
            .0
            .iter()
            .any(|record| matches!(record.event, Event::Partial { .. })),
        "whole_articles must not emit Event::Partial"
    );
}

/// Waits until `id`'s stalled request has timed out.
async fn paused_until_failed(server: &LoopbackServer, id: &str) {
    while server.stalled(id) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
}

#[tokio::test]
async fn the_disk_cache_survives_a_restart() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let dir = std::env::temp_dir().join(format!("infinidysk-disk-cache-{}", std::process::id()));
    let config = CacheConfig {
        memory_enabled: false,
        memory_bytes: 1 << 20,
        disk: Some(DiskConfig {
            dir: dir.clone(),
            max_bytes: 1 << 30,
            max_age: Duration::from_secs(3600),
        }),
    };
    let read = |cache: &Arc<Cache>| {
        let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 8)
            .with_cache(Arc::clone(cache));
        async move {
            let mut all = Vec::new();
            reader.read_to_end(&mut all).await.unwrap();
            all
        }
    };

    let cache = Arc::new(Cache::new(false, 1 << 20));
    cache.configure(&config).await;
    assert!(read(&cache).await == corpus.data, "first read");
    for _ in 0..500 {
        if cache.stats().disk.is_some_and(|d| d.items == 12) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(cache);

    let cache = Arc::new(Cache::new(false, 1 << 20));
    cache.configure(&config).await;
    for _ in 0..500 {
        if cache.stats().disk.is_some_and(|d| d.items == 12) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(read(&cache).await == corpus.data, "read from disk");
    assert_eq!(server.body_commands(), 12, "nothing fetched twice");
    assert_eq!(cache.stats().disk_hits, 12);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_stalled_segment_is_hedged_instead_of_blocking_the_reader() {
    const STALL: Duration = Duration::from_secs(4);
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start_stalling(corpus.articles.clone(), 3, STALL)
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);

    let started = std::time::Instant::now();
    let trace = Arc::new(Trace::new(10_000));
    let mut all = Vec::new();
    SegmentReader::new(client, layout, 8)
        .with_trace(Arc::clone(&trace))
        .read_to_end(&mut all)
        .await
        .unwrap();
    assert!(all == corpus.data, "sequential read");
    assert!(
        started.elapsed() < STALL / 2,
        "took {:?}",
        started.elapsed()
    );
    // The trace blames the wait on the provider and shows the hedge that ended it.
    let summary = trace.summary();
    assert_eq!(summary.served, 12);
    assert!(summary.first_byte_ns.is_some());
    assert!(summary.hedges >= 1, "{summary:?}");
    let provider = summary.causes.latency + summary.causes.transfer + summary.causes.decode;
    assert!(provider >= summary.longest_stall_ns / 2, "{summary:?}");
}

#[tokio::test]
async fn response_waits_use_spare_capacity_without_moving_the_stall() {
    const SIZE: usize = 1_000_000;
    const PREFETCH: usize = 8;
    const READ_BYTES: usize = PREFETCH * SIZE;
    const STALL: Duration = Duration::from_secs(4);
    let corpus = Corpus::generate(1025, 16, SIZE);
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };

    // (shared permits, alternative's priority, slow bodies instead of slow status lines)
    for (permits, priority, transfer) in
        [(32, 0, false), (8, 0, false), (32, 1, false), (32, 0, true)]
    {
        let slow = LoopbackServer::start_impaired(
            corpus.articles.clone(),
            Impairment {
                handshake_delay: Duration::from_millis(50),
                response_delay: if transfer { Duration::ZERO } else { STALL },
                bandwidth: transfer.then_some(500_000),
            },
        )
        .await
        .unwrap();
        let fast = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let (_, layout) = setup(&corpus, &slow);
        let downloads = Downloads::new(permits);
        let fast_usage = Arc::new(infinidysk_nntp::Usage::default());
        let mut providers = Vec::new();
        for (index, server) in [&slow, &fast].into_iter().enumerate() {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            let endpoint = if index == 1 {
                endpoint.with_usage(Arc::clone(&fast_usage))
            } else {
                endpoint
            };
            let pool = Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap();
            if index == 1 {
                pool.prewarm(config.max_connections).await;
                // Keep the warm peer out of the initial read window. It becomes
                // available only after the originals are on the slow provider.
                fast_usage.set_used(1);
                fast_usage.set_cap(Some(1));
            }
            providers.push(Provider {
                pool,
                key: format!("p{index}"),
                name: String::new(),
                priority: if index == 0 { 0 } else { priority },
                backbone: None,
            });
        }
        let client = Arc::new(Client::new(providers));
        let trace = Arc::new(Trace::new(10_000));
        let mut reader = SegmentReader::new(client, layout, PREFETCH)
            .with_cache(Arc::new(Cache::new(true, 16_000_000)))
            .with_budget(Budget::new(64_000_000))
            .with_trace(Arc::clone(&trace));
        reader.set_end(READ_BYTES as u64);
        let mut received = vec![0; READ_BYTES];

        let first = tokio::time::timeout(
            Duration::from_millis(250),
            reader.read_exact(&mut received[..1]),
        )
        .await;
        let consumed = if transfer {
            first
                .expect("the status line and first body bytes arrive promptly")
                .unwrap();
            1
        } else {
            assert!(first.is_err(), "original status lines are still blocked");
            assert_eq!(
                fast.body_commands(),
                0,
                "the fast peer must only serve hedges"
            );
            assert_eq!(downloads.available_permits(), permits - PREFETCH);
            0
        };

        fast_usage.set_cap(None);
        let result = tokio::time::timeout(
            Duration::from_millis(1500),
            reader.read_exact(&mut received[consumed..]),
        )
        .await;
        if permits > PREFETCH && priority == 0 && !transfer {
            result
                .expect("every head is rescued before the originals reply")
                .unwrap();
            assert!(received == corpus.data[..READ_BYTES], "exact bytes");
            assert!(trace.summary().hedges > 0);
            assert!(fast.body_commands() > 0);
        } else {
            assert!(result.is_err(), "no eligible pre-response hedge");
            assert_eq!(trace.summary().hedges, 0);
            assert_eq!(fast.body_commands(), 0);
        }
    }
}

#[tokio::test]
async fn the_segment_being_waited_on_is_served_before_it_fully_arrives() {
    const SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(1025, 2, SIZE);
    // A second per article.
    let impairment = Impairment {
        bandwidth: Some(SIZE as u64),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let trace = Arc::new(Trace::new(10_000));
    let mut reader = SegmentReader::new(client, layout, 1).with_trace(Arc::clone(&trace));
    reader
        .seek(SeekFrom::Start(SIZE as u64 + 10))
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let mut buf = vec![0; 1000];
    reader.read_exact(&mut buf).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(buf, corpus.data[SIZE + 10..SIZE + 1010]);
    // The wait ended with the streamed prefix, not the whole body.
    let summary = trace.summary();
    assert_eq!(summary.served, 0);
    assert!(summary.first_byte_ns.is_some(), "{summary:?}");
    assert!(summary.longest_stall_ns < 500_000_000, "{summary:?}");
}

#[tokio::test]
async fn readers_seeking_into_one_streaming_fetch_read_the_right_bytes() {
    const SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    // A second per article.
    let impairment = Impairment {
        bandwidth: Some(SIZE as u64),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let cache = Arc::new(Cache::new(true, 4 * SIZE as u64));
    let read = |at: usize| {
        let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 1)
            .with_cache(Arc::clone(&cache));
        async move {
            reader.seek(SeekFrom::Start(at as u64)).await.unwrap();
            let mut head = vec![0; 1000];
            reader.read_exact(&mut head).await.unwrap();
            // Back to an earlier offset of the same segment, then to its end.
            reader.seek(SeekFrom::Start(at as u64 / 2)).await.unwrap();
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).await.unwrap();
            (head, rest)
        }
    };
    let (a, b) = tokio::join!(read(10), read(SIZE / 8));
    assert_eq!(a.0, corpus.data[10..1010]);
    assert!(a.1 == corpus.data[5..], "first reader's rest");
    assert_eq!(b.0, corpus.data[SIZE / 8..SIZE / 8 + 1000]);
    assert!(b.1 == corpus.data[SIZE / 16..], "second reader's rest");
}

#[tokio::test]
async fn a_prefetched_segment_streams_in_before_it_becomes_the_head() {
    const SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(1025, 3, SIZE);
    // A second per article.
    let impairment = Impairment {
        bandwidth: Some(SIZE as u64),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let mut reader = SegmentReader::new(client, layout, 3);
    reader.set_end(corpus.data.len() as u64 - 1);
    reader.read_exact(&mut [0; 10]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    reader
        .seek(SeekFrom::Start(SIZE as u64 + 10))
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let mut buf = vec![0; 1000];
    reader.read_exact(&mut buf).await.unwrap();
    let waited = started.elapsed();
    drop(reader);
    assert_eq!(buf, corpus.data[SIZE + 10..SIZE + 1010]);
    // Waiting for the whole article would take about 700 ms more.
    assert!(waited < Duration::from_millis(200), "{waited:?}");
}

#[tokio::test]
async fn a_final_article_gets_one_retry_after_a_transfer_timeout() {
    let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
    let id = &corpus.articles[0].message_id;
    for (offset, fail_again) in [(0, false), (0, true), (ARTICLE_SIZE - 1, false)] {
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        // Keep the connection open past its timeout, below the transfer hedge delay.
        let (arrived, _hold) = server.drop_midway(id);
        let (client, layout) = setup_timed(&corpus, &[&server], Duration::from_millis(400));
        let trace = Arc::new(Trace::new(256));
        let mut reader = SegmentReader::new(client, layout, 2).with_trace(Arc::clone(&trace));
        reader.set_end(ARTICLE_SIZE as u64);
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut data = vec![0; ARTICLE_SIZE];
            // A seek past the held prefix cannot serve anything before the retry.
            reader.seek(SeekFrom::Start(offset as u64)).await.unwrap();
            reader.read_exact(&mut data[offset..=offset]).await.unwrap();
            arrived.await.unwrap();
            let _second = fail_again.then(|| server.drop_midway(id));
            let result = reader.read_exact(&mut data[offset + 1..]).await;
            if fail_again {
                let error = result.unwrap_err();
                assert!(matches!(
                    error
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<Arc<infinidysk_nntp::Error>>())
                        .map(AsRef::as_ref),
                    Some(infinidysk_nntp::Error::Timeout)
                ));
            } else {
                result.unwrap();
                assert_eq!(data[offset..], corpus.data[offset..ARTICLE_SIZE]);
            }
        })
        .await
        .unwrap();
        assert_eq!(trace.summary().hedges, 0);
        assert_eq!(server.body_counts()[id], 2);
    }
}

/// A connection that drops mid-body is retried on the same provider, and a read that
/// already served the first copy's bytes continues with the retry's identical bytes.
#[tokio::test(start_paused = true)]
async fn a_read_continues_after_a_connection_drops_mid_body() {
    const SIZE: usize = 64 * 1024;
    // The paused clock stays still while this blocking task runs, so the 500 ms hedge
    // never races the retry. It ends after 10 s of wall time, which fails the test.
    let (frozen, until) = std::sync::mpsc::channel::<()>();
    let mut clock = tokio::task::spawn_blocking(move || {
        let _ = until.recv_timeout(Duration::from_secs(10));
    });
    let corpus = Corpus::generate(1025, 1, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (arrived, release) = server.drop_midway(&corpus.articles[0].message_id);
    let (client, layout) = setup(&corpus, &server);
    let mut reader = SegmentReader::new(client, layout, 1);

    let read = async {
        let mut head = vec![0; 1024];
        let n = reader.read(&mut head).await.unwrap();
        assert!(n > 0, "streamed bytes are read before the connection drops");
        assert_eq!(head[..n], corpus.data[..n], "the first copy's bytes");
        arrived.await.unwrap();
        release.send(()).unwrap();

        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        head.truncate(n);
        head.extend_from_slice(&rest);
        head
    };
    tokio::select! {
        all = read => {
            assert!(all == corpus.data, "whole file");
        }
        _ = &mut clock => panic!("the read did not finish within 10 s of wall time"),
    }
    assert_eq!(server.body_commands(), 2, "one drop, one retry, no hedge");
    drop(frozen);
    clock.await.unwrap();
}

#[tokio::test]
async fn a_body_stalled_midway_is_hedged() {
    const STALL: Duration = Duration::from_secs(4);
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start_stalling_midway(corpus.articles.clone(), 3, STALL)
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);

    let started = std::time::Instant::now();
    let mut all = Vec::new();
    SegmentReader::new(client, layout, 8)
        .read_to_end(&mut all)
        .await
        .unwrap();
    assert!(all == corpus.data, "sequential read");
    assert!(
        started.elapsed() < STALL / 2,
        "took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_streamed_segment_that_fails_its_crc_is_still_reported() {
    const SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(1025, 2, SIZE);
    let mut bad = corpus.articles.clone();
    // Flip an encoded data byte on the third line: it decodes, but the CRC fails.
    let wire = &mut bad[0].wire;
    let line = wire
        .iter()
        .enumerate()
        .filter(|&(_, &b)| b == b'\n')
        .nth(2)
        .unwrap()
        .0;
    let at = line
        + 1
        + wire[line + 1..]
            .iter()
            .position(|&b| b.is_ascii_lowercase() && b != b'z')
            .unwrap();
    wire[at] += 1;
    // A second per article: the reader streams segment 0 whole from the first provider
    // and moves on while the second one, holding the same corrupt copy, is retried.
    let impairment = Impairment {
        bandwidth: Some(SIZE as u64),
        ..Impairment::default()
    };
    let a = LoopbackServer::start_impaired(bad.clone(), impairment)
        .await
        .unwrap();
    let b = LoopbackServer::start_impaired(bad, impairment)
        .await
        .unwrap();
    let (client, layout) = setup_on(&corpus, &[&a, &b]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let report: Report = Arc::new(move |index, fault| {
        let _ = tx.send((index, fault));
    });
    let mut reader = SegmentReader::new(client, layout, 1).with_report(report);
    reader.read_to_end(&mut Vec::new()).await.unwrap();
    drop(reader);
    let reported = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await;
    assert_eq!(reported.unwrap(), Some((0, Fault::Corrupt)));
}

fn setup(corpus: &Corpus, server: &LoopbackServer) -> (Arc<Client>, Arc<Layout>) {
    setup_on(corpus, &[server])
}

#[tokio::test]
async fn the_watch_shows_what_a_blocked_read_waits_on() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    // Never greets, so every fetch waits for a connection.
    let server = LoopbackServer::start_hanging(corpus.articles.clone(), 0, 0, Duration::ZERO)
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let budget = Budget::new(64 * ARTICLE_SIZE);
    let watch = Arc::new(Watch::default());
    let mut reader = SegmentReader::new(client, layout, 8)
        .with_budget(budget.clone())
        .with_watch(Arc::clone(&watch));

    let read = tokio::time::timeout(Duration::from_secs(1), reader.read(&mut [0; 1])).await;
    assert!(read.is_err(), "the read blocks");
    let (segment, wait) = watch.head().unwrap();
    assert_eq!(segment, 0);
    let wait = wait.unwrap();
    assert_eq!((wait.stage, wait.provider), (Stage::Connection, Some(0)));
    assert!(wait.elapsed >= Duration::from_millis(500), "{wait:?}");
    assert!(watch.budget() > 0, "read-ahead holds budget");

    drop(reader);
    for _ in 0..200 {
        if watch.budget() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(watch.budget(), 0);
    assert_eq!(budget.available(), 64 * ARTICLE_SIZE);
}

#[tokio::test]
async fn a_reader_joining_a_fetch_shows_the_fetch_it_waits_on() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start_hanging(corpus.articles.clone(), 0, 0, Duration::ZERO)
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let cache = Arc::new(Cache::new(true, 64 * ARTICLE_SIZE as u64));
    let reader = |watch: &Arc<Watch>| {
        SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 8)
            .with_cache(Arc::clone(&cache))
            .with_watch(Arc::clone(watch))
    };
    let (first, second) = (Arc::new(Watch::default()), Arc::new(Watch::default()));
    let (mut a, mut b) = (reader(&first), reader(&second));

    let wait = Duration::from_millis(300);
    assert!(
        tokio::time::timeout(wait, a.read(&mut [0; 1]))
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(wait, b.read(&mut [0; 1]))
            .await
            .is_err()
    );
    let (_, Some(led)) = first.head().unwrap() else {
        panic!("the first reader has a fetch")
    };
    let (segment, Some(joined)) = second.head().unwrap() else {
        panic!("the second reader has a fetch")
    };
    assert_eq!(segment, 0);
    assert!(!led.joined && joined.joined);
    assert_eq!(joined.flight, led.flight);
    assert_eq!(
        (joined.stage, joined.provider),
        (Stage::Connection, Some(0))
    );
    assert!(
        joined.elapsed >= wait,
        "the leader's time in stage: {joined:?}"
    );
}

#[tokio::test]
async fn the_watch_counts_the_articles_each_provider_delivered() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let mut partial = corpus.articles.clone();
    partial.remove(MISSING);
    let primary = LoopbackServer::start(partial).await.unwrap();
    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup_on(&corpus, &[&primary, &backup]);
    let watch = Arc::new(Watch::default());
    let mut reader = SegmentReader::new(client, layout, 8).with_watch(Arc::clone(&watch));
    reader.read_to_end(&mut Vec::new()).await.unwrap();

    let size = ARTICLE_SIZE as u64;
    let mut supplied: Vec<_> = watch
        .supplied()
        .iter()
        .map(|s| (s.provider, s.articles, s.bytes))
        .collect();
    supplied.sort_unstable();
    assert_eq!(supplied, [(0, 11, 11 * size), (1, 1, size)]);
}

/// [`setup`] with `servers` as providers, tried in order.
fn setup_on(corpus: &Corpus, servers: &[&LoopbackServer]) -> (Arc<Client>, Arc<Layout>) {
    setup_timed(corpus, servers, Duration::from_secs(5))
}

fn setup_timed(
    corpus: &Corpus,
    servers: &[&LoopbackServer],
    timeout: Duration,
) -> (Arc<Client>, Arc<Layout>) {
    let article_size = corpus.data.len() / corpus.articles.len();
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let layout = Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: article_size as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    );
    let client = Client::new(servers.iter().zip(0..).map(|(server, priority)| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            timeout,
        )
        .unwrap();
        Provider {
            pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
            key: format!("p{priority}"),
            name: String::new(),
            priority,
            backbone: None,
        }
    }));
    (Arc::new(client), Arc::new(layout))
}

#[tokio::test]
async fn a_provider_copy_after_a_damaged_repair_skips_a_bad_cache_and_clears_the_hole() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.iter().cloned())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let damaged = corpus.articles[MISSING].message_id.clone();
    let cache = Arc::new(Cache::new(true, 1_000_000));
    cache.insert(&damaged, &kept(0, bytes::Bytes::from(vec![9; 2])));
    // The lookup installs once, so shared state turns the local repair off later.
    let local = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let lookup = Arc::clone(&local);
    client.set_repairs(Box::new(move |id| {
        if !lookup.load(std::sync::atomic::Ordering::SeqCst)
            || !matches!(id, infinidysk_nntp::RepairKey::Article(id) if id == damaged)
        {
            return None;
        }
        Some(Box::pin(async {
            Err(infinidysk_nntp::Error::Repair(
                "stored article is missing or corrupt",
            ))
        }))
    }));
    let gaps = Arc::new(Gaps::default());
    gaps.refresh([MISSING].into_iter().collect(), true);

    let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 3)
        .with_cache(cache)
        .with_gaps(Arc::clone(&gaps));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, corpus.data, "a wrong-size cache entry is not served");

    local.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut reader = SegmentReader::new(client, layout, 3).with_gaps(gaps);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(
        bytes, corpus.data,
        "a hole a provider served is asked again"
    );
}

#[tokio::test]
async fn a_damaged_local_repair_falls_back_to_providers_and_reports_only_when_they_miss() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    for provider_has_it in [true, false] {
        let served = corpus
            .articles
            .iter()
            .enumerate()
            .filter_map(|(i, a)| (provider_has_it || i != MISSING).then_some(a.clone()));
        let server = LoopbackServer::start(served).await.unwrap();
        let (client, layout) = setup(&corpus, &server);
        let damaged = corpus.articles[MISSING].message_id.clone();
        client.set_repairs(Box::new(move |id| {
            if !matches!(id, infinidysk_nntp::RepairKey::Article(id) if id == damaged) {
                return None;
            }
            Some(Box::pin(async {
                Err(infinidysk_nntp::Error::Repair(
                    "stored article is missing or corrupt",
                ))
            }))
        }));
        let mut reader = SegmentReader::new(client, layout, 3);
        let mut bytes = Vec::new();
        let result = reader.read_to_end(&mut bytes).await;
        if provider_has_it {
            result.unwrap();
            assert_eq!(bytes, corpus.data, "the provider's copy serves the article");
        } else {
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("stored article is missing or corrupt"),
                "the local error is reported when no provider has the article: {error}"
            );
        }
    }
}

#[tokio::test]
async fn a_repair_storage_outage_serves_providers_and_never_fills_or_reports_a_hole() {
    let corpus = Corpus::generate(1025, 12, ARTICLE_SIZE);
    for provider_has_it in [true, false] {
        let served = corpus
            .articles
            .iter()
            .enumerate()
            .filter_map(|(i, a)| (provider_has_it || i != MISSING).then_some(a.clone()));
        let server = LoopbackServer::start(served).await.unwrap();
        let (client, layout) = setup(&corpus, &server);
        let repaired = corpus.articles[MISSING].message_id.clone();
        client.set_repairs(Box::new(move |id| {
            if !matches!(id, infinidysk_nntp::RepairKey::Article(id) if id == repaired) {
                return None;
            }
            Some(Box::pin(async {
                Err(infinidysk_nntp::Error::RepairUnavailable)
            }))
        }));
        // A known hole would normally play as filler without asking anyone.
        let gaps = Arc::new(Gaps::default());
        gaps.refresh([MISSING].into_iter().collect(), true);
        let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&reported);
        let mut reader = SegmentReader::new(client, layout, 3)
            .with_gaps(gaps)
            .with_report(Arc::new(move |index, _| seen.lock().unwrap().push(index)));
        let mut bytes = Vec::new();
        let result = reader.read_to_end(&mut bytes).await;
        if provider_has_it {
            result.unwrap();
            assert_eq!(bytes, corpus.data, "the provider's copy serves the article");
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), "repair storage is unavailable");
            assert_eq!(bytes, &corpus.data[..MISSING * ARTICLE_SIZE], "no filler");
        }
        assert!(reported.lock().unwrap().is_empty(), "no hole is reported");
    }
}

/// A body to keep in a cache, posted at `offset` and announcing its own length.
fn kept(offset: u64, data: bytes::Bytes) -> infinidysk_nntp::Body {
    infinidysk_nntp::Body {
        provider: None,
        inferred: None,
        announced: data.len() as u64,
        data,
        offset,
        file_size: 0,
        part: None,
        total: None,
    }
}

/// `wire` with its `pcrc32=` value replaced by `crc`.
fn with_crc(wire: &[u8], crc: &str) -> Vec<u8> {
    let key = b"pcrc32=";
    let at = wire.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
    [&wire[..at], crc.as_bytes(), &wire[at + 8..]].concat()
}

#[tokio::test]
async fn a_retry_never_mixes_its_bytes_with_a_failed_copy_already_read() {
    const SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    let crc = |wire: &[u8]| {
        let key = b"pcrc32=";
        let at = wire.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
        String::from_utf8(wire[at..at + 8].to_vec()).unwrap()
    };
    let good = crc(&corpus.articles[0].wire);
    // Another post's bytes posted the same way, failing the right article's CRC; and the
    // right bytes with a CRC that fails.
    let other = Corpus::generate(7, 1, SIZE).articles[0].wire.clone();
    let wrong = with_crc(&other, &good);
    let damaged = with_crc(&corpus.articles[0].wire, "0badc0de");
    for (copy, differs) in [(wrong, true), (damaged, false)] {
        let mut first = corpus.articles.clone();
        first[0].wire = copy;
        // A second per article, so the reader takes streamed bytes before the CRC fails.
        let slow = Impairment {
            bandwidth: Some(SIZE as u64),
            ..Impairment::default()
        };
        let a = LoopbackServer::start_impaired(first, slow).await.unwrap();
        let b = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let (client, layout) = setup_on(&corpus, &[&a, &b]);
        let mut reader = SegmentReader::new(client, layout, 1);
        let mut head = vec![0; 1024];
        let n = reader.read(&mut head).await.unwrap();
        assert!(n > 0, "streamed bytes are read before the article ends");
        let mut rest = Vec::new();
        if differs {
            // The bytes already read are the failed copy's; the read says so before any
            // byte of the second copy follows them.
            let error = reader.read_to_end(&mut rest).await.unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            let taken = n + rest.len();
            assert!(
                taken < SIZE,
                "the end of the segment waited for the whole copy"
            );
            let mut tail = Vec::new();
            reader.read_to_end(&mut tail).await.unwrap();
            assert_eq!(
                tail,
                corpus.data[taken..],
                "the next read serves the whole copy"
            );
        } else {
            reader.read_to_end(&mut rest).await.unwrap();
            assert_eq!([&head[..n], &rest[..]].concat(), corpus.data);
        }
    }
}

#[tokio::test]
async fn whole_articles_waits_for_verified_copy_on_slow_crc_failure() {
    const SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    let key = b"pcrc32=";
    let wire = &corpus.articles[0].wire;
    let at = wire.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
    let good = String::from_utf8(wire[at..at + 8].to_vec()).unwrap();
    let other = Corpus::generate(7, 1, SIZE).articles[0].wire.clone();
    let mut first = corpus.articles.clone();
    first[0].wire = with_crc(&other, &good);
    let slow = Impairment {
        bandwidth: Some(SIZE as u64),
        ..Impairment::default()
    };
    let a = LoopbackServer::start_impaired(first, slow).await.unwrap();
    let b = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup_on(&corpus, &[&a, &b]);
    let trace = Arc::new(Trace::new(1024));
    let mut reader = SegmentReader::new(client, layout, 1)
        .with_whole_articles()
        .with_trace(Arc::clone(&trace));
    let mut head = vec![0; 1024];
    reader.read_exact(&mut head).await.unwrap();
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).await.unwrap();
    assert_eq!([&head[..], &rest[..]].concat(), corpus.data);
    assert!(
        !trace
            .records()
            .0
            .iter()
            .any(|record| matches!(record.event, Event::Partial { .. })),
        "whole_articles must not emit Event::Partial"
    );
}

#[tokio::test]
async fn a_retry_after_a_seek_compares_only_the_bytes_read() {
    const SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    let key = b"pcrc32=";
    let wire = &corpus.articles[0].wire;
    let at = wire.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
    let good = String::from_utf8(wire[at..at + 8].to_vec()).unwrap();
    // A copy that differs only before the seek point, failing the right CRC.
    let mut differs = corpus.data.clone();
    for byte in &mut differs[..500] {
        *byte ^= 0xFF;
    }
    let mut copy = infinidysk_testkit::post("x", "loopback.bin", &differs, SIZE).remove(0);
    copy.message_id.clone_from(&corpus.articles[0].message_id);
    copy.wire = with_crc(&copy.wire, &good);
    let slow = Impairment {
        bandwidth: Some(SIZE as u64),
        ..Impairment::default()
    };
    let a = LoopbackServer::start_impaired([copy], slow).await.unwrap();
    let b = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup_on(&corpus, &[&a, &b]);
    let mut reader = SegmentReader::new(client, layout, 1);
    reader.seek(SeekFrom::Start(1000)).await.unwrap();
    let mut head = vec![0; 100];
    let n = reader.read(&mut head).await.unwrap();
    assert!(n > 0);
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).await.unwrap();
    assert_eq!([&head[..n], &rest[..]].concat(), corpus.data[1000..]);
}

#[tokio::test]
async fn playback_hedge_avoids_stalled_connection_for_cached_and_uncached_reads() {
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    const SIZE: usize = 32 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);

    for cached in [false, true] {
        // Primary accepts a single connection, greets, and stalls the first BODY reply.
        let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary_port = primary_listener.local_addr().unwrap().port();
        let primary_task = tokio::spawn(async move {
            let (mut stream, _) = primary_listener.accept().await.unwrap();
            stream.write_all(b"200 ready\r\n").await.unwrap();
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let backup = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let downloads = Downloads::new(8);
        let primary_pool = Pool::new(
            Endpoint::new(
                "127.0.0.1",
                primary_port,
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap(),
            PoolConfig {
                max_connections: 1,
                pipeline_depth: 2,
                idle_timeout: Duration::from_secs(60),
                min_connections: 0,
            },
            Arc::clone(&downloads),
        )
        .unwrap();
        let backup_pool = Pool::new(
            Endpoint::new(
                "127.0.0.1",
                backup.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap(),
            PoolConfig {
                max_connections: 2,
                pipeline_depth: 2,
                idle_timeout: Duration::from_secs(60),
                min_connections: 0,
            },
            Arc::clone(&downloads),
        )
        .unwrap();
        let client = Arc::new(Client::new([
            Provider {
                pool: primary_pool,
                key: "primary".into(),
                name: String::new(),
                priority: 0,
                backbone: None,
            },
            Provider {
                pool: backup_pool,
                key: "backup".into(),
                name: String::new(),
                priority: 1,
                backbone: None,
            },
        ]));
        let layout = Arc::new(Layout::new(vec![Segment {
            message_id: corpus.articles[0].message_id.clone(),
            size: SIZE as u64,
            expect: None,
            trusted: false,
        }]));
        let trace = Arc::new(Trace::new(1024));
        let mut reader = SegmentReader::new(Arc::clone(&client), layout, 1)
            .with_prewarm(false)
            .with_trace(Arc::clone(&trace));
        if cached {
            reader = reader.with_cache(Arc::new(Cache::new(true, 1024 * 1024)));
        }

        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_to_end(&mut out))
            .await
            .expect("hedge should rescue playback before primary times out")
            .unwrap();
        assert_eq!(out, corpus.data, "cached={cached}");
        assert!(
            trace.summary().hedges >= 1,
            "expected hedge for cached={cached}"
        );
        assert_eq!(
            backup.body_commands(),
            1,
            "backup should serve the hedge for cached={cached}"
        );
        assert!(
            client.stats()[0]
                .connections
                .iter()
                .all(|c| c.requests <= 1),
            "primary's stalled socket must not receive the hedge (cached={cached})"
        );

        primary_task.abort();
    }
}

#[tokio::test]
async fn playback_hedge_prefers_a_peer_even_when_the_stalled_provider_looks_less_busy() {
    // One request on each provider occupies 1/8 of A and 1/4 of B.
    check_playback_hedge([(4, 2), (2, 2)]).await;
}

#[tokio::test]
async fn playback_hedge_finds_spare_capacity_beyond_the_first_provider() {
    // A's only socket is stalled. Its empty pipeline slots make it look less busy
    // than B, which has a whole socket free.
    check_playback_hedge([(1, 4), (2, 1)]).await;
}

async fn check_playback_hedge(pools: [(usize, usize); 2]) {
    for cached in [false, true] {
        tokio::time::timeout(Duration::from_secs(3), async {
            let corpus = Corpus::generate(1025, 2, ARTICLE_SIZE);
            let a = LoopbackServer::start(corpus.articles.clone())
                .await
                .unwrap();
            let b = LoopbackServer::start(corpus.articles.clone())
                .await
                .unwrap();
            let mut providers = Vec::new();
            for (server, (max_connections, pipeline_depth)) in [&a, &b].into_iter().zip(pools) {
                let port = server.addr().port();
                let endpoint = Endpoint::new(
                    "127.0.0.1",
                    port,
                    TlsMode::Plain,
                    None,
                    Duration::from_secs(10),
                )
                .unwrap();
                let pool = Pool::with_own_downloads(
                    endpoint,
                    PoolConfig {
                        max_connections,
                        pipeline_depth,
                        idle_timeout: Duration::from_secs(30),
                        min_connections: 0,
                    },
                )
                .unwrap();
                pool.prewarm(max_connections).await;
                providers.push(Provider {
                    pool,
                    key: port.to_string(),
                    name: String::new(),
                    priority: 0,
                    backbone: Some(port.to_string()),
                });
            }
            let client = Arc::new(Client::new(providers));
            let (_, layout) = setup(&corpus, &a);
            let trace = Arc::new(Trace::new(256));
            let head = &corpus.articles[0].message_id;
            let later = corpus.articles[1].message_id.clone();
            let (started, _hold_head) = a.hold_article(head);
            let (prefetched, _hold_later) = b.hold_article(&later);
            let (release, gate) = tokio::sync::watch::channel(false);
            let mut reader = SegmentReader::new(client, layout, 2)
                .with_prewarm(false)
                .with_trace(Arc::clone(&trace))
                .with_access(Arc::new(move |id| {
                    let wait = id == later;
                    let mut gate = gate.clone();
                    Box::pin(async move {
                        if wait {
                            gate.wait_for(|open| *open).await.unwrap();
                        }
                        Ok(())
                    })
                }));
            if cached {
                reader = reader.with_cache(Arc::new(Cache::new(true, 1_000_000)));
            }
            let mut out = vec![0; ARTICLE_SIZE];
            let read = reader.read_exact(&mut out);
            tokio::pin!(read);
            tokio::select! {
                result = &mut read => panic!("head finished before the stall: {result:?}"),
                arrived = started => arrived.unwrap(),
            }
            // Keep both requests in flight. A second copy on A would stall too.
            let (_duplicate, _hold_duplicate) = a.hold_article(head);
            release.send_replace(true);
            prefetched.await.unwrap();
            read.await.unwrap();
            assert_eq!(out, corpus.data[..ARTICLE_SIZE]);
            assert_eq!(a.body_counts().get(head), Some(&1));
            assert_eq!(b.body_counts().get(head), Some(&1));
            assert_eq!(trace.summary().hedges_won, 1);
        })
        .await
        .expect("the peer should rescue the head while read-ahead is held");
    }
}

#[tokio::test]
async fn mid_body_stall_is_hedged_even_before_later_segment_arrives() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const SIZE: usize = 64 * 1024;
    let corpus = Corpus::generate(1025, 4, SIZE);
    let articles = corpus.articles.clone();

    // Primary sends 222 + first half of every body promptly, then stalls 4 s mid-body,
    // so later segments never finish ahead of segment 0 (`later == false`).
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    let primary_task = tokio::spawn(async move {
        let mut tasks = Vec::new();
        while let Ok((stream, _)) = primary_listener.accept().await {
            let articles = articles.clone();
            tasks.push(tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let _ = write.write_all(b"200 ready\r\n").await;
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(article) = articles.iter().find(|a| line.contains(&a.message_id)) {
                        let head = format!("222 0 <{}> body follows\r\n", article.message_id);
                        let _ = write.write_all(head.as_bytes()).await;
                        let half = article.wire.len() / 2;
                        let _ = write.write_all(&article.wire[..half]).await;
                        let _ = write.flush().await;
                        tokio::time::sleep(Duration::from_secs(4)).await;
                        let _ = write.write_all(&article.wire[half..]).await;
                        let _ = write.flush().await;
                    }
                }
            }));
        }
        drop(tasks);
    });

    // Same-priority prewarmed peer is idle and healthy, so `can_hedge` is true.
    let fast = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 2,
        idle_timeout: Duration::from_secs(60),
        min_connections: 0,
    };
    let primary_pool = Pool::new(
        Endpoint::new(
            "127.0.0.1",
            primary_port,
            TlsMode::Plain,
            None,
            Duration::from_secs(6),
        )
        .unwrap(),
        config,
        Arc::clone(&downloads),
    )
    .unwrap();
    let fast_pool = Pool::new(
        Endpoint::new(
            "127.0.0.1",
            fast.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(6),
        )
        .unwrap(),
        config,
        Arc::clone(&downloads),
    )
    .unwrap();
    fast_pool.prewarm(2).await;

    let client = Arc::new(Client::new([
        Provider {
            pool: primary_pool,
            key: "slow".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        },
        Provider {
            pool: fast_pool,
            key: "fast".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        },
    ]));
    let (_, layout) = setup(&corpus, &fast);
    let trace = Arc::new(Trace::new(2048));
    // Gate later prefetches behind an explicit Notify so `fast` stays idle and `later`
    // stays false until segment 0 is rescued via spare-capacity hedging.
    let seg0_id = corpus.articles[0].message_id.clone();
    let release_later = Arc::new(tokio::sync::Notify::new());
    let mut reader = SegmentReader::new(client, layout, 4)
        .with_prewarm(false)
        .with_trace(Arc::clone(&trace))
        .with_access(Arc::new({
            let release_later = Arc::clone(&release_later);
            move |id| {
                let blocked = id != seg0_id;
                let release_later = Arc::clone(&release_later);
                Box::pin(async move {
                    if blocked {
                        release_later.notified().await;
                    }
                    Ok(())
                })
            }
        }));

    // Read the first byte from the active partial transfer, proving we are in Transfer.
    let mut out = vec![0u8; SIZE];
    tokio::time::timeout(Duration::from_millis(500), reader.read_exact(&mut out[..1]))
        .await
        .expect("first partial bytes should arrive promptly")
        .unwrap();
    assert_eq!(
        fast.body_commands(),
        0,
        "later prefetches are gated so fast stays idle and later == false"
    );

    // The rest of segment 0 stalls mid-body; hedging must rescue it before the 4 s stall.
    tokio::time::timeout(
        Duration::from_millis(2000),
        reader.read_exact(&mut out[1..]),
    )
    .await
    .expect("mid-body stall should be hedged before the 4 s stall finishes")
    .unwrap();
    assert_eq!(out, corpus.data[..SIZE]);
    assert!(trace.summary().hedges >= 1);
    assert!(fast.body_commands() >= 1);

    release_later.notify_waiters();
    primary_task.abort();
}

#[tokio::test]
async fn slow_trickling_head_is_hedged_after_later_segment_finishes() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const SIZE: usize = 64 * 1024;
    let corpus = Corpus::generate(1025, 4, SIZE);
    let articles = corpus.articles.clone();
    let seg0_id = corpus.articles[0].message_id.clone();
    let seg0_requests = Arc::new(AtomicUsize::new(0));

    // One provider with 2 connections: the first request for segment 0 trickles bytes
    // every 50 ms (~2.5 s total, keeping `v.quiet` well below MIN_TRANSFER_STALL = 1 s),
    // while later segments and the rescue hedge for segment 0 finish immediately.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_task = tokio::spawn({
        let seg0_id = seg0_id.clone();
        let seg0_requests = Arc::clone(&seg0_requests);
        async move {
            let mut tasks = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                let articles = articles.clone();
                let seg0_id = seg0_id.clone();
                let seg0_requests = Arc::clone(&seg0_requests);
                tasks.push(tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let _ = write.write_all(b"200 ready\r\n").await;
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Some(article) =
                            articles.iter().find(|a| line.contains(&a.message_id))
                        {
                            let head = format!("222 0 <{}> body follows\r\n", article.message_id);
                            let _ = write.write_all(head.as_bytes()).await;
                            let slow = article.message_id == seg0_id
                                && seg0_requests.fetch_add(1, Ordering::SeqCst) == 0;
                            if slow {
                                // ~50 chunks * 50 ms = ~2.5 s total, with max silence ~50 ms.
                                let chunk = (article.wire.len() / 50).max(1);
                                for part in article.wire.chunks(chunk) {
                                    if write.write_all(part).await.is_err() {
                                        break;
                                    }
                                    let _ = write.flush().await;
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                            } else {
                                let _ = write.write_all(&article.wire).await;
                                let _ = write.flush().await;
                            }
                        }
                    }
                }));
            }
            drop(tasks);
        }
    });

    let downloads = Downloads::new(16);
    let pool = Pool::new(
        Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(6),
        )
        .unwrap(),
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        downloads,
    )
    .unwrap();
    pool.prewarm(2).await;

    let client = Arc::new(Client::new([Provider {
        pool,
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));
    let trace = Arc::new(Trace::new(2048));
    let mut reader = SegmentReader::new(client, layout, 4)
        .with_prewarm(false)
        .with_trace(Arc::clone(&trace));

    let mut out = vec![0u8; SIZE];
    tokio::time::timeout(Duration::from_millis(1500), reader.read_exact(&mut out))
        .await
        .expect("slow-trickling head should be hedged once later segments finish")
        .unwrap();
    assert_eq!(out, corpus.data[..SIZE]);
    assert!(
        trace.summary().hedges >= 1,
        "expected a rescue hedge once later segments finished"
    );
    assert!(
        seg0_requests.load(Ordering::SeqCst) >= 2,
        "expected segment 0 to be fetched a second time by the hedge"
    );

    server_task.abort();
}

#[tokio::test]
async fn bandwidth_paced_head_is_not_hedged_as_slow_outlier() {
    use infinidysk_nntp::Bandwidth;

    // Exceeds the 128 KiB NNTP read buffer so `fill_timed()` enters `pay()` mid-body,
    // holding segment 0 on the local bandwidth limiter past `MIN_HEDGE_DELAY` (500 ms).
    const SIZE: usize = 200 * 1024;
    let corpus = Corpus::generate(1025, 2, SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();

    // 150 KB/s (burst 250 ms = ~37.5 KB) makes the 200 KiB head take ~1.1 s locally.
    let bandwidth = Arc::new(Bandwidth::new(Some(150_000)));
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(6),
    )
    .unwrap()
    .with_bandwidth(bandwidth);
    let pool = Pool::new(
        endpoint,
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Downloads::new(8),
    )
    .unwrap();
    pool.prewarm(2).await;

    let client = Arc::new(Client::new([Provider {
        pool,
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));
    // Pre-cache segment 1 so it finishes immediately (`later_finished == true`) while
    // segment 0 is still locally paced by the bandwidth limiter.
    let cache = Arc::new(Cache::new(true, (SIZE * 2) as u64));
    cache.insert(
        &corpus.articles[1].message_id,
        &kept(0, bytes::Bytes::copy_from_slice(&corpus.data[SIZE..])),
    );
    let trace = Arc::new(Trace::new(2048));
    let mut reader = SegmentReader::new(client, layout, 2)
        .with_prewarm(false)
        .with_cache(cache)
        .with_trace(Arc::clone(&trace));

    let started = std::time::Instant::now();
    let mut out = vec![0u8; SIZE];
    tokio::time::timeout(Duration::from_secs(4), reader.read_exact(&mut out))
        .await
        .expect("locally paced head finishes within timeout")
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(600),
        "test must exceed MIN_HEDGE_DELAY (500 ms) so slow_outlier would fire without the pacing guard"
    );
    assert_eq!(out, corpus.data[..SIZE]);
    assert_eq!(
        trace.summary().hedges,
        0,
        "locally bandwidth-paced head must not be hedged as a slow outlier"
    );
    assert_eq!(
        server.body_commands(),
        1,
        "segment 0 should be fetched only once when slowed by the local limiter"
    );
}

#[tokio::test]
async fn local_admission_wait_does_not_trigger_immediate_slow_outlier_hedge() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const SIZE: usize = 64 * 1024;
    let corpus = Corpus::generate(1025, 2, SIZE);
    let articles = corpus.articles.clone();
    let seg0_id = corpus.articles[0].message_id.clone();
    let seg0_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // Provider answers segment 0 in ~60 ms (well under MIN_HEDGE_DELAY = 500 ms), after
    // sending the first chunk immediately so the reader polls `poll_head` during Transfer.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_task = tokio::spawn({
        let seg0_id = seg0_id.clone();
        let seg0_requests = Arc::clone(&seg0_requests);
        async move {
            let mut tasks = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                let articles = articles.clone();
                let seg0_id = seg0_id.clone();
                let seg0_requests = Arc::clone(&seg0_requests);
                tasks.push(tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let _ = write.write_all(b"200 ready\r\n").await;
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Some(article) =
                            articles.iter().find(|a| line.contains(&a.message_id))
                        {
                            if article.message_id == seg0_id {
                                seg0_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            }
                            let head = format!("222 0 <{}> body follows\r\n", article.message_id);
                            let _ = write.write_all(head.as_bytes()).await;
                            let half = article.wire.len() / 2;
                            let _ = write.write_all(&article.wire[..half]).await;
                            let _ = write.flush().await;
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            let _ = write.write_all(&article.wire[half..]).await;
                            let _ = write.flush().await;
                        }
                    }
                }));
            }
            drop(tasks);
        }
    });

    let pool = Pool::new(
        Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(6),
        )
        .unwrap(),
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Downloads::new(8),
    )
    .unwrap();
    pool.prewarm(2).await;

    let client = Arc::new(Client::new([Provider {
        pool,
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));
    // Pre-cache segment 1 so `later_finished == true` while segment 0 waits on local
    // publication admission (`with_access`) for 600 ms (> MIN_HEDGE_DELAY).
    let cache = Arc::new(Cache::new(true, (SIZE * 2) as u64));
    cache.insert(
        &corpus.articles[1].message_id,
        &kept(0, bytes::Bytes::copy_from_slice(&corpus.data[SIZE..])),
    );
    let trace = Arc::new(Trace::new(2048));
    let mut reader = SegmentReader::new(client, layout, 2)
        .with_prewarm(false)
        .with_cache(cache)
        .with_trace(Arc::clone(&trace))
        .with_access(Arc::new({
            let seg0_id = seg0_id.clone();
            move |id| {
                let hold = id == seg0_id;
                Box::pin(async move {
                    if hold {
                        tokio::time::sleep(Duration::from_millis(600)).await;
                    }
                    Ok(())
                })
            }
        }));

    let mut out = vec![0u8; SIZE];
    tokio::time::timeout(Duration::from_secs(4), reader.read_exact(&mut out))
        .await
        .expect("segment 0 finishes promptly once admitted")
        .unwrap();
    assert_eq!(out, corpus.data[..SIZE]);
    assert_eq!(
        trace.summary().hedges,
        0,
        "local admission wait must not count toward slow_outlier provider wire time"
    );
    assert_eq!(
        seg0_requests.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "segment 0 should be fetched once when only local admission was slow"
    );

    server_task.abort();
}

#[tokio::test]
async fn head_failure_does_not_abort_active_rescue_hedge() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const SIZE: usize = 32 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    let article = corpus.articles[0].clone();
    let head_timed_out = Arc::new(tokio::sync::Notify::new());
    let release_hedge = Arc::clone(&head_timed_out);

    // Single provider with 2 connections and a 1.5 s timeout (1 s margin past the 500 ms
    // hedge delay):
    // - Connection 1 (head) stalls silently until head.task fails with Timeout.
    // - Connection 2 (hedge) answers only after `trace` confirms head timed out.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_task = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        first.write_all(b"200 ready\r\n").await.unwrap();
        let mut buf = [0u8; 256];
        let _ = first.read(&mut buf).await;

        let (second, _) = listener.accept().await.unwrap();
        let rescue = tokio::spawn(async move {
            let (read, mut write) = second.into_split();
            write.write_all(b"200 ready\r\n").await.unwrap();
            let mut lines = BufReader::new(read).lines();
            if let Ok(Some(_)) = lines.next_line().await {
                release_hedge.notified().await;
                let head = format!("222 0 <{}> body follows\r\n", article.message_id);
                let _ = write.write_all(head.as_bytes()).await;
                let _ = write.write_all(&article.wire).await;
                let _ = write.flush().await;
            }
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop((first, rescue));
    });

    let downloads = Downloads::new(8);
    let pool = Pool::new(
        Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_millis(1500),
        )
        .unwrap(),
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Arc::clone(&downloads),
    )
    .unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(vec![Segment {
        message_id: corpus.articles[0].message_id.clone(),
        size: SIZE as u64,
        expect: None,
        trusted: false,
    }]));
    let trace = Arc::new(Trace::new(1024));
    let mut reader = SegmentReader::new(client, layout, 1)
        .with_prewarm(false)
        .with_trace(Arc::clone(&trace));

    // Release the hedge reply only after the head fetch has actually timed out.
    let watcher = tokio::spawn({
        let trace = Arc::clone(&trace);
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            while tokio::time::Instant::now() < deadline {
                let done = trace.records().0.iter().any(|record| {
                    matches!(
                        record.event,
                        Event::Segment {
                            hedge: false,
                            step: Step::Done {
                                outcome: infinidysk_core::trace::Outcome::NotRetrieved(_),
                                ..
                            },
                            ..
                        }
                    )
                });
                if done {
                    head_timed_out.notify_one();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    });

    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(4), reader.read_to_end(&mut out))
        .await
        .expect("active hedge should complete after head fails with Timeout")
        .unwrap();
    assert_eq!(out, corpus.data);
    assert!(trace.summary().hedges >= 1);
    assert!(trace.summary().hedges_won >= 1);

    watcher.abort();
    server_task.abort();
}

/// `wire` with one payload byte changed, so its CRC no longer matches.
fn corrupted(wire: &[u8]) -> Vec<u8> {
    let mut wire = wire.to_vec();
    let mid = wire.len() / 2;
    let at = (mid..wire.len())
        .find(|&i| wire[i].is_ascii_alphanumeric())
        .expect("a yEnc payload holds plain characters");
    wire[at] = if wire[at] == b'A' { b'B' } else { b'A' };
    wire
}

#[tokio::test]
async fn a_hedge_that_finds_only_a_corrupt_copy_does_not_replace_a_live_head() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const SIZE: usize = 64 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    let articles = corpus.articles.clone();

    // One provider. Its first connection sends half the body, stalls 1.5 s mid-body,
    // then completes it intact. Later connections (the hedge's) send a copy whose CRC
    // fails, so the hedge's only copy is corrupt.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let mut first = true;
        while let Ok((stream, _)) = listener.accept().await {
            let articles = articles.clone();
            let stalls = std::mem::replace(&mut first, false);
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let _ = write.write_all(b"200 ready\r\n").await;
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Some(article) = articles.iter().find(|a| line.contains(&a.message_id))
                    else {
                        continue;
                    };
                    let head = format!("222 0 <{}> body follows\r\n", article.message_id);
                    let _ = write.write_all(head.as_bytes()).await;
                    if stalls {
                        let half = article.wire.len() / 2;
                        let _ = write.write_all(&article.wire[..half]).await;
                        let _ = write.flush().await;
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        let _ = write.write_all(&article.wire[half..]).await;
                    } else {
                        let _ = write.write_all(&corrupted(&article.wire)).await;
                    }
                    let _ = write.flush().await;
                }
            });
        }
    });

    let pool = Pool::new(
        Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(6),
        )
        .unwrap(),
        PoolConfig {
            max_connections: 2,
            pipeline_depth: 2,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Downloads::new(16),
    )
    .unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(vec![Segment {
        message_id: corpus.articles[0].message_id.clone(),
        size: SIZE as u64,
        expect: None,
        trusted: false,
    }]));
    let trace = Arc::new(Trace::new(2048));
    let mut reader = SegmentReader::new(client, layout, 1)
        .with_prewarm(false)
        .with_trace(Arc::clone(&trace));

    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(4), reader.read_to_end(&mut out))
        .await
        .expect("the live head should finish after its mid-body stall")
        .unwrap();
    assert!(
        out == corpus.data,
        "the head's intact copy is served, not filler"
    );
    let summary = trace.summary();
    assert!(summary.hedges >= 1, "the mid-body stall is hedged");
    assert_eq!(summary.hedges_won, 0, "a corrupt copy never wins");

    server.abort();
}

/// What a [`scripted`] provider does for one request.
enum Act {
    Send(Vec<u8>),
    Sleep(Duration),
    Wait(Arc<tokio::sync::Notify>),
}

/// A one-provider client whose loopback server answers each request on connection `n`
/// (counted from 0, in accept order) with `script(n, article)`.
fn scripted(
    articles: Vec<infinidysk_testkit::Article>,
    max_connections: usize,
    script: impl Fn(usize, &infinidysk_testkit::Article) -> Vec<Act> + Send + Sync + 'static,
) -> (Arc<Client>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = Arc::new(script);
    let server = tokio::spawn(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let mut n = 0;
        while let Ok((stream, _)) = listener.accept().await {
            let (articles, script, conn) = (articles.clone(), Arc::clone(&script), n);
            n += 1;
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let _ = write.write_all(b"200 ready\r\n").await;
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Some(article) = articles.iter().find(|a| line.contains(&a.message_id))
                    else {
                        continue;
                    };
                    for act in script(conn, article) {
                        match act {
                            Act::Send(bytes) => {
                                let _ = write.write_all(&bytes).await;
                                let _ = write.flush().await;
                            }
                            Act::Sleep(delay) => tokio::time::sleep(delay).await,
                            Act::Wait(notify) => notify.notified().await,
                        }
                    }
                }
            });
        }
    });
    let pool = Pool::new(
        Endpoint::new(
            "127.0.0.1",
            port,
            TlsMode::Plain,
            None,
            Duration::from_secs(6),
        )
        .unwrap(),
        PoolConfig {
            max_connections,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(60),
            min_connections: 0,
        },
        Downloads::new(16),
    )
    .unwrap();
    let client = Client::new([Provider {
        pool,
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]);
    (Arc::new(client), server)
}

fn body_follows(article: &infinidysk_testkit::Article) -> Act {
    Act::Send(format!("222 0 <{}> body follows\r\n", article.message_id).into_bytes())
}

fn one_segment(corpus: &Corpus, expect: Option<Expect>) -> Arc<Layout> {
    Arc::new(Layout::new(vec![Segment {
        message_id: corpus.articles[0].message_id.clone(),
        size: (corpus.data.len() / corpus.articles.len()) as u64,
        expect,
        trusted: false,
    }]))
}

#[tokio::test]
async fn recent_status_fragments_and_body_bytes_prevent_read_ahead_hedges() {
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout};

    for in_body in [false, true] {
        let sizes = [64_000, 768_000, 64_000, 64_000];
        let mut expected = Vec::new();
        let mut articles = vec![];
        let mut segments = vec![];
        let cache = Arc::new(Cache::new(true, 2_000_000));
        for (i, size) in sizes.into_iter().enumerate() {
            let mut corpus = Corpus::generate(1025, 1, size);
            let mut article = corpus.articles.pop().unwrap();
            article.message_id = format!("fragment-{i}@loopback");
            expected.extend_from_slice(&corpus.data);
            if i == 2 {
                cache.insert(&article.message_id, &kept(0, corpus.data.into()));
            }
            segments.push(Segment {
                message_id: article.message_id.clone(),
                size: size as u64,
                expect: None,
                trusted: true,
            });
            articles.push(article);
        }
        let release = Arc::new(Notify::new());
        let (client, server) = scripted(articles, 3, {
            let release = Arc::clone(&release);
            move |_, article| {
                let mut out = vec![];
                if article.message_id == "fragment-1@loopback" {
                    let mut wire =
                        format!("222 0 <{}> body follows\r\n", article.message_id).into_bytes();
                    wire.extend_from_slice(&article.wire);
                    let n = if in_body { 32_000 } else { 3 };
                    for part in wire[..3 * n].chunks(n) {
                        if !out.is_empty() {
                            out.push(Act::Sleep(Duration::from_millis(600)));
                        }
                        out.push(Act::Send(part.to_vec()));
                    }
                    out.push(Act::Wait(Arc::clone(&release)));
                    out.push(Act::Send(wire[3 * n..].to_vec()));
                } else {
                    if article.message_id == "fragment-3@loopback" {
                        out.push(Act::Sleep(Duration::from_millis(1400)));
                    }
                    out.extend([body_follows(article), Act::Send(article.wire.clone())]);
                }
                out
            }
        });
        client.prewarm(3).await;
        let trace = Arc::new(Trace::new(1024));
        let mut reader = SegmentReader::new(client, Arc::new(Layout::new(segments)), 4)
            .with_cache(Arc::clone(&cache))
            .with_budget(Budget::new(2_000_000))
            .with_trace(Arc::clone(&trace));
        let done = |segment: u32| {
            trace.records().0.iter().any(|r| {
                matches!(
                    r.event,
                    Event::Segment {
                        segment: s,
                        step: Step::Done { .. },
                        ..
                    } if s == segment
                )
            })
        };
        let mut data = vec![0; 2];
        let start = tokio::time::Instant::now();
        reader.read_exact(&mut data[..1]).await.unwrap();
        sleep(Duration::from_millis(1650)).await;
        // Segment 3 must finish on the wire first, so the only thing blocking a hedge is the
        // recent fragment. Its last fragment left at least 1.2 s after `start`, so before
        // 2.6 s its silence is still under the 1.5 s floor.
        timeout(Duration::from_secs(1), async {
            while !done(3) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(start.elapsed() < Duration::from_millis(2600));
        reader.read_exact(&mut data[1..]).await.unwrap();
        assert_eq!(trace.summary().hedges, 0);
        release.notify_one();
        timeout(Duration::from_secs(2), async {
            while !trace.records().0.iter().any(|r| {
                matches!(
                    r.event,
                    Event::Segment {
                        segment: 1,
                        step: Step::Done { .. },
                        ..
                    }
                )
            }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        reader.read_to_end(&mut data).await.unwrap();
        assert_eq!(data, expected);
        assert_eq!(trace.summary().hedges, 0);
        assert_eq!(cache.stats().memory_hits, 1);
        server.abort();
    }
}

#[tokio::test]
async fn an_early_winner_cannot_replace_a_different_prefix_already_read() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout};

    const SIZE: usize = 128_000;
    let corpus = Corpus::generate(1025, 3, SIZE);
    let wrong = Corpus::generate(1026, 3, SIZE);
    let proof = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (client, server) = scripted(corpus.articles.clone(), 3, {
        let proof = Arc::clone(&proof);
        let release = Arc::clone(&release);
        let target = corpus.articles[1].message_id.clone();
        let later = corpus.articles[2].message_id.clone();
        let wire = &wrong.articles[1].wire;
        let prefix = wire[..wire.len() / 2].to_vec();
        let first = AtomicBool::new(true);
        move |_, article| {
            let mut actions = vec![];
            if article.message_id == target {
                if first.swap(false, Ordering::Relaxed) {
                    return vec![
                        body_follows(article),
                        Act::Send(prefix.clone()),
                        Act::Wait(Arc::new(Notify::new())),
                    ];
                }
                actions.push(Act::Wait(Arc::clone(&release)));
            } else if article.message_id == later {
                actions.push(Act::Wait(Arc::clone(&proof)));
            }
            actions.extend([body_follows(article), Act::Send(article.wire.clone())]);
            actions
        }
    });
    client.prewarm(3).await;
    let layout = Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: SIZE as u64,
                expect: None,
                trusted: true,
            })
            .collect(),
    );
    let trace = Arc::new(Trace::new(1024));
    let mut reader = SegmentReader::new(client, Arc::new(layout), 3)
        .with_budget(Budget::new(4 * SIZE))
        .with_trace(Arc::clone(&trace));
    reader.read_exact(&mut [0]).await.unwrap();
    timeout(Duration::from_secs(2), async {
        while !trace.records().0.iter().any(|r| {
            matches!(
                r.event,
                Event::Segment {
                    segment: 1,
                    step: Step::Receiving { .. },
                    ..
                }
            )
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    proof.notify_one();
    // The later fetch must finish on the wire before it can prove the target silent.
    timeout(Duration::from_secs(2), async {
        while !trace.records().0.iter().any(|r| {
            matches!(
                r.event,
                Event::Segment {
                    segment: 2,
                    step: Step::Done { .. },
                    ..
                }
            )
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    sleep(Duration::from_millis(1550)).await;
    reader.read_exact(&mut [0]).await.unwrap();
    assert_eq!(trace.summary().hedges, 1);
    reader.seek(SeekFrom::Start(SIZE as u64)).await.unwrap();
    let mut prefix = [0; 128];
    reader.read_exact(&mut prefix).await.unwrap();
    assert_eq!(prefix, wrong.data[SIZE..SIZE + prefix.len()]);
    release.notify_one();
    let error = timeout(Duration::from_secs(2), reader.read_to_end(&mut Vec::new()))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(trace.summary().hedges_won, 1);
    server.abort();
}

#[tokio::test]
async fn a_hedge_never_plays_a_copy_posted_somewhere_else() {
    const SIZE: usize = 64 * 1024;
    let corpus = Corpus::generate(1025, 2, SIZE);
    let wrong = corpus.articles[1].wire.clone();
    // The head's connection answers late with the right copy. The hedge's connection has
    // only a copy posted at the second segment's offset.
    let (client, server) = scripted(corpus.articles.clone(), 2, move |conn, article| {
        if conn == 0 {
            vec![
                Act::Sleep(Duration::from_millis(1200)),
                body_follows(article),
                Act::Send(article.wire.clone()),
            ]
        } else {
            vec![body_follows(article), Act::Send(wrong.clone())]
        }
    });
    let trace = Arc::new(Trace::new(2048));
    let mut reader = SegmentReader::new(client, one_segment(&corpus, Some(Expect::at(0))), 1)
        .with_prewarm(false)
        .with_trace(Arc::clone(&trace));

    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(4), reader.read_to_end(&mut out))
        .await
        .unwrap()
        .unwrap();
    assert!(out == corpus.data[..SIZE], "the head's copy is served");
    assert!(trace.summary().hedges >= 1, "the late reply is hedged");
    assert_eq!(trace.summary().hedges_won, 0, "a misplaced copy never wins");
    server.abort();
}

#[tokio::test]
async fn a_missing_head_waits_for_the_in_flight_hedge() {
    const SIZE: usize = 64 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    let hedge_started = Arc::new(tokio::sync::Notify::new());
    let head_done = Arc::new(tokio::sync::Notify::new());
    let trigger_head = Arc::clone(&hedge_started);
    let release_hedge = Arc::clone(&head_done);
    // The head answers 430 once the hedge is in flight; the hedge finishes only after
    // `trace` confirms the head returned NotFound.
    let (client, server) = scripted(corpus.articles.clone(), 2, move |conn, article| {
        if conn == 0 {
            vec![
                Act::Wait(Arc::clone(&trigger_head)),
                Act::Send(b"430 no such article\r\n".to_vec()),
            ]
        } else {
            let half = article.wire.len() / 2;
            trigger_head.notify_one();
            vec![
                body_follows(article),
                Act::Send(article.wire[..half].to_vec()),
                Act::Wait(Arc::clone(&release_hedge)),
                Act::Send(article.wire[half..].to_vec()),
            ]
        }
    });
    let trace = Arc::new(Trace::new(1024));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let report: Report = Arc::new(move |index, fault| {
        let _ = tx.send((index, fault));
    });
    let mut reader = SegmentReader::new(client, one_segment(&corpus, None), 1)
        .with_prewarm(false)
        .with_trace(Arc::clone(&trace))
        .with_report(report);

    let watcher = tokio::spawn({
        let trace = Arc::clone(&trace);
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            while tokio::time::Instant::now() < deadline {
                let done = trace.records().0.iter().any(|record| {
                    matches!(
                        record.event,
                        Event::Segment {
                            hedge: false,
                            step: Step::Done {
                                outcome: infinidysk_core::trace::Outcome::NotFound,
                                ..
                            },
                            ..
                        }
                    )
                });
                if done {
                    head_done.notify_one();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    });

    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(4), reader.read_to_end(&mut out))
        .await
        .unwrap()
        .unwrap();
    assert!(out == corpus.data, "the hedge's copy is served, not filler");
    drop(reader);
    let reported = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
    assert!(
        !matches!(reported, Ok(Some(_))),
        "nothing is reported: {reported:?}"
    );
    watcher.abort();
    server.abort();
}

#[tokio::test]
async fn a_reader_joining_a_stalled_transfer_hedges_it() {
    const SIZE: usize = 64 * 1024;
    let corpus = Corpus::generate(1025, 1, SIZE);
    // The first connection sends part of the body and then stalls well past the test.
    let (client, server) = scripted(corpus.articles.clone(), 2, |conn, article| {
        if conn == 0 {
            vec![
                body_follows(article),
                Act::Send(article.wire[..article.wire.len() / 4].to_vec()),
                Act::Sleep(Duration::from_secs(30)),
                Act::Send(article.wire[article.wire.len() / 4..].to_vec()),
            ]
        } else {
            vec![body_follows(article), Act::Send(article.wire.clone())]
        }
    });
    let cache = Arc::new(Cache::new(true, 1_000_000));
    let layout = one_segment(&corpus, None);
    // The first reader takes one byte and then stops reading, so it never hedges.
    let mut leader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 1)
        .with_prewarm(false)
        .with_cache(Arc::clone(&cache));
    let mut byte = [0; 1];
    leader.read_exact(&mut byte).await.unwrap();

    let trace = Arc::new(Trace::new(1024));
    let mut follower = SegmentReader::new(client, layout, 1)
        .with_prewarm(false)
        .with_cache(cache)
        .with_trace(Arc::clone(&trace));
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), follower.read_to_end(&mut out))
        .await
        .expect("the joined reader hedges the stalled transfer")
        .unwrap();
    assert!(out == corpus.data);
    assert!(
        trace.records().0.iter().any(|record| matches!(
            record.event,
            Event::Segment {
                step: Step::Joined { .. },
                ..
            }
        )),
        "follower must have joined the stalled leader's flight"
    );
    assert!(
        trace.summary().hedges_won >= 1,
        "follower must rescue the stalled flight with a hedge"
    );
    drop(leader);
    server.abort();
}

#[tokio::test]
async fn a_blocked_seek_does_not_wait_behind_another_readers_read_ahead() {
    let corpus = Corpus::generate(1025, 24, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(2);
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: ARTICLE_SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));

    // Hold every read-ahead segment Reader A will queue after reading segment 0.
    let mut holds: Vec<(
        usize,
        tokio::sync::oneshot::Receiver<()>,
        Option<tokio::sync::oneshot::Sender<()>>,
    )> = (1..13)
        .map(|i| {
            let (arrived, release) = server.hold_article(&corpus.articles[i].message_id);
            (i, arrived, Some(release))
        })
        .collect();

    let trace_a = Arc::new(Trace::new(10_000));
    let mut reader_a = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 12)
        .with_prewarm(false)
        .with_trace(Arc::clone(&trace_a));
    // Read all of segment 0 so `consumed` increments and the full 12-segment read-ahead
    // window (segments 1..=12) is scheduled rather than the initial partial-stream window.
    let mut seg0 = vec![0_u8; ARTICLE_SIZE];
    reader_a.read_exact(&mut seg0).await.unwrap();
    assert_eq!(seg0, corpus.data[..ARTICLE_SIZE]);

    // Wait until both permits are held on the server and all 12 read-ahead fetches
    // have reached permit acquisition.
    let mut arrived = Vec::new();
    let arrive_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while arrived.len() < 2 && tokio::time::Instant::now() < arrive_deadline {
        for (idx, (_, rx, _)) in holds.iter_mut().enumerate() {
            if !arrived.contains(&idx) && rx.try_recv().is_ok() {
                arrived.push(idx);
            }
        }
        if arrived.len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    assert_eq!(arrived.len(), 2, "two read-ahead fetches hold both permits");

    let budget_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut budgeted = 0;
    while tokio::time::Instant::now() < budget_deadline {
        budgeted = trace_a
            .records()
            .0
            .into_iter()
            .filter(|e| {
                matches!(
                    e.event,
                    Event::Segment {
                        segment: 1..=12,
                        step: Step::Budgeted,
                        ..
                    }
                )
            })
            .count();
        if budgeted == 12 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        budgeted, 12,
        "all 12 read-ahead fetches reached permit wait"
    );
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert_eq!(downloads.available_permits(), 0);

    // Reader B seeks to segment 20 and blocks waiting for a permit.
    let watch_b = Arc::new(Watch::default());
    let mut reader_b = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 4)
        .with_prewarm(false)
        .with_watch(Arc::clone(&watch_b));
    reader_b
        .seek(SeekFrom::Start((20 * ARTICLE_SIZE) as u64))
        .await
        .unwrap();
    let read_b = tokio::spawn(async move {
        let mut buf = [0_u8; 1];
        reader_b.read_exact(&mut buf).await.unwrap();
        (buf[0], reader_b)
    });
    let permit_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut waiting_for_permit = false;
    while tokio::time::Instant::now() < permit_deadline {
        if let Some((20, Some(view))) = watch_b.head()
            && view.stage == Stage::Permit
        {
            waiting_for_permit = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(waiting_for_permit, "Reader B reached the permit wait stage");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        !read_b.is_finished(),
        "both permits are still held by Reader A"
    );

    // Release one of Reader A's two in-flight read-ahead fetches; the single freed permit
    // must go to Reader B's blocked seek rather than Reader A's 10 queued read-ahead fetches.
    let release_one = holds[arrived[0]].2.take().unwrap();
    let _ = release_one.send(());

    let (byte_b, reader_b) = tokio::time::timeout(Duration::from_secs(2), read_b)
        .await
        .expect("Reader B's seek must not wait behind Reader A's read-ahead")
        .unwrap();
    assert_eq!(byte_b, corpus.data[20 * ARTICLE_SIZE]);

    drop(reader_a);
    drop(reader_b);
    for (_, _, release) in holds {
        if let Some(release) = release {
            let _ = release.send(());
        }
    }
    let cleanup = tokio::time::Instant::now() + Duration::from_secs(2);
    while downloads.available_permits() < 2 && tokio::time::Instant::now() < cleanup {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(downloads.available_permits(), 2, "no permit leaked");
}

#[tokio::test]
async fn a_blocked_reader_joining_a_cached_read_ahead_promotes_its_permit() {
    let corpus = Corpus::generate(1025, 16, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(2);
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: ARTICLE_SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));
    let cache = Arc::new(Cache::new(true, 4 * 1024 * 1024));

    let mut holds: Vec<(
        usize,
        tokio::sync::oneshot::Receiver<()>,
        Option<tokio::sync::oneshot::Sender<()>>,
    )> = (1..13)
        .map(|i| {
            let (arrived, release) = server.hold_article(&corpus.articles[i].message_id);
            (i, arrived, Some(release))
        })
        .collect();

    let trace_a = Arc::new(Trace::new(10_000));
    let mut reader_a = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 12)
        .with_prewarm(false)
        .with_cache(Arc::clone(&cache))
        .with_trace(Arc::clone(&trace_a));
    // Read all of segment 0 so `consumed` increments and segments 1..=12 are all scheduled.
    let mut seg0 = vec![0_u8; ARTICLE_SIZE];
    reader_a.read_exact(&mut seg0).await.unwrap();
    assert_eq!(seg0, corpus.data[..ARTICLE_SIZE]);

    let mut arrived = Vec::new();
    let arrive_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while arrived.len() < 2 && tokio::time::Instant::now() < arrive_deadline {
        for (idx, (_, rx, _)) in holds.iter_mut().enumerate() {
            if !arrived.contains(&idx) && rx.try_recv().is_ok() {
                arrived.push(idx);
            }
        }
        if arrived.len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    assert_eq!(arrived.len(), 2);

    let budget_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut budgeted = 0;
    while tokio::time::Instant::now() < budget_deadline {
        budgeted = trace_a
            .records()
            .0
            .into_iter()
            .filter(|e| {
                matches!(
                    e.event,
                    Event::Segment {
                        segment: 1..=12,
                        step: Step::Budgeted,
                        ..
                    }
                )
            })
            .count();
        if budgeted == 12 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        budgeted, 12,
        "all 12 read-ahead fetches reached permit wait"
    );
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }

    // Pick the last queued (not yet in-flight) read-ahead segment so it sits behind
    // Reader A's other queued read-ahead segments, and unhold it on the server.
    let target_idx = (0..holds.len())
        .rev()
        .find(|idx| !arrived.contains(idx))
        .unwrap();
    let target_seg = holds[target_idx].0;
    let _ = holds[target_idx].2.take().unwrap().send(());

    // Reader B seeks to `target_seg`, joining Reader A's queued cache flight and promoting it.
    let watch_b = Arc::new(Watch::default());
    let mut reader_b = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 2)
        .with_prewarm(false)
        .with_cache(Arc::clone(&cache))
        .with_watch(Arc::clone(&watch_b));
    reader_b
        .seek(SeekFrom::Start((target_seg * ARTICLE_SIZE) as u64))
        .await
        .unwrap();
    let read_b = tokio::spawn(async move {
        let mut buf = [0_u8; 1];
        reader_b.read_exact(&mut buf).await.unwrap();
        (buf[0], reader_b)
    });
    let join_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut joined_permit = false;
    while tokio::time::Instant::now() < join_deadline {
        if let Some((seg, Some(view))) = watch_b.head()
            && seg == u32::try_from(target_seg).unwrap()
            && view.joined
            && view.stage == Stage::Permit
        {
            joined_permit = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        joined_permit,
        "Reader B joined Reader A's cached flight while waiting on a permit"
    );
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(!read_b.is_finished(), "both permits are still held");

    let _ = holds[arrived[0]].2.take().unwrap().send(());
    let (byte_b, reader_b) = tokio::time::timeout(Duration::from_secs(2), read_b)
        .await
        .expect("Reader B's joined read-ahead flight must be promoted ahead of other read-ahead")
        .unwrap();
    assert_eq!(byte_b, corpus.data[target_seg * ARTICLE_SIZE]);

    drop(reader_a);
    drop(reader_b);
    for (_, _, release) in holds {
        if let Some(release) = release {
            let _ = release.send(());
        }
    }
    let cleanup = tokio::time::Instant::now() + Duration::from_secs(2);
    while downloads.available_permits() < 2 && tokio::time::Instant::now() < cleanup {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(downloads.available_permits(), 2, "no permit leaked");
}

#[tokio::test]
async fn a_cancelled_seek_demotes_its_shared_flight_below_live_seeks() {
    let corpus = Corpus::generate(1025, 18, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(2);
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: ARTICLE_SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));
    let cache = Arc::new(Cache::new(true, 4 * 1024 * 1024));

    let mut holds: Vec<(
        usize,
        tokio::sync::oneshot::Receiver<()>,
        Option<tokio::sync::oneshot::Sender<()>>,
    )> = (1..13)
        .map(|i| {
            let (arrived, release) = server.hold_article(&corpus.articles[i].message_id);
            (i, arrived, Some(release))
        })
        .collect();

    let trace_a = Arc::new(Trace::new(10_000));
    let mut reader_a = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 12)
        .with_prewarm(false)
        .with_cache(Arc::clone(&cache))
        .with_trace(Arc::clone(&trace_a));
    let mut seg0 = vec![0_u8; ARTICLE_SIZE];
    reader_a.read_exact(&mut seg0).await.unwrap();
    assert_eq!(seg0, corpus.data[..ARTICLE_SIZE]);

    let mut arrived = Vec::new();
    let arrive_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while arrived.len() < 2 && tokio::time::Instant::now() < arrive_deadline {
        for (idx, (_, rx, _)) in holds.iter_mut().enumerate() {
            if !arrived.contains(&idx) && rx.try_recv().is_ok() {
                arrived.push(idx);
            }
        }
        if arrived.len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    assert_eq!(arrived.len(), 2);

    let budget_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut budgeted = 0;
    while tokio::time::Instant::now() < budget_deadline {
        budgeted = trace_a
            .records()
            .0
            .into_iter()
            .filter(|e| {
                matches!(
                    e.event,
                    Event::Segment {
                        segment: 1..=12,
                        step: Step::Budgeted,
                        ..
                    }
                )
            })
            .count();
        if budgeted == 12 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(budgeted, 12);
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }

    // Pick a queued read-ahead segment (keep it held on the server so if it took the
    // freed permit ahead of Reader C, Reader C would time out).
    let target_idx = (0..holds.len())
        .rev()
        .find(|idx| !arrived.contains(idx))
        .unwrap();
    let target_seg = holds[target_idx].0;

    // Reader B seeks to `target_seg`, joins Reader A's queued flight (promoting it),
    // and then cancels before any permit frees.
    let watch_b = Arc::new(Watch::default());
    let mut reader_b = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 2)
        .with_prewarm(false)
        .with_cache(Arc::clone(&cache))
        .with_watch(Arc::clone(&watch_b));
    reader_b
        .seek(SeekFrom::Start((target_seg * ARTICLE_SIZE) as u64))
        .await
        .unwrap();
    let read_b = tokio::spawn(async move {
        let mut buf = [0_u8; 1];
        reader_b.read_exact(&mut buf).await.unwrap();
    });
    let join_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut joined_permit = false;
    while tokio::time::Instant::now() < join_deadline {
        if let Some((seg, Some(view))) = watch_b.head()
            && seg == u32::try_from(target_seg).unwrap()
            && view.joined
            && view.stage == Stage::Permit
        {
            joined_permit = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(joined_permit, "Reader B joined the queued flight");
    read_b.abort();
    let _ = read_b.await;

    // Now Reader C seeks to segment 15 (unheld) and blocks on a permit.
    let watch_c = Arc::new(Watch::default());
    let mut reader_c = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 2)
        .with_prewarm(false)
        .with_cache(Arc::clone(&cache))
        .with_watch(Arc::clone(&watch_c));
    reader_c
        .seek(SeekFrom::Start((15 * ARTICLE_SIZE) as u64))
        .await
        .unwrap();
    let read_c = tokio::spawn(async move {
        let mut buf = [0_u8; 1];
        reader_c.read_exact(&mut buf).await.unwrap();
        (buf[0], reader_c)
    });
    let permit_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut waiting_c = false;
    while tokio::time::Instant::now() < permit_deadline {
        if let Some((15, Some(view))) = watch_c.head()
            && view.stage == Stage::Permit
        {
            waiting_c = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(waiting_c, "Reader C is waiting for a permit");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // Free one slot: Reader C must be served before the demoted shared flight for `target_seg`.
    let _ = holds[arrived[0]].2.take().unwrap().send(());
    let (byte_c, reader_c) = tokio::time::timeout(Duration::from_secs(2), read_c)
        .await
        .expect("live seek must beat an abandoned shared seek that demoted back to read-ahead")
        .unwrap();
    assert_eq!(byte_c, corpus.data[15 * ARTICLE_SIZE]);

    drop(reader_a);
    drop(reader_c);
    for (_, _, release) in holds {
        if let Some(release) = release {
            let _ = release.send(());
        }
    }
    let cleanup = tokio::time::Instant::now() + Duration::from_secs(2);
    while downloads.available_permits() < 2 && tokio::time::Instant::now() < cleanup {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(downloads.available_permits(), 2, "no permit leaked");
}

#[tokio::test]
async fn seeking_to_eof_releases_head_blocking_claim_and_seeking_back_re_promotes() {
    let corpus = Corpus::generate(1025, 16, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(1);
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
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
        key: "p0".into(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: ARTICLE_SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));

    // Occupy the only slot with an in-flight read on segment 0 (held at the server).
    let (arrived0, release0) = server.hold_article(&corpus.articles[0].message_id);
    // Hold segments 1 and 2 (Reader A's head and its older read-ahead) and 10 (Reader
    // B's head), so each arrival at the server shows which fetch took the single permit.
    let (mut arrived1, release1) = server.hold_article(&corpus.articles[1].message_id);
    let (mut arrived2, release2) = server.hold_article(&corpus.articles[2].message_id);
    let (arrived10, release10) = server.hold_article(&corpus.articles[10].message_id);
    let mut holder =
        SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 1).with_prewarm(false);
    let hold_task = tokio::spawn(async move {
        let mut buf = [0_u8; 1];
        let _ = holder.read_exact(&mut buf).await;
        holder
    });
    arrived0.await.unwrap();

    // Reader A starts a blocking read on segment 1, then stops polling (e.g. cancelled read)
    // and seeks to EOF.
    let watch_a = Arc::new(Watch::default());
    let mut reader_a = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 2)
        .with_prewarm(false)
        .with_watch(Arc::clone(&watch_a));
    reader_a
        .seek(SeekFrom::Start(ARTICLE_SIZE as u64))
        .await
        .unwrap();
    {
        let mut buf = [0_u8; 1];
        let read_fut = reader_a.read_exact(&mut buf);
        tokio::pin!(read_fut);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut waiting = false;
        while tokio::time::Instant::now() < deadline {
            if tokio::time::timeout(Duration::from_millis(5), &mut read_fut)
                .await
                .is_ok()
            {
                panic!("permit is held by segment 0");
            }
            if let Some((1, Some(view))) = watch_a.head()
                && view.stage == Stage::Permit
            {
                waiting = true;
                break;
            }
        }
        assert!(waiting, "Reader A queued segment 1 in the blocking lane");
    }
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // Seeking Reader A to EOF releases segment 1's blocking claim immediately (even
    // reading at EOF returns 0 bytes without calling `align`).
    reader_a.seek(SeekFrom::End(0)).await.unwrap();
    let mut eof_buf = [0_u8; 1];
    assert_eq!(reader_a.read(&mut eof_buf).await.unwrap(), 0);

    // Reader B seeks to segment 10 (unheld) and queues in the blocking lane.
    let watch_b = Arc::new(Watch::default());
    let mut reader_b = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), 1)
        .with_prewarm(false)
        .with_watch(Arc::clone(&watch_b));
    reader_b
        .seek(SeekFrom::Start((10 * ARTICLE_SIZE) as u64))
        .await
        .unwrap();
    let read_b = tokio::spawn(async move {
        let mut buf = [0_u8; 1];
        reader_b.read_exact(&mut buf).await.unwrap();
        (buf[0], reader_b)
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut waiting_b = false;
    while tokio::time::Instant::now() < deadline {
        if let Some((10, Some(view))) = watch_b.head()
            && view.stage == Stage::Permit
        {
            waiting_b = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(waiting_b, "Reader B is waiting on a permit");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // Free segment 0: Reader B must get the single permit ahead of Reader A's demoted
    // segment 1 and its read-ahead segment 2. Segment 10 then keeps that permit.
    let _ = release0.send(());
    tokio::time::timeout(Duration::from_secs(2), arrived10)
        .await
        .expect("live seek must beat an EOF-seeked reader's old head")
        .unwrap();
    assert!(arrived1.try_recv().is_err() && arrived2.try_recv().is_err());

    // Seeking Reader A back into segment 1 re-promotes its head fetch: once segment 10
    // frees the permit, segment 1 takes it ahead of the older read-ahead segment 2.
    reader_a
        .seek(SeekFrom::Start(ARTICLE_SIZE as u64))
        .await
        .unwrap();
    let mut back = [0_u8; 1];
    let read_back = reader_a.read_exact(&mut back);
    tokio::pin!(read_back);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut read_back)
            .await
            .is_err(),
        "segment 10 still holds the permit"
    );
    let _ = release10.send(());
    tokio::time::timeout(Duration::from_secs(2), &mut arrived1)
        .await
        .expect("the re-promoted head takes the freed permit")
        .unwrap();
    assert!(
        arrived2.try_recv().is_err(),
        "the older read-ahead stays queued behind the re-promoted head"
    );
    let _ = release1.send(());
    tokio::time::timeout(Duration::from_secs(2), &mut read_back)
        .await
        .expect("seeking back into segment 1 completes")
        .unwrap();
    assert_eq!(back[0], corpus.data[ARTICLE_SIZE]);
    let (byte_b, reader_b) = tokio::time::timeout(Duration::from_secs(2), read_b)
        .await
        .expect("Reader B's segment 10 completes")
        .unwrap();
    assert_eq!(byte_b, corpus.data[10 * ARTICLE_SIZE]);
    let _ = release2.send(());

    drop((reader_a, reader_b, hold_task.await.unwrap()));
    let cleanup = tokio::time::Instant::now() + Duration::from_secs(2);
    while downloads.available_permits() < 1 && tokio::time::Instant::now() < cleanup {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(downloads.available_permits(), 1, "no permit leaked");
}

#[tokio::test]
async fn head_gate_unblocks_prefetch_when_head_misses_primary_and_cascades_to_backup() {
    let corpus = Corpus::generate(1025, 8, ARTICLE_SIZE);
    // Primary lacks segment 0; backup holds everything.
    let primary = LoopbackServer::start(corpus.articles[1..].to_vec())
        .await
        .unwrap();
    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup_on(&corpus, &[&primary, &backup]);

    let mut reader = SegmentReader::new(client, layout, 8);
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut bytes))
        .await
        .expect("cascade head miss did not stall prefetch")
        .unwrap();
    assert_eq!(bytes, corpus.data);
}

#[tokio::test]
async fn head_gate_unblocks_prefetch_during_slow_cold_dial() {
    let corpus = Corpus::generate(1025, 8, ARTICLE_SIZE);
    let slow_dial = Impairment {
        handshake_delay: Duration::from_millis(250),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(corpus.articles.clone(), slow_dial)
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);

    let started = std::time::Instant::now();
    let mut reader = SegmentReader::new(client, layout, 8);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(bytes, corpus.data);
    // All 4 connections dial concurrently during the 250 ms handshake instead of serially.
    assert!(
        elapsed < Duration::from_millis(750),
        "cold-start dials serialized behind head gate: {elapsed:?}"
    );
}

#[tokio::test]
async fn head_gate_unblocks_on_cancel_and_seek() {
    let corpus = Corpus::generate(1025, 10, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (arrived, _release) = server.hold_article(&corpus.articles[0].message_id);
    let (client, layout) = setup(&corpus, &server);

    let mut reader = SegmentReader::new(client, layout, 4);
    let mut buf = [0u8; 64];
    tokio::select! {
        _ = reader.read(&mut buf) => panic!("segment 0 is held"),
        res = arrived => res.unwrap(),
    }
    // Seek past the held head: the old head gate is dropped and the new window proceeds.
    let from = 4 * ARTICLE_SIZE;
    reader.seek(SeekFrom::Start(from as u64)).await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut rest))
        .await
        .expect("new window proceeded after cancelling old head")
        .unwrap();
    assert_eq!(rest, corpus.data[from..]);
}

#[tokio::test]
async fn head_gate_unblocks_when_head_task_panics() {
    let corpus = Corpus::generate(1025, 6, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let panic_id = corpus.articles[0].message_id.clone();
    let trace = Arc::new(Trace::new(10_000));

    let mut reader = SegmentReader::new(client, layout, 4)
        .with_trace(Arc::clone(&trace))
        .with_access(Arc::new(move |id| {
            let should_panic = id == panic_id;
            Box::pin(async move {
                assert!(!should_panic, "simulated head access panic");
                Ok(())
            })
        }));
    let mut buf = [0u8; 64];
    assert!(
        reader.read(&mut buf).await.is_err(),
        "head panic surfaces as an io::Error"
    );
    // Retained prefetch must not wait on the panicked head's gate.
    let from = ARTICLE_SIZE;
    reader.seek(SeekFrom::Start(from as u64)).await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut rest))
        .await
        .expect("reader recovered after head task panic")
        .unwrap();
    assert_eq!(rest, corpus.data[from..]);
    assert_retained_prefetch_was_not_hedged(&trace);
}

#[tokio::test]
async fn head_gate_unblocks_when_head_task_is_aborted_before_first_poll() {
    let corpus = Corpus::generate(1025, 6, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let trace = Arc::new(Trace::new(10_000));

    let mut reader = SegmentReader::new(client, layout, 4).with_trace(Arc::clone(&trace));
    let mut buf = [0u8; 64];
    {
        // One poll spawns the window. The current-thread runtime has not run any of its
        // tasks yet, so the seek below aborts the head before its first poll.
        let read = reader.read(&mut buf);
        tokio::pin!(read);
        let polled = std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx)));
        assert!(polled.await.is_pending(), "no segment is fetched yet");
    }
    let from = ARTICLE_SIZE;
    reader.seek(SeekFrom::Start(from as u64)).await.unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut rest))
        .await
        .expect("reader recovered after aborting the head")
        .unwrap();
    assert_eq!(rest, corpus.data[from..]);
    assert_retained_prefetch_was_not_hedged(&trace);
}

/// Read-ahead kept from before a seek still waits on the old head's gate. Without the
/// head task's release guard it waits out the gate timeout, and the reader hedges each
/// segment after 500 ms instead; loopback fetches never come near that delay.
fn assert_retained_prefetch_was_not_hedged(trace: &Trace) {
    let summary = trace.summary();
    assert_eq!(
        (summary.hedges, summary.hedges_won),
        (0, 0),
        "retained prefetch stalled on the ended head's gate"
    );
}

#[tokio::test]
async fn strict_tail_reads_only_a_verified_prefix_at_the_requested_offset() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, _) = setup(&corpus, &server);
    for cache in [None, Some(Arc::new(Cache::new(true, 1 << 20)))] {
        for (size, expect, valid) in [
            (7, Expect::at_least(0, 7), true),
            (7, Expect::at_least(1, 7), false),
            (7, Expect::exact(0, 7), false),
            (7, Expect::at(0), false),
            (16_385, Expect::at_least(0, 16_385), false),
        ] {
            let layout = Arc::new(Layout::new(vec![Segment {
                message_id: corpus.articles[0].message_id.clone(),
                size,
                expect: Some(expect),
                trusted: false,
            }]));
            let mut reader = SegmentReader::new(Arc::clone(&client), layout, 1).with_strict();
            if let Some(cache) = &cache {
                reader = reader.with_cache(Arc::clone(cache));
            }
            let mut got = Vec::new();
            let result = reader.read_to_end(&mut got).await;
            if valid {
                assert_eq!(result.unwrap(), 7);
                assert_eq!(&got, &corpus.data[..7]);
            } else {
                assert!(result.is_err(), "{expect:?}");
                assert_eq!(got, [] as [u8; 0]);
            }
        }
    }
}

#[tokio::test]
async fn strict_reads_reject_same_length_misplaced_articles_without_retry() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let id = &corpus.articles[0].message_id;
    let layout = Arc::new(Layout::new(vec![Segment {
        message_id: id.clone(),
        size: ARTICLE_SIZE as u64,
        expect: Some(Expect::exact(1, u32::try_from(ARTICLE_SIZE).unwrap())),
        trusted: false,
    }]));
    for repaired in [false, true] {
        let (client, _) = setup(&corpus, &server);
        if repaired {
            client.set_repairs(Box::new(|_| {
                Some(Box::pin(async {
                    let mut body = kept(0, bytes::Bytes::from(vec![1; ARTICLE_SIZE]));
                    body.file_size = ARTICLE_SIZE as u64;
                    Ok(Some(body))
                }))
            }));
        }
        let before = server.body_commands();
        let mut reader = SegmentReader::new(client, Arc::clone(&layout), 1).with_strict();
        let mut got = Vec::new();
        let result = reader.read_to_end(&mut got).await;
        assert_eq!(server.body_commands() - before, 1);
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Other);
        assert_eq!(got, [] as [u8; 0]);
    }
}

#[tokio::test]
async fn strict_repair_refetch_keeps_the_offset_after_a_short_cache_hit() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, _) = setup(&corpus, &server);
    client.set_repairs(Box::new(|_| {
        Some(Box::pin(async {
            Err(infinidysk_nntp::Error::Repair("unreadable repair"))
        }))
    }));
    let id = &corpus.articles[0].message_id;
    let cache = Arc::new(Cache::new(true, 1 << 20));
    cache.insert(id, &kept(1, bytes::Bytes::from_static(b"short")));
    let layout = Arc::new(Layout::new(vec![Segment {
        message_id: id.clone(),
        size: ARTICLE_SIZE as u64,
        expect: Some(Expect::at(1)),
        trusted: false,
    }]));
    let mut reader = SegmentReader::new(client, layout, 1)
        .with_cache(cache)
        .with_strict();
    let mut got = Vec::new();
    let error = reader.read_to_end(&mut got).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "local repair unavailable: unreadable repair"
    );
    assert_eq!(server.body_commands(), 1);
    assert_eq!(got, [] as [u8; 0]);
}

#[tokio::test]
async fn strict_reads_use_a_verified_prefix_of_a_local_repair() {
    let corpus = Corpus::generate(1025, 1, ARTICLE_SIZE);
    let server = LoopbackServer::start([]).await.unwrap();
    let (client, _) = setup(&corpus, &server);
    client.set_repairs(Box::new(|_| {
        Some(Box::pin(async {
            let mut body = kept(100, bytes::Bytes::from_static(b"abcdef"));
            body.file_size = 106;
            Ok(Some(body))
        }))
    }));
    let layout = Arc::new(Layout::new(vec![Segment {
        message_id: corpus.articles[0].message_id.clone(),
        size: 3,
        expect: Some(Expect::at_least(100, 3)),
        trusted: false,
    }]));
    let mut reader = SegmentReader::new(client, layout, 1).with_strict();
    let mut got = Vec::new();
    reader.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, b"abc");
    assert_eq!(server.body_commands(), 0);
}

#[tokio::test]
async fn stalled_same_priority_provider_demotes_for_playback_while_keeping_retention_fallback() {
    let corpus = Corpus::generate(1025, 10, ARTICLE_SIZE);
    let stalled = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    // Hold segments 0..9 on p0 so pre-reply hedges cancel and drain-cut p0; keep segment 9
    // fast and exclusive to p0 while same-priority p1 returns 430 for segment 9.
    let mut holds = Vec::new();
    for article in &corpus.articles[..9] {
        let (_arrived, release) = stalled.hold_article(&article.message_id);
        holds.push(release);
    }
    let peer = LoopbackServer::start(corpus.articles[..9].to_vec())
        .await
        .unwrap();

    let make_provider = |srv: &LoopbackServer, key: &str| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            srv.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(30),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(30),
            min_connections: 0,
        };
        Provider {
            pool: Pool::new(endpoint, config, Downloads::new(4)).unwrap(),
            key: key.into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }
    };
    let client = Arc::new(Client::new([
        make_provider(&stalled, "p0"),
        make_provider(&peer, "p1"),
    ]));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|a| Segment {
                message_id: a.message_id.clone(),
                size: ARTICLE_SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));

    let mut reader = SegmentReader::new(Arc::clone(&client), layout, 1).with_prewarm(false);
    let mut buf = vec![0_u8; ARTICLE_SIZE];
    let mut got = Vec::with_capacity(corpus.data.len());
    let wait_p0_idle = || async {
        tokio::time::timeout(Duration::from_secs(4), async {
            while client.stats()[0].busy != 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("p0 finished draining its cancelled pre-reply request");
    };
    let mut demoted = false;
    let mut p0_after_demote = 0;
    let mut prev_p0_bodies = 0;
    for seg in 0..corpus.articles.len() {
        tokio::time::timeout(Duration::from_secs(5), reader.read_exact(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("segment {seg} timed out"))
            .unwrap();
        got.extend_from_slice(&buf);
        if !demoted {
            let bodies = stalled.body_commands();
            if bodies > prev_p0_bodies {
                // Wait for each pre-reply drain cutoff (2 s) to settle before the next
                // segment so three distinct coalesced stalls demote p0 deterministically.
                wait_p0_idle().await;
                prev_p0_bodies = stalled.body_commands();
                if prev_p0_bodies >= 3 {
                    demoted = true;
                    p0_after_demote = prev_p0_bodies;
                } else {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
        } else if seg < 9 {
            assert_eq!(
                stalled.body_commands(),
                p0_after_demote,
                "demoted p0 must not receive new primary playback segment {seg}"
            );
        }
    }

    assert!(demoted, "p0 should have reached 3 pre-reply drain cutoffs");
    assert_eq!(got, corpus.data);
    assert_eq!(
        client.stats()[0].trips,
        0,
        "pre-reply drain cutoffs must not trip the shared circuit breaker"
    );
    assert!(client.stats()[0].open_for.is_none());
    assert_eq!(
        stalled.body_commands(),
        p0_after_demote + 1,
        "demoted p0 must serve exactly the retention-gap fallback segment after p1 returns 430"
    );
    drop(holds);
}

#[tokio::test]
async fn warm_cached_probe_fires_zero_prefetch_and_preserves_access() {
    const SEG_SIZE: usize = 750_000;
    let corpus = Corpus::generate(1025, 32, SEG_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let cache = Arc::new(Cache::new(true, 64_000_000));
    // Populate segments 0..8 as a warm cache prefix (like after a prior cold open).
    for (i, article) in corpus.articles.iter().take(8).enumerate() {
        let start = i * SEG_SIZE;
        let data = bytes::Bytes::copy_from_slice(&corpus.data[start..start + SEG_SIZE]);
        cache.insert(&article.message_id, &kept(0, data));
    }
    let trace = Arc::new(Trace::new(10_000));
    let access_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut reader = SegmentReader::new(client, layout, 80)
        .with_cache(Arc::clone(&cache))
        .with_trace(Arc::clone(&trace))
        .with_access(Arc::new({
            let access_calls = Arc::clone(&access_calls);
            move |_| {
                access_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async { Ok(()) })
            }
        }));

    // A 1 MB warm probe spans segment 0 and part of segment 1: zero provider traffic and
    // zero speculative read-ahead, while still invoking the access gate on both segments.
    let mut probe = vec![0; 1_000_000];
    reader.read_exact(&mut probe).await.unwrap();
    assert_eq!(probe, corpus.data[..probe.len()]);
    let queued_after_probe: Vec<u32> = trace
        .records()
        .0
        .iter()
        .filter_map(|r| match r.event {
            Event::Segment {
                segment,
                step: Step::Queued,
                hedge: false,
            } => Some(segment),
            _ => None,
        })
        .collect();
    assert_eq!(queued_after_probe, vec![0, 1]);
    assert_eq!(server.body_commands(), 0);
    assert_eq!(
        access_calls.load(std::sync::atomic::Ordering::Relaxed),
        4,
        "access gate must still run (pre-budget + fetch) for both cached segments"
    );

    // Continuing past LAZY_CACHE_BYTES (2 MB) wakes read-ahead while segments 3..8 are
    // still cached ahead, warming network segments before the cached prefix runs dry.
    let mut more = vec![0; 1_200_000];
    reader.read_exact(&mut more).await.unwrap();
    assert_eq!(more, corpus.data[1_000_000..2_200_000]);
    assert!(
        last_queued(&trace) >= 13,
        "crossing LAZY_CACHE_BYTES must wake prefetch ahead of cached prefix: {}",
        last_queued(&trace)
    );
}

#[tokio::test]
async fn progressive_ramp_curve_across_segment_sizes_and_seek_resets() {
    for (seg_size, count, prefetch, expected_initial, expected_at_8mb) in [
        // 384 KB (7z): 8.0 MB -> 21 segs; 8 MB * 2.5 = 20 MB -> 53 segs; 60 MB -> 156 segs.
        (384_000_usize, 260_usize, 156_usize, 21_u32, 53_u32),
        // 750 KB (rar4/rar5/remux): 8.0 MB -> 11 segs; 20 MB -> 27 segs; 60 MB -> 80 segs.
        (750_000, 160, 80, 11, 27),
        // 4 MB (direct-large): 16 MiB floor -> 4 segs; 20 MB -> 5 segs; 60 MB -> 15 segs.
        (4_000_000, 32, 15, 4, 5),
    ] {
        let corpus = Corpus::generate(1025, count, seg_size);
        let server = LoopbackServer::start(corpus.articles.clone())
            .await
            .unwrap();
        let (client, layout) = setup(&corpus, &server);
        let trace = Arc::new(Trace::new(100_000));
        let mut reader = SegmentReader::new(Arc::clone(&client), Arc::clone(&layout), prefetch)
            .with_prewarm(false)
            .with_whole_articles()
            .with_trace(Arc::clone(&trace));

        // 1 byte read: opening window equals exact 6.5 MB byte floor (seg 0 + expected_initial).
        reader.read_exact(&mut [0; 1]).await.unwrap();
        assert_eq!(
            last_queued(&trace),
            expected_initial,
            "seg_size={seg_size} opening wave"
        );

        // Reading 8 MB total (8_000_000 bytes) ramps smoothly to ~20 MB ahead, well below prefetch.
        let mut buf = vec![0; 8_000_000 - 1];
        reader.read_exact(&mut buf).await.unwrap();
        let head_at_8mb = u32::try_from(8_000_000_usize.div_ceil(seg_size)).unwrap();
        let max_queued_at_8mb = last_queued(&trace);
        assert_eq!(
            max_queued_at_8mb,
            head_at_8mb + expected_at_8mb - 1,
            "seg_size={seg_size} at 8 MB delivered"
        );

        // Small in-window seek (like RAR volume header skip) preserves ramped window.
        reader.seek(SeekFrom::Current(128)).await.unwrap();
        reader.read_exact(&mut [0; 64]).await.unwrap();
        assert!(
            last_queued(&trace) >= head_at_8mb + expected_at_8mb - 1,
            "in-window seek must not collapse ramped window"
        );

        // Continuing to 24 MB delivered opens full steady-state prefetch (60 MB).
        let mut more = vec![0; 16_000_000];
        reader.read_exact(&mut more).await.unwrap();
        let head_at_24mb =
            u32::try_from((8_000_000_usize + 192 + 16_000_000).div_ceil(seg_size)).unwrap();
        assert_eq!(
            last_queued(&trace),
            head_at_24mb + u32::try_from(prefetch).unwrap() - 1,
            "seg_size={seg_size} reaches full prefetch at 24 MB"
        );

        // Out-of-window backward seek to segment 0 resets delivered-byte progress back to initial.
        let count_before_reset = trace.records().0.len();
        reader.seek(SeekFrom::Start(0)).await.unwrap();
        reader.read_exact(&mut [0; 1]).await.unwrap();
        let max_after_reset = trace.records().0[count_before_reset..]
            .iter()
            .filter_map(|r| match r.event {
                Event::Segment {
                    segment,
                    step: Step::Queued,
                    hedge: false,
                } => Some(segment),
                _ => None,
            })
            .max()
            .unwrap();
        assert_eq!(
            max_after_reset, expected_initial,
            "out-of-window seek must reset ramp to opening wave"
        );

        // Bounded range opens full prefetch immediately (up to range end), bypassing ramp.
        let bounded_trace = Arc::new(Trace::new(100_000));
        let mut bounded = SegmentReader::new(client, layout, prefetch)
            .with_prewarm(false)
            .with_whole_articles()
            .with_trace(Arc::clone(&bounded_trace));
        bounded.set_end((prefetch as u64 + 1) * seg_size as u64);
        bounded.read_exact(&mut [0; 1]).await.unwrap();
        assert_eq!(
            last_queued(&bounded_trace),
            u32::try_from(prefetch).unwrap(),
            "bounded range must open full prefetch immediately"
        );
    }
}

#[tokio::test]
async fn high_rtt_loopback_ramping_caps_wire_depth_then_unlocks_full_pipeline() {
    const SEG_SIZE: usize = 750_000;
    let corpus = Corpus::generate(1025, 96, SEG_SIZE);
    // 60 ms per-reply delay simulates a high-RTT provider link while keeping transfers fast.
    let impairment = Impairment {
        response_delay: Duration::from_millis(60),
        ..Impairment::default()
    };
    let server = LoopbackServer::start_impaired(corpus.articles.clone(), impairment)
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
            max_connections: 20,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        },
        Downloads::new(80),
    )
    .unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|article| Segment {
                message_id: article.message_id.clone(),
                size: SEG_SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));
    let mut reader = SegmentReader::new(Arc::clone(&client), layout, 80).with_prewarm(false);

    // During an 8 MB open-ended read (< 12 MB PIPELINE_RAMP_BYTES), ramping read-ahead
    // holds 4 admission slots each on a 20c pool (1 body/conn), so peak wire busy stays <= 20
    // even as ahead() grows to 27 segments.
    let mut buf = vec![0; 256 * 1024];
    let mut delivered = 0_usize;
    let mut peak_busy_ramping = 0_usize;
    while delivered < 8_000_000 {
        let want = buf.len().min(8_000_000 - delivered);
        let n = reader.read(&mut buf[..want]).await.unwrap();
        assert!(n > 0);
        assert_eq!(&buf[..n], &corpus.data[delivered..delivered + n]);
        delivered += n;
        peak_busy_ramping = peak_busy_ramping.max(client.stats()[0].busy);
    }
    assert!(
        peak_busy_ramping <= 20,
        "ramping open-ended read must cap wire concurrency to <= 1/conn (20), got {peak_busy_ramping}"
    );

    // Past 12 MB (PIPELINE_RAMP_BYTES), full pipeline_depth=4 unlocks so > 20 bodies
    // pipeline concurrently across the 20 high-RTT connections.
    let mut peak_busy_steady = 0_usize;
    while delivered < 26_000_000 {
        let want = buf.len().min(26_000_000 - delivered);
        let n = reader.read(&mut buf[..want]).await.unwrap();
        assert!(n > 0);
        assert_eq!(&buf[..n], &corpus.data[delivered..delivered + n]);
        delivered += n;
        peak_busy_steady = peak_busy_steady.max(client.stats()[0].busy);
    }
    assert!(
        peak_busy_steady > 20,
        "steady-state sequential read past 12 MB must unlock pipelining (>20 busy), got {peak_busy_steady}"
    );
}

#[tokio::test]
async fn seeded_seeks_preserve_bytes_when_leaving_a_held_prefetch() {
    let corpus = Corpus::generate(1025, 32, ARTICLE_SIZE);
    let server = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let (client, layout) = setup(&corpus, &server);
    let (arrived, release) = server.hold_article(&corpus.articles[1].message_id);
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut reader = SegmentReader::new(client, layout, 4);
        let mut buf = vec![0; 2 * ARTICLE_SIZE];
        reader.read_exact(&mut buf[..1]).await.unwrap();
        assert_eq!(buf[0], corpus.data[0]);
        arrived.await.unwrap();

        // Leave the window while its second article is still in flight.
        let far = 24 * ARTICLE_SIZE - 1;
        reader.seek(SeekFrom::Start(far as u64)).await.unwrap();
        reader.read_exact(&mut buf[..2]).await.unwrap();
        assert_eq!(buf[..2], corpus.data[far..far + 2]);
        let _ = release.send(());

        // The corpus also supplies reproducible random offsets and lengths. Alternate
        // jumps with sequential reads so the window has to both reset and advance.
        for sample in corpus.data[..96].as_chunks::<4>().0 {
            let start = usize::from(sample[0]) % 30 * ARTICLE_SIZE
                + usize::from(u16::from_le_bytes([sample[1], sample[2]])) % ARTICLE_SIZE;
            reader.seek(SeekFrom::Start(start as u64)).await.unwrap();
            let len = (1 + usize::from(sample[3])) * 64;
            for at in [start, start + len] {
                reader.read_exact(&mut buf[..len]).await.unwrap();
                assert_eq!(buf[..len], corpus.data[at..at + len], "offset {at}");
            }
        }
        reader
            .seek(SeekFrom::Start(ARTICLE_SIZE as u64))
            .await
            .unwrap();
        reader.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, corpus.data[ARTICLE_SIZE..3 * ARTICLE_SIZE]);
    })
    .await
    .expect("seeks and prefetch must make progress");
}
