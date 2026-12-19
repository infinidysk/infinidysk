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

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use infinidysk_core::trace::Outcome;
use infinidysk_nntp::{
    Client, Downloads, Endpoint, Error, Pool, PoolConfig, Provider, ProviderStats, Proxy, TlsMode,
    Workload,
};
use infinidysk_testkit::sim::{Dice, Published, ready, schedule};
use infinidysk_testkit::{Corpus, LoopbackServer, SocksProxy, sim};
use tokio::task::{JoinHandle, spawn_local};
use tokio::time::{Instant, sleep, sleep_until};

const PLAYER: &str = "player";
const PRIMARY: &str = "primary";
const BACKUP: &str = "backup";
/// The SOCKS5 proxy, in scenarios that go through one.
const PROXY: &str = "proxy";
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

/// How a scenario sets up the client.
#[derive(Clone, Copy, Debug)]
struct Setup {
    /// Of the primary and the backup.
    priorities: [u32; 2],
    /// Endpoint timeout.
    timeout: Duration,
    idle_timeout: Duration,
    pipeline_depth: usize,
    /// Every provider connection goes through the proxy host.
    proxied: bool,
}

/// The primary first, then the backup, both direct.
const CASCADE: Setup = Setup {
    priorities: [0, 1],
    timeout: TIMEOUT,
    idle_timeout: Duration::from_secs(30),
    pipeline_depth: 4,
    proxied: false,
};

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
    setup: Setup,
    client: Client,
    /// Set when the setup is proxied.
    proxy: Option<Rc<SocksProxy>>,
    downloads: Arc<Downloads>,
    corpus: Rc<Corpus>,
    started: Instant,
    log: RefCell<Vec<Event>>,
}

/// The hosts a scenario's player talks to.
struct Hosts {
    servers: [Published<LoopbackServer>; 2],
    proxy: Option<Published<SocksProxy>>,
}

/// A simulation with both providers running, and the proxy if the setup has one; the
/// scenario registers the player.
fn simulation(
    seed: u64,
    duration: Duration,
    corpus: &Rc<Corpus>,
    setup: Setup,
) -> (turmoil::Sim<'static>, Hosts) {
    let mut sim = sim::builder(seed, duration).build();
    let servers = PROVIDERS.map(|name| sim::provider(&mut sim, name, corpus));
    let proxy = setup.proxied.then(|| {
        let routes = PROVIDERS.map(|name| name).into_iter().zip(servers.clone());
        sim::proxy(&mut sim, PROXY, &routes.collect::<Vec<_>>())
    });
    (sim, Hosts { servers, proxy })
}

