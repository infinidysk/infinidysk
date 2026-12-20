//! loom models of [`Demand`] lanes and links, and of cancelled permit waits.
//!
//! The models check how overlapping blockers move a queued waiter between lanes, how
//! dropping a `FollowGuard` races with `attach_leader_blocker` on an existing follow,
//! and how `AcquireCancel::drop` races with `Downloads::release`. Loom tracks the
//! `blockers` atomic and the lock order of `Demand` state and `lanes`.
//!
//! The models leave out concurrent `follow` calls, time and `Weak` / `Arc` counts (loom's
//! `Arc` has no `Weak`). Loom cannot see inside tokio's `oneshot` or `Notify`, so it sees
//! the closed flag change as a single step. Futures are polled by hand with a no-op waker.
//!
//! Run (a private cfg name, because tokio removes `tokio::net` under `--cfg loom`):
//!
//! ```text
//! RUSTFLAGS="--cfg infinidysk_loom" CARGO_TARGET_DIR=target/loom \
//!     cargo test -p infinidysk-core -p infinidysk-nntp --lib -- loom_models::
//! ```
//!
//! Keep the `loom_models::` filter: the other unit tests build loom types outside a model
//! under this cfg and panic.

use super::*;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

/// `(blocking, readahead)` queue lengths. Copied out, so no model asserts under the lock.
fn queued(downloads: &Downloads) -> (usize, usize) {
    let lanes = downloads.lock();
    (lanes.blocking.len(), lanes.readahead.len())
}

#[test]
fn a_queued_wait_ends_in_the_lane_its_demand_asks_for() {
    loom::model(|| {
        let downloads = Downloads::new(1);
        let _held = downloads.try_spare(1, 0).unwrap();
        let demand = Demand::read_ahead();
        let first = demand.block();
        let mut acquire = pin!(downloads.acquire(Request::Stream(&demand), 1));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(acquire.as_mut().poll(&mut cx).is_pending());
        assert_eq!(queued(&downloads), (1, 0));
        let promote = {
            let demand = demand.clone();
            loom::thread::spawn(move || demand.block())
        };
        drop(first);
        let second = promote.join().unwrap();
        assert!(demand.is_blocking());
        assert_eq!(queued(&downloads), (1, 0));
        drop(second);
        assert!(!demand.is_blocking());
        assert_eq!(queued(&downloads), (0, 1));
    });
}

#[test]
fn a_dropped_follow_releases_its_claim_on_the_leader() {
    // `lock_pair` locks the two demands in address order. loom replays each schedule and
    // needs the same path every time, so each run fixes the order: the leader is the lower
    // address in one run and the higher address in the other.
    for leader_is_lower in [true, false] {
        loom::model(move || {
            let (a, b) = (Demand::read_ahead(), Demand::read_ahead());
            let a_is_lower = Arc::as_ptr(&a.0) < Arc::as_ptr(&b.0);
            let (leader, follower) = if a_is_lower == leader_is_lower {
                (a, b)
            } else {
                (b, a)
            };
            let guard = follower.follow(&leader);
            let block = {
                let follower = follower.clone();
                loom::thread::spawn(move || follower.block())
            };
            drop(guard);
            let blocker = block.join().unwrap();
            assert!(follower.is_blocking());
            assert!(
                !leader.is_blocking(),
                "a claim outlived its follow (leader_is_lower={leader_is_lower})"
            );
            drop(blocker);
        });
    }
}

/// Guards the unconditional `release(0)` in `AcquireCancel::drop`. This model found a lost
/// wakeup when that call sat behind a lock-free "is a slot free" hint.
#[test]
fn cancelling_a_front_waiter_never_strands_the_waiter_behind_it() {
    loom::model(|| {
        let downloads = Downloads::new(2);
        let x = downloads.try_spare(1, 0).unwrap();
        let _y = downloads.try_spare(1, 0).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let mut heavy = {
            let downloads = Arc::clone(&downloads);
            Box::pin(async move { downloads.acquire(Request::Blocking, 2).await })
        };
        assert!(heavy.as_mut().poll(&mut cx).is_pending());
        let mut light = pin!(downloads.acquire(Request::Blocking, 1));
        assert!(light.as_mut().poll(&mut cx).is_pending());
        let cancel = loom::thread::spawn(move || drop(heavy));
        drop(x);
        cancel.join().unwrap();
        let Poll::Ready(Some(permit)) = light.as_mut().poll(&mut cx) else {
            panic!("a free slot was not handed to the waiter behind a cancelled one");
        };
        assert_eq!(permit.slots(), 1);
    });
}
