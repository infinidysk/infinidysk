//! One memory limit for the read-ahead of every open hosted file.

use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

/// Bytes that read-ahead may hold. A reader that holds them without reading (an idle
/// handle) can slow the read-ahead of others but never a read that waits, because only
/// read-ahead asks here.
#[derive(Debug)]
pub(crate) struct Memory {
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Debug, Default)]
struct State {
    limit: u64,
    held: u64,
    /// Waiters by arrival.
    queue: Vec<Waiter>,
    arrivals: u64,
}

#[derive(Debug)]
struct Waiter {
    arrival: u64,
    /// What its open file holds already.
    holds: Holds,
}

/// The bytes of one [`Lease`], for as long as they change.
pub(crate) type Holds = Arc<AtomicU64>;

impl State {
    /// Whose turn it is, and what it holds. That is whoever holds the least, so that the
    /// shares become equal. Among equals the first one, and nobody overtakes it with a
    /// smaller request.
    fn first(&self) -> Option<(u64, u64)> {
        let waiters = self.queue.iter();
        let waiters = waiters.map(|w| (w.holds.load(Ordering::Relaxed), w.arrival));
        waiters.min()
    }

    fn take(&mut self, bytes: u64) -> bool {
        let fits = self.held + bytes <= self.limit;
        if fits {
            self.held += bytes;
        }
        fits
    }
}

impl Memory {
    pub(crate) fn new(limit: u64) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                limit,
                ..State::default()
            }),
            changed: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the limit. Bytes already held above it stay until their readers let go.
    pub(crate) fn set_limit(&self, limit: u64) {
        self.lock().limit = limit;
        self.changed.notify_waiters();
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> u64 {
        self.lock().held
    }

    /// Up to `bytes`, whatever is free now. For a read that waits, so it goes before every
    /// waiter.
    pub(crate) fn take_some(self: &Arc<Self>, bytes: u64) -> Lease {
        let mut state = self.lock();
        let bytes = bytes.min(state.limit.saturating_sub(state.held));
        state.held += bytes;
        drop(state);
        self.lease(bytes)
    }

    /// `bytes`, if they are free now and nobody waits for them.
    pub(crate) fn try_take(self: &Arc<Self>, bytes: u64) -> Option<Lease> {
        let mut state = self.lock();
        (state.queue.is_empty() && state.take(bytes)).then(|| self.lease(bytes))
    }

    /// Waits for `bytes`, or for the whole limit where that is less, on behalf of the open
    /// file that `holds` this much.
    pub(crate) async fn take(self: &Arc<Self>, bytes: u64, holds: &Holds) -> Lease {
        let place = Place::new(self, holds);
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            {
                let mut state = self.lock();
                let bytes = bytes.min(state.limit);
                if state
                    .first()
                    .is_some_and(|(_, arrival)| arrival == place.arrival)
                    && bytes > 0
                    && state.take(bytes)
                {
                    return self.lease(bytes);
                }
            }
            changed.await;
        }
    }

    /// The least that an open file holds which waits for more.
    pub(crate) fn least(&self) -> Option<u64> {
        self.lock().first().map(|(holds, _)| holds)
    }

    /// Whether somebody waits for memory.
    pub(crate) fn is_wanted(&self) -> bool {
        !self.lock().queue.is_empty()
    }

    /// Completes once somebody waits for memory.
    pub(crate) async fn wanted(&self) {
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            if self.is_wanted() {
                return;
            }
            changed.await;
        }
    }

    fn lease(self: &Arc<Self>, bytes: u64) -> Lease {
        Lease {
            memory: Arc::clone(self),
            bytes: Arc::new(AtomicU64::new(bytes)),
        }
    }
}

/// A place in the queue, given up on drop.
struct Place<'a> {
    memory: &'a Memory,
    arrival: u64,
}

impl<'a> Place<'a> {
    fn new(memory: &'a Memory, holds: &Holds) -> Self {
        let mut state = memory.lock();
        state.arrivals += 1;
        let arrival = state.arrivals;
        state.queue.push(Waiter {
            arrival,
            holds: Arc::clone(holds),
        });
        drop(state);
        memory.changed.notify_waiters();
        Self { memory, arrival }
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut state = self.memory.lock();
        state.queue.retain(|waiter| waiter.arrival != self.arrival);
        drop(state);
        self.memory.changed.notify_waiters();
    }
}

