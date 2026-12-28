//! loom models of the [`Wait`] wire clock.
//!
//! Covers: the wire and body clocks read by [`Wait::view`] against `pacing` and
//! `progressed`, with one writer.
//!
//! Leaves out: real time (inside a model, [`now_ns`] is a tick counter), the `follow`
//! mutex, and a second writer (see [`Wait`]). The elapsed-time bound includes paced
//! ticks. It checks for double counting, not exact exclusion of every paced tick.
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
use std::cell::Cell;

thread_local! {
    /// The model clock; 0 means no model runs. loom runs every thread of a model as a
    /// coroutine on the calling OS thread, so one thread-local serves all of them.
    static TICK: Cell<u64> = const { Cell::new(0) };
}

/// The next tick inside a model, or `None` outside one.
pub(super) fn tick() -> Option<u64> {
    TICK.with(|t| {
        let now = t.get();
        (now != 0).then(|| {
            t.set(now + 1);
            now + 1
        })
    })
}

/// Moves the model clock on by `ticks`.
fn advance(ticks: u64) {
    TICK.with(|t| t.set(t.get() + ticks));
}

/// Runs the model clock while alive. Stops it on drop, also when the model panics.
struct Clock;

impl Clock {
    fn start() -> Self {
        TICK.with(|t| t.set(1));
        Self
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        TICK.with(|t| t.set(0));
    }
}

#[test]
fn view_never_counts_a_wire_interval_twice() {
    loom::model(|| {
        let _clock = Clock::start();
        let wait = Arc::new(Wait::default());
        let begin = now_ns();
        wait.step(Step::Permitted { provider: 0 });
        advance(1_000);
        let body = now_ns();
        wait.step(Step::Receiving { provider: 0 });
        let writer = {
            let wait = Arc::clone(&wait);
            loom::thread::spawn(move || {
                advance(1_000);
                wait.pacing();
                advance(1_000);
                wait.progressed(now_ns());
            })
        };
        let view = wait.view();
        let seen = view.wire_elapsed;
        let end = now_ns();
        writer.join().unwrap();
        assert_eq!(
            view.body_elapsed,
            seen.saturating_sub(Duration::from_nanos(body - begin))
        );
        assert!(
            seen <= Duration::from_nanos(end - begin),
            "view counted {seen:?} of wire time in {} ticks",
            end - begin
        );
    });
}
