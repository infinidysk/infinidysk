//! Compact database: `VACUUM`s the library database and the metrics store.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use infinidysk_core::format_decimal_bytes;
use infinidysk_db::metrics::Metrics as Store;
use infinidysk_db::{BUSY_TIMEOUT, Db, SqliteStats};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::{
    DatabaseCompaction, IMPORTING, Maintenance, MaintenanceReport, Order, RunTrigger, Stop, TARGET,
};

const MB: u64 = 1_000_000;
/// The window compacts a database once this share of it is unused, and at least
/// [`COMPACT_MIN_FREE_BYTES`].
const COMPACT_MIN_FREE_PERCENT: u64 = 25;
const COMPACT_MIN_FREE_BYTES: u64 = 100 * MB;
/// How long compacting waits for background work to pause before it skips.
const PAUSE_WAIT: Duration = Duration::from_mins(2);

impl Maintenance {
    /// `VACUUM`s the library database (SQLite only) and the metrics store when enough of
    /// them is unused and the disks have room for the copy.
    pub(super) async fn compact_database(
        &self,
        run: &Order,
        cancel: &CancellationToken,
        report: &mut MaintenanceReport,
    ) -> Result<(), Stop> {
        let live = &self.parts.live;
        let manual = run.trigger != RunTrigger::Window;
        let mut databases = vec![("library", Database::Library(&self.parts.db))];
        if let Some(store) = self.parts.metrics.store() {
            databases.push(("metrics", Database::Metrics(store)));
        }
        live.step("Compacting databases", Some(databases.len() as u64));
        for (n, (name, database)) in (1..).zip(databases) {
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            if !self.parts.queue.active().is_empty() {
                return Err(Stop::Reason(IMPORTING.to_owned()));
            }
            let Some(before) = database.stats().await? else {
                info!(
                    target: TARGET,
                    database = name,
                    reason = "PostgreSQL reclaims space on its own",
                    "skipped compacting the database"
                );
                live.done(n);
                continue;
            };
            let check = should_compact(
                &before,
                before.path.parent().and_then(infinidysk_stream::free_space),
                infinidysk_stream::free_space(&sqlite_temp_dir()),
                manual,
            );
            let mut entry = DatabaseCompaction {
                name,
                size_bytes_before: before.size_bytes,
                free_bytes_before: before.free_bytes,
                size_bytes_after: None,
                duration_ms: None,
                skipped_reason: None,
            };
            // The metrics store pauses its own writes.
            let paused = match (&check, &database) {
                (Ok(()), Database::Library(db)) => tokio::select! {
                    () = cancel.cancelled() => return Err(Stop::Cancelled),
                    paused = tokio::time::timeout(PAUSE_WAIT, db.pause_writes()) => paused
                        .map(Some)
                        .map_err(|_| "background work did not pause within 2 minutes".to_owned()),
                },
                _ => Ok(None),
            };
            match check.and(paused) {
                Err(reason) => {
                    info!(target: TARGET, database = name, reason, "skipped compacting the database");
                    entry.skipped_reason = Some(reason);
                }
                Ok(paused) => {
                    let started = Instant::now();
                    database.compact().await?;
                    drop(paused);
                    let took = started.elapsed();
                    let after = database.stats().await?.map_or(0, |s| s.size_bytes);
                    let duration_ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
                    let reclaimed_bytes = before.size_bytes.saturating_sub(after);
                    if took >= BUSY_TIMEOUT && matches!(database, Database::Library(_)) {
                        warn!(
                            target: TARGET,
                            database = name,
                            duration_ms,
                            size_bytes_before = before.size_bytes,
                            size_bytes_after = after,
                            reclaimed_bytes,
                            reason = "UI and settings writes made while it ran may have failed",
                            "compacted the database"
                        );
                    } else {
                        info!(
                            target: TARGET,
                            database = name,
                            duration_ms,
                            size_bytes_before = before.size_bytes,
                            size_bytes_after = after,
                            reclaimed_bytes,
                            "compacted the database"
                        );
                    }
                    entry.size_bytes_after = Some(after);
                    entry.duration_ms = Some(duration_ms);
                }
            }
            report.databases.push(entry);
            live.done(n);
        }
        Ok(())
    }
}

