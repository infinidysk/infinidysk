//! `--scenario par2-` compares playback through a shared pool while repair runs.
//! `par2cmdline` generates the fixture before measurement and is never used by repair.

use std::error::Error;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use infinidysk_core::{BlobId, FileMeta, ItemId, ItemKind, NzbFile, Segment, Segments, blob};
use infinidysk_db::{Db, Item};
use infinidysk_health::{Availability, AvailabilityOptions, Evidence, Health, Settings};
use infinidysk_nntp::{Client, Workload, patch::Store};
use infinidysk_queue::{nzb, repair};
use infinidysk_testkit::{Article, Corpus, Impairment, LoopbackServer, post};
use serde_json::{Map, Value, json};
use tokio::runtime::{Handle, Runtime};
use tokio::time;
use tokio_util::sync::CancellationToken;

use super::{
    KIB, REPETITIONS, SEED, Scratch, Trace, client, generate, plain, read, seek_read, usage,
    wait_for_idle,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const ARTICLE: usize = 512 * KIB;
/// Source articles, one PAR2 slice each, that the repair scenarios must rebuild. They are
/// spread out, so each one is a separate patch.
const LOST: [usize; 8] = [3, 11, 19, 27, 35, 43, 51, 59];
/// Eight recovery blocks with exponents 1 to 8. A block with exponent 0 is plain XOR, so it
/// would skip the field multiplication.
const VOLUME: &str = "repair.vol1+8.par2";
const MODES: [&str; 9] = [
    "par2-idle",
    "par2-active",
    "par2-single-active",
    "par2-cancelled",
    "par2-failing",
    "par2-verify",
    "par2-availability",
    "par2-availability-active",
    "par2-availability-idle",
];
const LIMITS: repair::Limits = repair::Limits {
    requests: 10_000,
    decoded_bytes: 1_000_000_000,
    memory_bytes: 160_000_000,
    comparisons: 10_000_000,
    retained_bytes: 10_000_000,
};

/// The source articles `mode` leaves out of the posting.
fn lost(mode: &str) -> &'static [usize] {
    if mode == "par2-single-active" {
        &LOST[..1]
    } else if mode == "par2-verify" || mode.starts_with("par2-availability") {
        &[]
    } else {
        &LOST
    }
}

/// A sample task that an early error exit aborts instead of detaching.
struct Task<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> Task<T> {
    fn spawn(future: impl Future<Output = T> + Send + 'static) -> Self
    where
        T: Send + 'static,
    {
        Self(Some(tokio::spawn(future)))
    }

    fn is_finished(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished)
    }

