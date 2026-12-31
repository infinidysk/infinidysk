//! Check access: a person asks whether one hosted file can be read now.
//!
//! It first asks the service about the file. A file that may be lost is read only after a
//! clear yes: an old link can outlive its file. The reads are those bytes that failed before, or the head, the middle and the end when none
//! did. At most [`MAX_READS`] requests of at most [`MAX_READ`] bytes each go to the file
//! host, within [`TIME`]. What was read is recorded piece by piece, so a check that ends
//! early has still made progress and the next one goes on from there.

use std::io::SeekFrom;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use infinidysk_core::{ByteRange, ItemId, format_decimal_bytes};
use infinidysk_db::torrents::{FailedRead, FaultKind, Presence, TorrentFile, VerifiedRead};
use infinidysk_debrid::{Account, Error, Proof, RangeReader, ReadEvent, ReadMode};
use infinidysk_vfs::file_ref;
use serde::Serialize;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::time::{Instant, timeout_at};
use utoipa::ToSchema;

use super::checks::{Checks, Found, ask};
use super::sentence;
use super::verdict::{Context, HostedFileHealth, bytes};

/// Requests to the file host in one check. A player that seeks a little makes as many.
pub(super) const MAX_READS: usize = 8;
/// Bytes in each, which is what one probe request asks for at most.
pub(super) const MAX_READ: u64 = 1_000_000;
/// Read at the head, the middle and the end of a file that has no known bad bytes, as before
/// it was published.
const PIECE: u64 = 64 * 1024;
/// A proxy in front of infinidysk may give up on the answer after a minute.
pub(super) const TIME: Duration = Duration::from_secs(45);
/// Checks at once. Players need the connections.
const AT_ONCE: usize = 2;

/// How a check of access ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccessResult {
    /// Every byte it tried arrived and was verified, and nothing is left in doubt.
    Works,
    /// What it tried works, but it reached its limit with more left. Check again to go on.
    Partial,
    /// The service has the file, but reading it failed.
    ReadFailed,
    /// The service says that it does not have the file, or cannot serve it. Nothing was read.
    NotThere,
    /// No clear answer, so nothing changed.
    Unknown,
    /// The account serves nothing now. The service was not asked.
    AccountDown,
}

/// What one check of access did and found.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct AccessReport {
    pub(super) result: AccessResult,
    /// The result in a sentence.
    pub(super) message: String,
    /// Test reads that worked, and their bytes. They count as traffic at the service.
    pub(super) reads: usize,
    pub(super) read_bytes: u64,
    /// Bytes that failed before and that no verified read has covered yet.
    pub(super) left_bytes: u64,
    /// The file as it is known now.
    pub(super) health: HostedFileHealth,
}

/// Why there was no check.
#[derive(Debug, thiserror::Error)]
pub(super) enum Refused {
    #[error("only files from a debrid account have access to check")]
    NotHosted,
    #[error("{0}")]
    Busy(&'static str),
    #[error(transparent)]
    Db(#[from] infinidysk_db::Error),
}

/// A file that is being checked, until it is dropped.
struct Running<'a>(&'a Checks, ItemId);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut checking = self
            .0
            .checking
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        checking.remove(&self.1);
    }
}

/// How the reads went.
#[derive(Default)]
struct Reads {
    done: usize,
    bytes: u64,
    /// The file has no more to read: every planned piece worked and no other was left out.
    whole: bool,
    failure: Option<Failure>,
}

enum Failure {
    /// It is about this file, for this reason.
    File,
    /// It says nothing about the file.
    Elsewhere(Error),
    /// The time was up.
    Time,
}

