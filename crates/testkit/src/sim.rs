//! What the turmoil simulation tests share: the network settings, provider and proxy
//! hosts, a fault schedule that depends on the seed alone, and the seeds of a random run.
//!
//! Built only in a simulation build (`--cfg turmoil`).

use std::cell::OnceCell;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use tokio::time::sleep;

use crate::{Corpus, LoopbackServer, SocksConfig, SocksProxy};

/// Every simulated host's clock moves in steps of this length.
pub const TICK: Duration = Duration::from_millis(5);
/// Each message takes between these two to cross a link.
pub const MIN_LATENCY: Duration = Duration::from_millis(1);
pub const MAX_LATENCY: Duration = Duration::from_millis(20);

/// A simulation with the shared network settings. `duration` bounds the simulated time
/// of the whole run, final checks included.
#[must_use]
pub fn builder(seed: u64, duration: Duration) -> turmoil::Builder {
    let mut builder = turmoil::Builder::new();
    builder
        .rng_seed(seed)
        .simulation_duration(duration)
        .tick_duration(TICK)
        .min_message_latency(MIN_LATENCY)
        .max_message_latency(MAX_LATENCY);
    builder
}

/// What a host publishes once it listens. Listener calls must run on the listener's own
/// host, so other hosts wait for the handle.
pub type Published<T> = Rc<OnceCell<Rc<T>>>;

/// Waits until `host` published its handle.
pub async fn ready<T>(host: &Published<T>) -> Rc<T> {
    loop {
        if let Some(handle) = host.get() {
            return Rc::clone(handle);
        }
        sleep(Duration::from_millis(1)).await;
    }
}

/// Runs a loopback NNTP server with every article of `corpus` on its own host `name`.
pub fn provider(
    sim: &mut turmoil::Sim<'static>,
    name: &'static str,
    corpus: &Rc<Corpus>,
) -> Published<LoopbackServer> {
    let published: Published<LoopbackServer> = Rc::default();
    let (out, corpus) = (Rc::clone(&published), Rc::clone(corpus));
    sim.host(name, move || {
        let (out, corpus) = (Rc::clone(&out), Rc::clone(&corpus));
        async move {
            let server = LoopbackServer::start(corpus.articles.clone()).await?;
            let _ = out.set(Rc::new(server));
            std::future::pending::<()>().await;
            Ok(())
        }
    });
    published
}