/// Waits for every host to listen, then builds the client on the player host.
async fn start(hosts: &Hosts, corpus: Rc<Corpus>, setup: Setup) -> Rc<Run> {
    let mut ports = Vec::new();
    for server in &hosts.servers {
        ports.push(ready(server).await.addr().port());
    }
    let mut proxy = None;
    let mut route = None;
    if let Some(published) = &hosts.proxy {
        let socks = ready(published).await;
        let host = turmoil::lookup(PROXY).to_string();
        route = Some(Arc::new(
            Proxy::new(host, socks.addr().port(), None).unwrap(),
        ));
        proxy = Some(socks);
    }
    let downloads = Downloads::new(PERMITS);
    let providers = PROVIDERS.into_iter().zip(ports).zip(setup.priorities);
    let client = Client::new(providers.map(|((name, port), priority)| {
        let host = turmoil::lookup(name).to_string();
        let endpoint = Endpoint::new(host, port, TlsMode::Plain, None, setup.timeout)
            .unwrap()
            .with_proxy(route.clone());
        let config = PoolConfig {
            max_connections: MAX_CONNECTIONS,
            pipeline_depth: setup.pipeline_depth,
            idle_timeout: setup.idle_timeout,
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
        setup,
        client,
        proxy,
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

/// Repairs the network and checks the invariants every scenario shares. `outages` are
/// when reads may fail for want of any reachable provider.
async fn settle(run: &Rc<Run>, outages: &[Range<Duration>]) {
    for provider in PROVIDERS {
        turmoil::repair(PLAYER, provider);
        if run.setup.proxied {
            turmoil::repair(PROXY, provider);
        }
    }
    if run.setup.proxied {
        turmoil::repair(PLAYER, PROXY);
    }
    wait_idle(run).await;

    // Liveness: once no breaker is cooling down, a full pass succeeds in bounded time.
    let until = Instant::now() + MAX_COOLDOWN + run.setup.timeout;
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
        let outage = outages.iter().any(|o| o.contains(&event.at));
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
    simulate_with(CASCADE, seed, duration, scenario, |_| {})
}

/// [`simulate`] with another setup. `control` runs on the test thread after every step,
/// for what only the simulation itself can change, such as a link's latency.
fn simulate_with<F, Fut>(
    setup: Setup,
    seed: u64,
    duration: Duration,
    scenario: F,
    mut control: impl FnMut(&turmoil::Sim<'static>),
) -> Vec<Event>
where
    F: FnOnce(Rc<Run>) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let corpus = corpus();
    let (mut sim, hosts) = simulation(seed, duration, &corpus, setup);
    let log = Rc::new(RefCell::new(Vec::new()));
    let out = Rc::clone(&log);
    sim.client(PLAYER, async move {
        let run = start(&hosts, corpus, setup).await;
        scenario(Rc::clone(&run)).await;
        *out.borrow_mut() = run.log.take();
        Ok(())
    });
    while !sim
        .step()
        .unwrap_or_else(|error| panic!("seed {seed}: {error}"))
    {
        control(&sim);
    }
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
            settle(&run, &[]).await;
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
            settle(&run, &[]).await;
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
            settle(&run, &[]).await;
        });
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
        fault.begin(PLAYER, PRIMARY);
        if i == seek_in {
            sleep(length / 2).await;
            stop(playback).await;
            playback = keep_playing(&run, dice.below(SEGMENTS));
        }
        sleep_until(run.started + start + length).await;
        fault.end(PLAYER, PRIMARY);
    }
    sleep_until(run.started + FAULT_RUN).await;
    stop(playback).await;
    settle(&run, &[]).await;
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

/// The seeded faults on the seeds of a random run: `SIM_SEED` (first, default 1) and
/// `SIM_RUNS` (count, default 1). A failing seed prints a `replay:` command.
#[test]
#[ignore = "run by the nightly simulation job"]
fn random_seeds() {
    sim::run_random_seeds(env!("CARGO_PKG_NAME"), |seed| {
        simulate(seed, LIMIT, move |run| faults(run, seed));
    });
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
            settle(&run, &[cut..back]).await;
        });
    }
}

/// The breaker counters that must stay clear while only the proxy fails.
fn blamed(run: &Run) -> Option<String> {
    run.client
        .stats()
        .iter()
        .find(|s| s.trips != 0 || s.connect_failures != 0 || s.open_for.is_some())
        .map(|_| run.describe())
}

/// Reads in flight when a link breaks end within two reply timeouts: one on the provider
/// that had them, one on the peer it fails over to.
const RECOVERY: Duration = Duration::from_secs(11);
/// A read sent into the partition just before the repair waits out its reply timeout,
/// then a new connection waits the flat 1 s dial pause at most once. A breaker cooldown
/// would take 60 s.
const BACK_WITHIN: Duration = Duration::from_secs(7);

#[test]
fn a_flapping_proxy_is_never_blamed_on_a_provider() {
    let setup = Setup {
        priorities: [0, 0],
        idle_timeout: LIMIT,
        proxied: true,
        ..CASCADE
    };
    for seed in [1, 2, 3, 4] {
        simulate_with(
            setup,
            seed,
            LIMIT,
            move |run| async move {
                let mut dice = Dice(seed);
                run.client.prewarm(2 * MAX_CONNECTIONS).await;
                // Checks the counters every 100 ms, so a blame that heals still shows.
                let watch = spawn_local({
                    let run = Rc::clone(&run);
                    async move {
                        loop {
                            if let Some(blame) = blamed(&run) {
                                return blame;
                            }
                            sleep(Duration::from_millis(100)).await;
                        }
                    }
                });
                let playback = keep_playing(&run, 0);
                let mut outages = Vec::new();
                let mut next = Duration::from_secs(5);
                for _ in 0..3 {
                    sleep_until(run.started + next).await;
                    // A partition during a dial's tunnel, greeting or login is the
                    // provider's fault, so the proxy only fails between dials.
                    while run.client.stats().iter().any(|s| s.connecting > 0) {
                        sleep(Duration::from_millis(10)).await;
                    }
                    let cut = run.started.elapsed();
                    turmoil::partition(PLAYER, PROXY);
                    sleep(dice.between(Duration::from_secs(3), Duration::from_secs(8))).await;
                    turmoil::repair(PLAYER, PROXY);
                    let repaired = run.started.elapsed();
                    outages.push(cut..repaired + RECOVERY);
                    let until = Instant::now() + BACK_WITHIN;
                    while !run
                        .reads_since(repaired)
                        .iter()
                        .any(|e| e.read == Read::Delivered)
                    {
                        assert!(
                            Instant::now() < until,
                            "seed {seed}: nothing delivered {BACK_WITHIN:?} after the repair: {}",
                            run.describe()
                        );
                        sleep(Duration::from_millis(50)).await;
                    }
                    next = repaired + Duration::from_secs(10);
                }
                sleep_until(run.started + next).await;
                stop(playback).await;
                assert!(
                    !watch.is_finished(),
                    "seed {seed}: {}",
                    watch.await.unwrap()
                );
                watch.abort();
                let connects = run.proxy.as_ref().unwrap().connects();
                for provider in PROVIDERS {
                    assert!(
                        connects
                            .iter()
                            .any(|c| c.starts_with(&format!("{}:", turmoil::lookup(provider)))),
                        "seed {seed}: no CONNECT for {provider}: {connects:?}"
                    );
                }
                settle(&run, &outages).await;
                assert_eq!(blamed(&run), None, "seed {seed}");
            },
            |_| {},
        );
    }
}

