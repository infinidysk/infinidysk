//! The measured window of a standalone speed test. It only does bookkeeping: the runner
//! passes in monotonic times, decrypted NNTP byte counts and valid BODY completions, and
//! gets back the speed and the evidence around it. No I/O, no clock reads, no async.
//!
//! The runner calls [`Window::start`] at the warmup boundary, [`Window::tick`] about once
//! a second until it returns [`Tick::Done`], [`Window::complete`] for every valid BODY
//! reply (late reports are fine), and [`Window::finish`] after the drain. Invalid replies,
//! lost workers, budget, route and cleanup failures stay with the runner.
use std::time::{Duration, Instant};

/// Length of the warm-up before the measured window.
pub(super) const WARMUP: Duration = Duration::from_secs(2);
/// Length of the measured window, after warmup.
pub(super) const MEASURED: Duration = Duration::from_secs(10);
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
    /// From the command reaching the head of the worker's queue to its status line.
    pub status_wait: Duration,
    /// From the status line to the last body byte.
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
    /// Work was pending at both ends, and no byte arrived.
    pub stalled: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WorkerStats {
    pub completions: usize,
    pub decoded_bytes: u64,
    /// Longest time without a completion, counting from the window start to its end.
    pub longest_silence: Duration,
    /// Buckets where this worker had work pending at both ends and completed nothing.
    pub silent_buckets: usize,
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

    /// A slow BODY can span several buckets. Only a lack of wire progress is a stall.
    pub fn unstable(&self) -> bool {
        self.buckets.iter().any(|b| b.stalled)
    }
}

pub(super) struct Window {
    workers: usize,
    snapshots: Vec<(Instant, u64)>,
    /// `workers` flags per snapshot.
    pending: Vec<bool>,
    replies: Vec<Reply>,
    done: bool,
    fault: Option<&'static str>,
}

impl Window {
    /// Starts the window at the warmup boundary. `pending` has one flag per tested worker,
    /// true while that worker has a command outstanding.
    pub fn start(at: Instant, wire_bytes: u64, pending: &[bool]) -> Self {
        let mut window = Self {
            workers: pending.len(),
            snapshots: Vec::with_capacity(12),
            pending: Vec::with_capacity(pending.len() * 12),
            replies: Vec::new(),
            done: false,
            fault: None,
        };
        window.snapshots.push((at, wire_bytes));
        window.pending.extend_from_slice(pending);
        if pending.is_empty() {
            window.fail("no tested workers");
        }
        window
    }

