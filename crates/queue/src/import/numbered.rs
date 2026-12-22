//! Discover headers before the PAR2 index is available. Only the numbered
//! file path retains a provisional prefix. Other reads require placed bytes.
use futures_util::StreamExt as _;
use infinidysk_core::Par2Proof;
use infinidysk_nntp::{Body, Expect, Numbered};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::articles::{self, Sample};
use super::par2::Par2;
use super::{Error, First, HeaderFailure, Job, Nzb, missing};

pub(super) async fn check_headers(
    job: &Job,
    nzb: &Nzb,
    par2: &Par2,
    firsts: &mut [Option<First>],
    failures: &mut [Option<HeaderFailure>],
    omitted: &[super::Omitted],
) -> Result<(), Error> {
    for (i, first) in firsts.iter_mut().enumerate() {
        let Some(head) = first else { continue };
        let Some(part) = &head.pending else { continue };
        if par2.parity[i] {
            continue;
        }
        let file = &nzb.files[i];
        let id = &file.segments[0].id;
        let n = file.segments.len();
        let prefix = (head.file_size, infinidysk_par2::hash_16k(&part.data));
        let mut options = HashMap::new();
        let bytes = file.bytes();
        let mut repaired = false;
        for (set, size, f) in &par2.files {
            let committed = f.length == head.file_size
                && omitted
                    .iter()
                    .any(|k| Some(k.set) == *set && k.file == f.id && k.file_length == f.length);
            repaired |= committed && (head.len < super::HEAD as u64 || f.hash_16k == prefix.1);
            // An omission can understate the file size. For a first
            // article shorter than 16,384 bytes, compare its complete slice.
            let gap = f.slices.len() > n
                && f.length == head.file_size
                && head.len == *size
                && part.total.is_none_or(|t| t as usize == f.slices.len());
            let hash = if gap && head.len < super::HEAD as u64 {
                f.slices[0].md5
            } else {
                f.hash_16k
            };
            let gap = gap && hash == prefix.1;
            if !committed
                && !gap
                && (f.length > bytes || u128::from(f.length) * 100 < u128::from(bytes) * 95)
            {
                continue;
            }
            // One matching boundary cannot identify the split of an uneven
            // file. A repair can account for missing entries. The first copy's
            // count and length only decide whether that copy is bound here,
            // and whether the slice binds every other copy with this prefix
            // or only one of its length.
            let own = f.slices.len() == n
                || (head.len == *size
                    && (committed || part.total.is_none_or(|t| t as usize == f.slices.len())));
            let check = set
                .and_then(|_| Expect::at(0).source(f, usize::try_from(*size).ok()?))
                // A complete listing of more articles than slices may number
                // a copy of the same checked bytes along the run instead.
                .map(|e| {
                    if committed || file.gap || n <= f.slices.len() {
                        return e;
                    }
                    e.numbered(0, n, 0, f.length, super::proof(*set, *size, f).as_ref())
                });
            options
                .entry((f.length, hash))
                .and_modify(|old| *old = None)
                .or_insert_with(|| check.map(|e| (e, own)));
        }
        // Equal article and slice counts do not establish equal widths.
        // A short first copy may still have an aligned backup.
        let slot = options.get(&prefix).copied();
        let candidate = slot.flatten().and_then(|(e, own)| own.then_some(e));
        let bound = candidate.filter(|e| e.admits(0, head.len));
        let whole = part.data.len() as u64 == head.len;
        // An unbound copy of the slice's length that fails its check is
        // damaged, whatever its numbering. Another copy can still be the slice.
        let damaged = candidate.is_none()
            && whole
            && slot.flatten().is_some_and(|(e, _)| {
                e.admits(0, head.len) && e.check().is_some_and(|c| !c.matches(&part.data))
            });
        let speculative = candidate != bound || damaged || (!options.is_empty() && slot.is_none());
        let disputed = part.total.is_some_and(|t| t as usize != n)
            && bound.is_none()
            && !file.gap
            && !repaired;
        if !speculative && !disputed && bound.is_none() {
            continue;
        }
        let selected = if let Some(body) = bound
            .filter(|_| whole)
            .and_then(|e| part.clone().place(e).ok())
        {
            Some(Sample::Placed(body))
        } else {
            let skip = if whole { part.provider } else { u16::MAX };
            let expected = if disputed {
                Expect::at(0)
                    .measuring(0, n, None, false, None)
                    .ok_or(Error::Unresolved)?
            } else {
                Expect::header()
            };
            match articles::search(job, id, skip, expected, options).await {
                Ok((Some(Sample::Numbered(part)), retained)) if part.part == 1 => {
                    *head = First::numbered(part, retained);
                    continue;
                }
                Ok((reply, _)) => reply,
                Err(Error::Unresolved) => None,
                Err(Error::Retry(_)) if speculative && !disputed => None,
                Err(e) => return Err(e),
            }
        };
        match selected {
            Some(Sample::Placed(body)) => {
                if !job.inspected() {
                    job.client.remember_verified(id, &body);
                }
                *first = Some(First::keep(job, id.clone(), body, n));
            }
            _ if bound.is_none() => {}
            _ => {
                *first = None;
                failures[i] = Some(HeaderFailure::Unresolved);
            }
        }
    }
    Ok(())
}

