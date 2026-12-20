//! Disk-cache hits with the memory tier disabled. A paced loopback provider fills
//! the cache. After that, even one BODY command invalidates the entire scenario.
//!
//! `--scenario disk-` runs the suite. Use one scenario per process for memory
//! comparisons. `BENCH_PASSES` defaults to 20, `BENCH_IDLE_SECS` to 0 and
//! `BENCH_DISK_DIR` to the system temp directory. Set `BENCH_LOG` for debug logs.
//!
//! Hot passes follow a priming pass. Aged passes reopen files last used an hour
//! ago. Cold passes additionally ask Linux to discard just those files' pages.
//! The filesystem, device and any host caching underneath it can still be warm.
//! Reads are unpaced bursts. Timings include checking the bytes against the corpus.
//! Latencies measure a full random segment or the first byte of an open-ended seek.
//! CPU covers the whole process. Idle memory is sampled with the cache still open.
//! Thread, anonymous memory and arena samples use Linux procfs and are zero elsewhere.

use std::error::Error;
use std::fs;
use std::io::{self, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

use infinidysk_nntp::{Client, PrimaryHooks};
use infinidysk_stream::{Cache, CacheConfig, DiskConfig, Layout, SegmentReader};
use infinidysk_testkit::LoopbackServer;
use nix::sys::resource::{UsageWho, getrusage};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::runtime::Runtime;
use tokio::task::JoinSet;
use tokio::time;

use super::{
    KIB, READ_SIZE, SEED, SEEK_BYTES, SEEK_POINTS, Scenario, Scratch, client, generate, paced,
    usage, wait_for_idle,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const ARTICLES: usize = 363;
const ARTICLE: usize = 722 * KIB;
const PREFETCH: usize = 40;
/// Segments a probe reads at the head and at the tail.
const PROBE: usize = 2;
const SEEKS: usize = 20;

#[derive(Clone, Copy)]
enum Kind {
    /// Readers, each playing its own slice of the corpus.
    Play(usize),
    /// Concurrent one-segment reads in a shuffled order.
    Latency(usize),
    /// Head and tail probes, one playback, then seeks.
    Mix,
    /// [`SEEKS`] seeks in a shuffled order, each timed to its first byte.
    Seeks,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    Hot,
    Aged,
    Cold,
}

const SCENARIOS: &[(&str, Kind, Start)] = &[
    ("disk-hit-seq-aged", Kind::Play(1), Start::Aged),
    ("disk-hit-seq-hot", Kind::Play(1), Start::Hot),
    ("disk-hit-seq-cold", Kind::Play(1), Start::Cold),
    ("disk-hit-readers8-aged", Kind::Play(8), Start::Aged),
    ("disk-hit-readers8-hot", Kind::Play(8), Start::Hot),
    ("disk-hit-latency-c1-aged", Kind::Latency(1), Start::Aged),
    ("disk-hit-latency-c1-hot", Kind::Latency(1), Start::Hot),
    ("disk-hit-latency-c16-aged", Kind::Latency(16), Start::Aged),
    ("disk-hit-latency-c16-hot", Kind::Latency(16), Start::Hot),
    ("disk-mix", Kind::Mix, Start::Aged),
    ("disk-seek-aged", Kind::Seeks, Start::Aged),
    ("disk-seek-cold", Kind::Seeks, Start::Cold),
];

fn scenarios(filter: &str) -> impl Iterator<Item = (&'static str, Kind, Start)> + '_ {
    SCENARIOS
        .iter()
        .copied()
        .filter(move |s| s.0.contains(filter))
}

pub(super) fn matches(filter: &str) -> bool {
    scenarios(filter).next().is_some()
}

struct Fixture {
    data: Vec<u8>,
    article_size: usize,
    layout: Arc<Layout>,
    client: Arc<Client>,
    permits: usize,
    server: LoopbackServer,
}

impl Fixture {
    fn new(
        scenario: &Scenario,
        server_rt: &Runtime,
        client_rt: &Runtime,
        primary: &PrimaryHooks,
    ) -> Result<Arc<Self>> {
        let (corpus, layout) = generate(scenario);
        let server = server_rt.block_on(LoopbackServer::start_impaired(
            corpus.articles,
            scenario.impairment,
        ))?;
        let client = client(scenario, server.addr().port(), primary, client_rt)?;
        let permits = client.free_permits().ok_or("no provider for disk warmup")?;
        Ok(Arc::new(Self {
            data: corpus.data,
            article_size: scenario.article_size,
            layout,
            client,
            permits,
            server,
        }))
    }

    fn articles(&self) -> usize {
        self.data.len() / self.article_size
    }

    /// An open-ended seek abandons the rest of its read-ahead window after the sample.
    async fn read(
        &self,
        cache: &Arc<Cache>,
        range: Range<usize>,
        prefetch: usize,
        open_ended: bool,
    ) -> io::Result<Duration> {
        let start = Instant::now();
        let mut reader =
            SegmentReader::new(Arc::clone(&self.client), Arc::clone(&self.layout), prefetch)
                .with_prewarm(false)
                .with_cache(Arc::clone(cache));
        if !open_ended {
            reader.set_end(range.end as u64);
        }
        reader.seek(SeekFrom::Start(range.start as u64)).await?;
        let mut buf = vec![0; READ_SIZE];
        let mut first = None;
        let mut offset = range.start;
        while offset < range.end {
            let want = buf.len().min(range.end - offset);
            let n = reader.read(&mut buf[..want]).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("disk read ended at {offset} of {}", range.end),
                ));
            }
            first.get_or_insert_with(|| start.elapsed());
            if self.data.get(offset..offset + n) != Some(&buf[..n]) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("disk bytes differ from corpus in chunk at {offset}"),
                ));
            }
            offset += n;
        }
        first.ok_or_else(|| io::Error::other("empty disk read"))
    }

    /// Reader tasks hold a cache reference. The timestamp updates they queue
    /// can outlive even that reference and must finish before aging the files.
    async fn settle(&self, cache: &Arc<Cache>) -> Result<()> {
        time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(cache) > 1 || cache.disk_touches_pending() {
                time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .map_err(|_| "disk readers or timestamp updates did not finish within 5s")?;
        wait_for_idle(&self.client, self.permits, "disk cache").await
    }

    async fn fill(&self, dir: &Path) -> Result<Arc<Cache>> {
        let cache = open(dir).await?;
        // The disk writer can skip offers when its queue fills. Retry just the misses
        // through a fresh reader until an entire file is present.
        for _ in 0..8 {
            self.read(&cache, 0..self.data.len(), PREFETCH, false)
                .await?;
            self.settle(&cache).await?;
            let full = || {
                cache
                    .stats()
                    .disk
                    .is_some_and(|d| d.items == self.articles() as u64)
            };
            if time::timeout(Duration::from_secs(2), async {
                while !full() {
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok()
            {
                return Ok(cache);
            }
        }
        Err("the disk cache did not fill during warmup".into())
    }
}

async fn open(dir: &Path) -> Result<Arc<Cache>> {
    let cache = Arc::new(Cache::new(false, 0));
    cache
        .configure(&CacheConfig {
            memory_enabled: false,
            memory_bytes: 0,
            disk: Some(DiskConfig {
                dir: dir.to_owned(),
                max_bytes: 4_000_000_000,
                max_age: Duration::from_hours(30 * 24),
            }),
        })
        .await;
    if let Some((path, reason)) = cache.stats().disk_failure {
        return Err(format!("could not open disk cache {}: {reason}", path.display()).into());
    }
    time::timeout(Duration::from_secs(60), async {
        while cache.stats().disk.is_none_or(|d| d.indexing) {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| "cache indexing timed out")?;
    Ok(cache)
}

/// A new path forces a fresh index. Flush only the benchmark's own files.
fn age(previous: &Path, next: &Path, cold: bool) -> io::Result<()> {
    fs::rename(previous, next)?;
    let old = SystemTime::now() - Duration::from_secs(3600);
    for shard in fs::read_dir(next)? {
        for entry in fs::read_dir(shard?.path())? {
            let file = fs::File::options()
                .read(true)
                .write(true)
                .open(entry?.path())?;
            file.set_modified(old)?;
            file.sync_all()?;
            if cold {
                #[cfg(target_os = "linux")]
                {
                    use nix::fcntl::{PosixFadviseAdvice, posix_fadvise};
                    posix_fadvise(&file, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED)?;
                }
                #[cfg(not(target_os = "linux"))]
                return Err(io::Error::other("cold disk scenarios require Linux"));
            }
        }
    }
    Ok(())
}

/// Segment indices in an order fixed by the corpus seed.
fn shuffled(articles: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..articles).collect();
    let mut state = SEED;
    for i in (1..order.len()).rev() {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        order.swap(i, usize::try_from(state >> 33).unwrap_or(0) % (i + 1));
    }
    order
}

#[derive(Default)]
struct Sample {
    bytes: usize,
    latency_us: Vec<f64>,
}

async fn pass(fixture: &Arc<Fixture>, cache: &Arc<Cache>, kind: Kind) -> io::Result<Sample> {
    let size = fixture.article_size;
    let end = fixture.data.len();
    let window = usize::try_from(SEEK_BYTES).expect("8 MB fits usize");
    let mut tasks = JoinSet::new();
    let mut sample = Sample::default();
    match kind {
        Kind::Play(readers) => {
            let width = fixture.articles().div_ceil(readers) * size;
            for offset in (0..end).step_by(width) {
                let (fixture, cache) = (Arc::clone(fixture), Arc::clone(cache));
                tasks.spawn(async move {
                    let range = offset..(offset + width).min(end);
                    let bytes = range.len();
                    fixture.read(&cache, range, PREFETCH, false).await?;
                    Ok::<_, io::Error>(Sample {
                        bytes,
                        latency_us: Vec::new(),
                    })
                });
            }
        }
        Kind::Latency(workers) => {
            let order = Arc::new(shuffled(fixture.articles()));
            let next = Arc::new(AtomicUsize::new(0));
            for _ in 0..workers {
                let (fixture, cache) = (Arc::clone(fixture), Arc::clone(cache));
                let (order, next) = (Arc::clone(&order), Arc::clone(&next));
                tasks.spawn(async move {
                    let mut sample = Sample::default();
                    while let Some(&index) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let offset = index * size;
                        let start = Instant::now();
                        fixture
                            .read(&cache, offset..offset + size, 1, false)
                            .await?;
                        sample.latency_us.push(start.elapsed().as_secs_f64() * 1e6);
                        sample.bytes += size;
                    }
                    Ok(sample)
                });
            }
        }
        Kind::Mix => {
            let probe = PROBE * size;
            for _ in 0..3 {
                for offset in [0, end - probe] {
                    fixture
                        .read(cache, offset..offset + probe, PROBE, false)
                        .await?;
                    sample.bytes += probe;
                }
            }
            fixture.read(cache, 0..end, PREFETCH, false).await?;
            sample.bytes += end;
            for point in SEEK_POINTS {
                let offset = usize::try_from(end as u64 * point / 1000)
                    .expect("seek stays within the corpus");
                let len = window.min(end - offset);
                fixture
                    .read(cache, offset..offset + len, PREFETCH, false)
                    .await?;
                sample.bytes += len;
            }
        }
        Kind::Seeks => {
            for index in shuffled(fixture.articles()).into_iter().take(SEEKS) {
                let offset = index * size + size / 3;
                let len = window.min(end - offset);
                let first = fixture
                    .read(cache, offset..offset + len, PREFETCH, true)
                    .await?;
                sample.latency_us.push(first.as_secs_f64() * 1e6);
                sample.bytes += len;
            }
        }
    }
    while let Some(task) = tasks.join_next().await {
        let part = task??;
        sample.bytes += part.bytes;
        sample.latency_us.extend(part.latency_us);
    }
    Ok(sample)
}

fn context_switches() -> u64 {
    getrusage(UsageWho::RUSAGE_SELF).map_or(0, |u| {
        (u.voluntary_context_switches() + u.involuntary_context_switches()).unsigned_abs()
    })
}

/// `(threads, anonymous resident bytes)` now; zeros off Linux.
fn status() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (field("Threads:"), field("RssAnon:") * 1024)
}

/// Estimated glibc arena heaps now, as `(count, resident bytes)`: writable anonymous mappings that
/// start on glibc's usual 64 × 1024² byte alignment for secondary heaps.
/// Zeros off Linux.
fn arena_heaps() -> (u64, u64) {
    let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap_or_default();
    let (mut heaps, mut resident, mut inside) = (0, 0, false);
    for line in smaps.lines() {
        let mut fields = line.split_whitespace();
        match (fields.next(), fields.next()) {
            (Some("Rss:"), Some(kb)) if inside => {
                resident += kb.parse::<u64>().unwrap_or(0) * 1024;
            }
            // A mapping's first line: `start-end perms offset device inode [path]`.
            (Some(range), Some(perms)) if range.contains('-') && perms.len() == 4 => {
                let start = range
                    .split('-')
                    .next()
                    .and_then(|start| u64::from_str_radix(start, 16).ok());
                inside = perms.starts_with("rw")
                    && fields.nth(3).is_none()
                    && start.is_some_and(|start| start % (64 << 20) == 0);
                heaps += u64::from(inside);
            }
            _ => {}
        }
    }
    (heaps, resident)
}

fn quantile(sorted: &[f64], q: usize) -> f64 {
    sorted
        .get(sorted.len().saturating_sub(1) * q / 100)
        .copied()
        .unwrap_or_default()
}

/// Keep the same BODY baseline from the end of warmup through the last pass.
/// A late request between passes must invalidate the measurement too.
struct Trial<'a> {
    fixture: &'a Arc<Fixture>,
    base: &'a Path,
    bodies_before: usize,
}

impl Trial<'_> {
    fn bodies(&self) -> usize {
        self.fixture.server.body_commands() - self.bodies_before
    }

    async fn verify(&self, cache: &Arc<Cache>) -> Result<()> {
        let fixture = self.fixture;
        let before = cache.stats();
        fixture
            .read(cache, 0..fixture.data.len(), PREFETCH, false)
            .await?;
        fixture.settle(cache).await?;
        let after = cache.stats();
        if self.bodies() != 0
            || after.misses != before.misses
            || after.disk_hits - before.disk_hits != fixture.articles() as u64
        {
            return Err("disk verification did not hit every article".into());
        }
        Ok(())
    }

    async fn measure(
        &self,
        mut cache: Arc<Cache>,
        kind: Kind,
        start: Start,
        passes: u32,
        idle: u32,
    ) -> Result<Value> {
        let fixture = self.fixture;
        let articles = fixture.articles() as u64;
        if start == Start::Hot {
            let before = cache.stats();
            pass(fixture, &cache, kind).await?;
            fixture.settle(&cache).await?;
            if self.bodies() != 0 || cache.stats().misses != before.misses {
                return Err("disk miss in hot priming pass".into());
            }
        }

        let (mut wall, mut cpu, mut switches) = (Duration::ZERO, Duration::ZERO, 0);
        let (mut bytes, mut hits, mut latencies, mut pass_ms) =
            (0_u64, 0_u64, Vec::new(), Vec::new());
        let (_, anon_before) = status();
        let (heaps_before, arena_before) = arena_heaps();
        let (stop, receiver) = mpsc::channel::<()>();
        let sampler = std::thread::spawn(move || {
            let mut peak = status();
            while receiver.recv_timeout(Duration::from_millis(20))
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                let current = status();
                peak = (peak.0.max(current.0), peak.1.max(current.1));
            }
            peak
        });
        let result = async {
            for index in 1..=passes {
                if start != Start::Hot {
                    drop(cache);
                    let previous = self.base.join((index - 1).to_string());
                    let next = self.base.join(index.to_string());
                    let dir = tokio::task::spawn_blocking(move || {
                        age(&previous, &next, start == Start::Cold)?;
                        io::Result::Ok(next)
                    }).await??;
                    cache = open(&dir).await?;
                }
                let before = cache.stats();
                let switches_before = context_switches();
                let cpu_before = usage::cpu();
                let began = Instant::now();
                let sample = pass(fixture, &cache, kind).await?;
                let elapsed = began.elapsed();
                fixture.settle(&cache).await?;
                cpu += usage::cpu().saturating_sub(cpu_before);
                switches += context_switches().saturating_sub(switches_before);
                let after = cache.stats();
                let count = after.disk_hits - before.disk_hits;
                let misses = after.misses - before.misses;
                let hits_valid = match kind {
                    Kind::Play(_) | Kind::Latency(_) => count == articles,
                    Kind::Mix => count >= articles,
                    Kind::Seeks => count >= SEEKS as u64,
                };
                if self.bodies() != 0 || misses != 0 || !hits_valid {
                    return Err(format!(
                        "pass {index} of {passes}: disk hits={count}, misses={misses}, BODY commands since warmup={}",
                        self.bodies()
                    ).into());
                }
                wall += elapsed;
                pass_ms.push(elapsed.as_secs_f64() * 1000.0);
                bytes += sample.bytes as u64;
                hits += count;
                latencies.extend(sample.latency_us);
            }
            Ok::<_, Box<dyn Error>>(cache)
        }.await;
        drop(stop);
        let (peak_threads, peak_anon) = sampler.join().map_err(|_| "disk sampler panicked")?;
        // Keep the final cache alive while sampling retained memory.
        let cache = result?;
        let (_, anon_after) = status();
        let (heaps_after, arena_after) = arena_heaps();
        time::sleep(Duration::from_secs(u64::from(idle))).await;
        let (idle_threads, idle_anon) = status();
        let (idle_heaps, idle_arena) = arena_heaps();
        drop(cache);
        let growth = |anon: u64| i128::from(anon) - i128::from(anon_before);
        latencies.sort_by(f64::total_cmp);
        pass_ms.sort_by(f64::total_cmp);
        Ok(json!({
            "passes": passes, "hits": hits, "bytesRead": bytes,
            "throughputMbps": bytes as f64 / wall.as_secs_f64() / 1e6,
            "passP50Ms": quantile(&pass_ms, 50),
            "passMaxMs": pass_ms.last(),
            "cpuUsPerHit": cpu.as_secs_f64() * 1e6 / hits as f64,
            "ctxSwitchesPerHit": switches as f64 / hits as f64,
            "latencyP50Us": quantile(&latencies, 50),
            "latencyP90Us": quantile(&latencies, 90),
            "latencyP99Us": quantile(&latencies, 99),
            "peakThreads": peak_threads,
            "peakAnonBytes": peak_anon,
            "anonGrowthBytes": growth(anon_after),
            "idleSecs": idle,
            "idleThreads": idle_threads,
            "idleAnonGrowthBytes": growth(idle_anon),
            "arenaHeapsBefore": heaps_before,
            "arenaRssBeforeBytes": arena_before,
            "arenaHeaps": heaps_after,
            "arenaRssBytes": arena_after,
            "idleArenaHeaps": idle_heaps,
            "idleArenaRssBytes": idle_arena,
            "maxRssBytes": usage::max_rss_bytes(),
        }))
    }
}

