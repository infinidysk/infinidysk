//! Real delays for the file host.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use tokio::time::Instant;

/// How far a pace may fall behind before it stops catching up. It hides the timer's
/// millisecond steps without letting an idle connection save up a burst.
const SLACK: Duration = Duration::from_millis(20);

/// How fast the file host is. The default is as fast as the machine allows. Rates are
/// bytes per second, and the clock is always the real one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Speed {
    /// Milliseconds from the request to the response head.
    pub first_byte_ms: u64,
    /// Up to this many milliseconds more, different for each response.
    pub jitter_ms: u64,
    /// The rate of one connection.
    pub per_connection: Option<u64>,
    /// The rate of all connections together.
    pub total: Option<u64>,
    /// A pause after every so many bytes of a response.
    pub stall: Option<Stall>,
}

/// A pause that repeats within one response.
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
        let cost = Duration::from_nanos(bytes.saturating_mul(1_000_000_000) / rate.max(1));
        let floor = Instant::now()
            .checked_sub(SLACK)
            .unwrap_or_else(Instant::now);
        let mut next = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let due = (*next).max(floor) + cost;
        *next = due;
        due
    }
}
