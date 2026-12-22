//! Body reads use the job's slots. The existence sample shares STAT slots across jobs. Only body
//! fetches count against an inspection's article budget.

use std::future::Future;

use futures_util::{Stream, StreamExt as _, stream};
use infinidysk_core::trace::Probe;
use infinidysk_nntp::{Body, Expect, Workload};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;

use super::{CONCURRENCY, Error, Job, STAT_ATTEMPTS, WINDOW};

/// What placement keeps of a decoded article copy instead of its bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Placed {
    pub(super) offset: u64,
    pub(super) len: u64,
    /// `None` when the bytes were not hashed, which proves nothing about another copy.
    pub(super) digest: Option<[u8; 32]>,
}

/// Tells copies of one decoded range apart. A valid yEnc CRC does not: each posting
/// carries its own.
pub(super) fn digest(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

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

/// Runs up to [`CONCURRENCY`] `reads` ahead, returning results in input order. Each read
/// is its own task, so it can finish and release its request slot while the caller waits
/// for a slot between results. Dropping the stream aborts the reads.
pub(super) fn read_ahead<'a, F>(
    reads: impl Iterator<Item = F> + Send + 'a,
) -> impl Stream<Item = F::Output> + Send + 'a
where
    F: Future<Output: Send> + Send + 'static,
{
    stream::iter(reads.map(|read| AbortOnDropHandle::new(tokio::spawn(read))))
        .buffered(CONCURRENCY)
        .map(|joined| match joined {
            Ok(value) => value,
            // The handle aborts its task only when dropped, so this is a panic.
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        })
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
) -> Result<Option<Placed>, Error> {
    Ok(read(job, id, expect, job.verify_article_offsets)
        .await?
        .map(|b| Placed {
            offset: b.offset,
            len: b.data.len() as u64,
            digest: Some(digest(&b.data)),
        }))
}

#[derive(Clone)]
pub(super) enum Sample {
    Placed(Body),
    Numbered(Box<infinidysk_nntp::Numbered>),
}

impl Sample {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Placed(b) => b.data.len(),
            Self::Numbered(p) => p.data.len(),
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

/// Only reuse a winning alternate when it satisfies this particular slice.
pub(super) fn verified(job: &Job, id: &str, expect: Expect) -> Option<Body> {
    expect.check()?;
    let bodies = job.bodies();
    if bodies.followed.is_empty() {
        return None;
    }
    let prior = bodies
        .followed
        .get(&(id.to_owned(), expect))
        .or_else(|| bodies.followed.get(&(id.to_owned(), Expect::header())))?;
    let Sample::Placed(body) = prior.as_ref()?.clone() else {
        return None;
    };
    drop(bodies);
    (expect.admits_body(&body) && expect.accepts_evidence(body.inferred)).then_some(body)
}

pub(super) async fn alternate(
    job: &Job,
    id: &str,
    provider: u16,
    expect: Expect,
) -> Result<Option<Sample>, Error> {
    let (sample, _) = search(job, id, provider, expect, std::collections::HashMap::new()).await?;
    Ok(sample)
}

/// The second result says whether the job has reserved the full sample.
pub(super) async fn search(
    job: &Job,
    id: &str,
    provider: u16,
    expect: Expect,
    prefixes: infinidysk_nntp::Prefixes,
) -> Result<(Option<Sample>, bool), Error> {
    let filtered = !prefixes.is_empty();
    let key = (id.to_owned(), expect);
    let previous = job.bodies().followed.get(&key).cloned();
    if let Some(previous) = previous {
        // An ID can be shared by listings with different candidate sources.
        if !filtered {
            return Ok((previous, true));
        }
        if let Some(hit) = previous.filter(|sample| {
            let (size, data, inferred) = match sample {
                Sample::Placed(b) => (b.file_size, &b.data, b.inferred),
                Sample::Numbered(p) => (p.file_size, &p.data, None),
            };
            let Some(slot) = prefixes.get(&(size, infinidysk_par2::hash_16k(data))) else {
                return expect != Expect::header();
            };
            slot.is_none_or(|(e, every)| {
                // Another length is evidence only, unless the slice binds
                // every copy. A header copy it binds must be that slice, as
                // in a fresh search.
                ((expect != Expect::header() || !every) && !e.admits(0, data.len() as u64))
                    || matches!(sample, Sample::Placed(b) if e.accepts_evidence(inferred)
                        && (expect != Expect::header() || e.checks_body(b)))
            })
        }) {
            return Ok((Some(hit), true));
        }
    }
    if let Some(b) = verified(job, id, expect) {
        return Ok((Some(Sample::Placed(b)), true));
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
    // Excluding a provider can never prove that the ID is missing.
    let sample = match result {
        Err(infinidysk_nntp::Error::NotFound | infinidysk_nntp::Error::Unresolved) => None,
        other => classify(job, id, other)?,
    };
    let mut bodies = job.bodies();
    let retained = bodies.reserve_pending(sample.as_ref().map_or(0, Sample::len));
    // A filtered miss says nothing about a different set of sources.
    if retained && (sample.is_some() || !filtered) {
        bodies.followed.insert(key, sample.clone());
        drop(bodies);
        if let Some(Sample::Placed(b)) = &sample {
            job.hold(
                id.to_owned(),
                super::Held {
                    inferred: b.inferred,
                    ..super::Held::whole(b.offset, b.data.clone())
                },
            );
        }
    }
    Ok((sample, retained))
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
