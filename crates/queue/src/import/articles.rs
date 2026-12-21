//! Body reads use the job's slots. The existence sample shares STAT slots across jobs. Only body
//! fetches count against an inspection's article budget.

use std::future::Future;

use infinidysk_core::trace::Probe;
use infinidysk_nntp::{Body, Expect, Workload};
use tokio::task::JoinSet;

use super::{Error, Job, STAT_ATTEMPTS, WINDOW};

/// Runs `futures` concurrently, returning results in input order. Requests are bounded by
/// the job's budget in [`fetch`], so nested calls do not multiply it.
/// At most [`WINDOW`] of them run at once.
pub(super) async fn join_all<'a, T, F, I>(futures: I) -> Vec<T>
where
    I: IntoIterator<Item = F>,
    I::IntoIter: Send + 'a,
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    // Erased: a caller's borrowing closure held across `.await` defeats the `Send` proof.
    let mut pending: Box<dyn Iterator<Item = (usize, F)> + Send + 'a> =
        Box::new(futures.into_iter().enumerate());
    let mut set = JoinSet::new();
    let mut out: Vec<Option<T>> = Vec::new();
    loop {
        while set.len() < WINDOW {
            let Some((index, future)) = pending.next() else {
                break;
            };
            out.push(None);
            set.spawn(async move { (index, future.await) });
        }
        let Some(joined) = set.join_next().await else {
            break;
        };
        match joined {
            Ok((index, value)) => out[index] = Some(value),
            Err(error) => {
                if let Ok(panic) = error.try_into_panic() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    }
    out.into_iter()
        .map(|v| v.expect("tasks are never aborted and panics were re-raised"))
        .collect()
}

/// A body, or `None` when no provider has a usable copy at the requested placement.
pub(super) async fn fetch(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
) -> Result<Option<Body>, Error> {
    read(job, id, expect, false).await
}

/// Only offset verification skips caching these bodies, including alternate
/// copies. The head, tail and metadata reads still warm the playback cache.
pub(super) async fn position(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
) -> Result<Option<(u64, u64)>, Error> {
    Ok(read(job, id, expect, job.verify_article_offsets)
        .await?
        .map(|b| (b.offset, b.data.len() as u64)))
}

pub(super) enum Sample {
    Placed(Body),
    Numbered(Box<infinidysk_nntp::Numbered>),
}

impl Sample {
    pub(super) fn resolve(self, proof: Option<&infinidysk_core::Par2Proof>) -> Result<Body, Error> {
        match self {
            Self::Placed(body) => Ok(body),
            Self::Numbered(part) => {
                let slot = proof
                    .and_then(|proof| part.slot(proof))
                    .ok_or(Error::Unresolved)?;
                part.place(slot).map_err(|_| Error::Unresolved)
            }
        }
    }
}

async fn read(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
    scan: bool,
) -> Result<Option<Body>, Error> {
    match sample(job, id, expect, scan).await? {
        Some(Sample::Placed(body)) => Ok(Some(body)),
        Some(Sample::Numbered(_)) => Err(Error::Unresolved),
        None => Ok(None),
    }
}

pub(super) async fn discover(job: &Job, id: &str) -> Result<Option<Sample>, Error> {
    sample(
        job,
        id,
        Some(Expect::discovery()),
        job.verify_article_offsets,
    )
    .await
}

pub(super) async fn sample(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
    scan: bool,
) -> Result<Option<Sample>, Error> {
    let (_slot, probe) = job.slot().await;
    // After the slot: only the requests in flight can pass the budget.
    job.charge()?;
    job.progress.request();
    let body = if scan {
        job.client.scan_body(id, &probe, expect).await
    } else if job.inspected() {
        job.client
            .body_unremembered(id, Workload::Queue, Some(&probe), expect)
            .await
    } else {
        job.client
            .body_with(id, Workload::Queue, Some(&probe), None, expect)
            .await
    };
    job.progress.answer();
    job.done(&probe);
    if expect == Some(Expect::header())
        && let Err(infinidysk_nntp::Error::Placement(p)) = &body
    {
        // The cascade already checked every provider for a start.
        return Err(if p.agree && p.offset != 0 {
            super::lacks(id)
        } else {
            Error::Unresolved
        });
    }
    classify(job, id, body)
}

pub(super) async fn alternate(
    job: &Job,
    id: &str,
    provider: u16,
    expect: Expect,
    prefixes: std::collections::HashMap<(u64, [u8; 16]), Option<Expect>>,
) -> Result<Option<Sample>, Error> {
    if !job.bodies().followed.insert((id.to_owned(), expect.offset)) {
        return Err(Error::Unresolved);
    }
    let (_slot, probe) = job.slot().await;
    job.charge()?;
    job.progress.request();
    let result = job
        .client
        .alternate(id, &probe, provider, expect, prefixes)
        .await;
    job.progress.answer();
    job.done(&probe);
    classify(job, id, result)
}

fn classify(
    job: &Job,
    id: &str,
    body: Result<Body, infinidysk_nntp::Error>,
) -> Result<Option<Sample>, Error> {
    use infinidysk_nntp::Error as E;
    match body {
        Ok(body) => {
            job.received(body.data.len())?;
            Ok(Some(Sample::Placed(body)))
        }
        Err(E::NoRange(part)) => {
            job.received(part.data.len())?;
            Ok(Some(Sample::Numbered(part)))
        }
        Err(E::Unresolved) => Err(Error::Unresolved),
        Err(E::NotFound) => {
            job.missed(id);
            Ok(None)
        }
        Err(
            E::CrcMismatch { .. }
            | E::Yenc(_)
            | E::TooLarge
            | E::InvalidArgument(_)
            | E::Placement(_),
        ) => Ok(None),
        Err(error) => Err(Error::Retry(error)),
    }
}

/// Whether any provider has the article; inconclusive answers are retried.
pub(super) async fn stat(job: &Job, id: &str, probe: &Probe) -> Result<bool, Error> {
    use infinidysk_nntp::Error as E;
    let mut attempt = 0;
    let found = loop {
        job.progress.request();
        // Client::stat checks local repairs first. Bound that possible full body
        // read with the job budget, releasing it before waiting on the network.
        let repair = if job.client.has_repair_lookup() {
            let _slot = job.requests.acquire().await;
            job.client.repaired(id, None).await
        } else {
            Ok(None)
        };
        let found = match repair {
            Ok(Some(_)) => Ok(()),
            Ok(None) => {
                job.client
                    .provider_stat(id, Workload::Queue, Some(probe))
                    .await
            }
            Err(E::RepairUnavailable) => job
                .client
                .provider_stat(id, Workload::Queue, Some(probe))
                .await
                .map_err(|_| E::RepairUnavailable),
            Err(error) => Err(error),
        };
        job.progress.answer();
        match found {
            Ok(()) => break Ok(true),
            Err(E::NotFound | E::InvalidArgument(_)) => break Ok(false),
            Err(E::QuotaExhausted) => break Err(Error::Retry(E::QuotaExhausted)),
            Err(error) => {
                attempt += 1;
                if attempt == STAT_ATTEMPTS {
                    break Err(Error::Retry(error));
                }
            }
        }
    };
    job.done(probe);
    found
}
