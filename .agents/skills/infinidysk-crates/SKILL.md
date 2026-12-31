---
name: infinidysk-crates
description: infinidysk crate layout, layering and streaming lifecycle invariants. Use before adding a crate, moving code between crates, adding a cross-crate dependency, or changing NNTP, stream, segment, BODY/ARTICLE, pool, permit or prefetch code.
---

# Crate layout and streaming invariants

## Crate layout

Dependencies point downward only. Parsers do no I/O. No traits just for mocking. Create a crate only when code for it exists.

| Layer | Crate | Owns |
|-------|-------|------|
| L0 pure (no tokio) | `core` | ids, byte ranges, metadata types, versioned zstd blob format, torrent and magnet parsing |
| | `archive` | stored-member headers for RAR4/RAR5/7z, multipart |
| | `par2` | PAR2 parse, verify, repair |
| | `allocator` | glibc `malloc_trim` for the idle memory trim; one `unsafe` FFI call, no dependencies |
| L1 | `nntp` | provider pool, circuit breaker, download permits, lifecycle guards |
| | `db` | sqlx, SQLite + PostgreSQL, per-backend migrations; one runtime SQL string per query (`$N` placeholders, portable SQL; PostgreSQL-only row locks such as `FOR UPDATE` run behind a backend check) |
| | `debrid` | TorBox and Real-Debrid accounts, delivery links, checked range reads and their read-ahead; depends on `core` only |
| | `arr` | Arr HTTP client: profiles, system status, SAB and qBittorrent download-client discovery, repair calls |
| L2 | `stream` | multi-segment seekable stream, prefetch |
| L3 | `vfs` | tree shared by WebDAV and FUSE: lookup, listing, `/.ids`, `/completed-symlinks`, read handles |
| | `queue` | NZB → archive/multipart → PAR2 → items; torrent jobs through `debrid`, published beside them |
| | `health` | health checks and repair |
| L4 | `webdav` | axum WebDAV |
| | `mount` | FUSE mount on `infinidysk-fuse`; Linux only (`cfg(target_os = "linux")`), so macOS dev builds skip it |
| bin | `infinidysk` | lib + thin `main.rs`: config, auth, SAB API, qBittorrent API, admin API, embedded UI |
| side | `import` | one-time importers of a C# `/config` and of an altmount install (deletable, one module per source) |
| | `testkit` | loopback NNTP server, simulated debrid services, seed-1025 corpus, turmoil simulation helpers (dev-dependency only) |
| | `bench` | benchmarks with C# scenario names |

A simulation build (`--cfg turmoil`) is the one exception to "no tokio" in `core`: there `core::wait::now_ns` reads the Tokio clock, so every wait stamp follows simulated time.

## Streaming lifecycle invariants

Encode these as types and `Drop` guards, not conventions.

- Every BODY/ARTICLE completion fires **exactly once**, including cancellation, missing articles, setup failures and stream failures.
- Outcomes: `Retrieved` (success, connection reusable), `Cancelled` (drained cleanly, reusable), `NotFound` (clean server miss), `NotRetrieved` (connection must be replaced).
- Completion releases both the provider-pool lease and the global download permit. Callback panics/errors must not fault transport tasks.
- Pipelined batch responses complete in request order. Mixed cache-hit batches request only misses while preserving order.
- Fallback transfers within a batch start in response order and stay bounded; unordered permit acquisition can deadlock sequential consumers.