enum Database<'a> {
    Library(&'a Db),
    Metrics(&'a Store),
}

impl Database<'_> {
    /// `None` on PostgreSQL.
    async fn stats(&self) -> Result<Option<SqliteStats>, infinidysk_db::Error> {
        match self {
            Self::Library(db) => db.sqlite_stats().await,
            Self::Metrics(store) => store.stats().await.map(Some),
        }
    }

    async fn compact(&self) -> Result<(), infinidysk_db::Error> {
        match self {
            Self::Library(db) => db.compact().await,
            Self::Metrics(store) => store.compact().await,
        }
    }
}

/// Why a database is not compacted now. The window waits for enough unused space; a
/// manual run compacts any. Both need room for `VACUUM`'s copy: twice the file next to
/// it (the new file goes through the WAL) and once in SQLite's temp folder.
fn should_compact(
    stats: &SqliteStats,
    free_dir: Option<u64>,
    free_tmp: Option<u64>,
    manual: bool,
) -> Result<(), String> {
    let (size, free) = (stats.size_bytes, stats.free_bytes);
    if free == 0 {
        return Err("nothing to reclaim".to_owned());
    }
    if !manual && (free * 100 < size * COMPACT_MIN_FREE_PERCENT || free < COMPACT_MIN_FREE_BYTES) {
        return Err(format!(
            "{} of its {} can be reclaimed; the window compacts at \
             {COMPACT_MIN_FREE_PERCENT}% and {} MB",
            format_decimal_bytes(free),
            format_decimal_bytes(size),
            COMPACT_MIN_FREE_BYTES / MB
        ));
    }
    for (free_disk, need, place) in [
        (free_dir, size * 2, "its folder"),
        (free_tmp, size, "the temp folder"),
    ] {
        match free_disk {
            None => return Err(format!("could not read the free space in {place}")),
            Some(f) if f < need => {
                return Err(format!(
                    "{place} has {} free; compacting needs {} more",
                    format_decimal_bytes(f),
                    format_decimal_bytes(round_up(need - f))
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// `bytes` rounded up to the decimal [`format_decimal_bytes`] shows, so freeing the
/// amount in the message is enough.
fn round_up(bytes: u64) -> u64 {
    let unit = 10_u64.pow(bytes.max(1).ilog10() / 3 * 3);
    bytes.next_multiple_of((unit / 10).max(1))
}

/// Where SQLite writes `VACUUM`'s temporary copy on Unix.
fn sqlite_temp_dir() -> PathBuf {
    ["SQLITE_TMPDIR", "TMPDIR"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .chain(["/var/tmp", "/usr/tmp", "/tmp"].map(PathBuf::from))
        .find(|dir| dir.is_dir())
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacting_needs_unused_space_and_room_on_disk() {
        let stats = |size_bytes, free_bytes| SqliteStats {
            path: PathBuf::from("/data/db.sqlite"),
            size_bytes,
            free_bytes,
        };
        let gb = 1000 * MB;
        let room = (Some(10 * gb), Some(10 * gb));
        let check = |s: &SqliteStats, (dir, tmp): (Option<u64>, Option<u64>), manual| {
            should_compact(s, dir, tmp, manual)
        };
        assert!(check(&stats(gb, 300 * MB), room, false).is_ok());
        // Under 25% or under 100 MB waits for the window, but not by hand.
        assert!(check(&stats(gb, 200 * MB), room, false).is_err());
        assert!(check(&stats(200 * MB, 90 * MB), room, false).is_err());
        assert!(check(&stats(gb, 200 * MB), room, true).is_ok());
        assert!(check(&stats(gb, 0), room, true).is_err());
        // Twice the file next to it, once in the temp folder.
        assert!(check(&stats(gb, 300 * MB), (Some(2 * gb - 1), Some(gb)), true).is_err());
        assert!(check(&stats(gb, 300 * MB), (Some(2 * gb), Some(gb - 1)), true).is_err());
        assert!(check(&stats(gb, 300 * MB), (Some(2 * gb), Some(gb)), true).is_ok());
        assert!(check(&stats(gb, 300 * MB), (None, Some(gb)), true).is_err());
        // The shortfall is rounded up: freeing exactly what the message says is enough.
        assert_eq!(
            check(
                &stats(gb, 300 * MB),
                (Some(2 * gb - 1_090_000_001), Some(gb)),
                true
            ),
            Err("its folder has 909.9 MB free; compacting needs 1.1 GB more".to_owned())
        );
    }
}
