//! Files a debrid account serves: opening them, who stops serving, and what their reads
//! show.
//!
//! The record of an item names one remote file, and the account reads it. Nothing here
//! touches article metadata, the segment cache, the read-ahead [`Budget`](crate::Vfs::budget)
//! or a repair fence.

use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use infinidysk_core::{ByteRange, ItemId};
use infinidysk_db::torrents::{
    FailedRead, FaultKind, HOSTED_RETRY_MS, Presence, TorrentFile, VerifiedRead,
};
use infinidysk_db::{Db, Item, now_ms};
use infinidysk_debrid::{
    self as debrid, Accounts, FileRef, Proof, RangeReader, ReadEvent, ReadEvents, ReadMode,
    Service, Suspended, Suspension,
};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::{Error, Handle, Origin, Reader, Vfs};

/// How long what reads show gathers before it is written.
const GATHER: Duration = Duration::from_secs(5);
/// Reports kept for one file between two writes.
const KEPT: usize = 64;
/// When to ask again after a failure that may be over at any moment, as for Usenet files.
const SOON: Duration = Duration::from_secs(5);

/// The account behind a read of a hosted file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hosted {
    /// Its id in the settings.
    pub account: Uuid,
    pub service: Service,
}

/// What the [`Vfs`] needs to serve hosted files.
pub(crate) struct Source {
    accounts: Arc<Accounts>,
    reports: Arc<Reports>,
}

