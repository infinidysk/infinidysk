use std::pin::pin;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::{Instant, timeout_at};

/// Bytes a reader may get ahead of the limit, as time at the limited rate.
const BURST: Duration = Duration::from_millis(250);
/// How far ahead of now the limit may be paid when a [`Lane::Yield`] reader takes its
/// turn: enough that yielding readers alone keep the limit busy between their timer
/// wakeups, small next to [`BURST`], so a normal reader arriving then is not held.
const YIELD_LEAD: Duration = Duration::from_millis(25);
/// While normal readers keep the limit busy, allow one yielding chunk per
/// interval across the whole pool.
const YIELD_STARVE: Duration = Duration::from_secs(1);

/// How a reader's bytes queue on the limit. Both lanes pay the same limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    /// In turn with every other reader, with the full burst.
    Normal,
    /// Behind normal readers: its bytes join the queue only once it is nearly paid off,
    /// or after [`YIELD_STARVE`] without a yielding turn.
    Yield,
}

/// One download speed limit shared by every provider connection it is attached to.
/// Attach with [`Endpoint::with_bandwidth`](crate::Endpoint::with_bandwidth).
#[derive(Debug)]
pub struct Bandwidth {
    /// Bytes per second; 0 for no limit.
    rate: AtomicU64,
    clock: Mutex<Clock>,
    changed: Notify,
}

#[derive(Debug)]
struct Clock {
    /// When the bytes taken so far are paid off at `rate`.
    paid_at: Instant,
    /// When a [`Lane::Yield`] reader last took its turn.
    yielded_at: Instant,
}

/// What a reader waits for.
enum Wait {
    /// Nothing: its bytes are queued and fit the burst.
    Done,
    /// Its bytes are queued; until they fit the burst.
    Paid(Instant),
    /// Its turn, as a yielding reader; its bytes are not queued yet.
    Turn(Instant),
}

impl Clock {
    /// Queues bytes costing `cost` at `now`, unless a yielding reader must wait for its
    /// turn first.
    fn queue(&mut self, cost: Duration, lane: Lane, now: Instant) -> Wait {
        let starved = self.yielded_at + YIELD_STARVE;
        if lane == Lane::Yield {
            if self.paid_at > now + YIELD_LEAD && now < starved {
                let lead = self.paid_at.checked_sub(YIELD_LEAD).unwrap_or(now);
                return Wait::Turn(lead.min(starved));
            }
            self.yielded_at = now;
        }
        self.paid_at = self.paid_at.max(now) + cost;
        match self.paid_at.checked_sub(BURST) {
            Some(ready) if ready > now => Wait::Paid(ready),
            _ => Wait::Done,
        }
    }
}

impl Bandwidth {
    #[must_use]
    pub fn new(bytes_per_s: Option<u64>) -> Self {
        let now = Instant::now();
        Self {
            rate: AtomicU64::new(bytes_per_s.unwrap_or(0)),
            clock: Mutex::new(Clock {
                paid_at: now,
                yielded_at: now,
            }),
            changed: Notify::new(),
        }
    }

    /// Applies at once, also to readers already waiting.
    pub fn set_limit(&self, bytes_per_s: Option<u64>) {
        let rate = bytes_per_s.unwrap_or(0);
        if self.rate.swap(rate, Ordering::Relaxed) != rate {
            self.clock
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .paid_at = Instant::now();
            self.changed.notify_waiters();
        }
    }

    /// Whether a download rate limit is currently active.
    pub(crate) fn is_limited(&self) -> bool {
        self.rate.load(Ordering::Relaxed) != 0
    }

