//! Body reads use the job's slots. The existence sample shares STAT slots across jobs. Only body
//! fetches count against an inspection's article budget.

use std::future::Future;

use infinidysk_core::trace::Probe;
use infinidysk_nntp::{Body, Expect, Workload};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinSet;

use super::{Error, Job, STAT_ATTEMPTS, WINDOW};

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
            file_size: b.file_size,
            total: b.total,
        }))
}

async fn read(
    job: &Job,
    id: &str,
    expect: Option<Expect>,
    scan: bool,
) -> Result<Option<Body>, Error> {
    use infinidysk_nntp::Error as E;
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
    match body {
        Ok(body) => {
            job.received(body.data.len())?;
            Ok(Some(body))
        }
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
    Ok((read(job, id, expect, scan).await?, hidden))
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
