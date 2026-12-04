# Vendored crates

Patched copies of third-party crates. Each one replaces the crates.io crate through
`[patch.crates-io]` in the root `Cargo.toml`, and is excluded from the workspace, so
workspace lints, Clippy and tests do not run on it.

Every change is marked `infinidysk patch`. The first commit that adds a crate here
copies the crates.io package unchanged, so `git log -p vendor/<crate>` shows the patch.

## sqlx-sqlite 0.9.1

Upstream: crates.io package `sqlx-sqlite` 0.9.1 (launchbadge/sqlx commit `30f4eae`),
MIT OR Apache-2.0. The license files are kept next to the source.

Why: every SQLite connection has its own worker thread, and the handle can close on that
thread after `Pool::close` has returned. That happens when a connect future is dropped
while the thread still opens the file, and when a connection is dropped without `close`.
The `-wal` file is then still there, or comes back for a moment, while restore or
rollback moves the database files.

Patch: `SqliteOpenHandles` (`src/connection/open_handles.rs`) and
`SqliteConnectOptions::open_handles`. Each connection counts from just before its worker
thread starts until its SQLite handle closes. `infinidysk-db` closes a pool and then
waits for `SqliteOpenHandles::closed`.

Upgrading sqlx: copy the new `sqlx-sqlite` package unchanged in one commit, then reapply
the marked changes. Check that `ConnectionWorker::establish` still spawns the worker
thread and that `WorkerSharedState` still owns the `ConnectionState`. Drop this copy when
upstream sqlx lets a pool wait for its connection handles to close.
