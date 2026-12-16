//! Deterministic loopback impairment and stall benchmark.
//!
//! Scenarios:
//! - `blackhole-body`: primary accepts auth but blackholes BODY; priority-1 backup is healthy.
//! - `stalled-socket-2stream`: 1-of-4 sockets stalls for 8 s under 2-stream load.
//! - `hanging-connect`: 1 hanging reconnect (`state.connecting == 1`) with 3 live sockets.
//! - `healthy-5mbps-guardrail`: healthy 5 MB/s 3.84 MB transfers after warm cache hits.
//! - `paced-{mid,reply,short,healthy}`: paced sequential demand with a known target.
//!   Compare `--rescue off`, `observe` and `on`. Optional `--connections`, `--depth`,
//!   `--article-bytes` and `--peer` (another reader seeking during playback).

#![allow(
    clippy::cast_precision_loss, // Throughput and percentile math uses f64 on bounded counts.
    clippy::too_many_lines // Self-contained benchmark scenarios read clearest inline.
)]

#[path = "stall-bench/paced.rs"]
mod paced;

use std::collections::HashMap;
use std::error::Error as StdError;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use infinidysk_core::trace::{Event, Step, Trace};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_stream::{Cache, Layout, Segment, SegmentReader};
use infinidysk_testkit::{Article, Corpus, Impairment, LoopbackServer};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

const SEED: u64 = 1025;
const CHUNK_SIZE: usize = 128 * 1024;
const MB: f64 = 1_000_000.0;

type BenchResult<T> = Result<T, Box<dyn StdError + Send + Sync>>;

#[derive(Default)]
struct ReadMetrics {
    elapsed_ms: f64,
    longest_stall_ms: f64,
    mean_mbps: f64,
    p05_mbps: f64,
    rebuffer_count: u64,
    rebuffer_ms: f64,
    matched: bool,
}