fn setting(name: &str, default: u32) -> Result<u32> {
    match std::env::var(name) {
        Ok(value) => value
            .parse()
            .map_err(|_| format!("invalid {name}: {value:?}").into()),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn run(
    filter: &str,
    json_path: Option<&str>,
    server_rt: &Runtime,
    client_rt: &Runtime,
    primary: &PrimaryHooks,
) -> Result<()> {
    let passes = setting("BENCH_PASSES", 20)?;
    if passes == 0 {
        return Err("BENCH_PASSES must be positive".into());
    }
    let idle = setting("BENCH_IDLE_SECS", 0)?;
    if std::env::var_os("BENCH_LOG").is_some() {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(std::io::stderr)
            .try_init()
            .map_err(|error| error.to_string())?;
    }
    let mut selected = scenarios(filter)
        .filter(|(name, _, start)| {
            if *start == Start::Cold && !cfg!(target_os = "linux") {
                eprintln!("skipping {name} because cold disk reads require Linux");
                return false;
            }
            true
        })
        .peekable();
    if selected.peek().is_none() {
        return Err("cold disk scenarios require Linux".into());
    }
    let root = std::env::var_os("BENCH_DISK_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    fs::create_dir_all(&root)?;
    let scenario = Scenario {
        articles: ARTICLES,
        article_size: ARTICLE,
        ..paced("disk", 4, 20)
    };
    let fixture = Fixture::new(&scenario, server_rt, client_rt, primary)?;
    let mut results = Vec::new();
    let mut validation = Ok(());
    for (name, kind, start) in selected {
        let dir = Scratch::create(&root, "disk")?;
        let cache = client_rt.block_on(fixture.fill(&dir.0.join("0")))?;
        let trial = Trial {
            fixture: &fixture,
            base: &dir.0,
            bodies_before: fixture.server.body_commands(),
        };
        let result = client_rt.block_on(async {
            trial.verify(&cache).await?;
            trial.measure(cache, kind, start, passes, idle).await
        });
        let bodies = trial.bodies();
        let mut sample = match result {
            Ok(metrics) if bodies == 0 => metrics,
            other => {
                let reason = other
                    .err()
                    .map_or_else(|| format!("{bodies} late BODY commands"), |e| e.to_string());
                validation = Err(format!("{name}: {reason}"));
                json!({"validationError": reason})
            }
        };
        sample["scenario"] = json!(name);
        sample["bodyCommands"] = json!(bodies);
        sample["valid"] = json!(validation.is_ok());
        println!("{sample}");
        results.push(sample);
        if validation.is_err() {
            break;
        }
    }
    if let Some(path) = json_path {
        fs::write(path, serde_json::to_string_pretty(&results)? + "\n")?;
    }
    validation?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IoRuntimeConfig, plain};
    use tokio::runtime::Builder;

    #[test]
    fn disk_workloads_require_a_complete_cache() -> Result<()> {
        let server_rt = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let rt = Builder::new_current_thread().enable_all().build()?;
        let hooks = PrimaryHooks::new(IoRuntimeConfig::default());
        let fixture = Fixture::new(
            &plain("disk", 24, 4096, 4, 4, 8, None),
            &server_rt,
            &rt,
            &hooks,
        )?;
        let dir = Scratch::create(&std::env::temp_dir(), "disk-test")?;
        rt.block_on(async {
            let initial = dir.0.join("0");
            let cache = fixture.fill(&initial).await?;
            let trial = Trial {
                fixture: &fixture,
                base: &dir.0,
                bodies_before: fixture.server.body_commands(),
            };
            trial.verify(&cache).await?;
            for kind in [
                Kind::Play(1),
                Kind::Latency(1),
                Kind::Latency(16),
                Kind::Mix,
                Kind::Seeks,
            ] {
                let sample = pass(&fixture, &cache, kind).await?;
                fixture.settle(&cache).await?;
                assert_eq!(trial.bodies(), 0);
                match kind {
                    Kind::Play(_) => assert_eq!(sample.bytes, fixture.data.len()),
                    Kind::Latency(_) => assert_eq!(sample.latency_us.len(), fixture.articles()),
                    Kind::Mix => assert!(sample.bytes > fixture.data.len()),
                    Kind::Seeks => assert_eq!(sample.latency_us.len(), SEEKS),
                }
            }
            let measured = trial
                .measure(cache, Kind::Play(8), Start::Hot, 2, 0)
                .await?;
            assert_eq!(measured["hits"], fixture.articles() * 2);
            assert_eq!(measured["bytesRead"], fixture.data.len() * 2);

            // Remove a file after verification. The provider can still return
            // correct bytes, but that pass must not produce any timing results.
            let cache = open(&initial).await?;
            trial.verify(&cache).await?;
            let shard = fs::read_dir(&initial)?.next().unwrap()?.path();
            let file = fs::read_dir(shard)?.next().unwrap()?.path();
            fs::remove_file(file)?;
            let start = if cfg!(target_os = "linux") {
                Start::Cold
            } else {
                Start::Aged
            };
            let error = trial
                .measure(cache, Kind::Play(1), start, 1, 0)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("pass 1 of 1"), "{error}");
            assert_eq!(trial.bodies(), 1);
            Ok(())
        })
    }
}
