//! Checks of the simulated debrid services themselves, where a mistake in them would hide
//! a mistake in a client.
#![allow(clippy::unwrap_used, clippy::expect_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

mod client;
mod files;
mod real_debrid;
mod torbox;