/// The pieces to read, and whether they are all there is to read.
fn plan(file: &TorrentFile) -> (Vec<ByteRange>, bool) {
    let left = file.fault.as_ref().map_or(&[][..], |f| &f.left);
    if left.is_empty() {
        return (places(file.size), true);
    }
    let mut pieces = left.iter().flat_map(|range| {
        let count = (range.end - range.start).div_ceil(MAX_READ);
        (0..count).map(|n| {
            let start = range.start + n * MAX_READ;
            ByteRange {
                start,
                end: range.end.min(start + MAX_READ),
            }
        })
    });
    let planned = pieces.by_ref().take(MAX_READS).collect();
    (planned, pieces.next().is_none())
}

/// The head, the middle and the end of a file of `size` bytes; all of a short one.
fn places(size: u64) -> Vec<ByteRange> {
    if size == 0 {
        return Vec::new();
    }
    if size <= 3 * PIECE {
        return vec![ByteRange {
            start: 0,
            end: size,
        }];
    }
    [0, size / 2 - PIECE / 2, size - PIECE]
        .map(|start| ByteRange {
            start,
            end: start + PIECE,
        })
        .to_vec()
}

/// How a failed read counts against the file; `None` when it says nothing about it.
/// `served`: another open file of the account got bytes meanwhile. When none did, a silent
/// host can be the service's trouble as well as the file's.
const fn fault_kind(error: &Error, served: bool) -> Option<FaultKind> {
    match error {
        Error::Changed => Some(FaultKind::Changed),
        Error::Malformed(_) => Some(FaultKind::Invalid),
        Error::Unavailable(_) | Error::Timeout if !served => None,
        Error::NotCached
        | Error::Refused(_)
        | Error::Gone
        | Error::Unavailable(_)
        | Error::Timeout => Some(FaultKind::Unavailable),
        Error::Unauthorized
        | Error::Plan(_)
        | Error::Quota { .. }
        | Error::Throttled { .. }
        | Error::Busy
        | Error::Suspended(_) => None,
    }
}

