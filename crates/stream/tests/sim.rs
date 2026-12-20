#![cfg(turmoil)]
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

//! `SegmentReader` playback on turmoil's simulated network: a player host plays a file
//! through one reader while the link to a provider breaks, stalls and recovers.
//!
//! Built only in a simulation build, which needs its own target directory:
//!
//! ```text
//! RUSTFLAGS="--cfg turmoil --cfg tokio_unstable" \
//!     cargo test -p infinidysk-stream --test sim --locked --target-dir target/turmoil
//! ```
//!
//! Memory only: no segment cache, so no disk and no blocking threads.

use std::cell::Cell;
use std::io::SeekFrom;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use infinidysk_core::trace::{Event, Outcome, Trace};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_stream::{Layout, Segment, SegmentReader};
use infinidysk_testkit::sim::{Dice, Published, ready, schedule};
use infinidysk_testkit::{Corpus, LoopbackServer, sim};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Notify;
use tokio::task::spawn_local;
use tokio::time::{Instant, sleep, sleep_until};

const PLAYER: &str = "player";
const PRIMARY: &str = "primary";
const BACKUP: &str = "backup";
const PROVIDERS: [&str; 2] = [PRIMARY, BACKUP];

const SEGMENTS: usize = 64;
const SIZE: usize = 16 * 1024;
const LENGTH: u64 = (SEGMENTS * SIZE) as u64;
const MAX_CONNECTIONS: usize = 4;
const PERMITS: usize = 16;
/// Segments the reader fetches ahead.
const PREFETCH: usize = 8;
/// Playback time of one segment's bytes.
const PACE: Duration = Duration::from_millis(100);
/// A dropped fetch may drain until its read budget ends.
const IDLE_BOUND: Duration = Duration::from_secs(15);
/// The longest breaker cooldown, after repeated failed probes.
const MAX_COOLDOWN: Duration = Duration::from_secs(300);
/// A full pass over the file on a repaired network.
const PASS_BOUND: Duration = Duration::from_secs(60);
/// Simulated time a scenario may take, its final checks included.
const LIMIT: Duration = Duration::from_secs(600);

/// How a scenario sets up the client.
#[derive(Clone, Copy, Debug)]
struct Setup {
    /// Of the primary and the backup.
    priorities: [u32; 2],
    /// Endpoint timeout.
    timeout: Duration,
}

/// One read the player made: where, how much, and when it returned.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Played {
    /// Simulated time since the player started.
    at: Duration,
    offset: u64,
    len: usize,
    /// How long the read waited.
    took: Duration,
}

/// The player host's view of one simulation run.
struct Run {
    client: Arc<Client>,
    downloads: Arc<Downloads>,
    layout: Arc<Layout>,
    corpus: Rc<Corpus>,
    trace: Arc<Trace>,
    started: Instant,
}

impl Run {
    fn reader(&self) -> SegmentReader {
        SegmentReader::new(Arc::clone(&self.client), Arc::clone(&self.layout), PREFETCH)
            .with_trace(Arc::clone(&self.trace))
    }

    /// Every permit and every connection lease is back.
    fn is_idle(&self) -> bool {
        let (open, idle) = self.client.connections();
        self.downloads.available_permits() == self.downloads.total_permits()
            && self.client.free_permits() == self.client.total_permits()
            && open == idle
            && self.client.stats().iter().all(|s| s.busy == 0)
    }

    fn describe(&self) -> String {
        let (open, idle) = self.client.connections();
        let providers: Vec<_> = self
            .client
            .stats()
            .into_iter()
            .map(|s| {
                format!(
                    "{}: busy {} live {} trips {} open_for {:?}",
                    s.name, s.busy, s.live, s.trips, s.open_for
                )
            })
            .collect();
        format!(
            "downloads {}/{}, client permits {:?}/{:?}, connections {open} open {idle} idle, {}",
            self.downloads.available_permits(),
            self.downloads.total_permits(),
            self.client.free_permits(),
            self.client.total_permits(),
            providers.join("; ")
        )
    }

    fn hedges_won(&self) -> usize {
        let (records, _) = self.trace.records();
        records
            .iter()
            .filter(|r| matches!(r.event, Event::HedgeWon { .. }))
            .count()
    }
}

/// Waits for both servers to listen, then builds the client on the player host.
async fn start(servers: &[Published<LoopbackServer>; 2], corpus: Rc<Corpus>, setup: Setup) -> Run {
    let mut ports = Vec::new();
    for server in servers {
        ports.push(ready(server).await.addr().port());
    }
    let downloads = Downloads::new(PERMITS);
    let providers = PROVIDERS.into_iter().zip(ports).zip(setup.priorities);
    let client = Client::new(providers.map(|((name, port), priority)| {
        let host = turmoil::lookup(name).to_string();
        let endpoint = Endpoint::new(host, port, TlsMode::Plain, None, setup.timeout).unwrap();
        let config = PoolConfig {
            max_connections: MAX_CONNECTIONS,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(30),
            min_connections: 0,
        };
        Provider {
            pool: Pool::new(endpoint, config, Arc::clone(&downloads)).unwrap(),
            key: name.into(),
            name: name.into(),
            priority,
            backbone: None,
        }
    }));
    let layout = corpus
        .articles
        .iter()
        .map(|article| Segment {
            message_id: article.message_id.clone(),
            size: SIZE as u64,
            expect: None,
            trusted: false,
        })
        .collect();
    Run {
        client: Arc::new(client),
        downloads,
        layout: Arc::new(Layout::new(layout)),
        corpus,
        trace: Arc::new(Trace::new(100_000)),
        started: Instant::now(),
    }
}