/// Bytes held until dropped.
#[derive(Debug)]
pub(crate) struct Lease {
    memory: Arc<Memory>,
    bytes: Holds,
}

impl Lease {
    /// Holding nothing.
    pub(crate) fn none(memory: &Arc<Memory>) -> Self {
        memory.lease(0)
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn holds(&self) -> Holds {
        Arc::clone(&self.bytes)
    }

    pub(crate) fn add(&mut self, mut other: Self) {
        let more = std::mem::take(&mut other.bytes).load(Ordering::Relaxed);
        self.bytes.fetch_add(more, Ordering::Relaxed);
    }

    /// Gives back everything above `bytes`.
    pub(crate) fn shrink(&mut self, bytes: u64) {
        let excess = self.bytes().saturating_sub(bytes);
        if excess > 0 {
            self.bytes.store(bytes, Ordering::Relaxed);
            self.memory.lock().held -= excess;
            self.memory.changed.notify_waiters();
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.shrink(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    const SOON: Duration = Duration::from_millis(50);

    #[tokio::test(start_paused = true)]
    async fn waiters_go_in_order_and_give_up_cleanly() {
        let memory = Memory::new(10);
        let mut held = memory.try_take(8).unwrap();
        assert!(memory.try_take(3).is_none());

        assert!(!memory.is_wanted());
        let first = tokio::spawn({
            let memory = Arc::clone(&memory);
            async move { memory.take(9, &Holds::default()).await }
        });
        tokio::task::yield_now().await;
        memory.wanted().await;
        assert!(memory.try_take(1).is_none(), "someone came first");
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());

        let second = timeout(SOON, memory.take(2, &Holds::default()))
            .await
            .unwrap();
        held.shrink(5);
        assert_eq!((held.bytes(), memory.held()), (5, 7));
        drop((held, second));
        assert_eq!(memory.held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn whoever_holds_the_least_goes_first() {
        let memory = Memory::new(10);
        let (mut rich, mut poor) = (memory.take_some(8), memory.take_some(2));
        let wait = |holds: Holds| {
            let memory = Arc::clone(&memory);
            async move { memory.take(1, &holds).await }
        };
        for _ in 0..3 {
            let (mut first, mut second) = (pin!(wait(rich.holds())), pin!(wait(poor.holds())));
            assert!(timeout(SOON, &mut first).await.is_err());
            assert!(timeout(SOON, &mut second).await.is_err());
            rich.shrink(rich.bytes() - 1);
            assert!(timeout(SOON, &mut first).await.is_err());
            poor.add(second.await);
        }
        assert_eq!((rich.bytes(), poor.bytes()), (5, 5));
    }

    #[test]
    fn a_waiting_read_takes_what_is_left() {
        let memory = Memory::new(10);
        let held = memory.try_take(8).unwrap();
        let some = memory.take_some(5);
        assert_eq!((some.bytes(), memory.take_some(5).bytes()), (2, 0));
        drop((held, some));
        memory.set_limit(3);
        assert_eq!(memory.take_some(5).bytes(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_limit_applies_to_waiters_and_new_requests() {
        let memory = Memory::new(0);
        assert_eq!(memory.take_some(1).bytes(), 0);
        assert!(
            timeout(SOON, memory.take(4, &Holds::default()))
                .await
                .is_err()
        );
        let waiter = tokio::spawn({
            let memory = Arc::clone(&memory);
            async move { memory.take(4, &Holds::default()).await }
        });
        tokio::task::yield_now().await;
        memory.set_limit(4);
        let lease = waiter.await.unwrap();
        memory.set_limit(2);
        assert!(memory.try_take(1).is_none());
        drop(lease);
        assert!(memory.try_take(2).is_some());
        // A limit below the request is no reason to wait for ever.
        assert_eq!(memory.take(4, &Holds::default()).await.bytes(), 2);
    }
}
