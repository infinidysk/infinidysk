//! Pace actual calls to the reader so a stalled primary ages during consumption.
use super::{
    Arc, AsyncReadExt, BenchResult, Cache, Client, Corpus, Downloads, Duration, Event, Impairment,
    Instant, LoopbackServer, MB, SEED, SegmentReader, Step, Trace, io, json, layout_for,
    make_provider, sleep,
};
use infinidysk_core::trace::Rescue;
use infinidysk_nntp::MAX_DECODED_LEN;
use infinidysk_stream::{Budget, ReadAheadHedge};
use tokio::io::AsyncSeekExt;

const COUNT: usize = 10;
const RATE: f64 = 10_000_000.0;

pub(super) struct Config {
    mode: ReadAheadHedge,
    connections: usize,
    depth: usize,
    size: usize,
    pub(super) peer: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: ReadAheadHedge::On,
            connections: 10,
            depth: 1,
            size: 3_840_000,
            peer: false,
        }
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

impl Config {
    pub(super) fn set(&mut self, arg: &str, value: &str) -> BenchResult<()> {
        match arg {
            "--connections" => self.connections = value.parse()?,
            "--depth" => self.depth = value.parse()?,
            "--article-bytes" => self.size = value.parse()?,
            "--rescue" => {
                self.mode = match value {
                    "off" => ReadAheadHedge::Off,
                    "observe" => ReadAheadHedge::Observe,
                    "on" => ReadAheadHedge::On,
                    _ => return Err("expected off, observe or on".into()),
                }
            }
            _ => return Err("unknown paced option".into()),
        }
        Ok(())
    }

    pub(super) async fn run(&self, name: &str) -> BenchResult<serde_json::Value> {
        if self.size == 0 || self.connections == 0 || self.depth == 0 {
            return Err("article size, depth and connection count must be positive".into());
        }
        // The cap also keeps the corpus size (`COUNT` articles) far from overflow.
        if self.size > MAX_DECODED_LEN {
            return Err(format!("article size must be at most {MAX_DECODED_LEN} bytes").into());
        }
        let permits = self
            .connections
            .checked_mul(self.depth)
            .ok_or("connections times depth is too large")?;
        // `Client::prewarm` multiplies the count by the pool size, which is the same number.
        self.connections
            .checked_mul(self.connections)
            .ok_or("connection count is too large")?;
        let target = if name == "paced-short" { 3 } else { 7 };
        let corpus = Corpus::generate(SEED, COUNT, self.size);
        let id = &corpus.articles[target].message_id;
        let mut articles = corpus.articles.clone();
        let peer = self.peer.then(|| {
            let mut peer = Corpus::generate(SEED + 1, 4, self.size);
            for article in &mut peer.articles {
                article.message_id.insert_str(0, "peer-");
            }
            articles.extend(peer.articles.clone());
            peer
        });
        let server = LoopbackServer::start_impaired(
            articles,
            Impairment {
                response_delay: Duration::from_millis(40),
                bandwidth: Some(6_000_000),
                ..Impairment::default()
            },
        )
        .await?;
        let hold = match name {
            "paced-healthy" => None,
            "paced-reply" => Some(server.hold_article(id)),
            _ => Some(server.drop_midway(id)),
        };
        let downloads = Downloads::new(permits);
        let client = Arc::new(Client::new([make_provider(
            "p0",
            server.addr().port(),
            0,
            self.connections,
            self.depth,
            Duration::from_secs(30),
            &downloads,
        )?]));
        client.prewarm(self.connections).await;
        let cache = Arc::new(Cache::new(true, 64_000_000));
        let budget = Budget::new(100_000_000);
        let trace = Arc::new(Trace::new(16_384));
        let reader = |data: &Corpus, ahead| {
            SegmentReader::new(Arc::clone(&client), layout_for(data, self.size), ahead)
                .with_prewarm(false)
                .with_cache(Arc::clone(&cache))
                .with_budget(budget.clone())
                .with_read_ahead_hedge(self.mode)
        };
        let mut primary = reader(&corpus, COUNT).with_trace(Arc::clone(&trace));
        let (signal, _held) = hold.unzip();
        let held_at = async {
            if let Some(rx) = signal {
                rx.await.map_err(io::Error::other)?;
                Ok::<_, io::Error>(Some(Instant::now()))
            } else {
                Ok(None)
            }
        };
        let competing = async {
            let Some(peer) = &peer else {
                return Ok::<_, io::Error>(None);
            };
            // Seek six segment times into playback, including for small articles.
            sleep(Duration::from_secs_f64(6.0 * self.size as f64 / RATE)).await;
            let peer_trace = Arc::new(Trace::new(4096));
            let mut other = reader(peer, 2).with_trace(Arc::clone(&peer_trace));
            other.seek(io::SeekFrom::Start(self.size as u64)).await?;
            let mut result = consume(&mut other, &peer.data[self.size..], self.size, 0).await?;
            let (records, dropped) = peer_trace.records();
            if dropped != 0 {
                return Err(io::Error::other("incomplete peer trace"));
            }
            let mut demanded = 1;
            let mut prefetched = 0;
            for r in records {
                match r.event {
                    Event::Demand { segment } => demanded = segment,
                    Event::Segment {
                        segment,
                        hedge: false,
                        step: Step::Connected { .. },
                    } if segment > demanded => prefetched += 1,
                    _ => {}
                }
            }
            result["prefetched"] = json!(prefetched);
            result["hedges"] = json!(peer_trace.summary().hedges);
            Ok(Some(result))
        };
        let (measured, held, peer) = tokio::try_join!(
            consume(&mut primary, &corpus.data, self.size, target),
            held_at,
            competing
        )?;
        drop(primary);
        let ended = Instant::now();
        while downloads.available_permits() != permits || budget.held() != 0 {
            sleep(Duration::from_millis(2)).await;
        }
        let drain = ended.elapsed();
        let (records, dropped) = trace.records();
        if dropped != 0 {
            return Err("incomplete paced trace".into());
        }
        let mut candidate = None;
        let mut launch = None;
        let mut outcome = None;
        let mut extra = 0;
        let mut early = 0;
        let mut first = None;
        let mut second = None;
        let mut demand = None;
        let mut detail = None;
        for r in records {
            let at = trace.started() + Duration::from_nanos(r.at_ns);
            match r.event {
                Event::Demand { segment } if segment as usize == target => demand = Some(at),
                Event::Candidate { segment, .. } if segment as usize == target => {
                    candidate = Some(at);
                    detail = Some(r.event);
                }
                Event::Rescue {
                    segment,
                    outcome: why,
                    budget_bytes,
                } => {
                    if why == Rescue::Sent {
                        early += 1;
                    }
                    extra = extra.max(budget_bytes);
                    if segment as usize == target {
                        outcome = Some(why);
                    }
                }
                Event::Segment {
                    segment,
                    hedge,
                    step: Step::Connected { connection, .. },
                } if segment as usize == target => {
                    if hedge {
                        second = Some(connection);
                        launch = Some(at);
                    } else {
                        first = Some(connection);
                    }
                }
                _ => {}
            }
        }
        let demand = demand.ok_or("missing target demand")?;
        let relative = |at: Instant| {
            ms(at.duration_since(trace.started())) - ms(demand.duration_since(trace.started()))
        };
        let target_bodies = server.body_counts().get(id).copied().unwrap_or(0);
        if held.is_some_and(|at| at >= demand)
            || first.is_none()
            || (held.is_some() && target_bodies < 2)
        {
            return Err("the fault was not isolated to the first prefetched target request".into());
        }
        let summary = trace.summary();
        Ok(json!({
            "scenario":name, "mode":format!("{:?}",self.mode), "target":target, "articleBytes":self.size,
            "connections":self.connections, "depth":self.depth, "peakConnections":server.peak_connections(),
            "match":true, "stream":measured, "peer":peer, "candidate":detail, "outcome":outcome,
            "heldBeforeDemandMs":held.map(|at| -relative(at)),
            "eligibleBeforeDemandMs":candidate.map(|at| -relative(at)),
            "dispatchAfterDemandMs":launch.map(relative),
            "primaryConnection":first, "hedgeConnection":second,
            "early":early, "hedges":summary.hedges, "hedgeWins":summary.hedges_won,
            "extraBudgetBytes":extra, "releaseAfterReadMs":ms(drain),
            "serverBodies":server.body_commands(), "targetBodies":target_bodies,
            "totalWireBytes":server.total_wire_bytes(),
            "duplicateWireBytes":server.duplicate_wire_bytes(), "drainedBytes":summary.drained_bytes,
        }))
    }
}