    /// Waits until `bytes` already read fit under the limit. Normal readers queue in
    /// order; a [`Lane::Yield`] reader queues behind them, waking immediately if `wake`
    /// notifies that its socket was promoted to [`Lane::Normal`].
    pub(crate) async fn take(&self, bytes: u64, lane: impl Fn() -> Lane, wake: Option<&Notify>) {
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let rate = self.rate.load(Ordering::Relaxed);
            if rate == 0 {
                return;
            }
            let nanos = u128::from(bytes) * 1_000_000_000 / u128::from(rate);
            let cost = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
            // Playback can queue behind this reply while it waits for a turn.
            // Recheck before queuing the bytes. Once queued they stay charged.
            let mut lane_now = lane();
            let wake_fut = match wake {
                Some(w) if lane_now == Lane::Yield => Some(w.notified()),
                _ => None,
            };
            let mut wake_fut = pin!(wake_fut);
            if let Some(promoted) = wake_fut.as_mut().as_pin_mut() {
                promoted.enable();
                lane_now = lane();
            }
            let wait = self
                .clock
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .queue(cost, lane_now, Instant::now());
            match wait {
                Wait::Done => return,
                // A new limit forgives the debt; take again at the new rate.
                Wait::Paid(ready) => {
                    if timeout_at(ready, changed).await.is_err() {
                        return;
                    }
                }
                Wait::Turn(at) => {
                    if let Some(promoted) = wake_fut.as_pin_mut() {
                        tokio::select! {
                            biased;
                            () = promoted => {}
                            _ = timeout_at(at, changed) => {}
                        }
                    } else {
                        let _ = timeout_at(at, changed).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Takes `chunk` bytes `count` times in `lane`, as one connection reading a reply.
    async fn read(limit: Arc<Bandwidth>, lane: Lane, chunk: u64, count: usize) -> Instant {
        for _ in 0..count {
            limit.take(chunk, || lane, None).await;
        }
        Instant::now()
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_drain_pays_in_turn_once_playback_needs_its_socket() {
        let limit = Bandwidth::new(Some(1_000_000));
        limit.take(100_000, || Lane::Normal, None).await;
        let start = Instant::now();
        let wanted = std::cell::Cell::new(false);
        let wake = Notify::new();
        let drain = limit.take(
            10_000,
            || {
                if wanted.get() {
                    Lane::Normal
                } else {
                    Lane::Yield
                }
            },
            Some(&wake),
        );
        let playback = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            wanted.set(true);
            wake.notify_waiters();
            limit.take(100_000, || Lane::Normal, None).await;
        };
        tokio::join!(biased; drain, playback);
        // Waking immediately on promotion lets the drain pay within the burst at 10 ms
        // instead of waiting for the lead (75 ms) or starve (1 s) timer.
        assert!(start.elapsed() < Duration::from_millis(25));
    }

    #[tokio::test(start_paused = true)]
    async fn promoting_a_starved_yield_reader_wakes_it_before_the_starve_timer() {
        // 1 MB/s: saturate the burst (300 ms ahead), so a Yield reader waits for
        // YIELD_STARVE (1 s) unless explicitly promoted.
        let limit = Arc::new(Bandwidth::new(Some(1_000_000)));
        limit.take(300_000, || Lane::Normal, None).await;
        let start = Instant::now();
        let wanted = std::cell::Cell::new(false);
        let wake = Notify::new();
        let drain = async {
            limit
                .take(
                    10_000,
                    || {
                        if wanted.get() {
                            Lane::Normal
                        } else {
                            Lane::Yield
                        }
                    },
                    Some(&wake),
                )
                .await;
            start.elapsed()
        };
        let promote = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            wanted.set(true);
            wake.notify_waiters();
        };
        let (elapsed, ()) = tokio::join!(biased; drain, promote);
        // 300 ms + 10 ms - 250 ms burst = 60 ms, far below the 1 s YIELD_STARVE timer.
        assert!(elapsed < Duration::from_millis(100), "woke in {elapsed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn yielding_readers_wait_behind_normal_ones_and_still_move() {
        // 1 MB/s; 100 kB chunks cost 100 ms each.
        let limit = Arc::new(Bandwidth::new(Some(1_000_000)));
        let start = Instant::now();
        let normal = tokio::spawn(read(Arc::clone(&limit), Lane::Normal, 100_000, 20));
        let yielding: Vec<_> = (0..4)
            .map(|_| tokio::spawn(read(Arc::clone(&limit), Lane::Yield, 100_000, 5)))
            .collect();
        let normal = normal.await.unwrap() - start;
        // 2 MB alone is 1.75 s past the burst; at most one yielding chunk per second
        // joins it.
        assert!(
            normal <= Duration::from_millis(1_750 + 2 * 100 + 10),
            "normal reader took {normal:?}"
        );
        let mut last = start;
        for task in yielding {
            last = last.max(task.await.unwrap());
        }
        // The yielding 2 MB follows at the full rate, never above it.
        let total = last - start;
        assert!(
            total >= Duration::from_millis(3_750) && total <= Duration::from_millis(4_100),
            "both lanes together took {total:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn yielding_readers_alone_use_the_full_rate() {
        let limit = Arc::new(Bandwidth::new(Some(1_000_000)));
        let start = Instant::now();
        let tasks: Vec<_> = (0..8)
            .map(|_| tokio::spawn(read(Arc::clone(&limit), Lane::Yield, 125_000, 4)))
            .collect();
        let mut last = start;
        for task in tasks {
            last = last.max(task.await.unwrap());
        }
        // 4 MB at 1 MB/s: the last chunk is taken once the clock is within the lead.
        let total = last - start;
        assert!(
            total >= Duration::from_millis(3_800) && total <= Duration::from_millis(4_000),
            "took {total:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_normal_reader_arriving_behind_yielding_ones_is_not_held() {
        let limit = Arc::new(Bandwidth::new(Some(1_000_000)));
        let busy: Vec<_> = (0..8)
            .map(|_| tokio::spawn(read(Arc::clone(&limit), Lane::Yield, 125_000, 40)))
            .collect();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let start = Instant::now();
        limit.take(100_000, || Lane::Normal, None).await;
        assert_eq!(Instant::now(), start, "within the burst at once");
        // Then it pays at the full rate: its own 1.1 MB, behind at most the lead, one
        // yielding chunk queued before it and one starved turn, less the burst.
        let done = read(Arc::clone(&limit), Lane::Normal, 100_000, 10).await - start;
        assert!(
            done <= Duration::from_millis(1_100 + 25 + 125 + 125 - 250 + 10),
            "took {done:?}"
        );
        for task in busy {
            task.abort();
        }
    }
}