/// Runs a SOCKS5 proxy on its own host `name`, with a route to each provider. A route
/// maps the provider's simulated IP and port, as a client sends them in its CONNECT, to
/// that address: a server in a simulation listens on `0.0.0.0`, so its own address does
/// not name its host.
pub fn proxy(
    sim: &mut turmoil::Sim<'static>,
    name: &'static str,
    providers: &[(&'static str, Published<LoopbackServer>)],
) -> Published<SocksProxy> {
    let published: Published<SocksProxy> = Rc::default();
    let out = Rc::clone(&published);
    let providers: Rc<[_]> = providers.into();
    sim.host(name, move || {
        let (out, providers) = (Rc::clone(&out), Rc::clone(&providers));
        async move {
            let mut routes = HashMap::new();
            for (host, server) in providers.iter() {
                let to = SocketAddr::new(turmoil::lookup(*host), ready(server).await.addr().port());
                routes.insert(to.to_string(), to);
            }
            let proxy = SocksProxy::start(SocksConfig {
                routes,
                ..SocksConfig::default()
            })
            .await?;
            let _ = out.set(Rc::new(proxy));
            std::future::pending::<()>().await;
            Ok(())
        }
    });
    published
}

/// `SplitMix64`: a fault schedule that depends on the seed alone.
pub struct Dice(pub u64);

impl Dice {
    pub const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `[0, n)`.
    ///
    /// # Panics
    ///
    /// If `n` is 0.
    pub fn below(&mut self, n: usize) -> usize {
        assert!(n > 0, "no number below 0");
        let n = u64::try_from(n).unwrap_or(u64::MAX);
        // A remainder below `n` fits the `usize` that `n` came from.
        usize::try_from(self.next() % n).unwrap_or(0)
    }

    /// Whole milliseconds in `[low, high)`.
    ///
    /// # Panics
    ///
    /// If `high` is not at least 1 ms above `low`.
    pub fn between(&mut self, low: Duration, high: Duration) -> Duration {
        let span = high.saturating_sub(low).as_millis();
        let span = u64::try_from(span).unwrap_or(u64::MAX);
        assert!(span > 0, "no whole millisecond in {low:?}..{high:?}");
        low + Duration::from_millis(self.next() % span)
    }
}

/// What goes wrong on the link from host `a` to host `b`.
#[derive(Clone, Copy, Debug)]
pub enum Fault {
    /// Nothing gets through; a connect is refused.
    Partition,
    /// Messages from `a` are lost; a connect from `a` is refused.
    Deaf,
    /// Messages from `b` are lost; a connect from `a` is accepted and never answered.
    Mute,
    /// Everything waits and arrives at the end, a connect included.
    Hold,
}

impl Fault {
    pub const ALL: [Self; 4] = [Self::Partition, Self::Deaf, Self::Mute, Self::Hold];

    pub fn begin(self, a: &str, b: &str) {
        match self {
            Self::Partition => turmoil::partition(a, b),
            Self::Deaf => turmoil::partition_oneway(a, b),
            Self::Mute => turmoil::partition_oneway(b, a),
            Self::Hold => turmoil::hold(a, b),
        }
    }

    /// Each fault ends with its own opposite: turmoil does not combine a hold with a
    /// one-way partition, and a repair does not deliver held messages.
    pub fn end(self, a: &str, b: &str) {
        match self {
            Self::Partition => turmoil::repair(a, b),
            Self::Deaf => turmoil::repair_oneway(a, b),
            Self::Mute => turmoil::repair_oneway(b, a),
            Self::Hold => turmoil::release(a, b),
        }
    }
}

/// One fault window: `(start, length, fault)`.
pub type Window = (Duration, Duration, Fault);

/// Non-overlapping fault windows from 5 s on that all end before `until`.
pub fn schedule(dice: &mut Dice, until: Duration) -> Vec<Window> {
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

/// The seeds of a random run, from the environment: `SIM_SEED` is the first (default 1)
/// and `SIM_RUNS` the count (default 1), so without them a run is deterministic. The
/// seeds after the first count up, wrapping at `u64::MAX`.
///
/// # Panics
///
/// If either variable is set and is not a whole number that fits a `u64`.
pub fn random_seeds() -> impl Iterator<Item = u64> {
    let first = number("SIM_SEED", 1);
    let runs = number("SIM_RUNS", 1);
    (0..runs).map(move |i| first.wrapping_add(i))
}

fn number(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(value) => value
            .parse()
            .unwrap_or_else(|_| panic!("{name} must be a whole number, not {value:?}")),
        Err(_) => default,
    }
}

/// Runs `scenario` once for each of the [`random_seeds`] and prints each seed first. When
/// a run panics, prints one `replay:` line to standard error with the command that runs
/// that seed alone in `package`'s `sim` test, then continues the panic.
pub fn run_random_seeds(package: &str, mut scenario: impl FnMut(u64)) {
    for seed in random_seeds() {
        println!("seed {seed}");
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scenario(seed)));
        if let Err(panic) = run {
            eprintln!("{}", replay(package, seed));
            std::panic::resume_unwind(panic);
        }
    }
}

/// The command that replays `seed` of a random run in `package`'s `sim` test.
#[must_use]
pub fn replay(package: &str, seed: u64) -> String {
    format!(
        "replay: RUSTFLAGS=\"--cfg turmoil --cfg tokio_unstable\" SIM_SEED={seed} SIM_RUNS=1 \
         cargo test -p {package} --test sim --locked --target-dir target/turmoil \
         -- --ignored random_seeds --nocapture"
    )
}