async fn consume(
    reader: &mut SegmentReader,
    expected: &[u8],
    size: usize,
    target: usize,
) -> io::Result<serde_json::Value> {
    let mut buf = vec![0; 100_000];
    let mut pos = 0;
    let mut first = None;
    let mut sum = Duration::ZERO;
    let mut longest = Duration::ZERO;
    let mut peak = Duration::ZERO;
    let mut rebuffer = Duration::ZERO;
    let start = Instant::now();
    let mut due = start;
    while pos < expected.len() {
        tokio::time::sleep_until(due.into()).await;
        let before = Instant::now();
        let n = reader.read(&mut buf).await?;
        let end = Instant::now();
        let wait = end.duration_since(before);
        if n == 0 || expected.get(pos..pos + n) != Some(&buf[..n]) {
            return Err(io::Error::other("paced bytes differ from corpus"));
        }
        if pos / size == target {
            first.get_or_insert(wait);
            sum += wait;
            longest = longest.max(wait);
        }
        peak = peak.max(wait);
        // Model a consumer with one read of slack. Timer overshoot is not a read stall.
        let slack = Duration::from_secs_f64(n as f64 / RATE);
        rebuffer += wait.saturating_sub(slack);
        due = due.max(end.checked_sub(Duration::from_millis(2)).unwrap_or(start)) + slack;
        pos += n;
    }
    Ok(json!({
        "firstTargetMs":first.map(ms), "targetWaitMs":ms(sum), "longestTargetMs":ms(longest),
        "longestStallMs":ms(peak), "rebufferMs":ms(rebuffer),
        "meanMBps":pos as f64 / MB / start.elapsed().as_secs_f64(),
    }))
}
