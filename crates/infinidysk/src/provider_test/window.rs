//! The measured window of a standalone speed test. It only does bookkeeping: the runner
//! passes in monotonic times, decrypted NNTP byte counts, valid BODY completions and
//! each worker's wire silence, and gets back the speed and the evidence around it. No
//! I/O, no clock reads, no async.
//!
//! The runner calls [`Window::start`] at the warmup boundary, [`Window::tick`] about once
//! a second until it returns [`Tick::Done`], [`Window::hear`] with the wire silence its
//! connections measured since the start once ticking stops, [`Window::complete`] for
//! every valid BODY reply (late reports are fine), and [`Window::finish`] after the
//! drain. Invalid replies, lost workers, budget, route and cleanup failures stay with the
//! runner.
use std::time::{Duration, Instant};

use infinidysk_nntp::Silence;

/// Length of the warm-up before the measured window.
pub(super) const WARMUP: Duration = Duration::from_secs(2);
/// Length of the measured window, after warmup.
pub(super) const MEASURED: Duration = Duration::from_secs(10);
/// Wire silence on one tested connection, while it waits for a reply, that counts as a
/// stall. A slow reply that keeps sending bytes is no stall, and neither is local
/// bandwidth pacing.
pub(super) const STALL: Duration = Duration::from_secs(1);
const MB: f64 = 1_000_000.0;

/// Whether the runner keeps ticking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tick {
    Measuring,
    /// The window is full, or the runner broke an input rule; stop ticking and drain.
    Done,
}

/// One valid BODY reply.
#[derive(Clone, Copy, Debug)]
pub(super) struct Reply {
    /// Dense index of the tested worker, below the worker count given to `start`.
    pub worker: usize,
    /// When the last body byte arrived.
    pub at: Instant,
    pub decoded_bytes: u64,
    /// Socket wait for the status line once the command reached the head of the
    /// worker's queue; zero when it was already buffered.
    pub status_wait: Duration,
    /// Socket wait for the rest of the reply, without pacing and decode work.
    pub body: Duration,
}

/// Why a window gives no speed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rejection {
    /// The runner broke an input rule; the reason names which.
    Inconsistent(&'static str),
    /// The window ended before [`MEASURED`] elapsed.
    Incomplete,
    /// No decrypted NNTP bytes arrived in the window.
    NoWireProgress,
    /// This many tested workers completed no BODY in the window.
    IdleWorkers(usize),
}

/// One interval between two snapshots, normally one second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Bucket {
    pub elapsed: Duration,
    pub wire_bytes: u64,
    pub completions: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WorkerStats {
    pub completions: usize,
    pub decoded_bytes: u64,
    /// Longest time its connection received no byte while it waited for a reply, in
    /// the window. Local bandwidth pacing does not count.
    pub longest_silence: Duration,
    /// Silences of at least [`STALL`] in the window, each counted once, also when it
    /// spans several ticks.
    pub stalls: u32,
}

/// Nearest-rank percentiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Percentiles {
    pub p50: Duration,
    pub p90: Duration,
    pub p99: Duration,
}

#[derive(Clone, Debug)]
pub(super) struct Report {
    /// Actual monotonic time from the warmup boundary to the last snapshot.
    pub elapsed: Duration,
    /// Decrypted NNTP bytes in the window, including work that was still unfinished.
    pub wire_bytes: u64,
    /// Decoded body bytes of measured completions; kept apart from the wire speed.
    pub decoded_bytes: u64,
    pub completions: usize,
    pub buckets: Vec<Bucket>,
    pub workers: Vec<WorkerStats>,
    /// Workers with at least one measured completion.
    pub sustained: usize,
    pub status_wait: Option<Percentiles>,
    pub body: Option<Percentiles>,
    pub rejection: Option<Rejection>,
}

