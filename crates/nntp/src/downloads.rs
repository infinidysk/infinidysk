use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::oneshot;

/// Request slots shared by every provider pool. A freed slot goes to the oldest waiting
/// playback request before any background (import, health) request, so imports never
/// make a stream wait behind them; requests already admitted run to completion.
#[derive(Debug)]
pub struct Downloads {
    lanes: Mutex<Lanes>,
}

type Waiter = (usize, oneshot::Sender<Permit>);

#[derive(Debug)]
struct Lanes {
    total: usize,
    free: usize,
    priority: VecDeque<Waiter>,
    urgent: VecDeque<Waiter>,
    background: VecDeque<Waiter>,
}

#[derive(Clone, Copy)]
enum Lane {
    Priority,
    Urgent,
    Background,
}

/// One admitted request holding `.1` slots; dropping it hands them to the next waiters.
#[derive(Debug)]
pub(crate) struct Permit(Option<Arc<Downloads>>, usize);

impl Permit {
    /// Slots this permit holds.
    pub(crate) const fn slots(&self) -> usize {
        self.1
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(owner) = self.0.take() {
            owner.release(self.1);
        }
    }
}

impl Downloads {
    #[must_use]
    pub fn new(permits: usize) -> Arc<Self> {
        Arc::new(Self {
            lanes: Mutex::new(Lanes {
                total: permits,
                free: permits,
                priority: VecDeque::new(),
                urgent: VecDeque::new(),
                background: VecDeque::new(),
            }),
        })
    }

    /// Slots nobody holds.
    #[must_use]
    pub fn available_permits(&self) -> usize {
        self.lock().free
    }

    /// Every slot, held or not.
    #[must_use]
    pub fn total_permits(&self) -> usize {
        self.lock().total
    }

    /// Whether [`Self::acquire_priority`] would admit this request right now. A snapshot,
    /// not a reservation.
    pub(crate) fn can_acquire_priority(&self, weight: usize) -> bool {
        let lanes = self.lock();
        let weight = weight.clamp(1, lanes.total.max(1));
        lanes.priority.is_empty() && lanes.free >= weight
    }

    /// Waits for `weight` slots (capped at the total); `urgent` waiters are served
    /// before every background one, each lane strictly in order.
    /// Cancel-safe: slots granted to a waiter that left are handed on.
    pub(crate) async fn acquire(self: &Arc<Self>, urgent: bool, weight: usize) -> Option<Permit> {
        let lane = if urgent {
            Lane::Urgent
        } else {
            Lane::Background
        };
        self.acquire_lane(lane, weight).await
    }

    /// Like [`acquire`](Self::acquire) for a playback hedge: served ahead of the urgent
    /// and background lanes so a rescue for a stalled head does not queue behind prefetch.
    /// Priority waiters are still served in arrival order among themselves.
    pub(crate) async fn acquire_priority(self: &Arc<Self>, weight: usize) -> Option<Permit> {
        self.acquire_lane(Lane::Priority, weight).await
    }

    async fn acquire_lane(self: &Arc<Self>, kind: Lane, weight: usize) -> Option<Permit> {
        let rx = {
            let mut lanes = self.lock();
            let weight = weight.clamp(1, lanes.total.max(1));
            let queued = match kind {
                Lane::Priority => !lanes.priority.is_empty(),
                Lane::Urgent => !lanes.priority.is_empty() || !lanes.urgent.is_empty(),
                Lane::Background => {
                    !lanes.priority.is_empty()
                        || !lanes.urgent.is_empty()
                        || !lanes.background.is_empty()
                }
            };
            if !queued && lanes.free >= weight {
                lanes.free -= weight;
                return Some(Permit(Some(Arc::clone(self)), weight));
            }
            let (tx, rx) = oneshot::channel();
            let lane = match kind {
                Lane::Priority => &mut lanes.priority,
                Lane::Urgent => &mut lanes.urgent,
                Lane::Background => &mut lanes.background,
            };
            // Amortised sweep of waiters that gave up.
            if lane.len() >= 64 && lane.len().is_power_of_two() {
                lane.retain(|(_, w)| !w.is_closed());
            }
            lane.push_back((weight, tx));
            drop(lanes);
            rx
        };
        rx.await.ok()
    }