/// Runs `scenario` on the player host of a fresh simulation and returns its reads.
fn simulate<F, Fut>(setup: Setup, seed: u64, scenario: F) -> Vec<Played>
where
    F: FnOnce(Rc<Run>) -> Fut + 'static,
    Fut: Future<Output = Vec<Played>> + 'static,
{
    let corpus = Rc::new(Corpus::generate(1025, SEGMENTS, SIZE));
    let mut sim = sim::builder(seed, LIMIT).build();
    let servers = PROVIDERS.map(|name| sim::provider(&mut sim, name, &corpus));
    let played = Rc::new(Cell::new(Vec::new()));
    let out = Rc::clone(&played);
    sim.client(PLAYER, async move {
        let run = Rc::new(start(&servers, corpus, setup).await);
        out.set(scenario(run).await);
        Ok(())
    });
    sim.run()
        .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
    played.take()
}

/// Reads `len` bytes at the reader's position and checks every byte against the file.
async fn play(run: &Run, reader: &mut SegmentReader, offset: u64, len: usize) -> Played {
    let mut buf = vec![0; len];
    let began = Instant::now();
    reader
        .read_exact(&mut buf)
        .await
        .unwrap_or_else(|error| panic!("read at {offset}: {error}: {}", run.describe()));
    let start = usize::try_from(offset).unwrap();
    // Integrity: no filler, no bytes of another offset.
    if let Some(at) = (0..len).find(|&i| buf[i] != run.corpus.data[start + i]) {
        panic!("byte {} differs from the file", start + at);
    }
    Played {
        at: run.started.elapsed(),
        offset,
        len,
        took: began.elapsed(),
    }
}

/// A seek that another task asks the player for.
#[derive(Default)]
struct Seek {
    to: Cell<Option<u64>>,
    asked: Notify,
}

impl Seek {
    fn ask(&self, to: u64) {
        self.to.set(Some(to));
        // Only a read in flight has to wake; between reads the player finds `to`.
        self.asked.notify_waiters();
    }
}

/// Plays from `offset`, where the reader is, until `until`: one segment's bytes per
/// [`PACE`], from the start again at the end of the file. A `seek` that is asked for
/// does not wait for the read in flight, as a player's does not: the read is dropped, and
/// the seek is played even when it comes at the very end.
async fn keep_playing(
    run: &Run,
    reader: &mut SegmentReader,
    mut offset: u64,
    until: Instant,
    seek: &Seek,
) -> Vec<Played> {
    let mut played = Vec::new();
    let mut next = Instant::now();
    while Instant::now() < until || seek.to.get().is_some() {
        if let Some(to) = seek.to.take() {
            offset = to;
            reader.seek(SeekFrom::Start(offset)).await.unwrap();
        }
        let len = usize::try_from((LENGTH - offset).min(SIZE as u64)).unwrap();
        tokio::select! {
            biased;
            () = seek.asked.notified() => continue,
            read = play(run, reader, offset, len) => played.push(read),
        }
        offset += len as u64;
        if offset == LENGTH {
            offset = 0;
            reader.seek(SeekFrom::Start(0)).await.unwrap();
        }
        next += PACE;
        sleep_until(next).await;
    }
    played
}

async fn wait_idle(run: &Run) {
    let until = Instant::now() + IDLE_BOUND;
    while !run.is_idle() {
        assert!(
            Instant::now() < until,
            "not idle after {IDLE_BOUND:?}: {}",
            run.describe()
        );
        sleep(Duration::from_millis(50)).await;
    }
}

/// With the reader dropped and the network repaired: every permit and lease comes back,
/// once no breaker is cooling down a new reader plays the whole file, and no article was
/// taken for missing.
async fn settle(run: &Run, timeout: Duration) {
    for provider in PROVIDERS {
        turmoil::repair(PLAYER, provider);
    }
    wait_idle(run).await;
    let until = Instant::now() + MAX_COOLDOWN + timeout;
    while run
        .client
        .stats()
        .iter()
        .any(|s| s.open_for.is_some_and(|left| !left.is_zero()))
    {
        assert!(
            Instant::now() < until,
            "breakers still open: {}",
            run.describe()
        );
        sleep(Duration::from_millis(500)).await;
    }
    let mut reader = run.reader();
    tokio::time::timeout(PASS_BOUND, play(run, &mut reader, 0, SEGMENTS * SIZE))
        .await
        .unwrap_or_else(|_| panic!("no full pass within {PASS_BOUND:?}: {}", run.describe()));
    drop(reader);
    wait_idle(run).await;
    // Every article is on both providers, so a miss is always false. The reader does not
    // see one that the other provider covers. It shows as a provider's `NotFound` answer,
    // or as a provider skipped for an article that is asked for again, as the pass above
    // asked for every one.
    for stats in run.client.stats() {
        let not_found: u64 = stats
            .workloads
            .iter()
            .map(|w| w.attempts[Outcome::NotFound.index()])
            .sum();
        assert_eq!(not_found, 0, "{}: {}", stats.name, run.describe());
    }
    assert_eq!(run.client.missing_hits(), 0, "{}", run.describe());
}

