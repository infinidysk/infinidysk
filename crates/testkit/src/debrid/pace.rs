//! Speeds and limits.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use tokio::time::{Instant, sleep_until};

use super::Service;

pub(super) const MIB: u64 = 1 << 20;

/// How far a pace may fall behind and still catch up. It hides the timer's millisecond
/// steps. After a longer pause the pace starts anew, so waiting never earns a burst.
const SLACK: Duration = Duration::from_millis(20);

/// How fast the file host is. The default is as fast as the machine allows. Rates are
/// bytes per second, and the clock is always the real one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Speed {
    /// Milliseconds the first request on a new connection waits in addition.
    pub connect_ms: u64,
    /// Milliseconds from the request to the response head.
    pub first_byte_ms: u64,
    /// Milliseconds the first MiB of a response takes at least.
    pub first_mib_ms: u64,
    /// Up to this many milliseconds more, different for each response.
    pub jitter_ms: u64,
    /// The rate of one connection.
    pub per_connection: Option<u64>,
    /// The rate of all connections together.
    pub total: Option<u64>,
    /// Pauses that no way of reading avoids.
    pub stall: Option<Stall>,
}

impl Speed {
    /// What others measured in December 2026 with ranged requests. Do not compare range
    /// sizes at `TorBox` with it: four connections with ranges of 8 MiB reach about 65 MB/s
    /// here and 105 MB/s in the published figures.
    // MODEL: a new connection costs about three round trips.
    #[must_use]
    pub fn measured(service: Service) -> Self {
        let torbox = service == Service::TorBox;
        Self {
            connect_ms: 100,
            first_byte_ms: if torbox { 35 } else { 460 },
            first_mib_ms: if torbox { 185 } else { 915 },
            per_connection: Some(if torbox { 36_000_000 } else { 66_000_000 }),
            total: Some(if torbox { 105_000_000 } else { 185_000_000 }),
            ..Self::default()
        }
    }

    /// The rate of one connection after `done` bytes of a response.
    pub(super) fn of_connection(&self, done: u64) -> Option<u64> {
        let slow = (done < MIB && self.first_mib_ms > 0).then(|| MIB * 1000 / self.first_mib_ms);
        slow.into_iter().chain(self.per_connection).min()
    }
}

/// A pause at every multiple of `every_bytes` in the file, however it is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct Stall {
    pub every_bytes: u64,
    pub millis: u64,
}

/// Hands out sending times at a fixed rate.
#[derive(Clone, Debug)]
pub(super) struct Pace(Arc<Mutex<Instant>>);

impl Pace {
    pub(super) fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    /// Books the time that `bytes` take at `rate`.
    pub(super) fn book(&self, bytes: u64, rate: u64) -> Booking {
        let cost = Duration::from_nanos(bytes.saturating_mul(1_000_000_000) / rate.max(1));
        let now = Instant::now();
        let mut next = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let start = if *next + SLACK < now { now } else { *next };
        *next = start + cost;
        Booking {
            pace: self.clone(),
            due: *next,
            cost,
        }
    }
}

/// Time booked on a [`Pace`]. Dropped early, it gives back what has not passed.
pub(super) struct Booking {
    pace: Pace,
    due: Instant,
    cost: Duration,
}

impl Booking {
    /// Waits until the bytes may go out.
    pub(super) async fn wait(self) {
        sleep_until(self.due).await;
    }
}

impl Drop for Booking {
    fn drop(&mut self) {
        let left = self.due.saturating_duration_since(Instant::now());
        let mut next = self.pace.0.lock().unwrap_or_else(PoisonError::into_inner);
        *next = next.checked_sub(left.min(self.cost)).unwrap_or(*next);
    }
}

/// Counts requests over the last `period`.
#[derive(Clone, Debug)]
pub(super) struct Window {
    pub(super) limit: usize,
    pub(super) period: Duration,
    /// Real-Debrid documents that refused requests count as well.
    refused_count: bool,
    hits: VecDeque<Duration>,
}

impl Window {
    pub(super) fn new(limit: usize, period: Duration, refused_count: bool) -> Self {
        Self {
            limit,
            period,
            refused_count,
            hits: VecDeque::new(),
        }
    }

    /// Counts a request. False when there was no place for it.
    pub(super) fn hit(&mut self, now: Duration) -> bool {
        while self.hits.front().is_some_and(|&at| at + self.period <= now) {
            self.hits.pop_front();
        }
        let free = self.hits.len() < self.limit;
        if free || self.refused_count {
            self.hits.push_back(now);
        }
        free
    }

    /// How long until the next place is free, or until the window ends when some are.
    pub(super) fn wait(&self, now: Duration) -> Duration {
        let first = self.hits.len().saturating_sub(self.limit);
        let hit = self.hits.get(first);
        hit.map_or(self.period, |&at| (at + self.period).saturating_sub(now))
    }

    pub(super) fn left(&self) -> usize {
        self.limit.saturating_sub(self.hits.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn refused_requests_keep_a_strict_limit_closed() {
        let mut strict = Window::new(2, 10 * SECOND, true);
        let mut fair = Window::new(2, 10 * SECOND, false);
        for (window, wait) in [(&mut strict, 7 * SECOND), (&mut fair, 6 * SECOND)] {
            assert!(window.hit(Duration::ZERO));
            assert!(window.hit(SECOND));
            assert!(!window.hit(4 * SECOND));
            assert_eq!(window.wait(4 * SECOND), wait);
        }
        // The first two requests have left the period. Only the refused one can still count.
        assert!(fair.hit(11 * SECOND) && fair.hit(11 * SECOND));
        assert!(strict.hit(11 * SECOND) && !strict.hit(11 * SECOND));
    }

    #[tokio::test(start_paused = true)]
    async fn pauses_earn_nothing_and_time_left_comes_back() {
        let pace = Pace::new();
        let started = Instant::now();
        pace.book(100, 1_000).wait().await;
        tokio::time::advance(SECOND).await;
        pace.book(100, 1_000).wait().await;
        assert_eq!(
            started.elapsed(),
            Duration::from_millis(1_200),
            "a pause is no credit"
        );
        // The first one leaves after 40 of its 100 ms.
        let (left, _other) = (pace.book(100, 1_000), pace.book(100, 1_000));
        tokio::time::advance(Duration::from_millis(40)).await;
        drop(left);
        pace.book(100, 1_000).wait().await;
        assert_eq!(started.elapsed(), Duration::from_millis(1_440));
    }
}