async fn read_and_measure(
    reader: &mut SegmentReader,
    expected: &[u8],
    target_bps: f64,
    max_buffer_s: f64,
) -> io::Result<ReadMetrics> {
    let mut out = Vec::with_capacity(expected.len());
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut samples: Vec<(Duration, usize)> = Vec::new();
    let started = Instant::now();
    let mut longest_stall = Duration::ZERO;

    // Leaky-bucket player buffer model starting empty so initial stalls are measured
    // honestly rather than masked by undownloaded startup buffer.
    let mut buffer_bytes = 0.0_f64;
    let max_buffer_bytes = target_bps * max_buffer_s;
    let mut last_tick = started;
    let mut rebuffer_count: u64 = 0;
    let mut rebuffer_ms = 0.0_f64;

    loop {
        let before = Instant::now();
        let n = reader.read(&mut buf).await?;
        let now = Instant::now();
        let wait = now.duration_since(before);
        if wait > longest_stall {
            longest_stall = wait;
        }
        let dt = now.duration_since(last_tick).as_secs_f64();
        last_tick = now;
        let consumed = target_bps * dt;
        if buffer_bytes >= consumed {
            buffer_bytes -= consumed;
        } else {
            // Every read before this one added bytes, so playback ran and then stopped:
            // each deficit is its own interruption.
            let deficit_s = (consumed - buffer_bytes) / target_bps;
            buffer_bytes = 0.0;
            rebuffer_count += 1;
            rebuffer_ms += deficit_s * 1000.0;
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        buffer_bytes = (buffer_bytes + n as f64).min(max_buffer_bytes);
        samples.push((now.duration_since(started), n));
    }

    let elapsed = started.elapsed();
    let elapsed_s = elapsed.as_secs_f64().max(1e-6);
    let mean_mbps = (out.len() as f64 / MB) / elapsed_s;
    let p05_mbps = compute_p05_mbps(&samples, elapsed, Duration::from_millis(250));

    Ok(ReadMetrics {
        elapsed_ms: elapsed.as_secs_f64() * 1000.0,
        longest_stall_ms: longest_stall.as_secs_f64() * 1000.0,
        mean_mbps,
        p05_mbps,
        rebuffer_count,
        rebuffer_ms,
        matched: out == expected,
    })
}

fn compute_p05_mbps(samples: &[(Duration, usize)], total: Duration, window: Duration) -> f64 {
    let win_ns = window.as_nanos().max(1);
    let full_windows = usize::try_from(total.as_nanos() / win_ns).unwrap_or(usize::MAX);
    if full_windows == 0 {
        let total_bytes: usize = samples.iter().map(|&(_, bytes)| bytes).sum();
        let secs = total.as_secs_f64().max(1e-6);
        return (total_bytes as f64 / MB) / secs;
    }
    let mut buckets = vec![0usize; full_windows];
    for &(at, bytes) in samples {
        let idx = usize::try_from(at.as_nanos() / win_ns).unwrap_or(usize::MAX);
        // Drop the incomplete trailing window so partial-tail samples neither inflate
        // the last full bucket nor create an artificially low partial bucket.
        if let Some(bucket) = buckets.get_mut(idx) {
            *bucket += bytes;
        }
    }
    let win_s = window.as_secs_f64();
    let mut speeds: Vec<f64> = buckets
        .into_iter()
        .map(|b| (b as f64 / MB) / win_s)
        .collect();
    speeds.sort_by(f64::total_cmp);
    let idx = speeds.len() / 20;
    speeds[idx.min(speeds.len() - 1)]
}

fn trace_counts(trace: &Trace) -> (u64, u64, u64, HashMap<u32, u64>) {
    let (records, _) = trace.records();
    let mut hedges = 0u64;
    let mut hedge_wins = 0u64;
    let mut pipelined = 0u64;
    let mut by_conn: HashMap<u32, u64> = HashMap::new();
    for rec in records {
        match rec.event {
            Event::Hedge { .. } => hedges += 1,
            Event::HedgeWon { .. } => hedge_wins += 1,
            Event::Segment {
                step: Step::Connected {
                    ahead, connection, ..
                },
                ..
            } => {
                if ahead > 0 {
                    pipelined += 1;
                }
                *by_conn.entry(connection).or_default() += 1;
            }
            _ => {}
        }
    }
    (hedges, hedge_wins, pipelined, by_conn)
}

fn layout_for(corpus: &Corpus, article_size: usize) -> Arc<Layout> {
    Arc::new(Layout::new(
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
    ))
}

fn make_provider(
    key: &str,
    port: u16,
    priority: u32,
    max_connections: usize,
    pipeline_depth: usize,
    timeout: Duration,
    downloads: &Arc<Downloads>,
) -> BenchResult<Provider> {
    let endpoint = Endpoint::new("127.0.0.1", port, TlsMode::Plain, None, timeout)?;
    let config = PoolConfig {
        max_connections,
        pipeline_depth,
        idle_timeout: Duration::from_secs(30),
        min_connections: 0,
    };
    Ok(Provider {
        pool: Pool::new(endpoint, config, Arc::clone(downloads))?,
        key: key.to_owned(),
        name: key.to_owned(),
        priority,
        backbone: None,
    })
}

/// Custom deterministic NNTP server for scenarios that need per-connection stalls,
/// blackholed BODY, or hanging greetings beyond `live_conns`.
struct CustomServer {
    addr: SocketAddr,
    bodies: Arc<AtomicUsize>,
    stalls_injected: Arc<AtomicUsize>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl Drop for CustomServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

#[derive(Clone)]
struct ServerMode {
    blackhole_body: bool,
    /// Connections with 0-based index >= `hang_connect_from` sleep `hang_connect_delay`
    /// before sending the 200 greeting.
    hang_connect_from: Option<(usize, Duration)>,
    /// On connection `conn_idx`, the `body_idx`-th (0-based) BODY stalls for `delay`.
    stall_conn_body: Option<(usize, usize, Duration)>,
    response_delay: Duration,
    bandwidth: Option<u64>,
}

impl CustomServer {
    async fn start(articles: Vec<Article>, mode: ServerMode) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let map: Arc<HashMap<String, Vec<u8>>> = Arc::new(
            articles
                .into_iter()
                .map(|a| (a.message_id, a.wire))
                .collect(),
        );
        let bodies = Arc::new(AtomicUsize::new(0));
        let bodies_clone = Arc::clone(&bodies);
        let stalls_injected = Arc::new(AtomicUsize::new(0));
        let stalls_clone = Arc::clone(&stalls_injected);
        let conn_seq = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let accept_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = accept_cancel.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else {
                    break;
                };
                let _ = stream.set_nodelay(true);
                let conn_idx = conn_seq.fetch_add(1, Ordering::SeqCst);
                let map = Arc::clone(&map);
                let bodies = Arc::clone(&bodies_clone);
                let stalls_injected = Arc::clone(&stalls_clone);
                let mode = mode.clone();
                let conn_cancel = accept_cancel.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        () = conn_cancel.cancelled() => {},
                        _ = serve_conn(stream, conn_idx, map, bodies, stalls_injected, mode) => {},
                    }
                });
            }
        });
        Ok(Self {
            addr,
            bodies,
            stalls_injected,
            cancel,
            task,
        })
    }
}