/// An omitted tail can put the listing below the size filter or leave
/// less than a full prefix. Use a unique verified first slice to check
/// the other positions, without assigning the source name or identity.
pub(super) fn short_listing(input: &super::Input, par2: &Par2) -> Option<Par2Proof> {
    let first = input.first.as_ref()?;
    let check = first.slice?;
    if first.len.checked_mul(input.ids.len() as u64)? >= first.file_size {
        return None;
    }
    let mut candidates = par2.files.iter().filter(|(set, size, f)| {
        set.is_some()
            && f.length == first.file_size
            && *size == first.len
            && f.slices.len() == input.ids.len() + 1
            && usize::try_from(*size)
                .ok()
                .and_then(|w| Expect::at(0).source(f, w))
                .and_then(Expect::check)
                == Some(check)
    });
    let (set, size, file) = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    super::proof(*set, *size, file)
}

/// Discover the actual slot even on a reordered post. If it needs a proof,
/// reject bad content before passing it on to placement.
pub(super) async fn resolve(
    job: &Job,
    id: &str,
    part: Box<Numbered>,
    proof: &Par2Proof,
    expected: Option<Expect>,
) -> Result<Body, Error> {
    let slot = part.slot(proof);
    replace(job, id, part, slot, expected.or(slot)).await
}

/// Place `part` by `direct`, or else take another provider's copy that fits `e`.
async fn replace(
    job: &Job,
    id: &str,
    part: Box<Numbered>,
    direct: Option<Expect>,
    e: Option<Expect>,
) -> Result<Body, Error> {
    let provider = part.provider;
    if let Some(direct) = direct
        && let Ok(body) = part.place(direct)
    {
        return Ok(body);
    }
    // A copy that fails its own slot cannot decide between `e` and that
    // slot. Another provider's copy can prove either: try `e` first.
    for e in [e, direct.filter(|&d| Some(d) != e)].into_iter().flatten() {
        // Boxed: only a copy that does not fit gets here, and callers stay small.
        if let Some(Sample::Placed(body)) =
            Box::pin(articles::alternate(job, id, provider, e)).await?
        {
            return Ok(body);
        }
    }
    Err(Error::Unresolved)
}

pub(super) async fn placed(
    job: &Job,
    id: &str,
    sample: Option<Sample>,
    proof: Option<&Par2Proof>,
    expected: Option<Expect>,
) -> Result<Option<Body>, Error> {
    match sample {
        Some(Sample::Numbered(p)) => Ok(Some(
            resolve(job, id, p, proof.ok_or(Error::Unresolved)?, expected).await?,
        )),
        Some(Sample::Placed(b)) => Ok(Some(b)),
        None => Ok(None),
    }
}

