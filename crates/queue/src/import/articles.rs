//! Body reads use the job's slots. The existence sample shares STAT slots across jobs. Only body
//! fetches count against an inspection's article budget.

use std::future::Future;

use infinidysk_core::trace::Probe;
use infinidysk_nntp::{Body, Expect, Workload};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinSet;

use super::{Error, First, Headers, Job, Listing, STAT_ATTEMPTS, WINDOW};

/// What placement keeps of a decoded article copy instead of its bytes.
#[derive(Clone, Copy)]
pub(super) struct Placed {
    pub(super) offset: u64,
    pub(super) len: u64,
    /// `None` when the bytes were not hashed, which proves nothing about another copy.
    pub(super) digest: Option<[u8; 32]>,
    /// `=ybegin size=`, or 0 when absent. It bounds a file whose first part omits it.
    pub(super) file_size: u64,
    /// `=ybegin total=`.
    pub(super) total: Option<u32>,
}

impl Placed {
    pub(super) fn from_body(body: &Body, hash: bool) -> Self {
        Self {
            offset: body.offset,
            len: body.data.len() as u64,
            digest: hash.then(|| digest(&body.data)),
            file_size: body.file_size,
            total: body.total,
        }
    }
}

/// Copies compare by range and bytes only: two postings of the same bytes may carry
/// different `=ybegin` headers and still agree.
impl PartialEq for Placed {
    fn eq(&self, other: &Self) -> bool {
        (self.offset, self.len, self.digest) == (other.offset, other.len, other.digest)
    }
}

impl Eq for Placed {}

impl std::hash::Hash for Placed {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.offset, self.len, self.digest).hash(state);
    }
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

pub(super) enum Reply {
    Found(Body, Option<Expect>),
    Misplaced(Option<Expect>),
    Missing(Option<Expect>),
}

/// A misplaced first entry can be an extra copy ahead of the real header.
/// Only try the next entry after all providers have had a chance to fit the first.
/// Return whether the first entry was misplaced so a failed search can
/// distinguish a gap in the NZB from an unavailable article without a reread.
pub(super) async fn header(
    job: &Job,
    listing: &Listing,
    headers: &Headers,
    length: Option<u32>,
    bound: bool,
) -> Result<(Option<First>, bool), Error> {
    let id = &listing.ids[0];
    let start = length.map_or_else(|| Expect::at(0), |len| Expect::exact(0, len));
    // A committed repair already identifies this source. Discover its header
    // in the same provider order as the proof, without warming a numbered backup.
    let number = |i: usize| if bound { None } else { listing.numbers[i] };
    let expect = start.with_number(number(0));
    match request(job, id, Some(expect), false).await? {
        Reply::Found(body, searched) => Ok((
            Some(First::keep(job, listing, 0, body, searched, headers)),
            false,
        )),
        // The next ID already supplied the boundary of this exact range.
        Reply::Misplaced(_) | Reply::Missing(_) if length.is_some() => Ok((None, true)),
        Reply::Misplaced(_) => {
            // Inspection stops at the first ID. Recovering a later header
            // can require placing every article of a source file.
            let Some(next) = listing.ids.get(1).filter(|s| !job.inspected() && *s != id) else {
                return Ok((None, true));
            };
            // Classify the copy chosen for the actual header entry. Placement
            // still comes first. A later surplus removal clears stored numbers.
            // ponytail: cover one leading repost. Extend only with a bounded search budget.
            let expect = Some(Expect::at(0).with_number(number(1)));
            let (body, searched) = read(job, next, expect, false).await?;
            let first = body.map(|body| First::keep(job, listing, 1, body, searched, headers));
            Ok((first, true))
        }
        Reply::Missing(_) => Ok((None, false)),
    }
}

/// A body, or `None` when no provider has a usable copy at the requested placement.
pub(super) async fn fetch(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
) -> Result<Option<Body>, Error> {
    read(job, id, expect, false).await.map(|(body, _)| body)
}

/// Full verification skips caching these bodies. Ordinary head, tail and
/// metadata reads still warm the playback cache.
pub(super) async fn position(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
    scan: bool,
) -> Result<Option<Placed>, Error> {
    Ok(read(job, id, expect, scan || job.verify_article_offsets)
        .await?
        .0
        .map(|b| Placed::from_body(&b, true)))
}

pub(super) async fn read(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
    scan: bool,
) -> Result<(Option<Body>, Option<Expect>), Error> {
    Ok(match request(job, id, expect, scan).await? {
        Reply::Found(body, searched) => (Some(body), searched),
        Reply::Missing(searched) | Reply::Misplaced(searched) => (None, searched),
    })
}

pub(super) async fn request(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
    scan: bool,
) -> Result<Reply, Error> {
    use infinidysk_nntp::Error as E;
    let (_slot, probe) = job.slot().await;
    // After the slot: only the requests in flight can pass the budget.
    job.charge()?;
    job.progress.request();
    let (body, searched) = if scan {
        (job.client.scan_body(id, &probe, expect).await, None)
    } else {
        job.client
            .import_body(id, &probe, expect, job.inspected())
            .await
    };
    job.progress.answer();
    job.done(&probe);
    match body {
        Ok(body) => {
            job.received(body.data.len())?;
            Ok(Reply::Found(body, searched))
        }
        Err(E::NotFound) => {
            job.missed(id);
            Ok(Reply::Missing(searched))
        }
        Err(E::Placement(_)) => Ok(Reply::Misplaced(searched)),
        Err(E::CrcMismatch { .. } | E::Yenc(_) | E::TooLarge | E::InvalidArgument(_)) => {
            Ok(Reply::Missing(searched))
        }
        Err(error) => Err(Error::Retry(error)),
    }
}

/// A body for a proof, and why the article's patch could not be read. The client hides that
/// error behind a provider's copy, which can be the wrong one the patch replaces. A lost or
/// corrupt patch never comes back, so it is no reason to retry.
pub(super) async fn prove_body(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
    scan: bool,
) -> Result<(Option<Body>, Option<Error>), Error> {
    use infinidysk_nntp::Error as E;
    let hidden = match job.client.repaired(id, None).await {
        Ok(Some(body)) if expect.is_none_or(|e| e.admits_body(&body)) => {
            return Ok((Some(body), None));
        }
        Err(error @ (E::RepairUnavailable | E::Repair(_))) => Some(Error::Retry(error)),
        _ => None,
    };
    Ok((read(job, id, expect, scan).await?.0, hidden))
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
            // A lost or corrupt repair never comes back: only a provider can have the article.
            Ok(None) | Err(E::DamagedRepair(_)) => {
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
