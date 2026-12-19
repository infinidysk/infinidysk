//! Tokio runtime load and scheduler lag, for Prometheus and support packs.
//!
//! Stable Tokio metrics only, so the release build needs no `tokio_unstable`. They tell
//! "playback waits on Usenet" from "Tokio cannot run the work". The [`Probe`] is a task
//! that sleeps [`PROBE_EVERY`] and records how late it runs. The [`Tracker`] keeps one
//! [`RuntimeSample`] per metrics sample for `status/runtime.json`.
//!
//! All of it reads the runtime the sampler runs in. In the release build that is the
//! primary runtime, one thread. NNTP shards on their own threads are other runtimes and
//! are not read.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::{RESOURCE_SAMPLES, SAMPLE_EVERY, family, ms};

/// How often the probe wakes.
pub(super) const PROBE_EVERY: Duration = Duration::from_millis(250);
/// Bucket i counts lags up to 1 ms << i (1 ms to 8.192 s); the last bucket the rest.
const LAG_BUCKETS: usize = 14;
/// A lag this long during playback is logged; it is the product's own stall threshold.
const OVERLOAD_LAG_MS: u64 = 1000;
const OVERLOAD_WARN_EVERY: Duration = Duration::from_mins(15);

const NOTES: &str = "Load of the primary Tokio runtime, one sample per 2 s. The release build \
    runs it on one thread (workers is 1); NNTP shards on their own threads are other \
    runtimes and are not counted. workers_busy_percent is the mean share of the interval \
    the worker threads spent running tasks, busiest_worker_percent the highest one (the \
    same number with one worker); null on the first sample or when the worker count \
    changed. Tokio publishes busy time when a worker parks or every 61 scheduler ticks, so \
    a value can come late and read over 100; values are not clamped. A busy share near 100 \
    with a low lag is a thread saturated with short polls. global_queue_depth counts ready \
    tasks woken from other threads (the blocking pool, NNTP shards); the queue of tasks \
    woken on a worker itself cannot be read. scheduler_lag_max_ms is how late a 250 ms \
    timer task ran at most since the previous sample; under about 2 ms is timer \
    granularity. It is null when that task did not run at all since the previous sample: \
    at start, or because the runtime ran it late, and then the next sample holds the lag. \
    It reads high when a task blocks the runtime thread in a long poll, when many ready \
    tasks run ahead of the timer task, or when the process is short of CPU (host load, \
    cgroup throttling, a paused container, memory reclaim or swap). With one thread the \
    timer task queues behind the other ready tasks, so the lag is close to what any woken \
    task waits; the sampler waits too, so the sample after a stall comes late and covers a \
    longer interval. With several workers a free worker runs the timer task first, so the \
    lag can read low while another worker is blocked.";

/// The scheduler-lag probe: how late a task woken by a timer runs.
#[derive(Default)]
pub(super) struct Probe {
    buckets: [AtomicU64; LAG_BUCKETS + 1],
    sum_us: AtomicU64,
    /// Largest lag since the sampler last took it, plus 1; 0 when none was recorded.
    max_us_plus_1: AtomicU64,
}

impl Probe {
    /// Sleeps [`PROBE_EVERY`] and records how late it woke, until `cancel`. Runs as its own
    /// task: inside the sampler, the sampler's own awaits would count as lag.
    pub(super) async fn run(&self, cancel: CancellationToken) {
        loop {
            // Tokio's clock, so a paused test clock gives no lag.
            let due = tokio::time::Instant::now() + PROBE_EVERY;
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep_until(due) => {}
            }
            self.record(due.elapsed());
        }
    }

    /// Relaxed: a scrape between two of these writes is off by one probe at most.
    fn record(&self, late: Duration) {
        let us = u64::try_from(late.as_micros()).unwrap_or(u64::MAX);
        let bucket = (0..LAG_BUCKETS)
            .find(|&i| us <= 1000 << i)
            .unwrap_or(LAG_BUCKETS);
        self.sum_us.fetch_add(us, Relaxed);
        self.buckets[bucket].fetch_add(1, Relaxed);
        self.max_us_plus_1.fetch_max(us.saturating_add(1), Relaxed);
    }

    /// Lags recorded since start.
    #[cfg(test)]
    fn count(&self) -> u64 {
        self.buckets.iter().map(|b| b.load(Relaxed)).sum()
    }

    /// The largest lag since the last call, `None` when the probe did not run since; for
    /// the sampler only.
    pub(super) fn take_max(&self) -> Option<Duration> {
        let us = self.max_us_plus_1.swap(0, Relaxed).checked_sub(1)?;
        Some(Duration::from_micros(us))
    }
}

