#![cfg(turmoil)]
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

//! Provider outages on turmoil's simulated network: a player host reads segments in
//! order from a primary and a backup provider while links break, stall and recover.
//!
//! Built only in a simulation build, which needs its own target directory:
//!
//! ```text
//! RUSTFLAGS="--cfg turmoil --cfg tokio_unstable" \
//!     cargo test -p infinidysk-nntp --test sim --locked --target-dir target/turmoil
//! ```
//!
//! Each scenario ends with the same checks: every body is the requested article, no
//! read is a false miss, every permit and connection lease is back, and a full pass
//! succeeds once the network is repaired and the breaker cooldowns are over.

use std::cell::{OnceCell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use infinidysk_core::trace::Outcome;
use infinidysk_nntp::{
    Client, Downloads, Endpoint, Error, Pool, PoolConfig, Provider, ProviderStats, TlsMode,
    Workload,
};
use infinidysk_testkit::{Corpus, LoopbackServer};
use tokio::task::{JoinHandle, spawn_local};
use tokio::time::{Instant, sleep, sleep_until};

const PLAYER: &str = "player";
const PRIMARY: &str = "primary";
const BACKUP: &str = "backup";
/// In cascade order: priority 0, then 1.
const PROVIDERS: [&str; 2] = [PRIMARY, BACKUP];

const SEGMENTS: usize = 64;
const SIZE: usize = 16 * 1024;
/// Endpoint timeout; with it the reply timeout is 5 s too.
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 4;
const PERMITS: usize = 16;
/// Reads in flight ahead of the play position.
const WINDOW: usize = 8;
/// Playback time of one segment.
const PACE: Duration = Duration::from_millis(100);
/// A refused or timed-out connect opens the breaker for this long.
const COOLDOWN: Duration = Duration::from_secs(60);
/// The longest breaker cooldown, after repeated failed probes.
const MAX_COOLDOWN: Duration = Duration::from_secs(300);
/// A dropped read may drain until its read budget ends.
const IDLE_BOUND: Duration = Duration::from_secs(15);
/// A full pass over the segments on a repaired network.
const PASS_BOUND: Duration = Duration::from_secs(60);
/// Simulated time a scenario may take, its final checks included.
const LIMIT: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Read {
    Delivered,
    /// A body that is not the requested article's.
    Wrong,
    NotFound,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Event {
    /// Simulated time since the player started.
    at: Duration,
    segment: usize,
    read: Read,
}

/// The player host's view of one simulation run.
struct Run {
    client: Client,
    downloads: Arc<Downloads>,
    corpus: Rc<Corpus>,
    started: Instant,
    log: RefCell<Vec<Event>>,
}

type Servers = Rc<[OnceCell<Rc<LoopbackServer>>; 2]>;

/// A simulation with both providers running; the scenario registers the player.
fn simulation(
    seed: u64,
    duration: Duration,
    corpus: &Rc<Corpus>,
) -> (turmoil::Sim<'static>, Servers) {
    let mut builder = turmoil::Builder::new();
    builder
        .rng_seed(seed)
        .simulation_duration(duration)
        .tick_duration(Duration::from_millis(5))
        .min_message_latency(Duration::from_millis(1))
        .max_message_latency(Duration::from_millis(20));
    let mut sim = builder.build();
    let servers: Servers = Rc::default();
    for (i, name) in PROVIDERS.into_iter().enumerate() {
        let (servers, corpus) = (Rc::clone(&servers), Rc::clone(corpus));
        // Listener calls must run on the server's own host, so the server lives here.
        sim.host(name, move || {
            let (servers, corpus) = (Rc::clone(&servers), Rc::clone(&corpus));
            async move {
                let server = Rc::new(LoopbackServer::start(corpus.articles.clone()).await?);
                let _ = servers[i].set(Rc::clone(&server));
                std::future::pending::<()>().await;
                Ok(())
            }
        });
    }
    (sim, servers)
}

/// Waits for both servers to listen, then builds the client on the player host.
async fn start(servers: &Servers, corpus: Rc<Corpus>) -> Rc<Run> {
    while servers.iter().any(|s| s.get().is_none()) {
        sleep(Duration::from_millis(1)).await;
    }
    let downloads = Downloads::new(PERMITS);
    let providers = PROVIDERS.into_iter().zip(servers.iter()).zip(0..);
    let client = Client::new(providers.map(|((name, server), priority)| {
        let port = server.get().unwrap().addr().port();
        let host = turmoil::lookup(name).to_string();
        let endpoint = Endpoint::new(host, port, TlsMode::Plain, None, TIMEOUT).unwrap();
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
    Rc::new(Run {
        client,
        downloads,
        corpus,
        started: Instant::now(),
        log: RefCell::default(),
    })
}

impl Run {
    fn stats(&self, name: &str) -> ProviderStats {
        self.client
            .stats()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap()
    }

    /// Decoded playback bytes the provider served so far.
    fn served(&self, name: &str) -> u64 {
        self.stats(name).workloads[Workload::Stream as usize].bytes
    }

    fn reads_since(&self, from: Duration) -> Vec<Event> {
        self.log
            .borrow()
            .iter()
            .filter(|e| e.at >= from)
            .cloned()
            .collect()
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
}

/// Reads one segment; `position` wraps around the corpus.
async fn read(run: Rc<Run>, position: usize) -> Event {
    let segment = position % SEGMENTS;
    let id = &run.corpus.articles[segment].message_id;
    let read = match run.client.body(id, Workload::Stream, None).await {
        Ok(body) if body.data[..] == run.corpus.data[segment * SIZE..][..SIZE] => Read::Delivered,
        Ok(_) => Read::Wrong,
        Err(Error::NotFound) => Read::NotFound,
        Err(error) => Read::Failed(error.to_string()),
    };
    Event {
        at: run.started.elapsed(),
        segment,
        read,
    }
}

/// Reads ahead of the play position; dropping it drops every read in flight, like a
/// reader that seeks.
#[derive(Default)]
struct Window(VecDeque<JoinHandle<Event>>);

impl Drop for Window {
    fn drop(&mut self) {
        for read in &self.0 {
            read.abort();
        }
    }
}

/// Plays `count` segments from `start` in order, one per `pace`, with [`WINDOW`] reads
/// in flight. A read that fails is logged and playback moves on.
async fn play(run: Rc<Run>, start: usize, count: usize, pace: Duration) {
    let began = Instant::now();
    let mut window = Window::default();
    let mut queued = 0;
    for played in 1..=count {
        while queued < count && queued < played - 1 + WINDOW {
            window
                .0
                .push_back(spawn_local(read(Rc::clone(&run), start + queued)));
            queued += 1;
        }
        // The head stays in the window while it is awaited, so a seek drops it too.
        let event = window.0.front_mut().unwrap().await.unwrap();
        window.0.pop_front();
        run.log.borrow_mut().push(event);
        sleep_until(began + pace * u32::try_from(played).unwrap()).await;
    }
}

/// Plays from `start` until stopped, like a viewer who keeps watching.
fn keep_playing(run: &Rc<Run>, start: usize) -> JoinHandle<()> {
    spawn_local(play(Rc::clone(run), start, usize::MAX / 2, PACE))
}

/// Stops playback and waits until its reads are dropped.
async fn stop(playback: JoinHandle<()>) {
    playback.abort();
    if let Err(error) = playback.await {
        assert!(error.is_cancelled(), "playback failed: {error}");
    }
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

/// Repairs the network and checks the invariants every scenario shares. `outage` is
/// when reads may fail for want of any reachable provider.
async fn settle(run: &Rc<Run>, outage: Option<std::ops::Range<Duration>>) {
    for provider in PROVIDERS {
        turmoil::repair(PLAYER, provider);
    }
    wait_idle(run).await;

    // Liveness: once no breaker is cooling down, a full pass succeeds in bounded time.
    let until = Instant::now() + MAX_COOLDOWN + TIMEOUT;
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
    let pass = run.started.elapsed();
    tokio::time::timeout(
        PASS_BOUND,
        play(Rc::clone(run), 0, SEGMENTS, Duration::ZERO),
    )
    .await
    .unwrap_or_else(|_| panic!("no full pass within {PASS_BOUND:?}: {}", run.describe()));
    let failed: Vec<_> = run
        .reads_since(pass)
        .into_iter()
        .filter(|e| e.read != Read::Delivered)
        .collect();
    assert!(
        failed.is_empty(),
        "the pass after repair failed: {failed:?}"
    );
    wait_idle(run).await;

    let log = run.log.borrow();
    for event in log.iter() {
        // Integrity and pairing: a reply never lands on another request.
        assert_ne!(event.read, Read::Wrong, "{event:?}");
        // Every article is on both providers, so a miss is always false.
        assert_ne!(event.read, Read::NotFound, "{event:?}");
        let outage = outage.as_ref().is_some_and(|o| o.contains(&event.at));
        assert!(
            event.read == Read::Delivered || outage,
            "read failed outside an outage: {event:?}"
        );
    }
    assert_eq!(run.client.missing_hits(), 0);
}

fn corpus() -> Rc<Corpus> {
    Rc::new(Corpus::generate(1025, SEGMENTS, SIZE))
}

/// Runs `scenario` on the player host of a fresh simulation and returns its reads.
fn simulate<F, Fut>(seed: u64, duration: Duration, scenario: F) -> Vec<Event>
where
    F: FnOnce(Rc<Run>) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let corpus = corpus();
    let (mut sim, servers) = simulation(seed, duration, &corpus);
    let log = Rc::new(RefCell::new(Vec::new()));
    let out = Rc::clone(&log);
    sim.client(PLAYER, async move {
        let run = start(&servers, corpus).await;
        scenario(Rc::clone(&run)).await;
        *out.borrow_mut() = run.log.take();
        Ok(())
    });
    sim.run()
        .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
    log.take()
}

#[test]
fn a_partitioned_primary_falls_back_and_serves_again_after_repair() {
    for seed in [1, 2, 3, 4] {
        simulate(seed, LIMIT, |run| async move {
            let playback = keep_playing(&run, 0);
            sleep(Duration::from_secs(5)).await;
            let cut = run.started.elapsed();
            let backup_before = run.served(BACKUP);
            turmoil::partition(PLAYER, PRIMARY);

            sleep(Duration::from_secs(15)).await;
            assert!(
                run.served(BACKUP) > backup_before,
                "the backup served nothing during the outage: {}",
                run.describe()
            );
            turmoil::repair(PLAYER, PRIMARY);

            // Past the cooldown of a breaker opened at the cut, and a probe.
            sleep_until(run.started + cut + COOLDOWN + Duration::from_secs(10)).await;
            let primary_after_cooldown = run.served(PRIMARY);
            sleep(Duration::from_secs(10)).await;
            assert!(
                run.served(PRIMARY) > primary_after_cooldown,
                "the primary did not serve again: {}",
                run.describe()
            );
            assert_eq!(run.stats(PRIMARY).open_for, None, "{}", run.describe());
            stop(playback).await;
            settle(&run, None).await;
        });
    }
}

#[test]
fn connections_that_stall_together_resume_or_fail_over_once() {
    for seed in [1, 2, 3, 4] {
        // a: a stall shorter than the reply timeout is waited out on the primary.
        simulate(seed, LIMIT, |run| async move {
            run.client.prewarm(MAX_CONNECTIONS).await;
            let playback = spawn_local(play(Rc::clone(&run), 0, 60, PACE));
            sleep(Duration::from_millis(1500)).await;
            turmoil::hold(PLAYER, PRIMARY);
            sleep(TIMEOUT / 2).await;
            let primary = run.stats(PRIMARY);
            let stalled = primary
                .connections
                .iter()
                .filter(|c| c.requests > 0)
                .count();
            assert!(stalled > 1, "{}", run.describe());
            turmoil::release(PLAYER, PRIMARY);
            playback.await.unwrap();
            let primary = run.stats(PRIMARY);
            assert_eq!(run.served(BACKUP), 0, "{}", run.describe());
            assert_eq!(primary.trips, 0);
            assert_eq!(primary.connect_failures, 0);
            let stream = &primary.workloads[Workload::Stream as usize];
            assert_eq!(stream.failed, 0);
            let not_retrieved: u64 = Outcome::ALL
                .iter()
                .zip(&stream.attempts)
                .filter(|(outcome, _)| matches!(outcome, Outcome::NotRetrieved(_)))
                .map(|(_, attempts)| attempts)
                .sum();
            assert_eq!(not_retrieved, 0, "{stream:?}");
            settle(&run, None).await;
        });
        // b: one batch stalls past the reply timeout; the backup takes over.
        simulate(seed, LIMIT, |run| async move {
            run.client.prewarm(MAX_CONNECTIONS).await;
            turmoil::hold(PLAYER, PRIMARY);
            let batch: Vec<_> = (0..MAX_CONNECTIONS)
                .map(|segment| spawn_local(read(Rc::clone(&run), segment)))
                .collect();
            sleep(TIMEOUT + Duration::from_millis(500)).await;
            turmoil::release(PLAYER, PRIMARY);
            for read in batch {
                let event = read.await.unwrap();
                run.log.borrow_mut().push(event);
            }
            assert!(run.served(BACKUP) > 0, "{}", run.describe());
            // The timeouts of one instant are one failure, not a trip.
            assert_eq!(run.stats(PRIMARY).trips, 0, "{}", run.describe());
            settle(&run, None).await;
        });
    }
}

/// `SplitMix64`: a fault schedule that depends on the seed alone.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n).unwrap()).unwrap()
    }

    /// Whole milliseconds in `[low, high)`.
    fn between(&mut self, low: Duration, high: Duration) -> Duration {
        let span = u64::try_from(high.checked_sub(low).unwrap().as_millis()).unwrap();
        low + Duration::from_millis(self.next() % span)
    }
}

/// What goes wrong on the link between the player and the primary.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// Nothing gets through; a connect is refused.
    Partition,
    /// Requests are lost; a connect is refused.
    Deaf,
    /// Replies are lost; a connect is accepted and never greeted.
    Mute,
    /// Everything waits and arrives at the end, a connect included.
    Hold,
}

impl Fault {
    const ALL: [Self; 4] = [Self::Partition, Self::Deaf, Self::Mute, Self::Hold];

    fn begin(self) {
        match self {
            Self::Partition => turmoil::partition(PLAYER, PRIMARY),
            Self::Deaf => turmoil::partition_oneway(PLAYER, PRIMARY),
            Self::Mute => turmoil::partition_oneway(PRIMARY, PLAYER),
            Self::Hold => turmoil::hold(PLAYER, PRIMARY),
        }
    }

    /// Each fault ends with its own opposite: turmoil does not combine a hold with a
    /// one-way partition, and a repair does not deliver held messages.
    fn end(self) {
        match self {
            Self::Partition => turmoil::repair(PLAYER, PRIMARY),
            Self::Deaf => turmoil::repair_oneway(PLAYER, PRIMARY),
            Self::Mute => turmoil::repair_oneway(PRIMARY, PLAYER),
            Self::Hold => turmoil::release(PLAYER, PRIMARY),
        }
    }
}

/// Non-overlapping fault windows from 5 s on: `(start, length, fault)`.
fn schedule(dice: &mut Dice, until: Duration) -> Vec<(Duration, Duration, Fault)> {
    let mut windows = Vec::new();
    let mut at = Duration::from_secs(5);
    loop {
        let start = at + dice.between(Duration::from_secs(2), Duration::from_secs(20));
        let length = dice.between(Duration::from_secs(1), Duration::from_secs(15));
        if start + length > until {
            return windows;
        }
        windows.push((start, length, Fault::ALL[dice.below(Fault::ALL.len())]));
        at = start + length;
    }
}

/// 16 seeds of about 150 simulated seconds each.
const FAULT_SEEDS: std::ops::Range<u64> = 1..17;
const FAULT_RUN: Duration = Duration::from_secs(150);

/// Fault windows on the primary while playing, with one seek inside a window.
async fn faults(run: Rc<Run>, seed: u64) {
    let mut dice = Dice(seed);
    let windows = schedule(&mut dice, FAULT_RUN);
    let seek_in = dice.below(windows.len());
    let mut playback = keep_playing(&run, 0);
    for (i, &(start, length, fault)) in windows.iter().enumerate() {
        sleep_until(run.started + start).await;
        fault.begin();
        if i == seek_in {
            sleep(length / 2).await;
            stop(playback).await;
            playback = keep_playing(&run, dice.below(SEGMENTS));
        }
        sleep_until(run.started + start + length).await;
        fault.end();
    }
    sleep_until(run.started + FAULT_RUN).await;
    stop(playback).await;
    settle(&run, None).await;
}

#[test]
fn seeded_faults_on_the_primary_never_break_playback() {
    for seed in FAULT_SEEDS {
        simulate(seed, LIMIT, move |run| faults(run, seed));
    }
}

/// The seed fixes the network schedule and, with `tokio_unstable`, every host's
/// scheduler, so a failing seed can be replayed.
#[test]
fn a_seed_replays_the_same_reads() {
    let replay = || simulate(1, LIMIT, |run| faults(run, 1));
    let (first, again) = (replay(), replay());
    let differs = first.iter().zip(&again).position(|(a, b)| a != b);
    assert_eq!(differs.map(|i| (&first[i], &again[i])), None);
    assert_eq!(first.len(), again.len());
}

#[test]
fn losing_every_provider_is_never_a_missing_article() {
    for seed in [1, 2, 3, 4] {
        simulate(seed, LIMIT, |run| async move {
            let playback = keep_playing(&run, 0);
            sleep(Duration::from_secs(5)).await;
            let cut = run.started.elapsed();
            for provider in PROVIDERS {
                turmoil::partition(PLAYER, provider);
            }
            sleep(Duration::from_secs(15)).await;
            let failed = run
                .reads_since(cut)
                .into_iter()
                .filter(|e| e.read != Read::Delivered)
                .count();
            assert!(failed > 0, "no read failed: {}", run.describe());
            for provider in PROVIDERS {
                turmoil::repair(PLAYER, provider);
            }
            // Past the cooldown of breakers opened during the outage, and a probe.
            let back = cut + COOLDOWN + Duration::from_secs(15);
            sleep_until(run.started + back).await;
            sleep(Duration::from_secs(10)).await;
            stop(playback).await;
            assert!(run.reads_since(back).len() > 1, "{}", run.describe());
            settle(&run, Some(cut..back)).await;
        });
    }
}
