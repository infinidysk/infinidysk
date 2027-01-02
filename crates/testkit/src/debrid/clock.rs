use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use serde::Serializer;
use tokio::time::Instant;

/// The clock of a simulated service: real time plus whatever a test skipped. Provider
/// downloads, link expiry, cached answers and rate limits follow it. The speed of the
/// file host does not: bytes always take real time.
#[derive(Clone, Debug)]
pub(crate) struct Clock {
    started: Instant,
    /// Unix time in seconds when the service started.
    epoch: i64,
    skipped: Arc<Mutex<Duration>>,
}

impl Clock {
    pub(crate) fn start() -> Self {
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            started: Instant::now(),
            epoch: i64::try_from(unix.as_secs()).unwrap_or(i64::MAX),
            skipped: Arc::default(),
        }
    }

    /// Time since the service started.
    pub(crate) fn now(&self) -> Duration {
        self.started.elapsed() + *self.skipped.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn advance(&self, by: Duration) {
        *self.skipped.lock().unwrap_or_else(PoisonError::into_inner) += by;
    }

    /// Unix seconds of a moment on this clock.
    pub(crate) fn unix(&self, at: Duration) -> i64 {
        self.epoch
            .saturating_add(i64::try_from(at.as_secs()).unwrap_or(i64::MAX))
    }

    /// A moment as `TorBox` writes it: `2024-10-21T20:47:03Z`.
    pub(crate) fn utc(&self, at: Duration) -> String {
        format_unix(self.unix(at), "%Y-%m-%dT%H:%M:%SZ")
    }

    /// A moment as JavaScript's `date.toJSON` writes it, which is what Real-Debrid
    /// documents: `2024-10-21T20:47:03.000Z`.
    pub(crate) fn json_date(&self, at: Duration) -> String {
        format_unix(self.unix(at), "%Y-%m-%dT%H:%M:%S.000Z")
    }
}

/// Writes a time in the evidence as seconds.
pub(super) fn seconds<S: Serializer>(at: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(at.as_secs_f64())
}

fn format_unix(seconds: i64, format: &str) -> String {
    Timestamp::from_second(seconds)
        .unwrap_or(Timestamp::MAX)
        .strftime(format)
        .to_string()
}