impl Report {
    /// Wire throughput in decimal MB/s over the actual elapsed time.
    pub fn mb_per_s(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64();
        if secs > 0.0 {
            #[expect(
                clippy::cast_precision_loss,
                reason = "byte counts stay far below 2^52"
            )]
            let bytes = self.wire_bytes as f64;
            bytes / MB / secs
        } else {
            0.0
        }
    }

    /// The speed, or why the window gives none.
    pub fn speed(&self) -> Result<f64, Rejection> {
        self.rejection.map_or_else(|| Ok(self.mb_per_s()), Err)
    }

    /// Silences of at least [`STALL`] across the tested connections.
    pub fn stalls(&self) -> u32 {
        self.workers.iter().map(|w| w.stalls).sum()
    }

    /// A slow BODY can span several buckets. Only a lack of wire progress is a stall.
    pub fn unstable(&self) -> bool {
        self.stalls() > 0
    }
}

pub(super) struct Window {
    workers: usize,
    snapshots: Vec<(Instant, u64)>,
    /// Each worker's wire silence, once heard.
    silence: Option<Vec<Silence>>,
    replies: Vec<Reply>,
    done: bool,
    fault: Option<&'static str>,
}

impl Window {
    /// Starts the window at the warmup boundary with `workers` tested workers.
    pub fn start(at: Instant, wire_bytes: u64, workers: usize) -> Self {
        let mut window = Self {
            workers,
            snapshots: Vec::with_capacity(12),
            silence: None,
            replies: Vec::new(),
            done: false,
            fault: None,
        };
        window.snapshots.push((at, wire_bytes));
        if workers == 0 {
            window.fail("no tested workers");
        }
        window
    }

    /// Records a snapshot. Returns [`Tick::Done`] once [`MEASURED`] has elapsed, or at
    /// once when an input breaks a rule; later ticks are ignored.
    pub fn tick(&mut self, at: Instant, wire_bytes: u64) -> Tick {
        if self.done {
            return Tick::Done;
        }
        let (start, _) = self.snapshots[0];
        let (last_at, last_wire) = self.snapshots[self.snapshots.len() - 1];
        if at < last_at {
            self.fail("time went backwards");
        } else if wire_bytes < last_wire {
            self.fail("the byte counter went backwards");
        } else {
            self.snapshots.push((at, wire_bytes));
            self.done = at - start >= MEASURED;
        }
        if self.done {
            Tick::Done
        } else {
            Tick::Measuring
        }
    }

    /// Reports each worker's wire silence from the window start until ticking stopped,
    /// by worker index, as its connection measured it.
    pub fn hear(&mut self, silence: Vec<Silence>) {
        if silence.len() == self.workers {
            self.silence = Some(silence);
        } else {
            self.fail("silence does not match the worker count");
        }
    }

    /// Reports a valid BODY reply. Replies outside the window are ignored, so the runner
    /// may report warmup and drain completions too.
    pub fn complete(&mut self, reply: Reply) {
        if reply.worker >= self.workers {
            self.fail("worker index out of range");
        } else if reply.at > self.snapshots[0].0 {
            self.replies.push(reply);
        }
    }

    fn fail(&mut self, reason: &'static str) {
        self.fault.get_or_insert(reason);
        self.done = true;
    }

