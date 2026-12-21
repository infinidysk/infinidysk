//! Discover headers before the PAR2 index is available. Only the numbered
//! file path retains a provisional prefix. Other reads require placed bytes.
use futures_util::{StreamExt as _, stream};
use infinidysk_core::Par2Proof;
use infinidysk_nntp::{Body, Expect, Numbered};
use std::collections::{HashMap, HashSet};

use super::articles::{self, Sample};
use super::par2::Par2;
use super::{CONCURRENCY, Error, First, HEAD, HeaderFailure, Job, Nzb, missing};

pub(super) async fn check_headers(
    job: &Job,
    nzb: &Nzb,
    par2: &Par2,
    firsts: &mut [Option<First>],
    failures: &mut [Option<HeaderFailure>],
) -> Result<(), Error> {
    for (i, first) in firsts.iter_mut().enumerate() {
        let Some(head) = first else { continue };
        if par2.parity[i] || par2.files.is_empty() {
            continue;
        }
        let file = &nzb.files[i];
        let id = &file.segments[0].id;
        let len = head.len;
        let prefix = (
            head.file_size,
            infinidysk_par2::hash_16k(
                &head
                    .pending
                    .as_ref()
                    .map_or_else(|| job.head(id), |p| p.data.clone()),
            ),
        );
        let mut options = HashMap::new();
        let bytes = file.bytes();
        if len >= HEAD as u64 || len == head.file_size {
            for (set, size, f) in &par2.files {
                if f.length != head.file_size
                    || f.length > bytes
                    || u128::from(f.length) * 100 < u128::from(bytes) * 95
                {
                    continue;
                }
                let check = set.and_then(|_| {
                    Expect::exact(0, u32::try_from(len).ok()?)
                        .source(f, usize::try_from(*size).ok()?)
                });
                options
                    .entry((f.length, f.hash_16k))
                    .and_modify(|old| *old = None)
                    .or_insert(check);
            }
        }
        let bound = options.get(&prefix).copied().flatten();
        let speculative = !options.is_empty() && !options.contains_key(&prefix);
        if !speculative && (bound.is_none() || head.pending.is_none()) {
            continue;
        }
        let Some(provider) = head.provider else {
            continue;
        };
        let valid = head.pending.as_ref().and_then(|part| {
            bound.and_then(|e| {
                if part.data.len() as u64 != len {
                    return None;
                }
                part.clone().place(e).ok()
            })
        });
        let selected = if let Some(body) = valid {
            Some(Sample::Placed(body))
        } else {
            let skip = if head
                .pending
                .as_ref()
                .is_none_or(|p| p.data.len() as u64 == len)
            {
                provider
            } else {
                u16::MAX
            };
            match articles::alternate(job, id, skip, Expect::header(), options).await {
                Ok(reply) => reply,
                Err(Error::Unresolved) => None,
                Err(e) => return Err(e),
            }
        };
        match selected {
            Some(Sample::Placed(body)) => {
                if !job.inspected() {
                    job.client.remember_verified(id, &body);
                }
                *first = Some(First::keep(job, id.clone(), body, file.segments.len()));
            }
            Some(Sample::Numbered(other)) => {
                let part = other;
                head.provider = Some(part.provider);
                head.len = part.data.len() as u64;
                head.file_size = part.file_size;
                head.total = part.total;
                head.pending = Some(part);
            }
            None if speculative => {}
            None => {
                *first = None;
                failures[i] = Some(HeaderFailure::Unresolved);
            }
        }
    }
    Ok(())
}

/// Discover the actual slot even on a reordered post. If it needs a proof,
/// reject bad content before passing it on to placement.
pub(super) async fn resolve(
    job: &Job,
    id: &str,
    part: Box<Numbered>,
    proof: &Par2Proof,
) -> Result<Body, Error> {
    let e = part.slot(proof).ok_or(Error::Unresolved)?;
    let provider = part.provider;
    if let Ok(body) = part.place(e) {
        return Ok(body);
    }
    match articles::alternate(job, id, provider, e, HashMap::new()).await? {
        Some(Sample::Placed(body)) => Ok(body),
        _ => Err(Error::Unresolved),
    }
}

pub(super) async fn placed(
    job: &Job,
    id: &str,
    proof: Option<&Par2Proof>,
) -> Result<Option<Body>, Error> {
    match articles::discover(job, id).await? {
        Some(Sample::Numbered(p)) => Ok(Some(
            resolve(job, id, p, proof.ok_or(Error::Unresolved)?).await?,
        )),
        Some(Sample::Placed(b)) => Ok(Some(b)),
        None => Ok(None),
    }
}

// Scoped to a single queue attempt. A conflicting read invalidates its file.
pub(super) struct Measurement {
    identity: (u64, u64, Option<u32>, Option<u16>, [u8; 16]),
    sizes: Vec<u64>,
    can_crop: bool,
}