/// Runtime numbers at one moment.
pub(super) struct Reading {
    workers: usize,
    alive_tasks: usize,
    global_queue_depth: usize,
    /// Busy time since start, per worker.
    busy: Vec<Duration>,
}

/// The runtime this runs in, or `None` outside one.
pub(super) fn read() -> Option<Reading> {
    let metrics = tokio::runtime::Handle::try_current().ok()?.metrics();
    let workers = metrics.num_workers();
    Some(Reading {
        workers,
        alive_tasks: metrics.num_alive_tasks(),
        global_queue_depth: metrics.global_queue_depth(),
        busy: (0..workers)
            .map(|i| metrics.worker_total_busy_duration(i))
            .collect(),
    })
}

/// Runtime load of one metrics sample, for support packs.
#[derive(Clone, Copy, Serialize)]
pub(super) struct RuntimeSample {
    /// When it was sampled, Unix milliseconds.
    pub(super) at: i64,
    pub(super) workers: usize,
    pub(super) alive_tasks: usize,
    pub(super) global_queue_depth: usize,
    /// Mean busy share of the workers since the previous sample; not clamped at 100.
    pub(super) workers_busy_percent: Option<u32>,
    pub(super) busiest_worker_percent: Option<u32>,
    /// The largest probe lag since the previous sample; `None` when the probe did not run.
    pub(super) scheduler_lag_max_ms: Option<u64>,
}

/// Runtime samples of the last 10 minutes.
#[derive(Default)]
pub(super) struct Tracker {
    /// Busy time per worker at the last sample.
    last: Option<(Instant, Vec<Duration>)>,
    /// Oldest first, capped at [`RESOURCE_SAMPLES`].
    samples: VecDeque<RuntimeSample>,
    /// When the overload warning was last logged.
    warned: Option<Instant>,
    /// Reads of samples with no lag yet. A probe the runtime ran late reports its lag
    /// one sample later, so the reads of that sample still count then.
    unseen_reads: usize,
}

impl Tracker {
    /// Keeps and returns the sample of `reading` taken at `now`.
    pub(super) fn sample(
        &mut self,
        reading: &Reading,
        lag_max: Option<Duration>,
        at: i64,
        now: Instant,
    ) -> RuntimeSample {
        let busy = self
            .last
            .replace((now, reading.busy.clone()))
            .filter(|(_, last)| last.len() == reading.busy.len())
            .and_then(|(then, last)| {
                let wall = now.saturating_duration_since(then).as_nanos();
                let deltas = reading
                    .busy
                    .iter()
                    .zip(&last)
                    .map(|(b, l)| b.saturating_sub(*l));
                let total: u128 = deltas.clone().map(|d| d.as_nanos()).sum();
                let busiest = deltas.max().unwrap_or_default().as_nanos();
                let percent = |busy: u128, wall: u128| {
                    (busy * 100)
                        .checked_div(wall)
                        .map(|p| u32::try_from(p).unwrap_or(u32::MAX))
                };
                Some((
                    percent(total, wall * last.len() as u128)?,
                    percent(busiest, wall)?,
                ))
            });
        let sample = RuntimeSample {
            at,
            workers: reading.workers,
            alive_tasks: reading.alive_tasks,
            global_queue_depth: reading.global_queue_depth,
            workers_busy_percent: busy.map(|b| b.0),
            busiest_worker_percent: busy.map(|b| b.1),
            scheduler_lag_max_ms: lag_max.map(ms),
        };
        if self.samples.len() == RESOURCE_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        sample
    }

    /// Whether to log that the runtime ran work late: a lag of [`OVERLOAD_LAG_MS`] or more
    /// in a sample with `reads` (open, or ended since the previous sample), at most once
    /// per [`OVERLOAD_WARN_EVERY`]. Reads of samples without a lag (the probe did not run
    /// yet) carry over to the next sample with one, which holds the late probe's lag.
    pub(super) fn overloaded(
        &mut self,
        sample: &RuntimeSample,
        reads: usize,
        now: Instant,
    ) -> bool {
        self.unseen_reads = self.unseen_reads.saturating_add(reads);
        let Some(lag) = sample.scheduler_lag_max_ms else {
            return false;
        };
        let reads = std::mem::take(&mut self.unseen_reads);
        if lag < OVERLOAD_LAG_MS || reads == 0 {
            return false;
        }
        if self
            .warned
            .is_some_and(|prev| now.saturating_duration_since(prev) < OVERLOAD_WARN_EVERY)
        {
            return false;
        }
        self.warned = Some(now);
        true
    }

