//! loom models of [`Demand`] lanes and links.
//!
//! Covers: `blockers`, the `Demand` `state` mutex, the `lanes` mutex and their lock order
//! (loom reports a deadlock), for `Demand::block`, `Blocker` drop, `Downloads::sync_lane`,
//! `Demand::follow`, `FollowGuard` drop and `attach_leader_blocker`.
//!
//! Leaves out: the tokio `oneshot` and `Notify` (loom cannot see inside them, so it
//! explores no interleaving there), `tokio::time::Instant`, and `Weak` / `Arc` counts
//! (`std`, because loom's `Arc` has no `Weak`). Futures are polled by hand with a no-op
//! waker.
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
use std::task::{Context, Waker};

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
            loom::thread::spawn(move || drop(demand.block()))
        };
        drop(first);
        promote.join().unwrap();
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
