//! Speeds and limits.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use tokio::time::Instant;

use super::Service;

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
    /// Close to what others measured in December 2026: Real-Debrid takes 0.46 s to the
    /// response head and 1.4 s to the first MiB, then it is fast. `TorBox` starts quickly.
    /// Four connections reach about 105 and 95 MB/s with long ranges.
    // MODEL: one number for the start, because the slow first MiB is not modelled.
    #[must_use]
    pub fn measured(service: Service) -> Self {
        let torbox = service == Service::TorBox;
        Self {
            first_byte_ms: if torbox { 180 } else { 1_360 },
            per_connection: Some(if torbox { 26_000_000 } else { 68_000_000 }),
            total: Some(105_000_000),
            ..Self::default()
        }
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

    /// Books `bytes` at `rate` and returns when they may go out.
    pub(super) fn book(&self, bytes: u64, rate: u64) -> Instant {
        let now = Instant::now();
        let mut next = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let start = if *next + SLACK < now { now } else { *next };
        *next = start + cost(bytes, rate);
        *next
    }

    /// Gives back what was booked and never sent.
    pub(super) fn refund(&self, bytes: u64, rate: u64) {
        let mut next = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *next = next.checked_sub(cost(bytes, rate)).unwrap_or(*next);
    }
}

fn cost(bytes: u64, rate: u64) -> Duration {
    Duration::from_nanos(bytes.saturating_mul(1_000_000_000) / rate.max(1))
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

    /// Counts a request. An error says how long to wait for a free place.
    pub(super) fn hit(&mut self, now: Duration) -> Result<(), Duration> {
        while self.hits.front().is_some_and(|&at| at + self.period <= now) {
            self.hits.pop_front();
        }
        let free = self.hits.len() < self.limit;
        if free || self.refused_count {
            self.hits.push_back(now);
        }
        if free {
            return Ok(());
        }
        // A place is free once fewer than `limit` of the hits are left in the period.
        let blocking = self.hits.len().saturating_sub(self.limit);
        Err(self
            .hits
            .get(blocking)
            .map_or(self.period, |&at| (at + self.period).saturating_sub(now)))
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
            assert!(window.hit(Duration::ZERO).is_ok());
            assert!(window.hit(SECOND).is_ok());
            assert_eq!(window.hit(4 * SECOND), Err(wait));
        }
        // The first two requests have left the period. Only the refused one can still count.
        assert!(fair.hit(11 * SECOND).is_ok());
        assert!(fair.hit(11 * SECOND).is_ok());
        assert!(strict.hit(11 * SECOND).is_ok());
        assert!(strict.hit(11 * SECOND).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn pauses_earn_nothing_and_refunds_come_back() {
        let pace = Pace::new();
        let wait = |bytes| pace.book(bytes, 1_000) - Instant::now();
        assert_eq!(wait(100), Duration::from_millis(100));
        tokio::time::advance(SECOND).await;
        assert_eq!(
            wait(100),
            Duration::from_millis(100),
            "a pause is no credit"
        );
        tokio::time::advance(Duration::from_millis(105)).await;
        assert_eq!(wait(100), Duration::from_millis(95), "a late timer is");
        pace.refund(100, 1_000);
        assert_eq!(wait(100), Duration::from_millis(95));
    }
}
