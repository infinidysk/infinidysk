//! loom models of [`Attempt::finish`].
//!
//! Covers: the `done` flag that settles one attempt from two clones (the caller, and the
//! connection that drains the reply after the caller left), and the `state` mutex.
//!
//! Leaves out: `Notify` wakeups (tokio, and no waiter in the model), `Instant` (a 60 s
//! cooldown compared against a model that runs for microseconds is stable), and `Arc`
//! counts. The probe slot needs no model: every read and write of it is under the one
//! `state` mutex, so plain unit tests check it.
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

#[test]
fn a_probe_outcome_is_recorded_once() {
    loom::model(|| {
        // A breaker that tripped once and whose cooldown is over.
        let breaker = Arc::new(Breaker::new());
        assert!(breaker.attempt(false).unwrap().finish(Outcome::Fatal));
        breaker.lapse();
        let probe = breaker.attempt(false).unwrap();
        assert!(probe.is_probe());
        let other = probe.clone();
        let failure = loom::thread::spawn(move || other.finish(Outcome::Fatal));
        probe.finish(Outcome::Success);
        failure.join().unwrap();
        drop(probe);
        let state = breaker.lock();
        let (open, next_cooldown) = (state.open_until.is_some(), state.next_cooldown);
        drop(state);
        // The success won and reset the ladder, or the failure won one step up the ladder.
        // `open` at `INITIAL_COOLDOWN * 2` means both were recorded: the success reset the
        // ladder and the failure then tripped as an ordinary request.
        let success_won = !open && next_cooldown == INITIAL_COOLDOWN;
        let failure_won = open && next_cooldown == INITIAL_COOLDOWN * 4;
        assert!(
            success_won || failure_won,
            "both outcomes were recorded: open={open} next_cooldown={next_cooldown:?}"
        );
    });
}