async fn serve_conn(
    stream: tokio::net::TcpStream,
    conn_idx: usize,
    articles: Arc<HashMap<String, Vec<u8>>>,
    bodies: Arc<AtomicUsize>,
    stalls_injected: Arc<AtomicUsize>,
    mode: ServerMode,
) -> io::Result<()> {
    if let Some((from, delay)) = mode.hang_connect_from
        && conn_idx >= from
    {
        sleep(delay).await;
    }
    let (read, mut write) = stream.into_split();
    write.write_all(b"200 ready\r\n").await?;
    write.flush().await?;

    let mut reader = BufReader::new(read);
    let mut line = String::new();
    let mut local_bodies = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("QUIT") {
            let _ = write.write_all(b"205 bye\r\n").await;
            let _ = write.flush().await;
            return Ok(());
        }
        if trimmed.starts_with("AUTHINFO USER ") {
            write.write_all(b"381 pass\r\n").await?;
            write.flush().await?;
            continue;
        }
        if trimmed.starts_with("AUTHINFO PASS ") {
            write.write_all(b"281 ok\r\n").await?;
            write.flush().await?;
            continue;
        }
        if let Some(id) = trimmed
            .strip_prefix("BODY <")
            .and_then(|s| s.strip_suffix('>'))
        {
            bodies.fetch_add(1, Ordering::SeqCst);
            let idx = local_bodies;
            local_bodies += 1;
            if mode.blackhole_body {
                // Accept TCP/auth cleanly, then never answer BODY.
                sleep(Duration::from_secs(3600)).await;
                return Ok(());
            }
            if let Some((target_conn, target_body, delay)) = mode.stall_conn_body
                && conn_idx == target_conn
                && idx == target_body
            {
                stalls_injected.fetch_add(1, Ordering::SeqCst);
                sleep(delay).await;
            }
            if !mode.response_delay.is_zero() {
                sleep(mode.response_delay).await;
            }
            if let Some(wire) = articles.get(id) {
                let status = format!("222 0 <{id}>\r\n");
                write.write_all(status.as_bytes()).await?;
                if let Some(bps) = mode.bandwidth {
                    let chunk = 64 * 1024;
                    let start = Instant::now();
                    let mut sent = 0usize;
                    for piece in wire.chunks(chunk) {
                        write.write_all(piece).await?;
                        write.flush().await?;
                        sent += piece.len();
                        let expected = Duration::from_secs_f64(sent as f64 / bps as f64);
                        if let Some(rem) = expected.checked_sub(start.elapsed()) {
                            sleep(rem).await;
                        }
                    }
                } else {
                    write.write_all(wire).await?;
                    write.flush().await?;
                }
            } else {
                write.write_all(b"430 no such article\r\n").await?;
                write.flush().await?;
            }
            continue;
        }
        write.write_all(b"500 unknown\r\n").await?;
        write.flush().await?;
    }
}