#[test]
fn a_provider_the_proxy_cannot_reach_falls_back() {
    let setup = Setup {
        proxied: true,
        ..CASCADE
    };
    for seed in [1, 2, 3, 4] {
        simulate_with(
            setup,
            seed,
            LIMIT,
            |run| async move {
                let playback = keep_playing(&run, 0);
                sleep(Duration::from_secs(5)).await;
                let cut = run.started.elapsed();
                let backup_before = run.served(BACKUP);
                turmoil::partition(PROXY, PRIMARY);
                sleep(Duration::from_secs(15)).await;
                assert!(
                    run.served(BACKUP) > backup_before,
                    "the backup served nothing during the outage: {}",
                    run.describe()
                );
                assert!(run.stats(PRIMARY).trips > 0, "{}", run.describe());
                turmoil::repair(PROXY, PRIMARY);

                // Past the cooldown of a breaker opened during the outage, and a probe.
                sleep_until(run.started + cut + COOLDOWN + Duration::from_secs(15)).await;
                let primary_after_cooldown = run.served(PRIMARY);
                sleep(Duration::from_secs(10)).await;
                assert!(
                    run.served(PRIMARY) > primary_after_cooldown,
                    "the primary did not serve again: {}",
                    run.describe()
                );
                assert_eq!(run.stats(PRIMARY).open_for, None, "{}", run.describe());
                stop(playback).await;
                settle(&run, &[]).await;
            },
            |_| {},
        );
    }
}

/// Every message on a slow link takes this long one way, so a reply comes 5 s after
/// its request: a stall even when it is delivered.
const SLOW_LINK: Duration = Duration::from_millis(2500);
/// The link speed after the slow period.
const FAST_LINK: Duration = Duration::from_millis(10);
/// Stalls that demote a provider for playback, and how long the first demotion lasts.
const DEMOTE_STALLS: usize = 3;
const DEMOTION: Duration = Duration::from_secs(30);
/// The shortest window in which a demoted provider must serve no playback.
const DEMOTED_WINDOW: Duration = Duration::from_secs(10);