impl Checks {
    fn begin(&self, item: ItemId) -> Result<Running<'_>, Refused> {
        let mut checking = self.checking.lock().unwrap_or_else(PoisonError::into_inner);
        if checking.contains(&item) {
            return Err(Refused::Busy("This file is being checked already."));
        }
        if checking.len() >= AT_ONCE {
            return Err(Refused::Busy(
                "Other files are being checked. Try again in a moment.",
            ));
        }
        checking.insert(item);
        drop(checking);
        Ok(Running(self, item))
    }

    /// The hosted file `item` with what is known about it.
    pub(super) async fn hosted_file(&self, item: ItemId) -> Result<HostedFileHealth, Refused> {
        let file = self.db.torrent_file(item).await?;
        self.health_of(&file.ok_or(Refused::NotHosted)?).await
    }

    async fn health_of(&self, file: &TorrentFile) -> Result<HostedFileHealth, Refused> {
        let accounts = self.debrid.view().await?;
        let context = Context {
            account: accounts.iter().find(|a| a.id == file.account),
            routine: self.routine(),
        };
        Ok(HostedFileHealth::of(file, context))
    }

    /// See the [module](self).
    pub(super) async fn check_access(&self, item: ItemId) -> Result<AccessReport, Refused> {
        let until = Instant::now() + self.access_time;
        let file = self
            .db
            .torrent_file(item)
            .await?
            .ok_or(Refused::NotHosted)?;
        let _running = self.begin(item)?;
        let accounts = self.debrid.accounts();
        let account = accounts
            .get(file.account)
            .filter(|a| a.suspension().is_none());
        let Some(account) = account else {
            return self.report(file, AccessResult::AccountDown, None).await;
        };
        let started = self.now();
        let answer = timeout_at(until, ask(&account, &file)).await;
        let (found, answered) = match answer.unwrap_or(Err(Error::Timeout)) {
            Ok(found) => (found, true),
            Err(Error::Suspended(_) | Error::Unauthorized | Error::Plan(_)) => {
                return self.report(file, AccessResult::AccountDown, None).await;
            }
            Err(error) => (Found::Unclear(sentence(&error.to_string())), false),
        };
        let found = [(file, found)];
        self.settle(&found, started).await?;
        let [(file, found)] = found;
        // Bound anew or deleted in the meantime: what was found is about another file.
        let now = self
            .db
            .torrent_file(item)
            .await?
            .ok_or(Refused::NotHosted)?;
        let bound = now.generation == file.generation;
        let present = now.access.presence == Presence::Present;
        let result = match found {
            Found::Absent | Found::Unavailable(_) => Some(AccessResult::NotThere),
            Found::Present if bound => None,
            // Some files cannot be told apart by asking, and reading them still says whether
            // their bytes come.
            Found::Unclear(_) if bound && answered && present => None,
            Found::Present | Found::Unclear(_) => Some(AccessResult::Unknown),
        };
        if let Some(result) = result {
            return self.report(now, result, None).await;
        }
        let reads = self.read(&account, &now, until).await?;
        let file = self
            .db
            .torrent_file(item)
            .await?
            .ok_or(Refused::NotHosted)?;
        let result = match &reads.failure {
            Some(Failure::File) => AccessResult::ReadFailed,
            Some(Failure::Elsewhere(
                Error::Suspended(_) | Error::Unauthorized | Error::Plan(_),
            )) => AccessResult::AccountDown,
            Some(Failure::Elsewhere(_)) => AccessResult::Unknown,
            Some(Failure::Time) if reads.done == 0 => AccessResult::Unknown,
            Some(Failure::Time) => AccessResult::Partial,
            None if !reads.whole => AccessResult::Partial,
            None => AccessResult::Works,
        };
        self.report(file, result, Some(reads)).await
    }

    /// Reads what [`plan`] says until something fails or the time is up.
    async fn read(
        &self,
        account: &Account,
        file: &TorrentFile,
        until: Instant,
    ) -> Result<Reads, Refused> {
        let (pieces, whole) = plan(file);
        let mut reads = Reads::default();
        // The proof of the last bytes, and whether others got theirs while a read failed.
        let told: Arc<Mutex<(Option<Proof>, bool)>> = Arc::default();
        let events = {
            let told = Arc::clone(&told);
            Arc::new(move |event| {
                let mut told = told.lock().unwrap_or_else(PoisonError::into_inner);
                match event {
                    ReadEvent::Verified { proof, .. } => told.0 = Some(proof),
                    ReadEvent::Failed { others_served, .. } => told.1 = others_served,
                }
            })
        };
        let started = self.now();
        let mut reader = match account.open(file_ref(file), ReadMode::Probe, Some(events)) {
            Ok(reader) => reader,
            Err(error) => {
                reads.failure = Some(Failure::Elsewhere(error));
                return Ok(reads);
            }
        };
        let mut buffer = Vec::new();
        for piece in pieces {
            let began = self.now();
            let read = timeout_at(until, read_piece(&mut reader, piece, &mut buffer)).await;
            let error = match read {
                Ok(Ok(())) => {
                    let proof = told
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                        .clone();
                    let read = VerifiedRead {
                        generation: file.generation,
                        range: piece,
                        proof: proof.as_ref().map_or("", Proof::as_str),
                        started_at: began,
                        at: self.now(),
                    };
                    let _writing = self.db.write_permit().await;
                    self.db.record_torrent_read(file.item, &read).await?;
                    reads.done += 1;
                    reads.bytes += piece.end - piece.start;
                    continue;
                }
                Ok(Err(error)) => error,
                Err(_) => {
                    reads.failure = Some(Failure::Time);
                    return Ok(reads);
                }
            };
            // Without a hosted error behind it, the answer ended too early.
            let error = Error::of(&error)
                .cloned()
                .unwrap_or(Error::Malformed("a file that ends too early"));
            let served = told.lock().unwrap_or_else(PoisonError::into_inner).1;
            reads.failure = Some(if let Some(kind) = fault_kind(&error, served) {
                let failed = FailedRead {
                    generation: file.generation,
                    range: Some(piece),
                    proof: None,
                    kind,
                    reason: &error.to_string(),
                    at: self.now(),
                };
                let _writing = self.db.write_permit().await;
                self.db.record_torrent_fault(file.item, &failed).await?;
                Failure::File
            } else {
                Failure::Elsewhere(error)
            });
            return Ok(reads);
        }
        drop(reader);
        // A fault that does not say which bytes failed ends when all three places work.
        if file.fault.as_ref().is_some_and(|f| f.found.is_empty()) {
            let _writing = self.db.write_permit().await;
            self.db
                .clear_torrent_fault(file.item, file.generation, started)
                .await?;
        }
        reads.whole = whole;
        Ok(reads)
    }

    async fn report(
        &self,
        file: TorrentFile,
        result: AccessResult,
        reads: Option<Reads>,
    ) -> Result<AccessReport, Refused> {
        let health = self.health_of(&file).await?;
        let reads = reads.unwrap_or_default();
        let left = file.fault.as_ref().map_or(0, |f| bytes(&f.left));
        let message = match (result, &reads.failure) {
            (AccessResult::Works, _) if file.access.presence == Presence::Present => {
                let what = if reads.done == 1 {
                    "the test read".to_owned()
                } else {
                    format!("all {} test reads", reads.done)
                };
                if reads.done == 0 {
                    "The service has this file. It is empty, so there is nothing to read."
                        .to_owned()
                } else {
                    format!("This file can be read: {what} worked.")
                }
            }
            (AccessResult::Partial, _) if left == 0 => {
                "The time was up before the check was done. Nothing failed so far. Check again."
                    .to_owned()
            }
            (AccessResult::Partial, _) => format!(
                "{} worked so far. {} that failed before are left. Check again to go on.",
                format_decimal_bytes(reads.bytes),
                format_decimal_bytes(left),
            ),
            (AccessResult::Unknown, Some(Failure::Elsewhere(error))) => {
                let why = error.to_string();
                format!(
                    "This file could not be read now: {}. Nothing shows that this is about the \
                     file. Try again later.",
                    why.trim_end_matches('.')
                )
            }
            (AccessResult::Unknown, Some(Failure::Time)) => {
                "The service sent no data in time. Nothing shows that this file is broken. Try \
                 again later."
                    .to_owned()
            }
            _ => health.summary.clone(),
        };
        Ok(AccessReport {
            result,
            message,
            reads: reads.done,
            read_bytes: reads.bytes,
            left_bytes: left,
            health,
        })
    }
}