    pub fn finish(mut self) -> Report {
        let (start, first_wire) = self.snapshots[0];
        let (end, last_wire) = self.snapshots[self.snapshots.len() - 1];
        let ticks: Vec<Instant> = self.snapshots.iter().map(|&(at, _)| at).collect();
        let n = self.workers;
        if self.silence.is_none() {
            self.fail("wire silence was not reported");
        }

        self.replies.retain(|b| b.at <= end);
        self.replies.sort_by_key(|b| b.at);

        let mut buckets: Vec<Bucket> = self
            .snapshots
            .windows(2)
            .map(|pair| Bucket {
                elapsed: pair[1].0 - pair[0].0,
                wire_bytes: pair[1].1 - pair[0].1,
                completions: 0,
            })
            .collect();
        let mut workers = vec![WorkerStats::default(); n];
        for (stats, silence) in workers.iter_mut().zip(self.silence.iter().flatten()) {
            stats.longest_silence = silence.longest;
            stats.stalls = silence.stalls;
        }
        for reply in &self.replies {
            // `start < at <= end`, so the bucket is in range.
            let bucket = ticks.partition_point(|&t| t < reply.at) - 1;
            buckets[bucket].completions += 1;
            let stats = &mut workers[reply.worker];
            stats.completions += 1;
            stats.decoded_bytes += reply.decoded_bytes;
        }

        let wire_bytes = last_wire - first_wire;
        let sustained = workers.iter().filter(|w| w.completions > 0).count();
        let rejection = if let Some(reason) = self.fault {
            Some(Rejection::Inconsistent(reason))
        } else if !self.done {
            Some(Rejection::Incomplete)
        } else if wire_bytes == 0 {
            Some(Rejection::NoWireProgress)
        } else if sustained < n {
            Some(Rejection::IdleWorkers(n - sustained))
        } else {
            None
        };
        Report {
            elapsed: end - start,
            wire_bytes,
            decoded_bytes: workers.iter().map(|w| w.decoded_bytes).sum(),
            completions: self.replies.len(),
            status_wait: percentiles(self.replies.iter().map(|b| b.status_wait).collect()),
            body: percentiles(self.replies.iter().map(|b| b.body).collect()),
            buckets,
            workers,
            sustained,
            rejection,
        }
    }
}