/// The primary first, then the backup, as in the nntp crate's seeded faults.
const CASCADE: Setup = Setup {
    priorities: [0, 1],
    timeout: Duration::from_secs(5),
};
/// About 150 simulated seconds of faults per seed.
const FAULT_RUN: Duration = Duration::from_secs(150);

/// Seeded fault windows on the primary while the reader plays, with one seek to a
/// seeded offset inside a window.
async fn faults(run: Rc<Run>, seed: u64) -> Vec<Played> {
    let mut dice = Dice(seed);
    let windows = schedule(&mut dice, FAULT_RUN);
    let seek_in = dice.below(windows.len());
    let seek_to = u64::try_from(dice.below(SEGMENTS * SIZE)).unwrap();
    let seek = Rc::new(Seek::default());
    let faults = spawn_local({
        let (run, seek) = (Rc::clone(&run), Rc::clone(&seek));
        async move {
            for (i, &(start, length, fault)) in windows.iter().enumerate() {
                sleep_until(run.started + start).await;
                fault.begin(PLAYER, PRIMARY);
                if i == seek_in {
                    sleep(length / 2).await;
                    seek.ask(seek_to);
                }
                sleep_until(run.started + start + length).await;
                fault.end(PLAYER, PRIMARY);
            }
        }
    });
    let mut reader = run.reader();
    let played = keep_playing(&run, &mut reader, 0, run.started + FAULT_RUN, &seek).await;
    faults.await.unwrap();
    assert!(
        played.iter().any(|p| p.offset == seek_to),
        "seed {seed}: the seek to {seek_to} was not played"
    );
    drop(reader);
    settle(&run, CASCADE.timeout).await;
    played
}

#[test]
fn a_reader_plays_through_seeded_faults_and_a_seek() {
    for seed in 1..=8 {
        simulate(CASCADE, seed, move |run| faults(run, seed));
    }
}

/// The seeded faults on the seeds of a random run: `SIM_SEED` (first, default 1) and
/// `SIM_RUNS` (count, default 1). A failing seed prints a `replay:` command.
#[test]
#[ignore = "run by the nightly simulation job"]
fn random_seeds() {
    sim::run_random_seeds(env!("CARGO_PKG_NAME"), |seed| {
        simulate(CASCADE, seed, move |run| faults(run, seed));
    });
}

/// The seed fixes the network schedule and, with `tokio_unstable`, every host's
/// scheduler, so a failing seed can be replayed: the same reads return at the same
/// simulated times.
#[test]
fn a_seed_replays_the_same_playback() {
    let replay = || simulate(CASCADE, 1, |run| faults(run, 1));
    let (first, again) = (replay(), replay());
    let differs = first.iter().zip(&again).position(|(a, b)| a != b);
    assert_eq!(differs.map(|i| (&first[i], &again[i])), None);
    assert_eq!(first.len(), again.len());
}

/// Far below the 10 s reply timeout: a read that waits for the silent provider shows as
/// a failure.
const HEDGED_WITHIN: Duration = Duration::from_secs(3);

#[test]
fn a_silent_head_is_hedged_long_before_the_timeout() {
    let setup = Setup {
        priorities: [0, 0],
        // The reply timeout is then 10 s.
        timeout: Duration::from_secs(30),
    };
    for seed in [1, 2, 3, 4] {
        simulate(setup, seed, move |run| async move {
            run.client.prewarm(2 * MAX_CONNECTIONS).await;
            let mut reader = run.reader();
            let none = Seek::default();
            let mut played = keep_playing(
                &run,
                &mut reader,
                0,
                Instant::now() + Duration::from_secs(3),
                &none,
            )
            .await;
            let won_before = run.hedges_won();
            turmoil::hold(PLAYER, PRIMARY);
            let offset = played.last().map_or(0, |p| p.offset + p.len as u64) % LENGTH;
            for read in keep_playing(
                &run,
                &mut reader,
                offset,
                Instant::now() + Duration::from_secs(10),
                &none,
            )
            .await
            {
                assert!(
                    read.took < HEDGED_WITHIN,
                    "seed {seed}: {read:?}: {}",
                    run.describe()
                );
                played.push(read);
            }
            assert!(
                run.hedges_won() > won_before,
                "seed {seed}: no hedge won: {:?}",
                run.trace.summary()
            );
            drop(reader);
            turmoil::release(PLAYER, PRIMARY);
            settle(&run, setup.timeout).await;
            played
        });
    }
}