    fn release(self: Arc<Self>, weight: usize) {
        let mut returned = weight;
        loop {
            let mut guard = self.lock();
            let Lanes {
                free,
                priority,
                urgent,
                background,
                ..
            } = &mut *guard;
            *free += returned;
            for lane in [&mut *priority, &mut *urgent, &mut *background] {
                while lane.front().is_some_and(|(_, w)| w.is_closed()) {
                    lane.pop_front();
                }
            }
            let lane = if !priority.is_empty() {
                priority
            } else if !urgent.is_empty() {
                urgent
            } else {
                background
            };
            match lane.front() {
                Some(&(next, _)) if next <= *free => *free -= next,
                _ => return,
            }
            let (next, waiter) = lane.pop_front().expect("front was just checked");
            drop(guard);
            returned = match waiter.send(Permit(Some(Arc::clone(&self)), next)) {
                Ok(()) => 0,
                // That waiter left; disarm so its slots are handed on here, not recursively.
                Err(mut permit) => {
                    permit.0 = None;
                    next
                }
            };
        }
    }

    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn streams_overtake_waiting_background_requests() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(false, 1).await;
        let background = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(false, 1).await }
        });
        tokio::task::yield_now().await;
        let abandoned = {
            let d = Arc::clone(&downloads);
            tokio::spawn(async move { d.acquire(true, 1).await })
        };
        tokio::task::yield_now().await;
        abandoned.abort();
        let _ = abandoned.await;
        let stream = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 1).await }
        });
        tokio::task::yield_now().await;

        drop(held);
        let stream = stream.await.unwrap();
        assert!(stream.is_some(), "the stream is served first");
        assert!(!background.is_finished());
        drop(stream);
        drop(background.await.unwrap());
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");
    }

    #[tokio::test]
    async fn a_heavy_waiter_is_not_overtaken_by_lighter_ones() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(true, 2).await;
        assert!(downloads.can_acquire_priority(1));
        assert!(!downloads.can_acquire_priority(4));
        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 9).await }
        });
        tokio::task::yield_now().await;
        let light = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(
            !light.is_finished(),
            "free slots wait for the older heavy request"
        );

        drop(held);
        let heavy = heavy.await.unwrap();
        assert_eq!(
            downloads.available_permits(),
            0,
            "weight is capped at the total"
        );
        drop(heavy);
        drop(light.await.unwrap());
        assert_eq!(downloads.available_permits(), 4, "no slot leaked");
        assert!(downloads.can_acquire_priority(9));
    }

    #[tokio::test]
    async fn priority_waiters_overtake_urgent_and_background_in_fifo_order() {
        let downloads = Downloads::new(1);
        let held = downloads.acquire(false, 1).await;

        let background = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(false, 1).await }
        });
        tokio::task::yield_now().await;
        let urgent = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 1).await }
        });
        tokio::task::yield_now().await;
        let first_priority = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire_priority(1).await }
        });
        tokio::task::yield_now().await;
        let second_priority = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire_priority(1).await }
        });
        tokio::task::yield_now().await;

        assert!(!downloads.can_acquire_priority(1));
        drop(held);

        let p1 = first_priority.await.unwrap();
        assert!(p1.is_some(), "oldest priority waiter runs first");
        assert!(!second_priority.is_finished());
        assert!(!urgent.is_finished());
        assert!(!background.is_finished());

        drop(p1);
        let p2 = second_priority.await.unwrap();
        assert!(p2.is_some(), "priority waiters are served in arrival order");
        assert!(!urgent.is_finished());
        assert!(!background.is_finished());

        drop(p2);
        let u = urgent.await.unwrap();
        assert!(u.is_some(), "urgent runs after priority");
        assert!(!background.is_finished());

        drop(u);
        drop(background.await.unwrap());
        assert_eq!(downloads.available_permits(), 1, "no slot leaked");
    }

    #[tokio::test]
    async fn priority_waiter_bypasses_queued_heavy_urgent_waiter() {
        let downloads = Downloads::new(4);
        let held = downloads.acquire(true, 2).await;

        let heavy = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 4).await }
        });
        tokio::task::yield_now().await;
        let regular = tokio::spawn({
            let d = Arc::clone(&downloads);
            async move { d.acquire(true, 1).await }
        });
        tokio::task::yield_now().await;
        assert!(!regular.is_finished());
        assert!(
            downloads.can_acquire_priority(1),
            "priority hedges see the free slot ahead of queued urgent waiters"
        );

        let hedge = downloads.acquire_priority(1).await;
        assert!(
            hedge.is_some(),
            "priority hedge takes a free slot ahead of queued urgent waiters"
        );
        assert_eq!(downloads.available_permits(), 1);
        assert!(!heavy.is_finished());

        drop(hedge);
        drop(held);
        let heavy = heavy.await.unwrap();
        assert!(heavy.is_some());
        drop(heavy);
        drop(regular.await.unwrap());
        assert_eq!(downloads.available_permits(), 4, "no slot leaked");
    }
}