/// Scenario 1: Blackholed BODY primary + healthy priority-1 backup.
async fn run_blackhole_body(timeout_ms: u64) -> BenchResult<serde_json::Value> {
    const SEGMENTS: usize = 5;
    const ARTICLE_SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(SEED, SEGMENTS, ARTICLE_SIZE);
    let primary = CustomServer::start(
        corpus.articles.clone(),
        ServerMode {
            blackhole_body: true,
            hang_connect_from: None,
            stall_conn_body: None,
            response_delay: Duration::ZERO,
            bandwidth: None,
        },
    )
    .await?;
    let backup = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            response_delay: Duration::from_millis(10),
            bandwidth: Some(40_000_000),
            ..Impairment::default()
        },
    )
    .await?;

    let timeout = Duration::from_millis(timeout_ms);
    let downloads = Downloads::new(4);
    let client = Arc::new(Client::new([
        make_provider("primary", primary.addr.port(), 0, 1, 1, timeout, &downloads)?,
        make_provider("backup", backup.addr().port(), 1, 2, 2, timeout, &downloads)?,
    ]));
    let trace = Arc::new(Trace::new(16_384));
    let mut reader = SegmentReader::new(Arc::clone(&client), layout_for(&corpus, ARTICLE_SIZE), 1)
        .with_prewarm(false)
        .with_trace(Arc::clone(&trace));
    let metrics = read_and_measure(&mut reader, &corpus.data, 2_000_000.0, 8.0).await?;
    let (hedges, hedge_wins, _, _) = trace_counts(&trace);
    let stats = client.stats();
    let primary_trips = stats.first().map_or(0, |s| s.trips);
    let primary_open = stats.first().is_some_and(|s| s.open_for.is_some());

    Ok(json!({
        "scenario": "blackhole-body",
        "timeoutMs": timeout_ms,
        "elapsedMs": metrics.elapsed_ms,
        "longestStallMs": metrics.longest_stall_ms,
        "meanMBps": metrics.mean_mbps,
        "p05MBps": metrics.p05_mbps,
        "rebufferCount": metrics.rebuffer_count,
        "rebufferMs": metrics.rebuffer_ms,
        "hedges": hedges,
        "hedgeWins": hedge_wins,
        "primaryTrips": primary_trips,
        "primaryOpen": primary_open,
        "primaryBodies": primary.bodies.load(Ordering::SeqCst),
        "backupBodies": backup.body_commands(),
        "match": metrics.matched,
    }))
}

/// Scenario 2: 1-of-4 stalled socket (8 s, cleanly below 10 s reply timeout) under 2-stream load.
async fn run_stalled_socket_2stream() -> BenchResult<serde_json::Value> {
    const SEGMENTS: usize = 40;
    const ARTICLE_SIZE: usize = 768 * 1024;
    const CONNECTIONS: usize = 4;
    let corpus_a = Corpus::generate(SEED, SEGMENTS, ARTICLE_SIZE);
    let mut corpus_b = Corpus::generate(SEED + 1, SEGMENTS, ARTICLE_SIZE);
    for a in &mut corpus_b.articles {
        a.message_id = format!("b-{}", a.message_id);
    }
    let mut all_articles = corpus_a.articles.clone();
    all_articles.extend(corpus_b.articles.clone());

    let server = CustomServer::start(
        all_articles,
        ServerMode {
            blackhole_body: false,
            hang_connect_from: None,
            stall_conn_body: Some((0, 4, Duration::from_secs(8))),
            response_delay: Duration::from_millis(15),
            bandwidth: Some(15_000_000),
        },
    )
    .await?;

    let downloads = Downloads::new(16);
    let client = Arc::new(Client::new([make_provider(
        "p0",
        server.addr.port(),
        0,
        CONNECTIONS,
        4,
        Duration::from_secs(30),
        &downloads,
    )?]));
    client.prewarm(CONNECTIONS).await;

    let trace_a = Arc::new(Trace::new(16_384));
    let trace_b = Arc::new(Trace::new(16_384));
    let mut reader_a =
        SegmentReader::new(Arc::clone(&client), layout_for(&corpus_a, ARTICLE_SIZE), 16)
            .with_prewarm(false)
            .with_trace(Arc::clone(&trace_a));
    let mut reader_b =
        SegmentReader::new(Arc::clone(&client), layout_for(&corpus_b, ARTICLE_SIZE), 16)
            .with_prewarm(false)
            .with_trace(Arc::clone(&trace_b));

    let (res_a, res_b) = tokio::join!(
        read_and_measure(&mut reader_a, &corpus_a.data, 12_000_000.0, 6.0),
        read_and_measure(&mut reader_b, &corpus_b.data, 12_000_000.0, 6.0),
    );
    let m_a = res_a?;
    let m_b = res_b?;
    let stalls_injected = server.stalls_injected.load(Ordering::SeqCst);
    if stalls_injected != 1 {
        return Err(format!(
            "expected exactly 1 injected socket stall, observed {stalls_injected}"
        )
        .into());
    }
    let (h_a, hw_a, _, conns_a) = trace_counts(&trace_a);
    let (h_b, hw_b, _, conns_b) = trace_counts(&trace_b);
    let mut conn_totals: HashMap<u32, u64> = conns_a;
    for (k, v) in conns_b {
        *conn_totals.entry(k).or_default() += v;
    }
    let min_conn_dispatches = if conn_totals.len() < CONNECTIONS {
        0
    } else {
        conn_totals.values().copied().min().unwrap_or(0)
    };

    Ok(json!({
        "scenario": "stalled-socket-2stream",
        "elapsedMs": m_a.elapsed_ms.max(m_b.elapsed_ms),
        "longestStallMs": m_a.longest_stall_ms.max(m_b.longest_stall_ms),
        "meanMBps": m_a.mean_mbps.midpoint(m_b.mean_mbps),
        "p05MBps": m_a.p05_mbps.min(m_b.p05_mbps),
        "rebufferCount": m_a.rebuffer_count + m_b.rebuffer_count,
        "rebufferMs": m_a.rebuffer_ms + m_b.rebuffer_ms,
        "hedges": h_a + h_b,
        "hedgeWins": hw_a + hw_b,
        "stallsInjected": stalls_injected,
        "minConnDispatches": min_conn_dispatches,
        "serverBodies": server.bodies.load(Ordering::SeqCst),
        "match": m_a.matched && m_b.matched,
    }))
}