#[test]
fn a_slow_provider_is_demoted_and_probed_back() {
    let setup = Setup {
        priorities: [0, 0],
        // The reply timeout is then 10 s, above a slow link's 5 s.
        timeout: Duration::from_secs(30),
        idle_timeout: LIMIT,
        // A deeper pipeline answers the requests behind a stalled head promptly, and
        // four prompt replies take a counted stall away.
        pipeline_depth: 1,
        proxied: false,
    };
    for seed in [1, 2, 3, 4] {
        // The player asks the test thread for a link latency.
        let latency: Rc<Cell<Option<Duration>>> = Rc::default();
        let ask = Rc::clone(&latency);
        simulate_with(
            setup,
            seed,
            LIMIT,
            move |run| async move {
                run.client.prewarm(2 * MAX_CONNECTIONS).await;
                ask.set(Some(SLOW_LINK));
                sleep(Duration::from_millis(100)).await;
                // Each burst fills both providers' connections, so the slow one has
                // requests in every slow period; its replies come back as one wave.
                let mut waves = 0;
                let mut last_wave = None;
                let mut position = 0;
                while waves < DEMOTE_STALLS {
                    let before = run.served(PRIMARY);
                    let burst: Vec<_> = (0..2 * MAX_CONNECTIONS)
                        .map(|i| spawn_local(read(Rc::clone(&run), position + i)))
                        .collect();
                    position += burst.len();
                    for read in burst {
                        let event = read.await.unwrap();
                        run.log.borrow_mut().push(event);
                    }
                    assert!(
                        run.served(PRIMARY) > before,
                        "seed {seed}: the slow primary got no request: {}",
                        run.describe()
                    );
                    waves += 1;
                    last_wave = Some(run.started.elapsed());
                }
                // The third wave started the cooldown; a slow probe would double it.
                ask.set(Some(FAST_LINK));
                let demoted_at = last_wave.unwrap();
                while run.stats(PRIMARY).busy > 0 {
                    sleep(Duration::from_millis(10)).await;
                }
                let from = run.started.elapsed();
                let primary_before = run.served(PRIMARY);
                let backup_before = run.served(BACKUP);
                let playback = keep_playing(&run, position);
                // Ends a second before the cooldown, which started at the third wave or before.
                let window_end = (demoted_at + DEMOTION)
                    .saturating_sub(Duration::from_secs(1))
                    .min(from + Duration::from_secs(15));
                assert!(
                    window_end >= from + DEMOTED_WINDOW,
                    "seed {seed}: the demoted window is only {:?}",
                    window_end.saturating_sub(from)
                );
                sleep_until(run.started + window_end).await;
                assert_eq!(
                    run.served(PRIMARY),
                    primary_before,
                    "seed {seed}: the demoted primary served playback: {}",
                    run.describe()
                );
                assert!(run.served(BACKUP) > backup_before, "{}", run.describe());

                // After the cooldown one probe finds the link fast again.
                sleep_until(run.started + demoted_at + DEMOTION + Duration::from_secs(10)).await;
                let primary_after_cooldown = run.served(PRIMARY);
                sleep(Duration::from_secs(10)).await;
                assert!(
                    run.served(PRIMARY) > primary_after_cooldown,
                    "seed {seed}: the primary did not serve again: {}",
                    run.describe()
                );
                stop(playback).await;
                for provider in PROVIDERS {
                    assert_eq!(run.stats(provider).trips, 0, "{}", run.describe());
                }
                settle(&run, &[]).await;
            },
            move |sim| {
                if let Some(value) = latency.take() {
                    sim.set_link_latency(PLAYER, PRIMARY, value);
                }
            },
        );
    }
}

/// A dropped read whose provider stays silent is cut after 2 s of silence.
const DRAIN_CUT: Duration = Duration::from_secs(2);

#[test]
fn a_seek_away_from_a_silent_provider_frees_its_permits_early() {
    let setup = Setup {
        // The reply timeout is then 10 s, far above the drain cut.
        timeout: Duration::from_secs(30),
        ..CASCADE
    };
    for seed in [1, 2, 3, 4] {
        simulate_with(
            setup,
            seed,
            LIMIT,
            move |run| async move {
                run.client.prewarm(MAX_CONNECTIONS).await;
                turmoil::hold(PLAYER, PRIMARY);
                let mut batch = Window::default();
                for segment in 0..WINDOW {
                    batch
                        .0
                        .push_back(spawn_local(read(Rc::clone(&run), segment)));
                }
                sleep(Duration::from_millis(500)).await;
                assert!(run.stats(PRIMARY).busy > 0, "{}", run.describe());
                drop(batch);
                let dropped = Instant::now();
                let bound = DRAIN_CUT + Duration::from_millis(1500);
                while !run.is_idle() {
                    assert!(
                        dropped.elapsed() < bound,
                        "seed {seed}: not idle {bound:?} after the seek: {}",
                        run.describe()
                    );
                    sleep(Duration::from_millis(10)).await;
                }
                let primary = run.stats(PRIMARY);
                assert_eq!(primary.trips, 0, "{}", run.describe());
                let stream = &primary.workloads[Workload::Stream as usize];
                assert_eq!(stream.failed, 0, "{stream:?}");
                let not_retrieved: u64 = Outcome::ALL
                    .iter()
                    .zip(&stream.attempts)
                    .filter(|(outcome, _)| matches!(outcome, Outcome::NotRetrieved(_)))
                    .map(|(_, attempts)| attempts)
                    .sum();
                assert_eq!(not_retrieved, 0, "{stream:?}");
                turmoil::release(PLAYER, PRIMARY);
                settle(&run, &[]).await;
            },
            |_| {},
        );
    }
}