    async fn join(mut self) -> std::result::Result<T, tokio::task::JoinError> {
        self.0
            .take()
            .expect("join consumes the guard, so the handle is present")
            .await
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

struct Fixture {
    bytes: Vec<u8>,
    index: Vec<u8>,
    parity: Vec<u8>,
}

impl Fixture {
    fn generate(root: &Path) -> Result<Self> {
        let bytes = Corpus::generate(SEED, 64, ARTICLE).data;
        std::fs::write(root.join("source.bin"), &bytes)?;
        let output = Command::new("par2")
            .current_dir(root)
            .args([
                "create",
                "-q",
                "-s524288",
                "-f1",
                "-c8",
                "-n1",
                "repair.par2",
                "source.bin",
            ])
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "par2 fixture generation failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        let index = std::fs::read(root.join("repair.par2"))?;
        let parity = std::fs::read(root.join(VOLUME))?;
        for name in ["source.bin", "repair.par2", VOLUME] {
            std::fs::remove_file(root.join(name))?;
        }
        Ok(Self {
            bytes,
            index,
            parity,
        })
    }

    fn posting(&self, mode: &str) -> Result<(Vec<Article>, Arc<nzb::Nzb>)> {
        let mut xml = String::from("<nzb>");
        let mut posted = Vec::new();
        for (name, bytes) in [
            ("source.bin", self.bytes.as_slice()),
            ("repair.par2", self.index.as_slice()),
            (VOLUME, self.parity.as_slice()),
        ] {
            if mode == "par2-failing" && name == VOLUME {
                continue;
            }
            write!(xml, "<file subject=\"{name}\"><segments>")?;
            for (i, article) in post(name, name, bytes, ARTICLE).into_iter().enumerate() {
                let len = (bytes.len() - i * ARTICLE).min(ARTICLE);
                write!(
                    xml,
                    "<segment bytes=\"{len}\" number=\"{}\">{}</segment>",
                    i + 1,
                    article.message_id
                )?;
                if name != "source.bin" || !lost(mode).contains(&i) {
                    posted.push(article);
                }
            }
            xml.push_str("</segments></file>");
        }
        xml.push_str("</nzb>");
        Ok((posted, Arc::new(nzb::parse(xml.as_bytes())?)))
    }
}

pub(super) fn scenarios(filter: &str) -> impl Iterator<Item = super::Scenario> + '_ {
    MODES
        .into_iter()
        .filter(move |mode| mode.contains(filter))
        .map(move |mode| super::Scenario {
            impairment: Impairment {
                response_delay: Duration::from_millis(
                    if mode == "par2-verify" || mode.starts_with("par2-availability") {
                        20
                    } else {
                        3
                    },
                ),
                ..super::PLAIN
            },
            ..plain(mode, 128, ARTICLE, 8, 4, 32, None)
        })
}

pub(super) fn run(
    filter: &str,
    json_path: Option<&str>,
    server_rt: &Runtime,
    client_rt: &Runtime,
    primary: &infinidysk_nntp::PrimaryHooks,
) -> Result<()> {
    let mut selected = scenarios(filter).peekable();
    if selected.peek().is_none() {
        return Err(format!("no PAR2 scenario matches {filter}").into());
    }
    let root = Scratch::create(&std::env::temp_dir(), "par2")?;
    let fixture = Fixture::generate(&root.0)?;
    let mut report = Map::new();
    let mut restoration = Ok(());
    for scenario in selected {
        let mode = scenario.name;
        let (playback, layout) = generate(&scenario);
        let (articles, nzb) = fixture.posting(mode)?;
        let mut runs = Vec::new();
        for _ in 0..REPETITIONS {
            let server = server_rt.block_on(LoopbackServer::start_impaired(
                playback
                    .articles
                    .iter()
                    .cloned()
                    .chain(articles.iter().cloned()),
                scenario.impairment,
            ))?;
            let mut metrics = client_rt.block_on(async {
                let client = client(&scenario, server.addr().port(), primary, client_rt)?;
                let permits = client.free_permits().ok_or("no provider for permit check")?;
                let stop = CancellationToken::new();
                if mode.starts_with("par2-availability") {
                    let db = Db::connect("sqlite::memory:").await?;
                    let parent = db.item(ItemId::CONTENT).await?.ok_or("content root missing")?;
                    let mut item = Item::child(&parent, "source.bin", ItemKind::NzbFile)?;
                    let meta = BlobId::new();
                    item.meta_blob = Some(meta);
                    item.size = Some(fixture.bytes.len() as u64);
                    let segments = post("source.bin", "source.bin", &fixture.bytes, ARTICLE).into_iter().enumerate().map(|(i, article)| Segment {
                        id: article.message_id,
                        size: u32::try_from((fixture.bytes.len() - i * ARTICLE).min(ARTICLE)).expect("benchmark articles fit u32"),
                        number: None,
                        fallbacks: Vec::new(),
                    }).collect();
                    let raw = blob::encode_meta(&FileMeta::Nzb(NzbFile { segments: Segments {
                        items: segments, sizes_trusted: true, missing: Vec::new(), corrupt: Vec::new(),
                    }, proof: None }))?;
                    db.insert(&[item.clone()], &[(meta, &raw)]).await?;
                    let sessions = Arc::new(AtomicBool::new(false));
                    let gate = Arc::clone(&sessions);
                    let health = Health::new(db.clone(), Arc::clone(&client), tokio::sync::watch::channel(Vec::new()).1,
                        tokio::sync::watch::channel(Settings::default()).1)?
                        .with_gates(|| false, move || gate.load(Ordering::Relaxed));
                    let idle = mode.ends_with("-idle");
                    let playing = idle || mode.ends_with("-active");
                    let foreground = Arc::clone(&sessions);
                    let cpu = usage::cpu();
                    let checking = (!idle).then(|| Task::spawn(async move {
                        let started = Instant::now();
                        let evidence = Arc::new(Evidence::default());
                        let mut preemptions = 0;
                        loop {
                            let result = health.check_availability(item.id, &stop, AvailabilityOptions {
                                evidence: Some(Arc::clone(&evidence)), ..AvailabilityOptions::default()
                            }).await;
                            if matches!(result, Ok(Availability::Yielded)) {
                                preemptions += 1;
                                while foreground.load(Ordering::Relaxed) { time::sleep(Duration::from_millis(5)).await; }
                            } else { break (result, started.elapsed(), preemptions); }
                        }
                    }));
                    if playing && checking.is_some() {
                        time::timeout(Duration::from_secs(5), async {
                            while server.stat_commands() == 0 { time::sleep(Duration::from_millis(1)).await; }
                        }).await?;
                    }
                    let playback_metrics = if playing {
                        sessions.store(true, Ordering::Relaxed);
                        if checking.as_ref().is_some_and(Task::is_finished) {
                            return Err("availability check finished before playback started".into());
                        }
                        let (bytes, timing) = read(&scenario, Arc::clone(&client), Arc::clone(&layout), true, true, None).await?;
                        sessions.store(false, Ordering::Relaxed);
                        assert!(bytes == playback.data, "playback bytes differ from fixture");
                        json!({ "throughputMbps": timing.throughput_mbps, "longestReadGapMs": timing.longest_read_gap_ms,
                            "timeTo8MbMs": timing.time_to_8mb_ms, "timeTo64MbMs": timing.time_to_64mb_ms })
                    } else { Value::Null };
                    let (elapsed, preemptions) = if let Some(checking) = checking {
                        let (result, elapsed, preemptions) = checking.join().await?;
                        assert!(matches!(result?, Availability::Available { articles: 64 }));
                        (elapsed, preemptions)
                    } else { (Duration::ZERO, 0) };
                    let bytes = client.stats()[0].workloads[Workload::Health as usize].bytes;
                    db.close().await;
                    let playback_bodies = if playing { scenario.articles } else { 0 };
                    assert!(server.body_commands() <= usize::from(!idle) * 6 + playback_bodies);
                    assert!(server.stat_commands() <= if idle { 0 } else { 122 });
                    restoration = wait_for_idle(&client, permits, mode).await;
                    return Ok(json!({ "availabilityMs": elapsed.as_secs_f64() * 1000.0,
                        "providerBytes": bytes, "bodyCommands": server.body_commands(), "statCommands": server.stat_commands(),
                        "playback": playback_metrics, "preemptions": preemptions,
                        "cpuMs": usage::cpu_ms_since(cpu), "maxRssBytes": usage::max_rss_bytes() }));
                }
                let cpu = usage::cpu();
                if mode == "par2-verify" {
                    let started = Instant::now();
                    let result = execute(Arc::clone(&client), Arc::clone(&nzb), &stop, true).await?;
                    assert_eq!(result.verified_bytes, fixture.bytes.len() as u64);
                    assert_eq!(result.patches.len(), 0);
                    let seconds = started.elapsed().as_secs_f64();
                    let provider_bytes = client.stats()[0].workloads[Workload::Health as usize].bytes;
                    let cpu_ms = usage::cpu_ms_since(cpu);
                    restoration = wait_for_idle(&client, permits, mode).await;
                    return Ok(json!({
                        "verificationMs": seconds * 1000.0,
                        "verifiedMbPerS": result.verified_bytes as f64 / seconds / 1e6,
                        "providerBytes": provider_bytes,
                        "sourcePassEquivalent": provider_bytes as f64 / fixture.bytes.len() as f64,
                        "verifiedBytes": result.verified_bytes,
                        "cpuMs": cpu_ms, "maxRssBytes": usage::max_rss_bytes(),
                    }));
                }
                let store = root.0.join("repairs");
                let repair = (mode != "par2-idle").then(|| {
                    let client = Arc::clone(&client);
                    let nzb = Arc::clone(&nzb);
                    let stop = stop.clone();
                    let store = store.clone();
                    Task::spawn(async move {
                        let started = Instant::now();
                        let outcome = execute(client, nzb, &stop, false).await;
                        (outcome, started.elapsed(), store)
                    })
                });
                if repair.is_some() {
                    time::timeout(Duration::from_secs(5), async {
                        while server.body_commands() == 0 { time::sleep(Duration::from_millis(1)).await; }
                    }).await?;
                }
                let cancel = (mode == "par2-cancelled").then(|| Task::spawn(async move {
                    time::sleep(Duration::from_millis(50)).await;
                    stop.cancel();
                }));
                let trace = Arc::new(Trace::new(scenario.articles * 16 + 64));
                let (bytes, timing) = read(&scenario, Arc::clone(&client), Arc::clone(&layout), true, true, Some(Arc::clone(&trace))).await?;
                // Sampled before the buffer compare, which can outlast a finishing repair.
                let overlap = repair.as_ref().is_some_and(|job| !job.is_finished());
                assert!(bytes == playback.data, "playback bytes differ from the fixture");
                // Whether repair ran across the seek, so overlapping and later seeks are not mixed; par2-idle is the control.
                let active = || repair.as_ref().is_some_and(|job| !job.is_finished());
                let seek_started = active();
                let (seek_first, seek_full) = seek_read(&client, &layout, scenario.prefetch(), layout.len()/2, true).await?;
                let seek_repair = match (repair.is_some(), seek_started, active()) {
                    (false, _, _) => "none",
                    (true, true, true) => "throughout",
                    (true, true, false) => "partial",
                    (true, false, _) => "after",
                };
                if let Some(cancel) = cancel { cancel.join().await?; }
                let (verified, stored, repair_ms) = if let Some(task) = repair {
                    let (result, elapsed, store) = task.join().await?;
                    match (mode, result) {
                        ("par2-active" | "par2-single-active", Ok(result)) => {
                            let lost = lost(mode);
                            assert_eq!(result.patches.len(), lost.len());
                            for ((patch, bytes), &article) in result.patches.iter().zip(lost) {
                                let start = article * ARTICLE;
                                assert_eq!(patch.source.range.start, start as u64);
                                assert!(bytes[..] == fixture.bytes[start..start + ARTICLE], "recovered bytes differ from the fixture");
                            }
                            let bytes = persist(&store, &result.patches)?;
                            (result.verified_bytes, bytes, elapsed.as_secs_f64() * 1000.0)
                        }
                        ("par2-cancelled", Err(repair::Error::Cancelled)) | ("par2-failing", Err(repair::Error::Content(_))) => (0, 0, elapsed.as_secs_f64() * 1000.0),
                        (_, Err(error)) => return Err(error.into()),
                        _ => return Err("unexpected repair success".into()),
                    }
                } else { (0, 0, 0.0) };
                let recovering = Instant::now();
                restoration = wait_for_idle(&client, permits, mode).await;
                let stats = &client.stats()[0].workloads;
                let repair_bytes = stats[Workload::Health as usize].bytes;
                assert_eq!(stats[Workload::Queue as usize].bytes, 0);
                let trace = trace.summary();
                Ok::<_, Box<dyn Error>>(json!({
                    "throughputMbps": timing.throughput_mbps, "timeTo8MbMs": timing.time_to_8mb_ms,
                    "timeTo64MbMs": timing.time_to_64mb_ms, "longestReadGapMs": timing.longest_read_gap_ms,
                    "firstByteMs": trace.first_byte_ns.map(|ns| ns as f64 / 1e6),
                    "seekFirstByteMs": seek_first, "seekTo8MbMs": seek_full, "seekRepair": seek_repair,
                    "prefetchStallMs": trace.stall_idle_ns as f64 / 1e6,
                    "repairActiveAtPlaybackEnd": overlap, "repairMs": repair_ms,
                    "repairProviderBytes": repair_bytes, "sourcePassEquivalent": repair_bytes as f64 / fixture.bytes.len() as f64,
                    "verifiedBytes": verified, "retainedPatchBytes": stored,
                    "cpuMs": usage::cpu_ms_since(cpu), "maxRssBytes": usage::max_rss_bytes(),
                    "permitDrainMs": recovering.elapsed().as_secs_f64() * 1000.0,
                }))
            })?;
            // Keep the failed sample in both reports before returning the timeout.
            metrics["permitsRestored"] = json!(restoration.is_ok());
            println!("{mode} {metrics}");
            runs.push(metrics);
            if restoration.is_err() {
                break;
            }
        }
        report.insert(mode.to_owned(), Value::Array(runs));
        if restoration.is_err() {
            break;
        }
    }
    if let Some(path) = json_path {
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&json!({"seed": SEED, "scenarios": report}))?,
        )?;
    }
    restoration
}