    pub(super) fn history(&self) -> RuntimeHistory {
        RuntimeHistory {
            sample_every_ms: ms(SAMPLE_EVERY),
            probe_every_ms: ms(PROBE_EVERY),
            max_samples: RESOURCE_SAMPLES,
            notes: NOTES,
            samples: self.samples.iter().copied().collect(),
        }
    }
}

/// The last 10 minutes of runtime load.
#[derive(Serialize)]
pub(crate) struct RuntimeHistory {
    sample_every_ms: u64,
    probe_every_ms: u64,
    max_samples: usize,
    notes: &'static str,
    /// Oldest first; empty when the sampler runs outside a Tokio runtime.
    samples: Vec<RuntimeSample>,
}

/// Writes the runtime gauges (when `reading` is set) and the lag histogram.
pub(super) fn write_prometheus(out: &mut String, reading: Option<&Reading>, probe: &Probe) {
    if let Some(r) = reading {
        for (name, help, value) in [
            (
                "runtime_workers",
                "Worker threads of the primary Tokio runtime. NNTP shards on their own \
                 threads are not counted.",
                r.workers,
            ),
            (
                "runtime_alive_tasks",
                "Tasks of the primary Tokio runtime, spawned and not finished.",
                r.alive_tasks,
            ),
            (
                "runtime_global_queue_depth",
                "Ready tasks of the primary Tokio runtime that another thread woke. Tasks \
                 woken on a worker itself are not counted.",
                r.global_queue_depth,
            ),
        ] {
            family(out, name, "gauge", help);
            let _ = writeln!(out, "infinidysk_{name} {value}");
        }
        family(
            out,
            "runtime_worker_busy_seconds_total",
            "counter",
            "Time each worker thread of the primary Tokio runtime spent running tasks. \
             Published when the worker parks or every 61 scheduler ticks, so a long poll \
             shows when it ends.",
        );
        for (i, busy) in r.busy.iter().enumerate() {
            let _ = writeln!(
                out,
                "infinidysk_runtime_worker_busy_seconds_total{{worker=\"{i}\"}} {}",
                busy.as_secs_f64()
            );
        }
    }
    family(
        out,
        "runtime_scheduler_lag_seconds",
        "histogram",
        "How late a task woken by a 250 ms timer ran on the primary Tokio runtime. High: a \
         task blocked the runtime thread, many ready tasks ran ahead of it, or the process \
         was short of CPU.",
    );
    let mut seen = 0;
    for (i, bucket) in probe.buckets.iter().enumerate().take(LAG_BUCKETS) {
        seen += bucket.load(Relaxed);
        let le = f64::from(1_u32 << i) / 1e3;
        let _ = writeln!(
            out,
            "infinidysk_runtime_scheduler_lag_seconds_bucket{{le=\"{le}\"}} {seen}"
        );
    }
    let count = seen + probe.buckets[LAG_BUCKETS].load(Relaxed);
    let _ = writeln!(
        out,
        "infinidysk_runtime_scheduler_lag_seconds_bucket{{le=\"+Inf\"}} {count}\n\
         infinidysk_runtime_scheduler_lag_seconds_sum {}\n\
         infinidysk_runtime_scheduler_lag_seconds_count {count}",
        Duration::from_micros(probe.sum_us.load(Relaxed)).as_secs_f64()
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Condvar, Mutex};

    use super::*;

    /// Metric values by name and labels.
    fn parse(text: &str) -> HashMap<&str, &str> {
        text.lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.rsplit_once(' '))
            .collect()
    }

    /// Polls `done` until it holds or `within` passes.
    fn wait_for(within: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + within;
        while !done() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Counts this thread in, then waits (at most 5 s) until `all` have arrived.
    fn meet((arrived, changed): &(Mutex<usize>, Condvar), all: usize) {
        let mut guard = arrived.lock().unwrap();
        *guard += 1;
        changed.notify_all();
        let _met = changed
            .wait_timeout_while(guard, Duration::from_secs(5), |n| *n < all)
            .unwrap();
    }

    fn reading(busy: &[u64]) -> Reading {
        Reading {
            workers: busy.len(),
            alive_tasks: 7,
            global_queue_depth: 3,
            busy: busy.iter().copied().map(Duration::from_millis).collect(),
        }
    }

    #[test]
    fn lags_land_in_their_bucket_and_export_cumulative() {
        let probe = Probe::default();
        for late in [
            Duration::from_micros(500),
            Duration::from_millis(1),
            Duration::from_millis(3),
            Duration::from_secs(20),
        ] {
            probe.record(late);
        }
        let mut out = String::new();
        write_prometheus(&mut out, None, &probe);
        let lines = parse(&out);
        let bucket = |le: &str| {
            lines
                [format!("infinidysk_runtime_scheduler_lag_seconds_bucket{{le=\"{le}\"}}").as_str()]
        };
        assert_eq!(bucket("0.001"), "2");
        assert_eq!(bucket("0.002"), "2");
        assert_eq!(bucket("0.004"), "3");
        assert_eq!(bucket("8.192"), "3");
        assert_eq!(bucket("+Inf"), "4");
        assert_eq!(lines["infinidysk_runtime_scheduler_lag_seconds_count"], "4");
        let sum: f64 = lines["infinidysk_runtime_scheduler_lag_seconds_sum"]
            .parse()
            .unwrap();
        assert!((sum - 20.0045).abs() < 1e-9, "{sum}");
        assert!(
            !out.contains("infinidysk_runtime_workers"),
            "no runtime, no gauges"
        );
        assert_eq!(probe.count(), 4);
        assert_eq!(probe.take_max(), Some(Duration::from_secs(20)));
        assert_eq!(probe.take_max(), None, "taking resets it");
        probe.record(Duration::ZERO);
        assert_eq!(
            probe.take_max(),
            Some(Duration::ZERO),
            "on time is not unknown"
        );
    }

    #[test]
    fn busy_share_is_the_delta_between_samples() {
        let mut tracker = Tracker::default();
        let start = Instant::now();
        let lag = Some(Duration::from_millis(4));
        let first = tracker.sample(&reading(&[0, 500]), lag, 1, start);
        assert_eq!(first.workers_busy_percent, None, "no previous sample");
        assert_eq!(first.busiest_worker_percent, None);
        assert_eq!(first.scheduler_lag_max_ms, Some(4));
        assert_eq!(first.workers, 2);
        assert_eq!((first.alive_tasks, first.global_queue_depth), (7, 3));

        let later = start + Duration::from_secs(2);
        let second = tracker.sample(&reading(&[1000, 2500]), None, 2, later);
        assert_eq!(second.workers_busy_percent, Some(75));
        assert_eq!(second.busiest_worker_percent, Some(100));
        assert_eq!(second.scheduler_lag_max_ms, None, "the probe did not run");

        let same_time = tracker.sample(&reading(&[1000, 2600]), None, 3, later);
        assert_eq!(same_time.workers_busy_percent, None, "zero wall time");
        let fewer = tracker.sample(&reading(&[3000]), None, 4, later + Duration::from_secs(2));
        assert_eq!(fewer.workers_busy_percent, None, "the worker count changed");

        let mut now = later + Duration::from_secs(2);
        for at in (5..).take(RESOURCE_SAMPLES) {
            now += Duration::from_secs(2);
            tracker.sample(&reading(&[3000]), None, at, now);
        }
        let history = tracker.history();
        assert_eq!(history.samples.len(), RESOURCE_SAMPLES);
        assert_eq!(history.samples[0].at, 5, "the oldest four were dropped");
        assert_eq!(history.sample_every_ms, 2000);
        assert_eq!(history.probe_every_ms, 250);
    }

    #[test]
    fn overload_is_logged_once_per_interval() {
        let lagged = |ms: Option<u64>| RuntimeSample {
            at: 0,
            workers: 2,
            alive_tasks: 1,
            global_queue_depth: 0,
            workers_busy_percent: None,
            busiest_worker_percent: None,
            scheduler_lag_max_ms: ms,
        };
        let mut tracker = Tracker::default();
        let start = Instant::now();
        assert!(
            !tracker.overloaded(&lagged(Some(999)), 1, start),
            "under the threshold"
        );
        assert!(
            !tracker.overloaded(&lagged(Some(5000)), 0, start),
            "no read"
        );
        assert!(!tracker.overloaded(&lagged(None), 1, start), "no probe ran");
        assert!(
            tracker.overloaded(&lagged(Some(1000)), 0, start),
            "the late lag counts the reads of the sample before it"
        );
        let soon = start + OVERLOAD_WARN_EVERY.saturating_sub(Duration::from_secs(1));
        assert!(
            !tracker.overloaded(&lagged(Some(5000)), 3, soon),
            "logged already"
        );
        assert!(tracker.overloaded(&lagged(Some(1000)), 1, start + OVERLOAD_WARN_EVERY));
        let later = start + OVERLOAD_WARN_EVERY * 2;
        assert!(!tracker.overloaded(&lagged(None), 1, later), "no probe ran");
        assert!(!tracker.overloaded(&lagged(Some(10)), 0, later), "on time");
        assert!(
            !tracker.overloaded(&lagged(Some(5000)), 0, later),
            "a sample with a lag uses up the reads carried to it"
        );
    }

    #[test]
    fn a_blocked_runtime_delays_the_probe() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .unwrap();
        let probe = Arc::new(Probe::default());
        let cancel = CancellationToken::new();
        let task = rt.spawn({
            let (probe, cancel) = (Arc::clone(&probe), cancel.clone());
            async move { probe.run(cancel).await }
        });
        assert!(wait_for(Duration::from_secs(5), || probe.count() > 0));
        probe.take_max();

        // Both workers meet, then block: no worker can run the probe for 600 ms.
        let met = Arc::new((Mutex::new(0), Condvar::new()));
        let blockers: Vec<_> = (0..2)
            .map(|_| {
                let met = Arc::clone(&met);
                rt.spawn(async move {
                    meet(&met, 2);
                    std::thread::sleep(Duration::from_millis(600));
                })
            })
            .collect();
        assert!(
            wait_for(Duration::from_secs(5), || *met.0.lock().unwrap() == 2),
            "both workers took a blocker"
        );
        // The probe was due at most 250 ms after this and cannot run before 600 ms.
        let before = probe.count();
        rt.block_on(async {
            for blocker in blockers {
                blocker.await.unwrap();
            }
        });
        assert!(wait_for(Duration::from_secs(5), || probe.count() > before));
        let lag = probe.take_max();
        assert!(lag >= Some(Duration::from_millis(300)), "{lag:?}");

        cancel.cancel();
        rt.block_on(task).unwrap();
    }

    /// Waits (at most 5 s) until the probe has recorded more than `seen` lags.
    async fn probed(probe: &Probe, seen: u64) -> bool {
        let more = async {
            while probe.count() <= seen {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), more)
            .await
            .is_ok()
    }

    /// The release build runs the server on a runtime like this one: one thread.
    #[test]
    fn one_blocked_thread_delays_the_probe_and_counts_as_busy() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let probe = Arc::new(Probe::default());
            let cancel = CancellationToken::new();
            let task = tokio::spawn({
                let (probe, cancel) = (Arc::clone(&probe), cancel.clone());
                async move { probe.run(cancel).await }
            });
            assert!(probed(&probe, 0).await);
            probe.take_max();
            let (seen, before) = (probe.count(), read().unwrap());
            assert_eq!(before.workers, 1);

            // The probe is due at most 250 ms after this and cannot run before 600 ms.
            tokio::spawn(async { std::thread::sleep(Duration::from_millis(600)) })
                .await
                .unwrap();
            assert!(probed(&probe, seen).await);
            let lag = probe.take_max();
            assert!(lag >= Some(Duration::from_millis(300)), "{lag:?}");
            // Tokio published the blocked time before it ran the probe.
            let busy = read().unwrap().busy[0].saturating_sub(before.busy[0]);
            assert!(busy >= Duration::from_millis(500), "{busy:?}");

            cancel.cancel();
            task.await.unwrap();
        });
    }

    #[test]
    fn the_runtime_is_read_inside_tokio() {
        assert!(read().is_none(), "no runtime here");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        let reading = rt.block_on(async { read() }).unwrap();
        assert_eq!(reading.workers, 2);
        assert_eq!(reading.busy.len(), 2);
        let mut out = String::new();
        write_prometheus(&mut out, Some(&reading), &Probe::default());
        assert!(out.contains("\ninfinidysk_runtime_workers 2\n"), "{out}");
        assert!(out.contains("infinidysk_runtime_worker_busy_seconds_total{worker=\"1\"}"));
    }
}
