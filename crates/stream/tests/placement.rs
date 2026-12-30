//! A provider serving another post's article under a segment's id.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use infinidysk_core::Segments;
use infinidysk_nntp::{Client, Downloads, Endpoint, Expect, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_stream::{
    Cache, CacheConfig, DiskConfig, Fault, Gaps, Layout, Report, Segment, SegmentReader,
};
use infinidysk_testkit::{Article, LoopbackServer, placed};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const SIZE: usize = 1000;

/// A file of `count` articles of [`SIZE`] bytes, posted with ids `f-<index>@test`.
fn file(count: usize) -> (Vec<u8>, Vec<Article>) {
    let data: Vec<u8> = (0..count * SIZE)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let articles = data
        .chunks(SIZE)
        .enumerate()
        .map(|(i, payload)| placed(&id(i), i + 1, count, data.len(), i * SIZE, payload))
        .collect();
    (data, articles)
}

fn id(index: usize) -> String {
    format!("f-{index}@test")
}

/// A layout over articles claimed to hold `sizes`, as `vfs` builds one for a file whose
/// posted bytes `data` are read.
fn layout(sizes: &[u32], trusted: bool, data: std::ops::Range<u64>) -> Arc<Layout> {
    let segments = Segments {
        items: sizes
            .iter()
            .enumerate()
            .map(|(i, &size)| infinidysk_core::Segment {
                id: id(i),
                size,
                number: None,
                fallbacks: Vec::new(),
            })
            .collect(),
        sizes_trusted: trusted,
        ..Segments::default()
    };
    let expects = Expect::for_run(&segments, 0, data);
    Arc::new(Layout::new(
        segments
            .items
            .iter()
            .zip(expects)
            .map(|(s, expect)| Segment {
                message_id: s.id.clone(),
                size: u64::from(s.size),
                expect,
                trusted,
            })
            .collect(),
    ))
}

/// A client asking `servers` in order, each on its own backbone.
fn client(servers: &[&LoopbackServer]) -> Arc<Client> {
    let config = PoolConfig {
        max_connections: 2,
        pipeline_depth: 1,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    Arc::new(Client::new(servers.iter().zip(0..).map(
        |(server, priority)| {
            let endpoint = Endpoint::new(
                "127.0.0.1",
                server.addr().port(),
                TlsMode::Plain,
                None,
                Duration::from_secs(5),
            )
            .unwrap();
            Provider {
                pool: Pool::new(endpoint, config, Downloads::new(8)).unwrap(),
                key: format!("p{priority}"),
                name: String::new(),
                priority,
                backbone: Some(format!("b{priority}")),
            }
        },
    )))
}

type Seen = Arc<Mutex<Vec<(usize, Fault)>>>;

/// What a reader with `report` reported, once it is dropped.
fn reports() -> (Report, Seen) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let report: Report = Arc::new(move |index, fault| sink.lock().unwrap().push((index, fault)));
    (report, seen)
}

#[tokio::test]
async fn a_wrong_article_on_one_provider_is_replaced_by_the_one_that_fits() {
    let (data, articles) = file(4);
    // Another post's article under the first id: another part with the same length, and
    // the first part of a post with another length, part count and file size.
    let others = [
        placed(&id(0), 2, 4, data.len(), SIZE, &data[SIZE..2 * SIZE]),
        placed(&id(0), 1, 9, 9000, 0, &[0xAB; 768]),
    ];
    for trusted in [true, false] {
        for other in others.clone() {
            let mut first = articles.clone();
            first[0] = other;
            let wrong = LoopbackServer::start(first).await.unwrap();
            let right = LoopbackServer::start(articles.clone()).await.unwrap();
            let (report, seen) = reports();
            let mut reader = SegmentReader::new(
                client(&[&wrong, &right]),
                layout(&[1000; 4], trusted, 0..4000),
                1,
            )
            .with_report(report)
            .with_gaps(Arc::new(Gaps::default()));
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            drop(reader);
            assert_eq!(bytes, data, "trusted {trusted}");
            assert!(seen.lock().unwrap().is_empty(), "nothing is reported");
            assert_eq!(
                right.body_commands(),
                1,
                "only the wrong article was asked again"
            );
        }
    }
}

#[tokio::test]
async fn no_fitting_copy_is_corrupt_when_trusted_and_played_when_not() {
    let (data, mut articles) = file(3);
    articles[1] = placed(&id(1), 1, 9, 9000, SIZE, &[0xAB; 900]);
    let server = LoopbackServer::start(articles).await.unwrap();
    for trusted in [true, false] {
        let (report, seen) = reports();
        let mut reader =
            SegmentReader::new(client(&[&server]), layout(&[1000; 3], trusted, 0..3000), 1)
                .with_report(report)
                .with_gaps(Arc::new(Gaps::default()));
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        drop(reader);
        assert_eq!(bytes[..SIZE], data[..SIZE]);
        assert_eq!(bytes[2 * SIZE..], data[2 * SIZE..]);
        let middle = &bytes[SIZE..2 * SIZE];
        if trusted {
            assert!(middle.iter().all(|&b| b == 0), "filled");
            assert_eq!(*seen.lock().unwrap(), [(1, Fault::Corrupt)]);
        } else {
            // The provider's copy, padded to the layout as before.
            assert!(middle[..900].iter().all(|&b| b == 0xAB));
            assert!(middle[900..].iter().all(|&b| b == 0));
            assert!(seen.lock().unwrap().is_empty(), "a guess is no evidence");
        }
    }
}

#[tokio::test]
async fn a_wrong_untrusted_size_is_checked_three_times_then_played_as_before() {
    let (data, articles) = file(6);
    let a = LoopbackServer::start(articles.clone()).await.unwrap();
    let b = LoopbackServer::start(articles).await.unwrap();
    // One claimed size is 4 bytes too long, so every later guessed offset is off by 4.
    let sizes = [1000, 1004, 1000, 1000, 1000, 1000];
    let (report, seen) = reports();
    let gaps = Arc::new(Gaps::default());
    let mut reader = SegmentReader::new(client(&[&a, &b]), layout(&sizes, false, 0..6004), 1)
        .with_report(report)
        .with_gaps(Arc::clone(&gaps));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    let before = [&data[..2 * SIZE], &[0; 4], &data[2 * SIZE..]].concat();
    assert_eq!(bytes, before, "the bytes played before");
    // Segments 1 to 3 were asked of both providers and once more; then checks stopped.
    assert_eq!((a.body_commands(), b.body_commands()), (9, 3));

    reader.seek(std::io::SeekFrom::Start(0)).await.unwrap();
    bytes.clear();
    reader.read_to_end(&mut bytes).await.unwrap();
    drop(reader);
    assert_eq!(bytes, before);
    assert_eq!(
        (a.body_commands(), b.body_commands()),
        (15, 3),
        "a read again asks once per segment"
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_end_of_untrusted_data_needs_only_the_bytes_read() {
    let (data, mut articles) = file(3);
    let right = LoopbackServer::start(articles.clone()).await.unwrap();
    // The claimed last size is 1000; the article holds 1200, or 950 when only 900 are read.
    for (len, read) in [(1200, 3000), (950, 2900)] {
        let tail: Vec<u8> = Vec::from_fn(len, |i| u8::try_from(i % 7).unwrap());
        articles[2] = placed(&id(2), 3, 3, 2 * SIZE + len, 2 * SIZE, &tail);
        let posted = LoopbackServer::start(articles.clone()).await.unwrap();
        let mut reader = SegmentReader::new(
            client(&[&posted, &right]),
            layout(&[1000; 3], false, 0..read),
            1,
        );
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        let read = usize::try_from(read).unwrap();
        assert_eq!(bytes[..2 * SIZE], data[..2 * SIZE]);
        assert_eq!(bytes[2 * SIZE..read], tail[..read - 2 * SIZE]);
        assert_eq!(
            right.body_commands(),
            0,
            "the copy fit, so no other provider was asked"
        );
    }
}

/// Every byte `layout` reads through `cache`.
async fn read_cached(client: &Arc<Client>, layout: &Arc<Layout>, cache: &Arc<Cache>) -> Vec<u8> {
    let mut reader =
        SegmentReader::new(Arc::clone(client), Arc::clone(layout), 1).with_cache(Arc::clone(cache));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    bytes
}

#[tokio::test]
async fn a_cached_copy_posted_elsewhere_is_passed_over_and_replaced() {
    let (data, articles) = file(2);
    let server = LoopbackServer::start(articles).await.unwrap();
    let client = client(&[&server]);
    let layout = layout(&[1000; 2], false, 0..2000);
    let cache = Arc::new(Cache::new(true, 1 << 20));
    // A wrong article kept before: the second part under the first id.
    cache.insert(
        &id(0),
        &kept(SIZE as u64, Bytes::copy_from_slice(&data[SIZE..])),
    );

    assert_eq!(read_cached(&client, &layout, &cache).await, data);
    assert_eq!(server.body_commands(), 2);
    assert_eq!(cache.stats().bypassed, 1);
    assert_eq!(read_cached(&client, &layout, &cache).await, data);
    assert_eq!(server.body_commands(), 2, "the right copy replaced it");
}

#[tokio::test]
async fn a_disk_copy_posted_elsewhere_is_replaced_on_disk() {
    let dir =
        std::env::temp_dir().join(format!("infinidysk-placement-disk-{}", std::process::id()));
    let (data, articles) = file(2);
    let server = LoopbackServer::start(articles).await.unwrap();
    let client = client(&[&server]);
    let layout = layout(&[1000; 2], true, 0..2000);
    let cache = Arc::new(Cache::new(false, 1 << 20));
    cache
        .configure(&CacheConfig {
            memory_enabled: false,
            memory_bytes: 1 << 20,
            disk: Some(DiskConfig {
                dir: dir.clone(),
                max_bytes: 1 << 30,
                max_age: Duration::from_secs(3600),
            }),
        })
        .await;
    let items = |n| {
        let cache = Arc::clone(&cache);
        async move {
            for _ in 0..500 {
                if cache
                    .stats()
                    .disk
                    .is_some_and(|d| !d.indexing && d.items == n)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the disk tier never held {n} files");
        }
    };
    items(0).await;
    cache.insert(
        &id(0),
        &kept(SIZE as u64, Bytes::copy_from_slice(&data[SIZE..])),
    );
    items(1).await;

    assert_eq!(read_cached(&client, &layout, &cache).await, data);
    assert_eq!(server.body_commands(), 2);
    assert_eq!(cache.stats().bypassed, 1);
    items(2).await;
    assert_eq!(read_cached(&client, &layout, &cache).await, data);
    assert_eq!(server.body_commands(), 2, "both now come from disk");
    assert_eq!(cache.stats().disk_hits, 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_reader_joining_a_fetch_takes_its_body_only_if_it_fits() {
    let (data, articles) = file(1);
    let other = placed(&id(0), 1, 9, 9000, 0, &[0xAB; 768]);
    let wrong = LoopbackServer::start([other]).await.unwrap();
    let right = LoopbackServer::start(articles).await.unwrap();
    let client = client(&[&wrong, &right]);
    let cache = Arc::new(Cache::new(true, 1 << 20));
    // The fetch in flight checks nothing, as when a file's checks are paused.
    let loose = Arc::new(Layout::new(vec![Segment {
        message_id: id(0),
        size: 1000,
        expect: None,
        trusted: false,
    }]));
    let (arrived, release) = wrong.hold_article(&id(0));
    let leader = tokio::spawn({
        let (client, cache) = (Arc::clone(&client), Arc::clone(&cache));
        async move { read_cached(&client, &loose, &cache).await }
    });
    arrived.await.unwrap();
    let joiner = tokio::spawn({
        let (client, cache) = (Arc::clone(&client), Arc::clone(&cache));
        let checked = layout(&[1000], true, 0..1000);
        async move { read_cached(&client, &checked, &cache).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    release.send(()).unwrap();

    let loose = leader.await.unwrap();
    assert!(loose[..768].iter().all(|&b| b == 0xAB), "played as before");
    assert_eq!(joiner.await.unwrap(), data);
    assert_eq!(right.body_commands(), 1);
    assert_eq!(cache.stats().bypassed, 1);
}

#[tokio::test]
async fn a_damaged_repair_still_plays_a_copy_that_fits_nowhere() {
    let (_, mut articles) = file(1);
    articles[0] = placed(&id(0), 1, 9, 9000, 0, &[0xAB; 900]);
    let server = LoopbackServer::start(articles).await.unwrap();
    let client = client(&[&server]);
    client.set_repairs(Box::new(|_| {
        Some(Box::pin(async {
            Err(infinidysk_nntp::Error::Repair("stored article is corrupt"))
        }))
    }));
    let mut reader = SegmentReader::new(client, layout(&[1000], false, 0..1000), 1)
        .with_cache(Arc::new(infinidysk_stream::Cache::new(true, 1 << 20)));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert!(
        bytes[..900].iter().all(|&b| b == 0xAB),
        "the provider's copy plays"
    );
    assert!(bytes[900..].iter().all(|&b| b == 0), "padded to the layout");
}

#[tokio::test]
async fn readers_sharing_a_fetch_with_one_expectation_sweep_providers_once() {
    let other = placed(&id(0), 1, 9, 9000, 0, &[0xAB; 900]);
    let a = LoopbackServer::start([other.clone()]).await.unwrap();
    let b = LoopbackServer::start([other]).await.unwrap();
    let client = client(&[&a, &b]);
    let cache = Arc::new(Cache::new(true, 1 << 20));
    let layout = layout(&[1000], false, 0..1000);
    let (arrived, release) = a.hold_article(&id(0));
    let read = || {
        let (client, layout, cache) =
            (Arc::clone(&client), Arc::clone(&layout), Arc::clone(&cache));
        tokio::spawn(async move { read_cached(&client, &layout, &cache).await })
    };
    let first = read();
    arrived.await.unwrap();
    let second = read();
    tokio::time::sleep(Duration::from_millis(200)).await;
    release.send(()).unwrap();
    for reader in [first, second] {
        let bytes = reader.await.unwrap();
        assert!(bytes[..900].iter().all(|&b| b == 0xAB), "played as posted");
    }
    assert_eq!(
        b.body_commands(),
        1,
        "one checked sweep reached the second provider"
    );
}

#[tokio::test]
async fn a_cached_copy_with_the_expected_decoded_length_is_reused() {
    let (_, articles) = file(1);
    let mut short = placed(&id(0), 1, 1, 1000, 0, &[0xAB; 1000]);
    let at = short
        .wire
        .windows(8)
        .position(|w| w == b"end=1000")
        .unwrap();
    short.wire.splice(at..at + 8, b"end=900".iter().copied());
    let a = LoopbackServer::start([short]).await.unwrap();
    let b = LoopbackServer::start(articles).await.unwrap();
    let client = client(&[&a, &b]);
    let cache = Arc::new(Cache::new(true, 1 << 20));
    let loose = Arc::new(Layout::new(vec![Segment {
        message_id: id(0),
        size: 1000,
        expect: None,
        trusted: false,
    }]));
    assert_eq!(read_cached(&client, &loose, &cache).await, [0xAB; 1000]);
    assert_eq!(b.body_commands(), 0);

    let checked = layout(&[1000], true, 0..1000);
    assert_eq!(read_cached(&client, &checked, &cache).await, [0xAB; 1000]);
    assert_eq!(a.body_commands(), 1);
    assert_eq!(b.body_commands(), 0);
    assert_eq!(cache.stats().bypassed, 0);
}

/// A body to keep in a cache, posted at `offset` and announcing its own length.
fn kept(offset: u64, data: bytes::Bytes) -> infinidysk_nntp::Body {
    infinidysk_nntp::Body {
        announced: data.len() as u64,
        data,
        offset,
        file_size: 0,
        part: None,
        total: None,
    }
}

#[tokio::test]
async fn a_damaged_repair_with_a_cached_misfit_still_plays_a_copy_that_fits_nowhere() {
    let (data, mut articles) = file(2);
    articles[0] = placed(&id(0), 1, 9, 9000, 4500, &[0xAB; 900]);
    let server = LoopbackServer::start(articles).await.unwrap();
    let client = client(&[&server]);
    client.set_repairs(Box::new(|_| {
        Some(Box::pin(async {
            Err(infinidysk_nntp::Error::Repair("stored article is corrupt"))
        }))
    }));
    let cache = Arc::new(Cache::new(true, 1 << 20));
    // A copy that fit nowhere, cached by an earlier read.
    cache.insert(&id(0), &kept(0, Bytes::from_static(&[0xCD; 900])));
    let mut reader =
        SegmentReader::new(client, layout(&[1000, 1000], false, 0..2000), 1).with_cache(cache);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert!(
        bytes[..900].iter().all(|&b| b == 0xAB),
        "the provider's copy plays"
    );
    assert!(
        bytes[900..1000].iter().all(|&b| b == 0),
        "padded to the layout"
    );
    assert_eq!(&bytes[1000..], &data[1000..]);
}

#[tokio::test]
async fn a_repair_that_misses_an_untrusted_guess_plays_when_no_provider_has_the_article() {
    let (data, mut articles) = file(2);
    articles.remove(0);
    let server = LoopbackServer::start(articles).await.unwrap();
    let client = client(&[&server]);
    client.set_repairs(Box::new(|key| {
        let infinidysk_nntp::RepairKey::Article(found) = key else {
            return None;
        };
        (found == id(0)).then(|| {
            Box::pin(async {
                Ok(Some(infinidysk_nntp::Body {
                    data: bytes::Bytes::from_static(&[0xAB; 900]),
                    offset: 0,
                    file_size: 9000,
                    part: Some(1),
                    total: Some(9),
                    announced: 900,
                }))
            }) as _
        })
    }));
    let mut reader = SegmentReader::new(client, layout(&[1000, 1000], false, 0..2000), 1);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.unwrap();
    assert!(bytes[..900].iter().all(|&b| b == 0xAB), "the repair plays");
    assert!(
        bytes[900..1000].iter().all(|&b| b == 0),
        "padded to the layout"
    );
    assert_eq!(&bytes[1000..], &data[1000..]);
}

#[tokio::test]
async fn a_reader_with_another_expectation_is_not_failed_by_a_shared_fetch() {
    let (data, articles) = file(1);
    let a = LoopbackServer::start(articles).await.unwrap();
    let b = LoopbackServer::start([]).await.unwrap();
    let client = client(&[&a, &b]);
    // The second provider cannot be asked, so a misplaced copy reads as unavailable.
    b.refuse().await;
    let cache = Arc::new(Cache::new(true, 1 << 20));
    let at = |offset| {
        Arc::new(Layout::new(vec![Segment {
            message_id: id(0),
            size: SIZE as u64,
            expect: Some(Expect::exact(offset, 1000)),
            trusted: true,
        }]))
    };
    let read = |layout: Arc<Layout>| {
        let (client, cache) = (Arc::clone(&client), Arc::clone(&cache));
        tokio::spawn(async move {
            let mut reader = SegmentReader::new(client, layout, 1).with_cache(cache);
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.map(|_| bytes)
        })
    };
    let (arrived, release) = a.hold_article(&id(0));
    let elsewhere = read(at(SIZE as u64));
    arrived.await.unwrap();
    let here = read(at(0));
    tokio::time::sleep(Duration::from_millis(200)).await;
    release.send(()).unwrap();
    assert!(elsewhere.await.unwrap().is_err(), "no copy fits the first");
    assert_eq!(
        here.await.unwrap().unwrap(),
        data,
        "the copy the first passed over fits the second"
    );
}

fn numbered(number: u32, trusted: bool) -> Arc<Layout> {
    let expect = if trusted {
        Expect::exact(2000, 1000)
    } else {
        Expect::at_least(2000, 1000)
    };
    Arc::new(Layout::new(vec![Segment {
        message_id: id(0),
        size: 1000,
        expect: Some(expect.with_number(std::num::NonZeroU32::new(number))),
        trusted,
    }]))
}

async fn copy(part: usize, byte: u8) -> LoopbackServer {
    LoopbackServer::start([placed(&id(0), part, 5, 5000, 2000, &[byte; SIZE])])
        .await
        .unwrap()
}

#[tokio::test]
async fn a_matching_part_wins_before_the_first_byte_and_replaces_a_warm_copy() {
    for trusted in [true, false] {
        for warm in [false, true] {
            let first = copy(4, 4).await;
            let backup = copy(3, 3).await;
            let client = client(&[&first, &backup]);
            let cache = Arc::new(Cache::new(true, 1 << 20));
            if warm {
                assert_eq!(
                    read_cached(&client, &numbered(4, trusted), &cache).await,
                    [4; SIZE]
                );
            }
            for _ in 0..2 {
                assert_eq!(
                    read_cached(&client, &numbered(3, trusted), &cache).await,
                    [3; SIZE]
                );
            }
            assert_eq!(first.body_commands(), 1 + usize::from(warm));
            assert_eq!(backup.body_commands(), 1);
        }
    }
}

#[tokio::test]
async fn a_part_conflict_is_playable_and_only_suppresses_a_repeat_search_of_that_segment() {
    let first = copy(4, 4).await;
    let backup = copy(5, 5).await;
    let client = client(&[&first, &backup]);
    let cache = Arc::new(Cache::new(true, 1 << 20));
    let gaps = Arc::new(Gaps::default());
    let (report, seen) = reports();
    for searches in [1, 1, 2] {
        if searches == 2 {
            gaps.clear_playback_gaps();
        }
        let mut reader = SegmentReader::new(Arc::clone(&client), numbered(3, false), 1)
            .with_cache(Arc::clone(&cache))
            .with_gaps(Arc::clone(&gaps))
            .with_report(Arc::clone(&report));
        let mut data = Vec::new();
        reader.read_to_end(&mut data).await.unwrap();
        assert_eq!(data, [4; SIZE]);
        assert_eq!(
            (first.body_commands(), backup.body_commands()),
            (searches, searches)
        );
    }
    assert!(seen.lock().unwrap().is_empty());
}

async fn shared_reads(
    first: &LoopbackServer,
    client: &Arc<Client>,
    cache: &Arc<Cache>,
    leader: u32,
    follower: u32,
    evict: bool,
) -> (Vec<u8>, Vec<u8>) {
    use infinidysk_core::trace::{Event, Step, Trace};
    let (arrived, release) = first.hold_article(&id(0));
    let a = numbered(leader, true);
    let trace = Arc::new(Trace::new(64));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(read_cached(client, &a, cache), async {
            arrived.await.unwrap();
            if evict {
                cache
                    .configure(&CacheConfig {
                        memory_enabled: false,
                        memory_bytes: 1 << 20,
                        disk: None,
                    })
                    .await;
            }
            // On this single-threaded runtime the follower reaches the
            // flight before the server can handle the release.
            let release = Mutex::new(Some(release));
            let mut reader = SegmentReader::new(Arc::clone(client), numbered(follower, true), 1)
                .with_access(Arc::new(move |_| {
                    if let Some(sender) = release.lock().unwrap().take() {
                        sender.send(()).unwrap();
                    }
                    Box::pin(std::future::ready(Ok(())))
                }))
                .with_trace(Arc::clone(&trace))
                .with_cache(Arc::clone(cache));
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            assert!(trace.records().0.iter().any(|r| matches!(
                r.event,
                Event::Segment {
                    step: Step::Joined { .. },
                    ..
                }
            )));
            bytes
        })
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn readers_sharing_a_fetch_keep_their_own_part_numbers() {
    for (leader, follower, evict, requests) in [
        (4, 3, false, (2, 1)),
        (3, 4, false, (2, 1)),
        (3, 3, false, (1, 1)),
        // Neither provider matches. Only the leader saw the original fallback.
        (2, 2, true, (1, 1)),
    ] {
        let first = copy(4, 4).await;
        let backup = copy(3, 3).await;
        let client = client(&[&first, &backup]);
        let cache = Arc::new(Cache::new(true, 1 << 20));
        if evict {
            let mut body = kept(2000, Bytes::from_static(&[5; SIZE]));
            body.part = Some(5);
            cache.insert(&id(0), &body);
        }
        let (a, b) = shared_reads(&first, &client, &cache, leader, follower, evict).await;
        let expected = |part| {
            if evict {
                5
            } else {
                u8::try_from(part).unwrap()
            }
        };
        assert_eq!(a, [expected(leader); SIZE]);
        assert_eq!(b, [expected(follower); SIZE]);
        assert_eq!((first.body_commands(), backup.body_commands()), requests);
        assert_eq!(cache.stats().joined, u64::from(leader == follower));
        assert_eq!(cache.stats().memory_hits, u64::from(evict));
    }
}

#[tokio::test]
async fn a_joining_reader_keeps_the_leaders_evicted_memory_copy() {
    let cache = Arc::new(Cache::new(true, 1 << 20));
    let mut body = kept(2000, Bytes::from_static(&[3; SIZE]));
    body.part = Some(3);
    cache.insert(&id(0), &body);
    let server = copy(4, 4).await;
    let online = client(&[&server]);
    let (leader, follower) = shared_reads(&server, &online, &cache, 4, 3, true).await;
    assert_eq!(leader, [4; SIZE]);
    assert_eq!(follower, [3; SIZE]);
    assert_eq!(server.body_commands(), 1);
}

async fn disk_cache(dir: &std::path::Path) -> Arc<Cache> {
    let config = CacheConfig {
        memory_enabled: false,
        memory_bytes: 1 << 20,
        disk: Some(DiskConfig {
            dir: dir.to_owned(),
            max_bytes: 1 << 30,
            max_age: Duration::from_secs(3600),
        }),
    };
    let cache = Arc::new(Cache::new(false, 1 << 20));
    cache.configure(&config).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while cache.stats().disk.unwrap().indexing {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cache
}

#[tokio::test]
async fn a_file_proof_invalidates_only_disproved_ranges_in_pending_disk_writes() {
    use infinidysk_stream::{PinArticle, PinMode};
    use sha2::{Digest as _, Sha256};

    let dir = std::env::temp_dir().join(format!("proof-{}", infinidysk_core::ItemId::new()));
    let cache = disk_cache(&dir).await;
    let offline = client(&[]);
    cache.attach(&offline);
    let verified = Sha256::digest([3; SIZE]).into();
    let range = Expect::exact(2000, 1000);
    for (i, offset, byte, remaining) in [(0, 2000, 4, 0), (1, 2000, 3, 1), (2, 1000, 4, 2)] {
        cache.insert(&id(i), &kept(offset, Bytes::from(vec![byte; SIZE])));
        tokio::time::timeout(
            Duration::from_secs(5),
            offline.check_cached(&id(i), range, verified),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(cache.stats().disk.unwrap().items, remaining);
    }
    // A disproved pin must still reserve space for the verified copy.
    let article = PinArticle {
        id: id(0).into(),
        expect: range,
    };
    let pin = cache
        .reserve_pin(std::slice::from_ref(&article), PinMode::New)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        cache
            .fill_pin(&client(&[&copy(4, 4).await]), &article)
            .await
            .unwrap();
        assert!(pin.intact());
        let before = cache.damage_epoch();
        offline
            .check_cached(&article.id, range, verified)
            .await
            .unwrap();
        assert!(!pin.intact());
        assert!(cache.damage_epoch() > before);
        cache
            .fill_pin(&client(&[&copy(3, 3).await]), &article)
            .await
            .unwrap();
        assert!(pin.intact());
    })
    .await
    .unwrap();
    drop((pin, cache, offline));
    let reopened = disk_cache(&dir).await;
    assert_eq!(reopened.stats().disk.unwrap().items, 3);
    assert_eq!(
        read_cached(&client(&[]), &numbered(3, true), &reopened).await,
        [3; SIZE]
    );
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_numbered_pin_rechecks_a_shared_copy_and_preserves_the_winner_offline() {
    use infinidysk_stream::{PinArticle, PinMode};
    let dir = std::env::temp_dir().join(format!("numbered-{}", infinidysk_core::ItemId::new()));
    let cache = disk_cache(&dir).await;
    let first = copy(4, 4).await;
    let backup = copy(3, 3).await;
    let online = client(&[&first, &backup]);
    let offline = client(&[]);
    let mut article = PinArticle {
        id: id(0).into(),
        expect: Expect::exact(2000, 1000),
    };
    let original = cache
        .reserve_pin(std::slice::from_ref(&article), PinMode::New)
        .await
        .unwrap();
    cache.fill_pin(&online, &article).await.unwrap();
    article.expect = article.expect.with_number(std::num::NonZeroU32::new(3));
    let second = cache
        .reserve_pin(std::slice::from_ref(&article), PinMode::New)
        .await
        .unwrap();
    cache.fill_pin(&offline, &article).await.unwrap();
    let layout = numbered(3, true);
    assert_eq!(read_cached(&offline, &layout, &cache).await, [4; SIZE]);
    cache.fill_pin(&online, &article).await.unwrap();
    assert!(original.intact() && second.intact());
    assert_eq!((first.body_commands(), backup.body_commands()), (2, 1));
    drop((original, second, cache));
    let reopened = disk_cache(&dir).await;
    assert_eq!(read_cached(&offline, &layout, &reopened).await, [3; SIZE]);
    assert_eq!(reopened.stats().disk_hits, 1);
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_joining_reader_checks_the_disk_copy_before_the_leader_replaces_it() {
    use infinidysk_stream::{PinArticle, PinMode};

    for pinned in [false, true] {
        let dir = std::env::temp_dir().join(format!("joined-{}", infinidysk_core::ItemId::new()));
        let cache = disk_cache(&dir).await;
        let article = PinArticle {
            id: id(0).into(),
            expect: Expect::exact(2000, 1000).with_number(std::num::NonZeroU32::new(3)),
        };
        let pin = cache
            .reserve_pin(std::slice::from_ref(&article), PinMode::New)
            .await
            .unwrap();
        cache
            .fill_pin(&client(&[&copy(3, 3).await]), &article)
            .await
            .unwrap();
        let pin = pinned.then_some(pin);

        // Part 3 is now available only on disk. Hold the leader until the
        // reader looking for part 3 has joined its request for part 4.
        let server = LoopbackServer::start([
            placed(&id(0), 4, 5, 5000, 2000, &[4; SIZE]),
            placed(&id(1), 1, 1, SIZE, 0, &[1; SIZE]),
        ])
        .await
        .unwrap();
        let online = client(&[&server]);
        let (leader, follower) = shared_reads(&server, &online, &cache, 4, 3, false).await;
        assert_eq!(leader, [4; SIZE]);
        assert_eq!(follower, [3; SIZE]);
        assert_eq!(server.body_commands(), 1);
        // A fresh pin waits for acknowledgment from the same FIFO writer,
        // even if it rejected the earlier replacement to protect part 3.
        tokio::time::timeout(Duration::from_secs(5), async {
            let last = PinArticle {
                id: id(1).into(),
                expect: Expect::exact(0, 1000),
            };
            let _lease = cache
                .reserve_pin(std::slice::from_ref(&last), PinMode::New)
                .await
                .unwrap();
            cache.fill_pin(&online, &last).await.unwrap();
        })
        .await
        .unwrap();
        if let Some(pin) = pin {
            assert!(pin.intact());
            assert_eq!(
                read_cached(&client(&[]), &numbered(3, true), &cache).await,
                [3; SIZE]
            );
        } else {
            assert_eq!(
                read_cached(&client(&[]), &numbered(4, true), &cache).await,
                [4; SIZE]
            );
        }
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn a_part_preference_never_outweighs_placement_and_survives_an_untrusted_retry() {
    for fits in [true, false] {
        let start = if fits { 2000 } else { 1000 };
        let first = LoopbackServer::start([placed(&id(0), 4, 5, 5000, start, &[4; SIZE])])
            .await
            .unwrap();
        let second = LoopbackServer::start([placed(&id(0), 3, 5, 5000, 1000, &[3; SIZE])])
            .await
            .unwrap();
        let client = client(&[&first, &second]);
        let cache = Arc::new(Cache::new(true, 1 << 20));
        let mut warm = kept(start as u64, Bytes::from_static(&[4; SIZE]));
        warm.part = Some(4);
        cache.insert(&id(0), &warm);
        let bytes = read_cached(&client, &numbered(3, false), &cache).await;
        assert_eq!(bytes, [if fits { 4 } else { 3 }; SIZE]);
        let raw = Arc::new(Layout::new(vec![Segment {
            message_id: id(0),
            size: SIZE as u64,
            expect: None,
            trusted: false,
        }]));
        assert_eq!(read_cached(&client, &raw, &cache).await, bytes);
        let searches = if fits { 1 } else { 2 };
        assert_eq!(
            (first.body_commands(), second.body_commands()),
            (searches, searches)
        );
    }
}