async fn execute(
    client: Arc<Client>,
    nzb: Arc<nzb::Nzb>,
    cancel: &CancellationToken,
    verify_only: bool,
) -> std::result::Result<repair::Execution, repair::Error> {
    let runtime = Handle::current();
    let (reader, limits, _) = tokio::task::spawn_blocking({
        let client = Arc::clone(&client);
        let nzb = Arc::clone(&nzb);
        let cancel = cancel.clone();
        move || runtime.block_on(repair::discover(&client, &nzb, LIMITS, &cancel))
    })
    .await??;
    let set = reader.sets()[0];
    repair::execute(
        &client,
        nzb,
        Arc::new(reader),
        set,
        limits,
        verify_only,
        repair::Context::default(),
        cancel,
    )
    .await
}

fn persist(path: &Path, patches: &[(infinidysk_core::repair::Patch, Vec<u8>)]) -> Result<u64> {
    let store = Store::open(path, LIMITS.retained_bytes)?;
    for (patch, bytes) in patches {
        store.write(patch, bytes, || false)?;
    }
    let retained = store.used_bytes()?;
    drop(store);
    std::fs::remove_dir_all(path)?;
    Ok(retained)
}

#[cfg(test)]
mod tests {
    #[test]
    fn suite_and_individual_modes_have_identical_provider_delays() {
        for scenario in super::scenarios("par2") {
            let individual = super::scenarios(scenario.name)
                .find(|selected| selected.name == scenario.name)
                .unwrap();
            assert_eq!(
                scenario.impairment.response_delay, individual.impairment.response_delay,
                "{}",
                scenario.name
            );
        }
    }
}