pub(super) async fn ordered(
    job: &Job,
    id: &str,
    sample: Sample,
    expected: Option<Expect>,
) -> Result<Sample, Error> {
    let e = expected.ok_or(Error::Unresolved)?;
    let provider = match &sample {
        Sample::Placed(b) if !e.measures_body(b) => b.provider.unwrap_or(u16::MAX),
        Sample::Numbered(p) if !e.measures_numbered(p) => p.provider,
        _ => return Ok(sample),
    };
    articles::alternate(job, id, provider, e)
        .await?
        .ok_or(Error::Unresolved)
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
    job: &Arc<Job>,
    name: &str,
    ids: &[String],
    first: &First,
    tail: Option<Box<Numbered>>,
    proof: Option<&Par2Proof>,
) -> Result<(Vec<(String, u64)>, bool), Error> {
    let n = ids.len();
    let f = first.file_size;
    // A proof for another size describes another file.
    let proof = proof.filter(|p| p.file_length == f);
    let prefix = first
        .pending
        .as_ref()
        .map_or_else(|| job.head(&ids[0]), |p| p.data.clone());
    // A first article proven to be the first PAR2 slice may carry the
    // slice count instead. The others still have to follow the run.
    let sliced = |t: u32| {
        first.offset == 0
            && match &first.pending {
                Some(p) => Expect::at(0)
                    .measuring(0, n, Some(f), false, proof)
                    .is_some_and(|e| e.measures_slice(p)),
                // Placed with the slice's checksums, or by its posted range
                // when the kept copy is that whole slice.
                None => proof.is_some_and(|p| {
                    t as usize == p.slice_md5.len()
                        && Expect::at(0).slice(p).is_some_and(|e| {
                            e.admits(0, first.len)
                                && e.check().is_some_and(|check| match first.slice {
                                    Some(slice) => slice == check,
                                    None => {
                                        prefix.len() as u64 == first.len && check.matches(&prefix)
                                    }
                                })
                        })
                }),
            }
    };
    if first.total.is_some_and(|t| t as usize != n && !sliced(t))
        || ids.iter().collect::<HashSet<_>>().len() != n
    {
        return Err(Error::Unresolved);
    }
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
                .numbered(0, n, 0, f, proof);
            let body = replace(job, &ids[0], p.clone(), Some(e), Some(e)).await?;
            First::keep(job, ids[0].clone(), body, n);
        }
        return Ok((ids.iter().cloned().zip(sizes).collect(), can_crop));
    }
    let mut can_crop = first.pending.as_ref().is_none_or(|p| p.total.is_some());
    let mut last = if n > 1 {
        let sample = match tail {
            Some(p) => Sample::Numbered(p),
            None => articles::discover(job, &ids[n - 1])
                .await?
                .ok_or_else(|| missing(name))?,
        };
        Some(
            ordered(
                job,
                &ids[n - 1],
                sample,
                Expect::at(first.len).measuring(n - 1, n, Some(f), n > 2, proof),
            )
            .await?,
        )
    } else {
        None
    };
    let mut sizes = vec![(ids[0].clone(), first.len)];
    let mut end = first.len;
    let mut reads = articles::read_ahead((1..n - 1).map(|i| {
        let (job, id) = (Arc::clone(job), ids[i].clone());
        async move { articles::discover(&job, &id).await }
    }));
    for (i, id) in ids.iter().enumerate().skip(1) {
        let sample = if i + 1 == n {
            last.take().ok_or(Error::Unresolved)?
        } else {
            reads
                .next()
                .await
                .ok_or(Error::Unresolved)??
                .ok_or_else(|| missing(name))?
        };
        let sample = ordered(
            job,
            id,
            sample,
            Expect::at(end).measuring(i, n, Some(f), false, proof),
        )
        .await?;
        can_crop &= !matches!(&sample, Sample::Numbered(p) if p.total.is_none());
        let len = sample.len() as u64;
        end += len;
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
            .numbered(0, n, 0, f, proof);
        // A copy whose prefix matched can still differ later on.
        let body = if p.data.len() as u64 == first.len {
            replace(job, &ids[0], p.clone(), Some(e), Some(e)).await?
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
            .numbered(n - 1, n, 0, f, proof);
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