    /// Records a snapshot. Returns [`Tick::Done`] once [`MEASURED`] has elapsed, or at
    /// once when an input breaks a rule; later ticks are ignored.
    pub fn tick(&mut self, at: Instant, wire_bytes: u64, pending: &[bool]) -> Tick {
        if self.done {
            return Tick::Done;
        }
        let (start, _) = self.snapshots[0];
        let (last_at, last_wire) = self.snapshots[self.snapshots.len() - 1];
        if pending.len() != self.workers {
            self.fail("pending flags do not match the worker count");
        } else if at < last_at {
            self.fail("time went backwards");
        } else if wire_bytes < last_wire {
            self.fail("the byte counter went backwards");
        } else {
            self.snapshots.push((at, wire_bytes));
            self.pending.extend_from_slice(pending);
            self.done = at - start >= MEASURED;
        }
        if self.done {
            Tick::Done
        } else {
            Tick::Measuring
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
        let pending = |snapshot: usize, worker: usize| self.pending[snapshot * n + worker];

        self.replies.retain(|b| b.at <= end);
        self.replies.sort_by_key(|b| b.at);

        let mut buckets: Vec<Bucket> = self
            .snapshots
            .windows(2)
            .map(|pair| Bucket {
                elapsed: pair[1].0 - pair[0].0,
                wire_bytes: pair[1].1 - pair[0].1,
                completions: 0,
                stalled: false,
            })
            .collect();
        let count = buckets.len();
        let mut active = vec![false; n * count];
        let mut workers = vec![WorkerStats::default(); n];
        let mut last_seen = vec![start; n];
        for reply in &self.replies {
            // `start < at <= end`, so the bucket is in range.
            let bucket = ticks.partition_point(|&t| t < reply.at) - 1;
            buckets[bucket].completions += 1;
            active[reply.worker * count + bucket] = true;
            let stats = &mut workers[reply.worker];
            stats.completions += 1;
            stats.decoded_bytes += reply.decoded_bytes;
            let silence = reply.at - last_seen[reply.worker];
            stats.longest_silence = stats.longest_silence.max(silence);
            last_seen[reply.worker] = reply.at;
        }
        for (worker, stats) in workers.iter_mut().enumerate() {
            stats.longest_silence = stats.longest_silence.max(end - last_seen[worker]);
        }
        for (b, bucket) in buckets.iter_mut().enumerate() {
            let mut any_pending = false;
            for (worker, stats) in workers.iter_mut().enumerate() {
                if pending(b, worker) && pending(b + 1, worker) {
                    any_pending = true;
                    if !active[worker * count + b] {
                        stats.silent_buckets += 1;
                    }
                }
            }
            bucket.stalled = any_pending && bucket.wire_bytes == 0;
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

    /// Ten one-second buckets of 1 MB each, every worker completing once a second.
    fn steady(workers: usize) -> (Window, Instant) {
        let t0 = Instant::now();
        let busy = vec![true; workers];
        let mut window = Window::start(t0, 5_000, &busy);
        for s in 1..=10 {
            let at = t0 + SECOND * s;
            for w in 0..workers {
                window.complete(reply(
                    w,
                    t0 + Duration::from_millis(1000 * u64::from(s) - 500),
                ));
            }
            let tick = window.tick(at, 5_000 + 1_000_000 * u64::from(s), &busy);
            assert_eq!(tick == Tick::Done, s == 10);
        }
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
        assert_eq!(worker.longest_silence, SECOND);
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
        let mut window = Window::start(t0, 0, &[true]);
        window.complete(reply(0, t0 + SECOND));
        assert_eq!(
            window.tick(t0 + SECOND * 5, 1_000, &[true]),
            Tick::Measuring
        );
        assert_eq!(
            window.tick(t0 + SECOND * 12, 21_000_000, &[true]),
            Tick::Done
        );
        let report = window.finish();
        assert_eq!(report.speed(), Ok(21.0 / 12.0));
        assert_eq!(report.workers[0].longest_silence, SECOND * 11);
        assert!(!report.unstable(), "bytes arrived in both intervals");
    }

    #[test]
    fn stalls_and_silent_workers_show_but_idle_workers_reject() {
        let t0 = Instant::now();
        let mut window = Window::start(t0, 0, &[true, true]);
        for s in 1..=10u32 {
            let at = t0 + SECOND * s;
            if s != 3 {
                window.complete(reply(0, at));
            }
            // Bucket 3 moves no bytes while both workers wait.
            let wire = 1_000 * u64::from(if s >= 3 { s - 1 } else { s });
            window.tick(at, wire, &[true, true]);
        }
        let report = window.finish();
        assert_eq!(report.rejection, Some(Rejection::IdleWorkers(1)));
        assert_eq!(report.speed(), Err(Rejection::IdleWorkers(1)));
        assert!(report.unstable());
        assert!(report.buckets[2].stalled);
        assert_eq!(report.buckets.iter().filter(|b| b.stalled).count(), 1);
        assert_eq!(report.workers[0].silent_buckets, 1);
        assert_eq!(report.workers[1].silent_buckets, 10);
        assert_eq!(report.workers[1].longest_silence, SECOND * 10);
    }

    #[test]
    fn an_unfinished_or_inconsistent_window_gives_no_speed() {
        let t0 = Instant::now();
        let mut early = Window::start(t0, 0, &[true]);
        early.tick(t0 + SECOND, 1_000, &[true]);
        assert_eq!(early.finish().rejection, Some(Rejection::Incomplete));

        let mut quiet = Window::start(t0, 0, &[true]);
        quiet.complete(reply(0, t0 + SECOND));
        quiet.tick(t0 + MEASURED, 0, &[true]);
        assert_eq!(quiet.finish().rejection, Some(Rejection::NoWireProgress));

        let mut backwards = Window::start(t0, 5_000, &[true]);
        assert_eq!(backwards.tick(t0 + SECOND, 4_000, &[true]), Tick::Done);
        assert_eq!(
            backwards.finish().rejection,
            Some(Rejection::Inconsistent("the byte counter went backwards"))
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