/// Which accounts stopped serving. See [`Vfs::revocations`].
pub struct Revocations(broadcast::Receiver<Suspended>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Revoked {
    Account(Uuid),
    /// Some went by unseen, so it can be any account.
    Any,
}

impl Revocations {
    /// The next one. Its readers have ended already. `None` once there are no accounts.
    pub async fn next(&mut self) -> Option<Revoked> {
        match self.0.recv().await {
            Ok(suspended) => Some(Revoked::Account(suspended.account)),
            Err(broadcast::error::RecvError::Lagged(_)) => Some(Revoked::Any),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

impl Error {
    /// Whether the account of a hosted file serves nothing for now. Its own status says so
    /// once, for all of its files.
    #[must_use]
    pub const fn is_account_suspended(&self) -> bool {
        matches!(self, Self::Hosted(debrid::Error::Suspended(_)))
    }

    /// [`Self::is_account_suspended`] for the error of a read.
    #[must_use]
    pub fn is_suspended_read(error: &io::Error) -> bool {
        matches!(debrid::Error::of(error), Some(debrid::Error::Suspended(_)))
    }

    /// The error of a read, with the hosted failure it may carry.
    #[must_use]
    pub fn of_read(error: io::Error) -> Self {
        match debrid::Error::of(&error) {
            Some(hosted) => Self::Hosted(hosted.clone()),
            None => Self::Io(error),
        }
    }

    /// When a hosted file is worth another try. `None` for any other error, and when no
    /// time is known or waiting alone does not help.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        let Self::Hosted(error) = self else {
            return None;
        };
        match error {
            debrid::Error::Throttled { after } => Some(*after),
            debrid::Error::Quota { until } => {
                let left = until
                    .as_ref()?
                    .saturating_mul(1000)
                    .saturating_sub(now_ms());
                u64::try_from(left).ok().map(Duration::from_millis)
            }
            other => other.is_transient().then_some(SOON),
        }
    }
}

impl Vfs {
    /// Serves hosted files through `accounts`. Without them such a file cannot be opened.
    ///
    /// The application always passes its one [`Accounts`], also while it is empty: a mount
    /// subscribes to it once, when it starts.
    #[must_use]
    pub fn with_accounts(mut self, accounts: Arc<Accounts>) -> Self {
        self.hosted = Some(Source {
            accounts,
            reports: Arc::new(Reports::new(self.db.clone())),
        });
        self
    }

    /// Accounts that stop serving from now on; `None` when there can be none.
    pub fn revocations(&self) -> Option<Revocations> {
        let hosted = self.hosted.as_ref()?;
        Some(Revocations(hosted.accounts.suspensions()))
    }

    /// Writes what reads of hosted files have shown so far, which otherwise happens within
    /// seconds. For shutdown, once nothing reads any more.
    pub async fn save_hosted_reads(&self) {
        let Some(hosted) = &self.hosted else {
            return;
        };
        if let Err(error) = hosted.reports.write().await {
            tracing::warn!(reason = %error, "{UNSAVED}");
        }
    }

    pub(crate) async fn open_hosted(&self, item: &Item, origin: Origin) -> Result<Handle, Error> {
        let (reader, hosted) = self.hosted_reader(item, ReadMode::Playback).await?;
        let session = self
            .sessions
            .start_from(
                item.id,
                item.path.clone(),
                reader.size(),
                origin,
                Some(hosted),
            )
            .ok_or(Error::ShuttingDown)?;
        let reader = match session.trace() {
            Some(trace) => reader.with_trace(trace),
            None => reader,
        };
        let reader = Reader::Hosted(Box::new(reader));
        Ok(Handle::new(reader, Some(session)))
    }

    /// Opens the remote file that `item` is recorded as. Nothing is requested before the
    /// first read. Only playback tells what its reads show.
    pub(crate) async fn hosted_reader(
        &self,
        item: &Item,
        mode: ReadMode,
    ) -> Result<(RangeReader, Hosted), Error> {
        let file = self
            .db
            .torrent_file(item.id)
            .await?
            .ok_or(Error::Corrupt("torrent file has no record"))?;
        if item.size != Some(file.size) {
            return Err(Error::Corrupt(
                "torrent file differs in size from its record",
            ));
        }
        let hosted = self.hosted.as_ref();
        let (reports, account) = hosted
            .and_then(|h| Some((&h.reports, h.accounts.get(file.account)?)))
            .ok_or(debrid::Error::Suspended(Suspension::Removed))?;
        let events = (mode == ReadMode::Playback).then(|| reports.events(Binding::of(&file)));
        let hosted = Hosted {
            account: file.account,
            service: account.service(),
        };
        Ok((account.open(file_ref(&file), mode, events)?, hosted))
    }
}

/// The remote file a record names. The account refuses a file whose listed path does not
/// end with this one. One service lists the torrent's top folder and the other does not, so
/// it stays out.
#[must_use]
pub fn file_ref(file: &TorrentFile) -> FileRef {
    let parts: Vec<&str> = file.path.split('/').collect();
    let below = parts.get(1..).filter(|below| !below.is_empty());
    FileRef {
        path: below
            .unwrap_or(&parts)
            .iter()
            .map(|&part| part.to_owned())
            .collect(),
        hash: file.info_hash,
        remote: file.remote_id.clone().into(),
        file: file.remote_file_id.clone().into(),
        size: file.size,
    }
}

const UNSAVED: &str = "could not save what reads of torrent files showed";

/// The remote file that an item was when it was opened.
#[derive(Debug, PartialEq, Eq)]
struct Binding {
    item: ItemId,
    generation: i64,
    account: Uuid,
    remote_id: String,
    remote_file_id: String,
}

impl Binding {
    fn of(file: &TorrentFile) -> Self {
        Self {
            item: file.item,
            generation: file.generation,
            account: file.account,
            remote_id: file.remote_id.clone(),
            remote_file_id: file.remote_file_id.clone(),
        }
    }
}

/// Bytes that a reader got, or waited for in vain.
#[derive(Debug)]
struct Report {
    binding: Arc<Binding>,
    range: Range<u64>,
    proof: Option<String>,
    at: i64,
    outcome: Outcome,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// The first byte was requested at `since`. Bytes read ahead can be older than a fault
    /// that is known by now.
    Read {
        since: i64,
    },
    Fault {
        kind: FaultKind,
        reason: String,
    },
}

impl Outcome {
    const fn is_read(&self) -> bool {
        matches!(self, Self::Read { .. })
    }
}

/// How `error` counts against a file. `None` for what is wrong with the account or its
/// limits: that says nothing about any one file. Neither does a service that did not answer,
/// unless others were served meanwhile: an outage must not mark a whole library.
#[must_use]
pub const fn fault_kind(error: &debrid::Error, others_served: bool) -> Option<FaultKind> {
    use debrid::Error as E;
    match error {
        E::Changed => Some(FaultKind::Changed),
        E::Malformed(_) => Some(FaultKind::Invalid),
        E::NotCached | E::Refused(_) | E::Gone => Some(FaultKind::Unavailable),
        E::Unavailable(_) | E::Timeout if others_served => Some(FaultKind::Unavailable),
        E::Unavailable(_)
        | E::Timeout
        | E::NoLink
        | E::Unauthorized
        | E::Plan(_)
        | E::Quota { .. }
        | E::Throttled { .. }
        | E::Busy
        | E::Suspended(_) => None,
    }
}

/// Whether only a lookup can tell what is wrong with the file: the service said that it no
/// longer has the item or this file of it, or nothing arrived and nobody else was served who
/// shows that it is not the service.
const fn needs_lookup(error: &debrid::Error, others_served: bool) -> bool {
    match error {
        debrid::Error::Gone | debrid::Error::Refused(_) => true,
        debrid::Error::Unavailable(_) | debrid::Error::Timeout => !others_served,
        _ => false,
    }
}

/// What reads of one file showed since the last write.
#[derive(Default)]
struct Gathered {
    reports: Vec<Report>,
    /// The file to look up, and since when that is known.
    lookup: Option<(Arc<Binding>, i64)>,
}

/// Gathers what reads show and writes it in batches, oldest first.
struct Reports {
    db: Db,
    pending: Mutex<Pending>,
    /// Held while a batch is written, so batches cannot overtake each other.
    writing: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Pending {
    files: HashMap<ItemId, Gathered>,
    /// A task is there to write them.
    scheduled: bool,
}

impl Reports {
    fn new(db: Db) -> Self {
        Self {
            db,
            pending: Mutex::default(),
            writing: tokio::sync::Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The callback of one open file.
    fn events(self: &Arc<Self>, binding: Binding) -> ReadEvents {
        let (reports, binding) = (Arc::clone(self), Arc::new(binding));
        Arc::new(move |event| {
            let at = now_ms();
            let report = |range, proof: Option<Proof>, outcome| Report {
                binding: Arc::clone(&binding),
                range,
                proof: proof.map(|p| p.as_str().to_owned()),
                at,
                outcome,
            };
            match event {
                ReadEvent::Verified {
                    range,
                    proof,
                    requested_at: since,
                } => {
                    let read = report(range, Some(proof), Outcome::Read { since });
                    reports.gather(binding.item, |file| merge(&mut file.reports, read));
                }
                ReadEvent::Failed {
                    range,
                    proof,
                    error,
                    others_served,
                } => {
                    let fault = fault_kind(&error, others_served).map(|kind| {
                        let reason = error.to_string();
                        report(range, proof, Outcome::Fault { kind, reason })
                    });
                    let lookup = needs_lookup(&error, others_served);
                    if fault.is_none() && !lookup {
                        return;
                    }
                    reports.gather(binding.item, |file| {
                        if let Some(fault) = fault {
                            merge(&mut file.reports, fault);
                        }
                        if lookup {
                            file.lookup = Some((Arc::clone(&binding), at));
                        }
                    });
                }
            }
        })
    }

    fn gather(self: &Arc<Self>, item: ItemId, add: impl FnOnce(&mut Gathered)) {
        let mut pending = self.lock();
        add(pending.files.entry(item).or_default());
        // Without a runtime the next report, or the shutdown, takes these along.
        if !pending.scheduled
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            pending.scheduled = true;
            drop(pending);
            runtime.spawn(write_soon(Arc::downgrade(self)));
        }
    }

    /// Writes everything gathered. What could not be written waits for the next time.
    async fn write(&self) -> Result<(), infinidysk_db::Error> {
        let _order = self.writing.lock().await;
        let files = std::mem::take(&mut self.lock().files);
        let mut result = Ok(());
        for (item, mut gathered) in files {
            if result.is_ok() {
                let _writing = self.db.write_permit().await;
                result = self.write_file(item, &mut gathered).await;
            }
            if result.is_err() {
                self.put_back(item, gathered);
            }
        }
        result
    }

    /// Puts `older` before what has gathered meanwhile.
    fn put_back(&self, item: ItemId, older: Gathered) {
        let mut pending = self.lock();
        let slot = pending.files.entry(item).or_default();
        let newer = std::mem::replace(slot, older);
        for report in newer.reports {
            merge(&mut slot.reports, report);
        }
        slot.lookup = newer.lookup.or_else(|| slot.lookup.take());
        drop(pending);
    }

    /// Whether nothing gathered while the last batch was written. The task ends then.
    fn is_done(&self) -> bool {
        let mut pending = self.lock();
        pending.scheduled = !pending.files.is_empty();
        !pending.scheduled
    }

    /// Writes what was gathered about `item` and takes it out of `gathered`, so that after
    /// an error only the rest is left. Telling it all again would bring back a fault that a
    /// read has ended.
    async fn write_file(
        &self,
        item: ItemId,
        gathered: &mut Gathered,
    ) -> Result<(), infinidysk_db::Error> {
        let Some(file) = self.db.torrent_file(item).await? else {
            *gathered = Gathered::default();
            return Ok(());
        };
        // Reports about another remote file say nothing about this one.
        let bound = Binding::of(&file);
        gathered.reports.retain(|r| *r.binding == bound);
        gathered.lookup.take_if(|(binding, _)| **binding != bound);
        if let Some((_, at)) = &gathered.lookup {
            self.db.request_torrent_check(item, *at).await?;
            gathered.lookup = None;
        }
        // A file that counts as lost plays again. An old link can outlive its file, so only a
        // lookup can say that it is back.
        if file.access.presence == Presence::Missing
            && let Some(read) = gathered.reports.iter().rfind(|r| r.outcome.is_read())
        {
            let rested = file.access.checked_at.map_or(0, |at| at + HOSTED_RETRY_MS);
            self.db
                .request_torrent_check(item, read.at.max(rested))
                .await?;
        }
        // While there is no fault to end and no return to prove, one read says it all.
        let mut open = file.fault.is_some() || file.access.presence == Presence::Returned;
        let last = gathered.reports.iter().rposition(|r| r.outcome.is_read());
        let mut written = 0;
        let mut result = Ok(());
        for (i, report) in gathered.reports.iter().enumerate() {
            open |= !report.outcome.is_read();
            if open || last == Some(i) {
                result = self.write_report(item, report).await;
            }
            if result.is_err() {
                break;
            }
            written = i + 1;
        }
        gathered.reports.drain(..written);
        result
    }

    async fn write_report(
        &self,
        item: ItemId,
        report: &Report,
    ) -> Result<(), infinidysk_db::Error> {
        let generation = report.binding.generation;
        let range = ByteRange {
            start: report.range.start,
            end: report.range.end,
        };
        let proof = report.proof.as_deref();
        match &report.outcome {
            Outcome::Read { since } => {
                let read = VerifiedRead {
                    generation,
                    range,
                    proof: proof.unwrap_or_default(),
                    started_at: *since,
                    at: report.at,
                };
                self.db.record_torrent_read(item, &read).await?;
            }
            Outcome::Fault { kind, reason } => {
                let failed = FailedRead {
                    generation,
                    range: Some(range),
                    proof,
                    kind: *kind,
                    reason,
                    at: report.at,
                };
                self.db.record_torrent_fault(item, &failed).await?;
            }
        }
        Ok(())
    }
}

/// Writes what gathers until nothing new came for a while. Ends with the [`Vfs`].
async fn write_soon(reports: Weak<Reports>) {
    let mut failing = false;
    loop {
        tokio::time::sleep(GATHER).await;
        let Some(reports) = reports.upgrade() else {
            return;
        };
        let result = reports.write().await;
        if let Err(error) = &result
            && !failing
        {
            tracing::warn!(reason = %error, "{UNSAVED}");
        }
        failing = result.is_err();
        if reports.is_done() {
            return;
        }
    }
}

/// Appends `new`, or extends what says the same. Order matters: a read ends only faults
/// that came before it.
fn merge(reports: &mut Vec<Report>, new: Report) {
    let same = |old: &Report| old.binding == new.binding && old.proof == new.proof;
    if new.outcome.is_read() {
        let reads = reports.iter_mut().rev();
        let mut reads = reads.take_while(|old| old.outcome.is_read());
        let touches =
            |old: &Report| new.range.start <= old.range.end && old.range.start <= new.range.end;
        if let Some(old) = reads.find(|old| same(old) && old.outcome == new.outcome && touches(old))
        {
            old.range.start = old.range.start.min(new.range.start);
            old.range.end = old.range.end.max(new.range.end);
            old.at = new.at;
            return;
        }
    } else if let Some(old) = reports.last_mut()
        && !old.outcome.is_read()
        && same(old)
        && old.range == new.range
    {
        // A player tries again and again.
        *old = new;
        return;
    }
    if reports.len() >= KEPT {
        // A read that is not told ends no fault, while a fault that is not told is lost.
        let read = reports.iter().position(|r| r.outcome.is_read());
        reports.remove(read.unwrap_or(0));
    }
    reports.push(new);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding() -> Arc<Binding> {
        Arc::new(Binding {
            item: ItemId::new(),
            generation: 1,
            account: Uuid::nil(),
            remote_id: "1".to_owned(),
            remote_file_id: "2".to_owned(),
        })
    }

    fn report(binding: &Arc<Binding>, range: Range<u64>, at: i64, since: Option<i64>) -> Report {
        Report {
            binding: Arc::clone(binding),
            range,
            proof: Some("proof".to_owned()),
            at,
            outcome: since.map_or_else(
                || Outcome::Fault {
                    kind: FaultKind::Unavailable,
                    reason: format!("failed at {at}"),
                },
                |since| Outcome::Read { since },
            ),
        }
    }

    /// The range, time and kind of each report.
    fn kept(reports: &[Report]) -> Vec<(Range<u64>, i64, bool)> {
        reports
            .iter()
            .map(|r| (r.range.clone(), r.at, r.outcome.is_read()))
            .collect()
    }

    #[test]
    fn reports_join_only_where_their_order_does_not_matter() {
        let file = binding();
        let mut all = Vec::new();
        // Two readers take turns.
        for (range, at, since) in [
            (0..10, 1, Some(0)),
            (50..60, 2, Some(1)),
            (10..20, 3, Some(0)),
            (60..70, 4, Some(1)),
            // The same range fails twice.
            (20..30, 5, None),
            (20..30, 6, None),
            // Reading on after the failure must not look older than it.
            (20..30, 7, Some(6)),
            (70..80, 8, Some(1)),
        ] {
            merge(&mut all, report(&file, range, at, since));
        }
        assert_eq!(
            kept(&all),
            [
                (0..20, 3, true),
                (50..70, 4, true),
                (20..30, 6, false),
                (20..30, 7, true),
                (70..80, 8, true),
            ]
        );
        assert!(matches!(&all[2].outcome, Outcome::Fault { reason, .. } if reason.ends_with('6')));
    }

    #[test]
    fn a_full_list_forgets_reads_before_faults() {
        let file = binding();
        let mut all = Vec::new();
        merge(&mut all, report(&file, 0..1, 0, None));
        for n in 1..200 {
            merge(&mut all, report(&file, 10 * n..10 * n + 1, 1, Some(0)));
        }
        assert_eq!(all.len(), KEPT);
        assert_eq!(kept(&all)[0], (0..1, 0, false));
        assert_eq!(kept(&all)[KEPT - 1].0, 1990..1991);
    }

    #[test]
    fn a_wait_is_passed_on_when_it_is_known() {
        let wait = |error| Error::Hosted(error).retry_after();
        let after = Duration::from_secs(90);
        assert_eq!(wait(debrid::Error::Throttled { after }), Some(after));
        let until = |ms: i64| Some((now_ms() + ms) / 1000);
        let soon = wait(debrid::Error::Quota {
            until: until(3_600_000),
        });
        let hour = Duration::from_secs(3590)..=Duration::from_secs(3600);
        assert!(soon.is_some_and(|left| hour.contains(&left)), "{soon:?}");
        let past = until(-60_000);
        assert_eq!(wait(debrid::Error::Quota { until: past }), None);
        assert_eq!(wait(debrid::Error::Quota { until: None }), None);
        assert_eq!(wait(debrid::Error::Timeout), Some(SOON));
        assert_eq!(wait(debrid::Error::Changed), None);
        let disabled = debrid::Error::Suspended(Suspension::Disabled);
        assert_eq!(wait(disabled), None);
        assert_eq!(Error::ShuttingDown.retry_after(), None);
    }
}