// Use each article's length once in numbered order. Multiplying by the
// current length can silently permute a perfectly contiguous uneven file.
pub(super) async fn measure(
    job: &Job,
    name: &str,
    ids: &[String],
    first: &First,
    tail: Option<Box<Numbered>>,
) -> Result<(Vec<(String, u64)>, bool), Error> {
    let n = ids.len();
    let f = first.file_size;
    if first.total.is_some_and(|t| t as usize != n) || ids.iter().collect::<HashSet<_>>().len() != n
    {
        return Err(Error::Unresolved);
    }
    let prefix = first
        .pending
        .as_ref()
        .map_or_else(|| job.head(&ids[0]), |p| p.data.clone());
    let identity = (
        first.file_size,
        first.len,
        first.total,
        first.provider,
        infinidysk_par2::hash_16k(&prefix),
    );
    let saved = job
        .bodies()
        .measured
        .get(ids)
        .filter(|m| m.identity == identity)
        .map(|m| (m.sizes.clone(), m.can_crop));
    if let Some((sizes, can_crop)) = saved {
        if let Some(p) = &first.pending
            && p.data.len() as u64 == first.len
        {
            let e = Expect::exact(0, u32::try_from(first.len).map_err(|_| Error::Unresolved)?)
                .numbered(0, n, 0, f, None);
            First::keep(
                job,
                ids[0].clone(),
                p.clone().place(e).map_err(|_| Error::Unresolved)?,
                n,
            );
        }
        return Ok((ids.iter().cloned().zip(sizes).collect(), can_crop));
    }
    let mut can_crop = first.pending.as_ref().is_none_or(|p| p.total.is_some());
    let mut last = None;
    let mut sizes = vec![(ids[0].clone(), first.len)];
    let mut end = first.len;
    let through = n - usize::from(tail.is_some());
    let mut reads = stream::iter(1..through)
        .map(|i| articles::discover(job, &ids[i]))
        .buffered(CONCURRENCY);
    for (i, id) in ids.iter().enumerate().skip(1) {
        let sample = if i == through {
            Sample::Numbered(tail.clone().ok_or(Error::Unresolved)?)
        } else {
            reads
                .next()
                .await
                .ok_or(Error::Unresolved)??
                .ok_or_else(|| missing(name))?
        };
        let len = match &sample {
            Sample::Placed(b)
                if b.file_size == f
                    && b.offset == end
                    && b.part.is_none_or(|p| p as usize == i + 1)
                    && b.total.is_none_or(|t| t as usize == n) =>
            {
                b.data.len()
            }
            Sample::Numbered(b)
                if b.file_size == f
                    && b.part as usize == i + 1
                    && b.total.is_none_or(|t| t as usize == n) =>
            {
                can_crop &= b.total.is_some();
                b.data.len()
            }
            _ => return Err(Error::Unresolved),
        };
        if len == 0 {
            return Err(Error::Unresolved);
        }
        end = end
            .checked_add(len as u64)
            .filter(|&e| e <= f)
            .ok_or(Error::Unresolved)?;
        let len = len as u64;
        can_crop &= if i + 1 < n {
            len == first.len
        } else {
            len <= first.len
        };
        if i + 1 == n {
            last = Some(sample);
        }
        sizes.push((id.clone(), len));
    }
    if end != f {
        return Err(Error::Unresolved);
    }
    if let Some(p) = &first.pending {
        let e = Expect::exact(0, u32::try_from(first.len).map_err(|_| Error::Unresolved)?)
            .numbered(0, n, 0, f, None);
        let body = if p.data.len() as u64 == first.len {
            p.clone().place(e).map_err(|_| Error::Unresolved)?
        } else {
            articles::fetch(job, &ids[0], Some(e))
                .await?
                .ok_or_else(|| missing(name))?
        };
        if !job.inspected() {
            job.client.remember_verified(&ids[0], &body);
        }
        First::keep(job, ids[0].clone(), body, n);
    }
    if let Some(sample) = last {
        let len = sizes[n - 1].1;
        let e = Expect::exact(f - len, u32::try_from(len).map_err(|_| Error::Unresolved)?)
            .numbered(n - 1, n, 0, f, None);
        let body = match sample {
            Sample::Placed(b) => b,
            Sample::Numbered(p) => p.place(e).map_err(|_| Error::Unresolved)?,
        };
        let id = &ids[n - 1];
        if !job.inspected() {
            job.client.remember_verified(id, &body);
        }
        job.hold(
            id.clone(),
            super::Held {
                inferred: body.inferred,
                ..super::Held::whole(body.offset, body.data)
            },
        );
    }
    job.bodies().measured.insert(
        ids.to_vec(),
        Measurement {
            identity,
            sizes: sizes.iter().map(|s| s.1).collect(),
            can_crop,
        },
    );
    Ok((sizes, can_crop))
}