/// Scenario 3: 1 hanging reconnect (`state.connecting == 1`) with 3 live sockets.
async fn run_hanging_connect() -> BenchResult<serde_json::Value> {
    const SEGMENTS: usize = 64;
    const ARTICLE_SIZE: usize = 256 * 1024;
    let corpus = Corpus::generate(SEED, SEGMENTS, ARTICLE_SIZE);
    let server = CustomServer::start(
        corpus.articles.clone(),
        ServerMode {
            blackhole_body: false,
            hang_connect_from: Some((3, Duration::from_secs(8))),
            stall_conn_body: None,
            response_delay: Duration::from_millis(80),
            bandwidth: Some(40_000_000),
        },
    )
    .await?;

    let downloads = Downloads::new(16);
    let client = Arc::new(Client::new([make_provider(
        "p0",
        server.addr.port(),
        0,
        4,
        4,
        Duration::from_secs(30),
        &downloads,
    )?]));
    // Warm up the 3 healthy live sockets; the 4th dial will hang for 8 s.
    client.prewarm(3).await;

    let trace = Arc::new(Trace::new(16_384));
    let mut reader = SegmentReader::new(Arc::clone(&client), layout_for(&corpus, ARTICLE_SIZE), 16)
        .with_prewarm(false)
        .with_trace(Arc::clone(&trace));
    let metrics = read_and_measure(&mut reader, &corpus.data, 12_000_000.0, 2.0).await?;
    let (hedges, hedge_wins, pipelined, _) = trace_counts(&trace);

    Ok(json!({
        "scenario": "hanging-connect",
        "elapsedMs": metrics.elapsed_ms,
        "longestStallMs": metrics.longest_stall_ms,
        "meanMBps": metrics.mean_mbps,
        "p05MBps": metrics.p05_mbps,
        "rebufferCount": metrics.rebuffer_count,
        "rebufferMs": metrics.rebuffer_ms,
        "hedges": hedges,
        "hedgeWins": hedge_wins,
        "pipelinedDispatches": pipelined,
        "match": metrics.matched,
    }))
}

