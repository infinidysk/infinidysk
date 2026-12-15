#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

//! A provider that starts a body and then goes silent with the socket open, while
//! another provider in the same priority level is idle.

use std::io::SeekFrom;
use std::sync::Arc;
use std::time::{Duration, Instant};

use infinidysk_core::trace::{Event, Step, Trace};
use infinidysk_core::wait::Watch;
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode, Usage};
use infinidysk_stream::{Layout, Segment, SegmentReader};
use infinidysk_testkit::{Corpus, Impairment, LoopbackServer};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::oneshot;

const SIZE: usize = 64 * 1024;
const SEGMENTS: usize = 16;
const PREFETCH: usize = 8;
/// Far above the hedge and drain limits, so waiting for it shows as a failure.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The segment the silent provider holds.
const TARGET: usize = 6;

#[derive(Clone, Copy, Debug)]
enum Silence {
    /// After the status line, before any of the body.
    AfterStatus,
    /// After half the body.
    Midway,
    /// After every data line, before the `=yend` trailer.
    BeforeTrailer,
}

struct Stalled {
    corpus: Corpus,
    client: Arc<Client>,
    reader: SegmentReader,
    trace: Arc<Trace>,
    watch: Arc<Watch>,
    started: oneshot::Receiver<()>,
    healthy_usage: Arc<Usage>,
    // Kept so the silent provider never resumes; servers last as long as the test.
    _held: oneshot::Sender<()>,
    _servers: (LoopbackServer, LoopbackServer),
}

/// Keep the warm peer unavailable until the target stalls so the initial window
/// queues behind it on the silent provider's single connection.
/// [`assert_hedged_while_quiet`] checks that this routing held.
async fn stalled(silence: Silence) -> Stalled {
    let corpus = Corpus::generate(1025, SEGMENTS, SIZE);
    let silent = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            handshake_delay: Duration::from_millis(50),
            ..Impairment::default()
        },
    )
    .await
    .unwrap();
    let healthy = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let id = &corpus.articles[TARGET].message_id;
    let (started, held) = match silence {
        Silence::AfterStatus => silent.drop_after_status(id),
        Silence::Midway => silent.drop_midway(id),
        Silence::BeforeTrailer => silent.hold_trailer(id),
    };

    let downloads = Downloads::new(32);
    let healthy_usage = Arc::new(Usage::default());
    let mut providers = Vec::new();
    for (index, (server, max_connections)) in [(&silent, 1), (&healthy, 4)].into_iter().enumerate()
    {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            TIMEOUT,
        )
        .unwrap();
        let endpoint = if index == 1 {
            endpoint.with_usage(Arc::clone(&healthy_usage))
        } else {
            endpoint
        };
        let config = PoolConfig {
            max_connections,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(30),
            min_connections: 0,
        };
        let pool = Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap();
        if index == 1 {
            pool.prewarm(max_connections).await;
            healthy_usage.set_used(1);
            healthy_usage.set_cap(Some(1));
        }
        providers.push(Provider {
            pool,
            key: format!("p{index}"),
            name: String::new(),
            priority: 0,
            backbone: None,
        });
    }
    let client = Arc::new(Client::new(providers));
    let layout = Arc::new(Layout::new(
        corpus
            .articles
            .iter()
            .map(|article| Segment {
                message_id: article.message_id.clone(),
                size: SIZE as u64,
                expect: None,
                trusted: false,
            })
            .collect(),
    ));
    let trace = Arc::new(Trace::new(10_000));
    let watch = Arc::new(Watch::default());
    let reader = SegmentReader::new(Arc::clone(&client), layout, PREFETCH)
        .with_trace(Arc::clone(&trace))
        .with_watch(Arc::clone(&watch));
    Stalled {
        corpus,
        client,
        reader,
        trace,
        watch,
        started,
        healthy_usage,
        _held: held,
        _servers: (silent, healthy),
    }
}

/// Seeks to `offset` in the target segment and reads one byte; how long that took.
async fn first_byte(stalled: &mut Stalled, offset: usize) -> Duration {
    let position = TARGET * SIZE + offset;
    stalled
        .reader
        .seek(SeekFrom::Start(position as u64))
        .await
        .unwrap();
    let started = Instant::now();
    let mut byte = [0];
    let (read, ()) = tokio::join!(stalled.reader.read_exact(&mut byte), async {
        tokio::time::timeout(TIMEOUT / 4, &mut stalled.started)
            .await
            .unwrap()
            .unwrap();
        stalled.healthy_usage.set_cap(None);
    });
    read.unwrap();
    assert_eq!(byte[0], stalled.corpus.data[position]);
    started.elapsed()
}

/// The hedge for the target came from its quiet transfer, not from a later segment
/// arriving first: before it, the target was receiving its body from the silent
/// provider and no segment behind it had finished.
fn assert_hedged_while_quiet(trace: &Trace, silence: Silence) {
    let target = u32::try_from(TARGET).unwrap();
    let (records, _) = trace.records();
    let hedge = records
        .iter()
        .position(|r| matches!(r.event, Event::Hedge { segment } if segment == target))
        .unwrap_or_else(|| panic!("{silence:?}: no hedge for the target"));
    let before = &records[..hedge];
    assert!(
        before.iter().any(|r| matches!(
            r.event,
            Event::Segment {
                segment,
                hedge: false,
                step: Step::Receiving { provider: 0 },
            } if segment == target
        )),
        "{silence:?}: the target was not receiving from the silent provider"
    );
    assert!(
        !before.iter().any(|r| matches!(
            r.event,
            Event::Segment {
                segment,
                step: Step::Done { .. },
                ..
            } if segment > target
        )),
        "{silence:?}: a later segment finished before the hedge"
    );
}

#[tokio::test]
async fn a_head_whose_body_goes_silent_after_a_seek_is_hedged() {
    for (silence, offset) in [
        (Silence::AfterStatus, 0),
        // Past the half the provider sent.
        (Silence::Midway, SIZE * 3 / 4),
        // The last byte is held back until the article is known to be whole.
        (Silence::BeforeTrailer, SIZE - 1),
    ] {
        let mut stalled = stalled(silence).await;
        let took = first_byte(&mut stalled, offset).await;
        let hedges = stalled.trace.summary().hedges;
        assert!(took < TIMEOUT / 4, "{silence:?}: {took:?}, {hedges} hedges");
        assert!(hedges >= 1, "{silence:?}");
        assert_hedged_while_quiet(&stalled.trace, silence);
        assert!(
            stalled.watch.supplied().iter().any(|s| s.provider == 1),
            "{silence:?}: the idle provider served it"
        );
    }
}

#[tokio::test]
async fn a_silent_head_frees_its_connection_soon_after_the_hedge_wins() {
    let mut stalled = stalled(Silence::Midway).await;
    first_byte(&mut stalled, SIZE * 3 / 4).await;
    let started = Instant::now();
    // The requests pipelined behind the silent one are answered once it is given up on.
    while stalled.client.stats()[0].busy != 0
        || stalled.client.free_permits() != stalled.client.total_permits()
    {
        assert!(
            started.elapsed() < TIMEOUT / 2,
            "the silent connection is still held"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
