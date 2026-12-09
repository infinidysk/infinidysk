//! Shared import progress, summary, and batched database writes used across sources.

use std::collections::BTreeMap;
use std::fmt;

use infinidysk_core::{BlobId, ItemId};
use infinidysk_db::{Db, Error as DbError, HealthStatus, HistoryEntry, Item};

/// Rows per write transaction.
pub const BATCH: usize = 500;
/// NZB bytes per write transaction.
pub const NZB_BATCH: usize = 64 << 20;
/// The longest interval between routine health checks (the health crate's cadence cap).
pub const MAX_CHECK_INTERVAL_MS: i64 = 90 * 86_400_000;

/// What an import wrote and what it left behind.
#[derive(Debug, Default)]
pub struct Imported {
    pub directories: u64,
    pub files: u64,
    pub nzbs: u64,
    pub history: u64,
    pub queued: u64,
    /// Articles fetched to learn segment sizes or volume offsets the source did not record.
    pub fetched: u64,
    /// Of those, fetches that failed at the provider rather than on the article; files
    /// they cost may carry over on a later try.
    pub provider_errors: u64,
    /// Files or pending queue jobs whose import hit a transient/provider error and must
    /// keep the import resumable until a later attempt resolves them.
    pub retryable_failures: u64,
    /// Files not carried over, as `(path, reason)`.
    pub skipped: Vec<(String, String)>,
    /// Files not carried over, by reason.
    pub skip_reasons: BTreeMap<String, u64>,
    pub skipped_count: u64,
    /// Pending queue jobs not carried over, as `(nzb_path, reason)`.
    pub queue_omitted: Vec<(String, String)>,
}

impl Imported {
    pub(crate) fn skip(&mut self, path: String, reason: String) {
        self.skipped_count += 1;
        *self.skip_reasons.entry(reason.clone()).or_default() += 1;
        self.skipped.push((path, reason));
    }

    pub(crate) fn omit_queue(&mut self, nzb_path: String, reason: String, retryable: bool) {
        if retryable {
            self.retryable_failures += 1;
        }
        self.queue_omitted.push((nzb_path, reason));
    }
}

impl fmt::Display for Imported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Imported {} directories, {} files, {} NZBs, {} history rows, {} queued jobs",
            self.directories, self.files, self.nzbs, self.history, self.queued
        )?;
        writeln!(
            f,
            "  fetched {} articles to learn segment sizes",
            self.fetched
        )?;
        if self.skipped_count > 0 {
            writeln!(f, "Files not carried over: {}", self.skipped_count)?;
            for (reason, n) in &self.skip_reasons {
                writeln!(f, "  {n}: {reason}")?;
                for (path, _) in self.skipped.iter().filter(|(_, r)| r == reason) {
                    writeln!(f, "    {path}")?;
                }
            }
        }
        if !self.queue_omitted.is_empty() {
            writeln!(
                f,
                "Queued jobs not carried over: {}",
                self.queue_omitted.len()
            )?;
            for (path, reason) in &self.queue_omitted {
                writeln!(f, "  {path}: {reason}")?;
            }
        }
        Ok(())
    }
}

/// What an import is doing, in order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    /// Copying the tables the import reads from a PostgreSQL database.
    Copying,
    /// Reading the source database and file metadata.
    #[default]
    Checking,
    Directories,
    Nzbs,
    Files,
    /// History, queue and settings.
    Finishing,
}

/// One stage of this attempt; items an earlier attempt wrote are not counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub stage: Stage,
    /// Items this stage has finished; in [`Stage::Files`], files written.
    pub done: u64,
    /// Items this stage has to do; `None` while still counting them.
    pub total: Option<u64>,
    /// Files not carried over in [`Stage::Files`].
    pub skipped: u64,
}

impl Progress {
    pub(crate) const fn counting(stage: Stage) -> Self {
        Self {
            stage,
            done: 0,
            total: None,
            skipped: 0,
        }
    }

    pub(crate) const fn at(stage: Stage, done: u64, total: u64) -> Self {
        Self {
            stage,
            done,
            total: Some(total),
            skipped: 0,
        }
    }
}

/// Caps a carried-over `next_check` timestamp to [`MAX_CHECK_INTERVAL_MS`] from `now`.
#[must_use]
pub fn cap_next_check(next_check: Option<i64>, now: i64) -> Option<i64> {
    next_check.map(|t| t.min(now.saturating_add(MAX_CHECK_INTERVAL_MS)))
}

/// Batches imported items, metadata blobs, and optional `legacy_paths` rows into
/// transactions of at most [`BATCH`] rows.
#[derive(Default)]
pub struct ItemBatch {
    items: Vec<(Item, HealthStatus)>,
    blobs: Vec<(BlobId, Vec<u8>)>,
    blob_bytes: usize,
    legacy: Vec<(String, ItemId)>,
}

impl ItemBatch {
    pub fn push_blob(&mut self, id: BlobId, bytes: Vec<u8>) {
        self.blob_bytes = self.blob_bytes.saturating_add(bytes.len());
        self.blobs.push((id, bytes));
    }

    pub fn push(
        &mut self,
        item: Item,
        health: HealthStatus,
        blob: Option<(BlobId, Vec<u8>)>,
        legacy_path: Option<String>,
    ) {
        let id = item.id;
        self.items.push((item, health));
        if let Some((blob_id, bytes)) = blob {
            self.push_blob(blob_id, bytes);
        }
        if let Some(path) = legacy_path {
            self.legacy.push((path, id));
        }
    }

    #[must_use]
    pub const fn is_full(&self) -> bool {
        self.items.len() >= BATCH || self.blob_bytes >= NZB_BATCH
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.items.is_empty() && self.blobs.is_empty() && self.legacy.is_empty()
    }

    /// Commits queued items, blobs, and `legacy_paths` to `db` in one transaction,
    /// returning the number of items written.
    pub async fn flush(&mut self, db: &Db) -> Result<u64, DbError> {
        if self.is_empty() {
            return Ok(0);
        }
        let blob_refs: Vec<(BlobId, &[u8])> = self
            .blobs
            .iter()
            .map(|(id, bytes)| (*id, bytes.as_slice()))
            .collect();
        db.import_items_with_legacy_paths(&self.items, &blob_refs, &self.legacy)
            .await?;
        let written = self.items.len() as u64;
        self.items.clear();
        self.blobs.clear();
        self.blob_bytes = 0;
        self.legacy.clear();
        Ok(written)
    }
}

/// Writes history entries in [`BATCH`]-sized transactions without notifying any Arr.
pub async fn write_history(db: &Db, entries: &[HistoryEntry]) -> Result<u64, DbError> {
    for chunk in entries.chunks(BATCH) {
        db.import_history(chunk).await?;
    }
    Ok(entries.len() as u64)
}