async fn read_piece(
    reader: &mut RangeReader,
    piece: ByteRange,
    buffer: &mut Vec<u8>,
) -> std::io::Result<()> {
    let len = usize::try_from(piece.end - piece.start).unwrap_or(usize::MAX);
    buffer.resize(len, 0);
    reader.set_end(piece.end);
    reader.seek(SeekFrom::Start(piece.start)).await?;
    reader.read_exact(buffer).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_host_counts_against_the_file_only_when_others_are_served() {
        for error in [Error::Timeout, Error::Unavailable("busy".to_owned())] {
            assert_eq!(fault_kind(&error, false), None);
            assert_eq!(fault_kind(&error, true), Some(FaultKind::Unavailable));
        }
        assert_eq!(fault_kind(&Error::Changed, false), Some(FaultKind::Changed));
    }

    #[test]
    fn a_file_without_bad_bytes_is_read_at_three_places() {
        let at = |size| {
            let places = places(size);
            places.iter().map(|r| (r.start, r.end)).collect::<Vec<_>>()
        };
        assert_eq!(at(0), []);
        assert_eq!(at(1), [(0, 1)]);
        assert_eq!(at(3 * PIECE), [(0, 3 * PIECE)]);
        let size = 10 * PIECE + 1;
        assert_eq!(
            at(size),
            [
                (0, PIECE),
                (size / 2 - PIECE / 2, size / 2 + PIECE / 2),
                (size - PIECE, size)
            ]
        );
    }
}
