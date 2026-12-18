//! One generation in a Fetch recovery data run. Uses repair discovery and bounds,
//! without claiming a repair or reading source articles to reconstruct damage.

use infinidysk_db::{Db, repair::Source, repair_bucket::MAX_RECOVERY_PACKETS};
use infinidysk_nntp::{Client, RunBudget};
use infinidysk_queue::repair::{self, Captured};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::{Session, archive, kept};
use crate::maintenance::Stop;
use crate::repair::worker;

#[derive(Default)]
pub(crate) struct Saved {
    pub indexes: u64,
    pub packets: u64,
    pub skipped: bool,
}

impl Saved {
    fn skipped() -> Self {
        Self {
            skipped: true,
            ..Self::default()
        }
    }

    fn stopped(mut self, error: &repair::Error) -> Result<Self, Stop> {
        match error {
            repair::Error::Cancelled => Err(Stop::Cancelled),
            repair::Error::Source(_) => Err(Stop::Reason(
                "Usenet is unavailable. Run the job again to resume.".into(),
            )),
            repair::Error::Archive(_) => Err(Stop::Reason(
                "The repair bucket is unavailable. Run the job again to resume.".into(),
            )),
            repair::Error::Limit("provider download") => Ok(self),
            _ => {
                self.skipped = true;
                Ok(self)
            }
        }
    }
}

pub(crate) async fn source(
    db: &Db,
    client: &Arc<Client>,
    session: &Arc<Session>,
    source: &Source,
    allowance: &Arc<RunBudget>,
    cancel: &CancellationToken,
) -> Result<Saved, Stop> {
    let Some(raw) = db.repair_blob(source.nzb(), 16_000_000).await? else {
        return Ok(Saved::skipped());
    };
    let mut context = repair::Context {
        run: Some(Arc::clone(allowance)),
        ..repair::Context::default()
    };
    let runtime = tokio::runtime::Handle::current();
    let prepared = tokio::task::spawn_blocking({
        let db = db.clone();
        let client = Arc::clone(client);
        let session = Arc::clone(session);
        let source = source.clone();
        let discovery = context.clone();
        let cancel = cancel.clone();
        move || {
            let Ok((nzb, _, limits)) = worker::parse_release(
                raw,
                0,
                worker::MEMORY_BYTES,
                worker::TRANSFER_BYTES,
                worker::STORE_BYTES,
            ) else {
                return Ok(None);
            };
            let (found, kept) = runtime.block_on(kept::discover(
                &db,
                &client,
                Some(&session),
                &source,
                &nzb,
                limits,
                discovery,
                &cancel,
            ))?;
            Ok(Some((nzb, found, kept)))
        }
    })
    .await
    .map_err(|_| Stop::Reason("PAR2 discovery stopped unexpectedly.".into()))?;
    let (nzb, found, kept) = match prepared {
        Err(error) => return Saved::default().stopped(&error),
        Ok(None) => return Ok(Saved::skipped()),
        Ok(Some(result)) => result,
    };
    let sets = found.reader.sets();
    if found.parity.stopped_early()
        || sets.is_empty()
        || (!found.provider_skipped
            && !db
                .record_set_inventory(&session.binding, source, &sets)
                .await?)
    {
        return Ok(Saved::skipped());
    }
    context.parity = Some(Arc::new(found.parity));
    let mut limits = found.limits;
    let mut saved = Saved::default();
    let archive = kept
        .archive
        .as_ref()
        .expect("collection always supplies a session");
    for set in sets {
        if cancel.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        let known = kept.known(set);
        let retry = archive.retry_indexes.contains(&set);
        if known.len() >= MAX_RECOVERY_PACKETS && !retry {
            continue;
        }
        let memory = limits.memory_bytes;
        let Ok(critical) = found.reader.critical_set(set, memory / 4) else {
            saved.skipped = true;
            continue;
        };
        // Verification rereads the largest offered object while its payload
        // and all other captured packets can still be live.
        let read_back = critical
            .as_bytes()
            .len()
            .max(critical.slice_size().saturating_add(68))
            .saturating_add(128);
        let Some(available) =
            memory.checked_sub(critical.as_bytes().len().saturating_add(read_back))
        else {
            saved.skipped = true;
            continue;
        };
        limits.memory_bytes = available;
        let rows = match repair::collect_recovery(
            client,
            &nzb,
            &critical,
            &known,
            limits,
            context.clone(),
            cancel,
        )
        .await
        {
            Ok(rows) => rows,
            Err(error) => return saved.stopped(&error),
        };
        limits = rows.remaining;
        let slice_size = critical.slice_size();
        let packets = Captured {
            critical: Some(critical),
            recovery: rows.packets,
        };
        let progress = archive.offer(db, source, set, slice_size, packets).await;
        saved.indexes += u64::from(progress.index && (retry || kept.saved(set).is_none()));
        saved.packets += progress.packets as u64;
        match progress.stopped {
            None => {}
            Some(archive::Stop::Cancelled) => return Err(Stop::Cancelled),
            Some(archive::Stop::Stale | archive::Stop::Conflict | archive::Stop::NoIndex) => {
                saved.skipped = true;
            }
            Some(reason) => return Err(Stop::Reason(reason.to_string())),
        }
        // Both the index and the owned recovery packets have been consumed.
        limits.memory_bytes = memory;
        if let Some(error) = rows.stopped {
            return saved.stopped(&error);
        }
        if allowance.exhausted() {
            break;
        }
    }
    Ok(saved)
}