/// Scenario 4: Healthy 5 MB/s 3.84 MB transfer guardrail (after warm cache hits).
async fn run_healthy_5mbps_guardrail() -> BenchResult<serde_json::Value> {
    const TOTAL_SEGMENTS: usize = 10;
    const ARTICLE_SIZE: usize = 3_840_000;
    let corpus = Corpus::generate(SEED, TOTAL_SEGMENTS, ARTICLE_SIZE);
    let server = LoopbackServer::start_impaired(
        corpus.articles.clone(),
        Impairment {
            response_delay: Duration::from_millis(20),
            bandwidth: Some(5_000_000),
            ..Impairment::default()
        },
    )
    .await?;

    let downloads = Downloads::new(16);
    let client = Arc::new(Client::new([make_provider(
        "p0",
        server.addr().port(),
        0,
        4,
        4,
        Duration::from_secs(30),
        &downloads,
    )?]));
    let cache = Arc::new(Cache::new(true, 64 * 1024 * 1024));

    for idx in (0..TOTAL_SEGMENTS).step_by(2) {
        let article = &corpus.articles[idx];
        let mut r = SegmentReader::new(
            Arc::clone(&client),
            Arc::new(Layout::new(vec![Segment {
                message_id: article.message_id.clone(),
                size: ARTICLE_SIZE as u64,
                expect: None,
                trusted: false,
            }])),
            1,
        )
        .with_prewarm(false)
        .with_cache(Arc::clone(&cache));
        let mut sink = Vec::new();
        r.read_to_end(&mut sink).await?;
    }
    let bodies_before = server.body_commands();
    let expected_bodies = TOTAL_SEGMENTS / 2;

    let trace = Arc::new(Trace::new(16_384));
    let mut reader = SegmentReader::new(Arc::clone(&client), layout_for(&corpus, ARTICLE_SIZE), 2)
        .with_prewarm(false)
        .with_cache(Arc::clone(&cache))
        .with_trace(Arc::clone(&trace));
    let metrics = read_and_measure(&mut reader, &corpus.data, 4_000_000.0, 8.0).await?;
    let (hedges, hedge_wins, _, _) = trace_counts(&trace);
    let bodies_after = server.body_commands() - bodies_before;

    Ok(json!({
        "scenario": "healthy-5mbps-guardrail",
        "elapsedMs": metrics.elapsed_ms,
        "longestStallMs": metrics.longest_stall_ms,
        "meanMBps": metrics.mean_mbps,
        "p05MBps": metrics.p05_mbps,
        "rebufferCount": metrics.rebuffer_count,
        "rebufferMs": metrics.rebuffer_ms,
        "hedges": hedges,
        "hedgeWins": hedge_wins,
        "providerBodies": bodies_after,
        "expectedBodies": expected_bodies,
        "match": metrics.matched,
    }))
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> BenchResult<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut scenario = String::from("all");
    let mut timeout_ms: u64 = 16_000;
    let mut paced = paced::Config::default();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--scenario" if i + 1 < args.len() => {
                scenario.clone_from(&args[i + 1]);
                i += 2;
            }
            "--timeout-ms" if i + 1 < args.len() => {
                timeout_ms = args[i + 1].parse()?;
                i += 2;
            }
            "--peer" => {
                paced.peer = true;
                i += 1;
            }
            arg @ ("--rescue" | "--connections" | "--depth" | "--article-bytes")
                if i + 1 < args.len() =>
            {
                paced.set(arg, &args[i + 1])?;
                i += 2;
            }
            other => {
                return Err(format!("unknown arg: {other}").into());
            }
        }
    }

    let list: Vec<&str> = match scenario.as_str() {
        "all" => vec![
            "blackhole-body",
            "stalled-socket-2stream",
            "hanging-connect",
            "healthy-5mbps-guardrail",
        ],
        "fast" => vec![
            "stalled-socket-2stream",
            "hanging-connect",
            "healthy-5mbps-guardrail",
        ],
        single => vec![single],
    };

    for name in list {
        let out = match name {
            "blackhole-body" => run_blackhole_body(timeout_ms).await?,
            "stalled-socket-2stream" => run_stalled_socket_2stream().await?,
            "hanging-connect" => run_hanging_connect().await?,
            "healthy-5mbps-guardrail" => run_healthy_5mbps_guardrail().await?,
            "paced-mid" | "paced-reply" | "paced-short" | "paced-healthy" => {
                tokio::time::timeout(Duration::from_millis(timeout_ms), paced.run(name)).await??
            }
            other => {
                return Err(format!("unknown scenario: {other}").into());
            }
        };
        println!("{out}");
    }
    Ok(())
}