fn percentiles(mut samples: Vec<Duration>) -> Option<Percentiles> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    // Nearest rank: the smallest sample with at least `p` percent at or below it. The rank
    // is between 1 and `len` because `len >= 1` and `p <= 100`.
    let at = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1];
    Some(Percentiles {
        p50: at(50),
        p90: at(90),
        p99: at(99),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn reply(worker: usize, at: Instant) -> Reply {
        Reply {
            worker,
            at,
            decoded_bytes: 700_000,
            status_wait: Duration::from_millis(20),
            body: Duration::from_millis(40),
        }
    }

    fn quiet(longest_ms: u64, stalls: u32) -> Silence {
        Silence {
            longest: Duration::from_millis(longest_ms),
            stalls,
        }
    }

    /// Ten one-second buckets of 1 MB each, every worker completing once a second.
    fn steady(workers: usize) -> (Window, Instant) {
        let t0 = Instant::now();
        let mut window = Window::start(t0, 5_000, workers);
        for s in 1..=10 {
            let at = t0 + SECOND * s;
            for w in 0..workers {
                window.complete(reply(
                    w,
                    t0 + Duration::from_millis(1000 * u64::from(s) - 500),
                ));
            }
            let tick = window.tick(at, 5_000 + 1_000_000 * u64::from(s));
            assert_eq!(tick == Tick::Done, s == 10);
        }
        window.hear(vec![quiet(30, 0); workers]);
        (window, t0)
    }

    #[test]
    fn counts_only_the_measured_window_over_actual_time() {
        let (mut window, t0) = steady(2);
        window.complete(reply(0, t0)); // at the warmup boundary, so warmup
        window.complete(reply(1, t0 + SECOND * 11)); // drain
        let report = window.finish();

        assert_eq!(report.speed(), Ok(1.0));
        assert_eq!(report.elapsed, SECOND * 10);
        assert_eq!((report.completions, report.sustained), (20, 2));
        assert_eq!(report.decoded_bytes, 20 * 700_000);
        assert_eq!(report.buckets.len(), 10);
        assert!(
            report
                .buckets
                .iter()
                .all(|b| b.completions == 2 && b.wire_bytes == 1_000_000)
        );
        assert!(!report.unstable());
        let worker = report.workers[0];
        assert_eq!((worker.completions, worker.decoded_bytes), (10, 7_000_000));
        assert_eq!(
            worker.longest_silence,
            Duration::from_millis(30),
            "wire silence, not the second between completions"
        );
        let ms = Duration::from_millis;
        assert_eq!(
            report.status_wait.map(|p| (p.p50, p.p90, p.p99)),
            Some((ms(20), ms(20), ms(20)))
        );
        assert_eq!(report.body.map(|p| p.p50), Some(ms(40)));
    }

    #[test]
    fn a_late_tick_lengthens_the_window() {
        let t0 = Instant::now();
        let mut window = Window::start(t0, 0, 1);
        window.complete(reply(0, t0 + SECOND));
        assert_eq!(window.tick(t0 + SECOND * 5, 1_000), Tick::Measuring);
        assert_eq!(window.tick(t0 + SECOND * 12, 21_000_000), Tick::Done);
        window.hear(vec![quiet(200, 0)]);
        let report = window.finish();
        assert_eq!(report.speed(), Ok(21.0 / 12.0));
        assert_eq!(
            report.workers[0].longest_silence,
            Duration::from_millis(200),
            "one completion in 12 s is a slow reply, not a silence"
        );
        assert!(!report.unstable(), "bytes kept arriving");
    }

    #[test]
    fn one_silent_worker_is_a_stall_while_the_others_keep_the_buckets_busy() {
        // Worker 1 goes 1.5 s without a byte across the second tick; worker 0 keeps
        // every bucket moving, so no bucket is empty.
        let (mut window, _) = steady(2);
        window.hear(vec![quiet(30, 0), quiet(1_500, 1)]);
        let report = window.finish();
        assert_eq!(report.speed(), Ok(1.0), "a stall warns, it does not reject");
        assert!(report.unstable());
        assert_eq!(report.stalls(), 1);
        assert_eq!(report.workers[1].longest_silence, SECOND * 3 / 2);
        assert!(report.buckets.iter().all(|b| b.wire_bytes > 0));
    }

    #[test]
    fn idle_workers_reject() {
        let t0 = Instant::now();
        let mut window = Window::start(t0, 0, 2);
        for s in 1..=10u32 {
            let at = t0 + SECOND * s;
            window.complete(reply(0, at));
            window.tick(at, 1_000 * u64::from(s));
        }
        window.hear(vec![quiet(30, 0), quiet(10_000, 1)]);
        let report = window.finish();
        assert_eq!(report.rejection, Some(Rejection::IdleWorkers(1)));
        assert_eq!(report.speed(), Err(Rejection::IdleWorkers(1)));
        assert_eq!(report.stalls(), 1, "one silence, counted once");
        assert_eq!(report.workers[1].longest_silence, SECOND * 10);
    }

    #[test]
    fn an_unfinished_or_inconsistent_window_gives_no_speed() {
        let t0 = Instant::now();
        let mut early = Window::start(t0, 0, 1);
        early.tick(t0 + SECOND, 1_000);
        early.hear(vec![Silence::default()]);
        assert_eq!(early.finish().rejection, Some(Rejection::Incomplete));

        let mut quiet_window = Window::start(t0, 0, 1);
        quiet_window.complete(reply(0, t0 + SECOND));
        quiet_window.tick(t0 + MEASURED, 0);
        quiet_window.hear(vec![Silence::default()]);
        assert_eq!(
            quiet_window.finish().rejection,
            Some(Rejection::NoWireProgress)
        );

        let mut backwards = Window::start(t0, 5_000, 1);
        assert_eq!(backwards.tick(t0 + SECOND, 4_000), Tick::Done);
        backwards.hear(vec![Silence::default()]);
        assert_eq!(
            backwards.finish().rejection,
            Some(Rejection::Inconsistent("the byte counter went backwards"))
        );

        let mut unheard = Window::start(t0, 0, 1);
        unheard.complete(reply(0, t0 + SECOND));
        unheard.tick(t0 + MEASURED, 1_000);
        assert_eq!(
            unheard.finish().rejection,
            Some(Rejection::Inconsistent("wire silence was not reported"))
        );

        let mut mismatched = Window::start(t0, 0, 2);
        mismatched.hear(vec![Silence::default()]);
        assert_eq!(
            mismatched.finish().rejection,
            Some(Rejection::Inconsistent(
                "silence does not match the worker count"
            ))
        );
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let samples = (1..=10).map(Duration::from_millis).collect();
        let p = percentiles(samples).map(|p| (p.p50, p.p90, p.p99));
        let ms = Duration::from_millis;
        assert_eq!(p, Some((ms(5), ms(9), ms(10))));
        assert_eq!(percentiles(Vec::new()), None);
    }
}
