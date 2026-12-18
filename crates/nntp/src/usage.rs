use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

use crate::{Body, Error, MAX_DECODED_LEN};

/// Bytes read from one provider's sockets, and the cap past which requests skip it.
/// Attach with [`Endpoint::with_usage`](crate::Endpoint::with_usage).
#[derive(Debug, Default)]
pub struct Usage {
    used: AtomicU64,
    /// 0 for no cap.
    cap: AtomicU64,
    /// Also counts every byte added here; see [`within`](Self::within).
    parent: Option<Arc<Self>>,
}

impl Usage {
    /// Counts its own bytes and adds each to `parent` too; used up when `parent` is.
    /// For a caller that needs the bytes of its own connections only, while they still
    /// count against the provider's quota.
    #[must_use]
    pub fn within(parent: Arc<Self>) -> Self {
        Self {
            parent: Some(parent),
            ..Self::default()
        }
    }

    pub(crate) fn add(&self, bytes: u64) {
        // A parent's increment publishes the preceding charge to its child meter.
        self.used.fetch_add(bytes, Ordering::Release);
        if let Some(parent) = &self.parent {
            parent.add(bytes);
        }
    }

    /// Bytes counted here. If a child meter added bytes to this counter, reading
    /// the child after observing that charge here includes the child's increment.
    #[must_use]
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    pub fn set_used(&self, bytes: u64) {
        self.used.store(bytes, Ordering::Relaxed);
    }

    #[must_use]
    pub fn cap(&self) -> Option<u64> {
        Some(self.cap.load(Ordering::Relaxed)).filter(|&cap| cap > 0)
    }

    pub fn set_cap(&self, cap: Option<u64>) {
        self.cap.store(cap.unwrap_or(0), Ordering::Relaxed);
    }

    /// Checked before each request, so requests in flight may overshoot the cap a little.
    #[must_use]
    pub fn exhausted(&self) -> bool {
        self.cap().is_some_and(|cap| self.used() >= cap)
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.exhausted())
    }
}

/// Estimated provider bytes of a delivered body: yEnc escapes and line breaks add a few
/// percent in practice (1/16 here), plus the status and yEnc header lines.
pub(crate) const fn wire_estimate(decoded: usize) -> u64 {
    let decoded = decoded as u64;
    decoded + decoded / 16 + 1024
}

/// Provider bytes one run may read, shared by every request that carries it (see
/// [`Client::provider_body_within`](crate::Client::provider_body_within)). Requests
/// without it, such as playback, never touch it. Provider caps still apply.
///
/// Every transfer, retries and other providers included, reserves a maximum-sized
/// article before it starts, so charges never exceed the budget, in flight or not. A
/// delivered body then costs its estimated wire bytes, a clean miss nothing, and a
/// failed, partial or abandoned transfer its whole reservation. A request that finds
/// too little left waits for the run's transfers in flight to settle, and fails with
/// [`Error::BudgetSpent`] once none is left to settle.
// ponytail: a delivered body costs an estimate from its decoded length, not counted
// socket bytes; count each response's bytes in the connection reader if runs must
// match provider meters exactly.
#[derive(Debug)]
pub struct RunBudget {
    state: Mutex<RunState>,
    settled: Notify,
}

#[derive(Debug)]
struct RunState {
    /// Neither spent nor reserved.
    left: u64,
    spent: u64,
    /// Reservations not yet settled.
    held: usize,
}

impl RunBudget {
    /// What one transfer reserves before it starts: a maximum-sized article. A run
    /// stops once less than this is left, so a smaller budget reads nothing.
    pub const RESERVE: u64 = wire_estimate(MAX_DECODED_LEN);

    #[must_use]
    pub fn new(bytes: u64) -> Self {
        Self {
            state: Mutex::new(RunState {
                left: bytes,
                spent: 0,
                held: 0,
            }),
            settled: Notify::new(),
        }
    }

    /// Bytes charged by settled transfers. Final once the run's requests have ended.
    #[must_use]
    pub fn spent(&self) -> u64 {
        self.lock().spent
    }

    /// Bytes neither spent nor reserved by a transfer in flight.
    #[must_use]
    pub fn remaining(&self) -> u64 {
        self.lock().left
    }

    /// Whether no further transfer can start, now or after those in flight settle.
    #[must_use]
    pub fn exhausted(&self) -> bool {
        let state = self.lock();
        state
            .left
            .saturating_add(Self::RESERVE.saturating_mul(state.held as u64))
            < Self::RESERVE
    }

    fn lock(&self) -> MutexGuard<'_, RunState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserves one transfer, waiting while transfers in flight may still refund enough.
    /// `None` once nothing in flight is left to settle.
    pub(crate) async fn reserve(self: &Arc<Self>) -> Option<Charge> {
        loop {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            {
                let mut state = self.lock();
                if state.left >= Self::RESERVE {
                    state.left -= Self::RESERVE;
                    state.held += 1;
                    return Some(Charge {
                        budget: Arc::clone(self),
                        sent: false,
                        cost: None,
                    });
                }
                if state.held == 0 {
                    return None;
                }
            }
            settled.await;
        }
    }
}

/// One transfer's reservation. Settles exactly once, on drop: unsent it refunds
/// everything; sent and unanswered (an error or a caller that left) it costs the whole
/// reservation.
pub(crate) struct Charge {
    budget: Arc<RunBudget>,
    sent: bool,
    cost: Option<u64>,
}

impl Charge {
    /// The request is about to go out; from here on its bytes may be read.
    pub(crate) const fn send(&mut self) {
        self.sent = true;
    }

    /// Settles from the reply: a body's estimated bytes, nothing for a clean miss.
    pub(crate) fn settle(mut self, reply: Option<&Result<Option<Body>, Error>>) {
        self.cost = match reply {
            Some(Ok(Some(body))) => Some(wire_estimate(body.data.len())),
            Some(Ok(None) | Err(Error::NotFound)) => Some(0),
            _ => None,
        };
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let reserved = RunBudget::RESERVE;
        let full = if self.sent { reserved } else { 0 };
        let cost = self.cost.map_or(full, |cost| cost.min(reserved));
        {
            let mut state = self.budget.lock();
            state.left += reserved - cost;
            state.spent += cost;
            state.held -= 1;
        }
        self.budget.settled.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_usage_within_another_counts_into_both_and_stops_with_it() {
        let quota = Arc::new(Usage::default());
        quota.set_used(10_000);
        let own = Usage::within(Arc::clone(&quota));
        own.add(300);
        assert_eq!(own.used(), 300);
        assert_eq!(quota.used(), 10_300);

        // Other traffic on the parent, and a reset of it, never reach the child.
        quota.add(5_000);
        quota.set_used(0);
        own.add(200);
        assert_eq!(own.used(), 500);
        assert_eq!(quota.used(), 200);

        assert!(!own.exhausted());
        quota.set_cap(Some(200));
        assert!(own.exhausted());
        assert_eq!(own.cap(), None);
    }
}
