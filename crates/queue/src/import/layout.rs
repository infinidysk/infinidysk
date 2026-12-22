//! Segment layouts: the decoded size and offset of every segment of a posted file, from
//! yEnc headers.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{StreamExt as _, stream};
use infinidysk_core::repair::Omitted;
use infinidysk_core::{ByteRange, FilePart, Par2Proof, Segment, Segments};
use infinidysk_nntp::{Articles, Body, Expect};

use super::articles::{Placed, Sample, digest, discover, fetch, join_all, position, read_ahead};
use super::numbered::{self, placed};
use super::par2::{Par2, proof};
use super::{CONCURRENCY, Error, First, HEAD, Held, Input, Job, Volume, lacks, missing, tail_from};

use crate::nzb;

/// NZB sizes include yEnc escapes. Their variation on random data grows with
/// the square root of the size. Allow for the spread across large postings
/// and changes in header digits. Only decoded bodies can disprove a layout.
// ponytail: cap speculative reads at four pairs per file. Smaller shifts or
// inaccurate counts can hide another split until an import read reaches it.
// Probe all yEnc ranges if they become available without full BODY transfers.
pub(super) fn suspects(listing: &[nzb::Segment]) -> Vec<[usize; 2]> {
    let mut pairs: Vec<[usize; 2]> = Vec::new();
    let [_, middle @ .., _] = listing else {
        return pairs;
    };
    for _ in 0..4 {
        let rest = middle
            .iter()
            .zip(1..)
            .filter(|(_, i)| !pairs.iter().any(|pair| pair.contains(i)));
        let (Some((low, i)), Some((high, j))) = (
            rest.clone().min_by_key(|(s, _)| s.bytes),
            rest.max_by_key(|(s, _)| s.bytes),
        ) else {
            break;
        };
        if high.bytes - low.bytes <= (2 * high.bytes.isqrt()).max(16) {
            break;
        }
        pairs.push([i.min(j), i.max(j)]);
    }
    pairs
}

/// Only adjacent articles can trade bytes. If distant probes disagree,
/// measure the intervening offsets even if uniform backups exist.
async fn check_pair(
    job: &Job,
    name: &str,
    ids: &[String],
    part: u64,
    [i, j]: [usize; 2],
    proof: Option<&Par2Proof>,
) -> Result<Option<[u64; 2]>, Error> {
    let (left, right) = tokio::try_join!(discover(job, &ids[i]), discover(job, &ids[j]))?;
    // A short or long numbered part can move the start of the other
    // probe. Establish both starts before applying any slice checks.
    let probes = [(i, &left), (j, &right)];
    if probes
        .iter()
        .any(|(_, p)| matches!(p, Some(Sample::Numbered(_))))
        && (proof.is_none()
            || probes.into_iter().any(|(index, p)| match p {
                Some(Sample::Numbered(p)) => p.data.len() as u64 != part,
                Some(Sample::Placed(b)) => {
                    b.offset != index as u64 * part || b.data.len() as u64 != part
                }
                None => false,
            }))
    {
        return Ok(None);
    }
    let read = |index: usize, sample| {
        placed(
            job,
            &ids[index],
            sample,
            proof,
            proof.and_then(|p| Expect::at(index as u64 * part).slice(p)),
        )
    };
    let (left, right) = tokio::try_join!(read(i, left), read(j, right))?;
    let (left, right) = match (left, right) {
        (Some(left), Some(right)) => (left, right),
        probes => {
            // A probe is speculative: the article may serve only blocked members.
            // Keep the uniform lengths and let check_articles fail the outputs that
            // use it. A probe that was read must still fit them, from another
            // provider if its first copy does not.
            let len = u32::try_from(part).expect("MAX_DECODED_LEN fits in u32");
            for (index, body) in [(i, probes.0), (j, probes.1)] {
                let expected = Expect::exact(index as u64 * part, len);
                match body {
                    Some(b) if !expected.admits_body(&b) => {
                        if fetch(job, &ids[index], Some(expected)).await?.is_none() {
                            return Err(missing(name));
                        }
                    }
                    Some(_) => {}
                    None if ids[index].is_empty() => return Err(missing(name)),
                    // An inspection reports the miss itself, like an unavailable tail.
                    None if job.inspected() => {}
                    None => {
                        job.bodies().unavailable_tails.insert(ids[index].clone());
                    }
                }
            }
            return Ok(Some([part, part]));
        }
    };
    let start = i as u64 * part;
    let end = (j as u64 + 1) * part;
    // A shift through either outer edge also moves a neighboring article.
    // Fitting backups for this pair alone cannot place that neighbor.
    if left.offset != start || right.offset.checked_add(right.data.len() as u64) != Some(end) {
        return Ok(None);
    }
    let a = left.data.len() as u64;
    let b = right.data.len() as u64;
    if j != i + 1 {
        return Ok((a == part && b == part).then_some([a, b]));
    }
    // Either neighbor can identify the exact span to ask another provider for.
    let lengths = [right.offset.saturating_sub(start), a, part];
    'boundary: for (k, &a) in lengths.iter().enumerate() {
        if !(1..2 * part).contains(&a) || lengths[..k].contains(&a) {
            continue;
        }
        let b = 2 * part - a;
        for (index, body, offset, len) in [(i, &left, start, a), (j, &right, end - b, b)] {
            let len = u32::try_from(len).expect("twice MAX_DECODED_LEN fits in u32");
            let expected = Expect::exact(offset, len);
            if !expected.admits_body(body)
                && fetch(job, &ids[index], Some(expected)).await?.is_none()
            {
                continue 'boundary;
            }
        }
        return Ok(Some([a, b]));
    }
    Ok(None)
}

/// Decoded segment sizes. Posters split files into equal parts, so the first part's size
/// and the file size give every offset; the last segment's yEnc header confirms it. Some
/// posters write a wrong `=ybegin size=` but right offsets: a last segment ending past it
/// counts when the file is a RAR volume or matches its PAR2 length. Skipped numbers, repeated
/// IDs or a conflicting read can expose a repost even when both ends fit. With offset
/// verification enabled, check the interior even without those signals.
#[allow(clippy::too_many_arguments)] // File evidence and the committed repairs for that file.
pub(super) async fn layout(
    job: &Arc<Job>,
    name: String,
    ids: Vec<String>,
    pairs: &[[usize; 2]],
    first: First,
    proof: Option<Par2Proof>,
    gap: bool,
    conflict: bool,
    archive: bool,
    repairs: &[Omitted],
) -> Result<Volume, Error> {
    let n = ids.len() as u64;
    let part = first.len;
    let total = first.file_size;
    let last = total
        .checked_sub(part * (n - 1))
        .filter(|&last| first.offset == 0 && last > 0 && last <= part);
    let proven = proof.as_ref().map(|p| p.file_length);
    let complete = |end: u64| end == total || proven == Some(end) || (archive && end > total);
    let tail = usize::try_from(n - 1).expect("segment count came from a Vec");
    // The listing is then not the posted order, and only decoded offsets can place it.
    // For a RAR volume or a file PAR2 sizes, the last article is still read first: it can
    // show the posted size and part count wrong.
    let repeated = {
        let mut seen = HashSet::with_capacity(ids.len());
        !ids.iter().all(|id| seen.insert(id.as_str()))
    };
    if repeated {
        tracing::debug!(
            target: "infinidysk_queue::import",
            file = name,
            segments = n,
            reason = "the NZB lists the same article more than once",
            "not trusting the listed order"
        );
    }
    // Keep the early exit when both the numbering and size show a short
    // listing. If the count fits, let the decoded offsets decide.
    let gap = gap && !repeated;
    let unordered = repeated || gap || conflict;
    if first.pending.is_some() && repairs.is_empty() {
        let (sizes, can_crop) =
            numbered::measure(job, &name, &ids, &first, None, proof.as_ref()).await?;
        return Ok(Volume {
            can_crop,
            ..volume(name, sizes, true, proof)
        });
    }
    let count_short = first.total.is_some_and(|t| u64::from(t) > n);
    let mut short = (gap || count_short) && !(last.is_some() && (gap || conflict));
    let verify = job.verify_article_offsets && n > 2;
    // Taken before the body is cut. Only offset verification compares it.
    let placed = |b: &Body| Placed {
        offset: b.offset,
        len: b.data.len() as u64,
        digest: verify.then(|| digest(&b.data)),
    };
    // A fitting tail proves the combined length of the preceding articles,
    // but two interior lengths can change by opposite amounts.
    let aligned = proof.as_ref().filter(|p| {
        p.file_length == total
            && p.slice_md5.len() == ids.len()
            && Expect::exact(0, u32::try_from(part).unwrap_or_default())
                .slice(p)
                .is_some()
    });
    // `last_copy` is the decoded tail, or `None` when it is unavailable.
    let fit = async |ids: Vec<String>, last: u64, last_copy: Option<Placed>| {
        let fallback = async || {
            if last_copy.is_some() {
                return measure(job, &name, &ids, complete, false, &[], proof.as_ref()).await;
            }
            // Infer only the unavailable tail. Prove every preceding byte.
            let prefix = |end| end == total - last;
            let (mut sizes, can_crop) =
                measure(job, &name, &ids[..tail], prefix, false, &[], proof.as_ref()).await?;
            sizes.push((ids[tail].clone(), last));
            Ok((sizes, can_crop))
        };
        if unordered || (verify && last_copy.is_none()) {
            return fallback().await;
        }
        if verify {
            // STAT cannot distinguish a repost with a new ID. Reuse both ends
            // and place the interior by decoded offset before building outputs.
            // ponytail: each retry reads the file again. Persist verified ranges
            // per NZB generation if retries prove too costly.
            let (mut bodies, can_crop) = positions(
                job,
                &ids[1..tail],
                proof.as_ref(),
                // The claimed size can be shorter than the last article itself.
                Some((part, total.saturating_sub(last), total)),
            )
            .await?;
            bodies.insert(
                0,
                Some(Placed {
                    offset: 0,
                    len: part,
                    digest: first.digest,
                }),
            );
            bodies.push(last_copy);
            // A complete permutation needs no more requests. Before trying
            // individual gaps, check the listed order in bounded batches.
            let proof = proof.as_ref();
            match place(job, &name, &ids, &bodies, complete, &[], proof, false).await {
                Err(Error::Missing(_)) => {}
                result => return result.map(|sizes| (sizes, can_crop)),
            }
            let len = u32::try_from(part).expect("MAX_DECODED_LEN fits in u32");
            let disputed = (1..tail)
                .filter(|&i| bodies[i].is_none_or(|b| (b.offset, b.len) != (part * i as u64, part)))
                .map(|i| {
                    let (job, id) = (Arc::clone(job), ids[i].clone());
                    let expected = Expect::exact(part * i as u64, len)
                        .numbered(i, ids.len(), 0, total, proof)
                        .complete();
                    async move { (i, position(&job, &id, Some(expected)).await) }
                });
            let mut copies = HashMap::new();
            let mut fixed = Vec::new();
            let mut unresolved = false;
            for (i, copy) in join_all(disputed).await {
                match copy {
                    Ok(Some(copy)) => {
                        copies.insert(copy.offset, (i, copy));
                    }
                    Ok(None) => fixed.push(i),
                    // Only this other copy is unproven, not the one already read.
                    Err(Error::Unresolved) if bodies[i].is_some() => {
                        unresolved = true;
                        fixed.push(i);
                    }
                    Err(error) => return Err(error),
                }
            }
            // An ID with no listed copy must keep its decoded position. That
            // can force another ID to keep its position too, as in a swap.
            while let Some(i) = fixed.pop() {
                if let Some(body) = bodies[i]
                    && let Some((j, _)) = copies.remove(&body.offset)
                {
                    fixed.push(j);
                }
            }
            if !copies.is_empty() {
                let mut fitted = bodies.clone();
                for (i, copy) in copies.into_values() {
                    fitted[i] = Some(copy);
                }
                match place(job, &name, &ids, &fitted, complete, &[], proof, false).await {
                    Err(Error::Missing(_)) => {}
                    result => return result.map(|sizes| (sizes, can_crop)),
                }
            }
            let arranged = arrange(job, &name, &ids, &bodies, complete, &[], proof, true).await;
            return match arranged {
                // Every article was read. A copy without a proven place could
                // still have completed the file.
                Err(Error::Missing(_)) if unresolved && bodies.iter().all(Option::is_some) => {
                    Err(Error::Unresolved)
                }
                arranged => agreed(&name, arranged?).map(|sizes| (sizes, can_crop)),
            };
        }
        let mut lengths = vec![part; ids.len()];
        lengths[tail] = last;
        for &[i, j] in pairs {
            let [a, b] = match check_pair(job, &name, &ids, part, [i, j], aligned).await {
                Ok(Some(pair)) => pair,
                Ok(None) => return fallback().await,
                Err(e) => return Err(e),
            };
            lengths[i] = a;
            lengths[j] = b;
        }
        Ok((ids.into_iter().zip(lengths).collect(), true))
    };
    // A RAR volume's last article: the headers closing the volume, from where its scan
    // resumes. Any other file's whole, since media structure reads (an MP4 `moov`) land
    // anywhere in it.
    let last_held = |b: Body| {
        let inferred = b.inferred;
        let held = match first.resume {
            Some(resume) if archive => {
                let tail = tail_from(resume, b.offset, b.data.len());
                Held::cut(b.offset, b.data, HEAD, tail)
            }
            _ => Held::whole(b.offset, b.data),
        };
        Held { inferred, ..held }
    };
    let mut cached = Vec::new();
    let mut trusted = true;
    let (sizes, can_crop) = match last {
        // The original listing can still have a plausible count and both ends.
        _ if !repairs.is_empty() => {
            measure(job, &name, &ids, complete, false, repairs, proof.as_ref()).await?
        }
        Some(last) if n == 1 => (ids.into_iter().map(|id| (id, last)).collect(), true),
        // No expected offset: a wrong part must reach `measure`, not look missing.
        _ if n > 1
            && first.offset == 0
            && (archive || proven.is_some() || (last.is_some() && !unordered)) =>
        {
            let tail_body =
                match super::articles::sample(job, &ids[tail], Some(Expect::discovery()), false)
                    .await?
                {
                    Some(Sample::Placed(b)) => Some(b),
                    Some(Sample::Numbered(p)) => {
                        let expected = aligned.and_then(|p| Expect::at(part * (n - 1)).slice(p));
                        let slot = proof.as_ref().and_then(|proof| p.slot(proof));
                        let ordered = !unordered
                            && u64::from(p.part) == n
                            && p.total.is_none_or(|count| u64::from(count) == n)
                            && p.file_size == total;
                        // The apparent tail may be an interior slice of a
                        // short listing or the end of a different split.
                        // Check its start against the preceding lengths.
                        let ambiguous = ordered
                            && p.total.is_none()
                            && slot.is_some_and(|e| e.offset + p.data.len() as u64 != total);
                        let uneven = ordered && expected.is_some() && slot.is_none();
                        let body = if ambiguous {
                            None
                        } else if expected.is_none()
                            && let Some(slot) = slot
                        {
                            // A copy that does not hold the slice its number
                            // names shows nothing about where the tail starts.
                            // Measure this entry in the run instead.
                            p.place(slot).ok()
                        } else if let Some(source) = proof.as_ref().filter(|_| expected.is_some()) {
                            match numbered::resolve(job, &ids[tail], p, source, expected).await {
                                Ok(body) => Some(body),
                                Err(Error::Unresolved) if uneven => None,
                                Err(e) => return Err(e),
                            }
                        } else {
                            let (sizes, can_crop) = numbered::measure(
                                job,
                                &name,
                                &ids,
                                &first,
                                Some(p),
                                proof.as_ref(),
                            )
                            .await?;
                            return Ok(Volume {
                                can_crop,
                                ..volume(name, sizes, true, proof)
                            });
                        };
                        if let Some(body) = body {
                            if !job.inspected() {
                                job.client.remember_verified(&ids[tail], &body);
                            }
                            Some(body)
                        } else {
                            let (sizes, can_crop) =
                                measure(job, &name, &ids, complete, false, &[], proof.as_ref())
                                    .await?;
                            return Ok(Volume {
                                can_crop,
                                ..volume(name, sizes, true, proof)
                            });
                        }
                    }
                    None => None,
                };
            match (last, tail_body) {
                (Some(last), Some(b))
                    if !unordered && b.offset == part * (n - 1) && b.data.len() as u64 == last =>
                {
                    let copy = placed(&b);
                    cached.push((ids[tail].clone(), last_held(b)));
                    fit(ids, last, Some(copy)).await?
                }
                // A tail can hold only closing headers. Keep the failed BODY probe
                // until check_articles knows which segments the outputs use.
                (Some(last), None) if !repeated => {
                    if !job.inspected() && !ids[tail].is_empty() {
                        job.bodies().unavailable_tails.insert(ids[tail].clone());
                    }
                    trusted = aligned.is_some() && first.slice.is_some();
                    fit(ids, last, None).await?
                }
                (_, Some(b))
                    if !unordered
                        && b.offset == part * (n - 1)
                        && (1..=part).contains(&(b.data.len() as u64))
                        && b.offset + b.data.len() as u64 > total
                        && complete(b.offset + b.data.len() as u64) =>
                {
                    tracing::debug!(target: "infinidysk_queue::import", file = name, claimed = total, "posted size disproved");
                    let copy = placed(&b);
                    cached.push((ids[tail].clone(), last_held(b)));
                    fit(ids, copy.len, Some(copy)).await?
                }
                (_, b) => {
                    if (archive || proven.is_some())
                        && let Some(b) = b
                        && b.offset + b.data.len() as u64 > total
                    {
                        short = gap && b.offset > part * (n - 1);
                    }
                    measure(job, &name, &ids, complete, short, &[], proof.as_ref()).await?
                }
            }
        }
        _ => measure(job, &name, &ids, complete, short, &[], proof.as_ref()).await?,
    };
    for (id, held) in cached {
        job.hold(id, held);
    }
    // After measurement require the decoded offsets. Otherwise a read
    // could fall back to a copy posted elsewhere.
    let trusted = trusted || unordered || job.verify_article_offsets;
    let prefix = proof
        .as_ref()
        .filter(|_| !repairs.is_empty() && first.len < HEAD as u64)
        .map(|p| p.md5_16k);
    let volume = Volume {
        can_crop,
        ..volume(name, sizes, trusted, proof)
    };
    if let Some(hash) = prefix {
        let head = volume.read(job, 0, HEAD as u64).await?;
        if infinidysk_par2::hash_16k(&head) != hash {
            return Err(lacks(&volume.name));
        }
    }
    Ok(volume)
}

fn volume(
    name: String,
    sizes: Vec<(String, u64)>,
    trusted: bool,
    proof: Option<Par2Proof>,
) -> Volume {
    let end = sizes.iter().map(|&(_, size)| size).sum();
    let segments: Vec<Segment> = sizes
        .into_iter()
        .map(|(id, size)| Segment {
            id,
            size: u32::try_from(size).unwrap_or(u32::MAX),
            fallbacks: Vec::new(),
        })
        .collect();
    Volume::new(
        name,
        vec![FilePart {
            segments: Segments {
                items: segments,
                sizes_trusted: trusted,
                missing: Vec::new(),
                corrupt: Vec::new(),
            },
            offset: 0,
            data: ByteRange { start: 0, end },
            split_after: false,
            proof,
        }],
    )
}

/// With no first article the patch alone cannot identify this posting. Use
/// the posted length to narrow the search, then verify the complete source,
/// including the surviving articles, before using its name or header.
pub(super) async fn recovered(
    job: &Job,
    input: &Input,
    par2: &Par2,
    omitted: &[Omitted],
    failure: &mut Option<super::HeaderFailure>,
) -> Result<(Volume, Vec<u8>), Error> {
    let name = &input.name;
    let ids = &input.ids;
    // A leading spare may have expired since repair. Probe one more ID
    // for the posted size without scanning an unrelated expired listing.
    let mut bodies = Vec::with_capacity(ids.len());
    let mut probes = ids.iter().take(2);
    if input.first.is_none() && failure.is_none() {
        probes.next();
        bodies.push(None);
    }
    let mut saved = match failure {
        Some(super::HeaderFailure::Later(part)) => part.take().map(Sample::Numbered),
        _ => input.first.as_ref().and_then(|h| {
            if let Some(p) = &h.pending {
                return (p.data.len() as u64 == h.len).then(|| Sample::Numbered(p.clone()));
            }
            let data = job.head(&ids[0]);
            (data.len() as u64 == h.len).then_some(Sample::Placed(Body {
                data,
                offset: h.offset,
                file_size: h.file_size,
                provider: h.provider,
                total: h.total,
                part: Some(1),
                announced: h.len,
                inferred: job.bodies().entries.get(&ids[0])?.inferred,
            }))
        }),
    };
    let first = loop {
        let id = probes.next().ok_or_else(|| missing(name))?;
        if let Some(body) = saved.take() {
            break body;
        }
        if let Some(body) = discover(job, id).await? {
            break body;
        }
        bodies.push(None);
    };
    let (length, header_bytes) = match &first {
        Sample::Placed(b) => (b.file_size, (b.offset == 0).then(|| b.data.clone())),
        Sample::Numbered(b) => (b.file_size, (b.part == 1).then(|| b.data.clone())),
    };
    // ponytail: without an existing proof, reject multiple first patches of
    // this length. Distinguishing them needs repair's surviving-slice checks.
    let mut starts = omitted.iter().filter(|k| {
        k.range.start == 0
            && k.file_length == length
            && input
                .proof
                .as_ref()
                .is_none_or(|p| (p.set_id, p.file_id) == (Some(k.set), k.file))
    });
    let start = match (starts.next(), starts.next()) {
        (Some(start), None) => start,
        (None, _) if !bodies.is_empty() => return Err(missing(name)),
        _ => return Err(lacks(name)),
    };
    let (header, begin) = if let Some(bytes) = header_bytes {
        (bytes, 0)
    } else {
        (patch(job, name, start).await?, start.range.end)
    };
    // Equal-sized volumes can have distinct prefixes. A short patch still
    // needs a unique length until the posted bytes complete the prefix.
    let hash = (header.len() >= HEAD).then(|| infinidysk_par2::hash_16k(&header));
    let mut candidates = par2
        .files
        .iter()
        .filter(|(_, _, f)| f.length == length && hash.is_none_or(|h| h == f.hash_16k));
    let (Some((Some(set), size, file)), None) = (candidates.next(), candidates.next()) else {
        return Err(lacks(name));
    };
    if (*set, file.id) != (start.set, start.file) {
        return Err(lacks(name));
    }
    let proof = proof(Some(*set), *size, file).ok_or_else(|| lacks(name))?;
    let first = match first {
        Sample::Placed(b) => b,
        Sample::Numbered(p) => {
            numbered::resolve(
                job,
                &ids[bodies.len()],
                p,
                &proof,
                Expect::at(begin).slice(&proof),
            )
            .await?
        }
    };
    let repairs: Vec<_> = omitted
        .iter()
        .copied()
        .filter(|k| k.set == *set && k.file == file.id && k.file_length == length)
        .collect();
    let mut verifier = infinidysk_par2::Verifier::new(length, file.hash, *size, &file.slices)
        .map_err(|_| lacks(name))?;
    let mut head = Vec::with_capacity(HEAD);
    let mut verify = |data: &[u8]| {
        head.extend_from_slice(&data[..data.len().min(HEAD - head.len())]);
        verifier.push(data, || false).map_err(|_| lacks(name))
    };
    let mut checked = Vec::new();
    if begin != 0 {
        verify(&header)?;
        checked.push((String::new(), begin));
    }

    // Hash in posted order as we measure. A surplus entry ahead of its
    // offset can wait for its other copy. Keep only the placement of each
    // body, even for a listing that is entirely out of order.
    let mut end = begin;
    let proof_ref = &proof;
    let rest =
        stream::iter(&ids[bodies.len() + 1..])
            .map(|id| async move {
                placed(job, id, discover(job, id).await?, Some(proof_ref), None).await
            })
            .buffered(CONCURRENCY);
    let mut reads = stream::once(std::future::ready(Ok(Some(first))))
        .chain(rest)
        .boxed();
    while let Some(result) = reads.next().await {
        let id = &ids[bodies.len()];
        let Some(body) = result? else {
            bodies.push(None);
            continue;
        };
        let len = body.data.len() as u64;
        if body.file_size != length
            || (body.offset < begin && (body.offset != 0 || body.data != header))
            || body.offset.checked_add(len).is_none_or(|n| n > length)
            || len == 0
        {
            return Err(lacks(name));
        }
        // A later ID may now supply the exact header we already verified.
        if body.offset < begin && checked[0].0.is_empty() {
            checked[0].0.clone_from(id);
        } else if body.offset == end {
            verify(&body.data)?;
            checked.push((id.clone(), len));
            end += len;
        }
        // The whole-source hash below decides, not a comparison of copies.
        bodies.push(Some(Placed {
            offset: body.offset,
            len,
            digest: None,
        }));
    }
    drop(reads);
    let whole = |n| n == length;
    let (mut sizes, _) =
        arrange(job, name, ids, &bodies, whole, &repairs, Some(&proof), true).await?;
    if sizes.len() < checked.len() || sizes.iter().zip(&checked).any(|(s, c)| s.1 != c.1) {
        return Err(lacks(name));
    }
    // Another ID can claim the same place as a verified one. Keep the ID
    // whose bytes were hashed: the other was never read at that place.
    for ((id, _), (verified, _)) in sizes.iter_mut().zip(&checked) {
        id.clone_from(verified);
    }
    // Only a displaced suffix or another omission needs a second read.
    for (id, len) in &sizes[checked.len()..] {
        let data = if id.is_empty() {
            let key = repairs
                .iter()
                .find(|k| k.range.start == end)
                .ok_or_else(|| lacks(name))?;
            patch(job, name, key).await?
        } else {
            let expected = Expect::exact(end, u32::try_from(*len).map_err(|_| Error::Unresolved)?);
            let body = fetch(job, id, Some(expected.slice(&proof).unwrap_or(expected)))
                .await?
                .ok_or_else(|| missing(name))?;
            if body.file_size != length || body.data.len() as u64 != *len {
                return Err(lacks(name));
            }
            body.data
        };
        verify(&data)?;
        end += len;
    }
    verifier.finish(|| false).map_err(|_| lacks(name))?;
    if hash.is_none() && infinidysk_par2::hash_16k(&head) != file.hash_16k {
        return Err(lacks(name));
    }
    Ok((volume(file.name.clone(), sizes, true, Some(proof)), head))
}

pub(super) async fn patch(job: &Job, name: &str, key: &Omitted) -> Result<Bytes, Error> {
    job.omitted(key).await.map_err(|error| match error {
        infinidysk_nntp::Error::NotFound => lacks(name),
        error => Error::Retry(error),
    })
}

/// Sizes of unevenly split files, read from every segment's yEnc header and ordered by the
/// decoded offsets, not by the listing. Entries whose bytes others already hold (reposts,
/// extra entries) are dropped, as are missing ones the file does not need: SABnzbd writes
/// articles by offset and ignores them too. Copies that disagree fail the file.
// ponytail: uneven splits and suspect listings can cost a full file per pass.
// Probe yEnc headers alone if these posts turn out to be common.
async fn measure(
    job: &Arc<Job>,
    name: &str,
    ids: &[String],
    complete: impl Fn(u64) -> bool,
    short: bool,
    repairs: &[Omitted],
    proof: Option<&Par2Proof>,
) -> Result<(Vec<(String, u64)>, bool), Error> {
    if short {
        return Err(lacks(name));
    }
    let (bodies, can_crop) = positions(job, ids, proof, None).await?;
    place(job, name, ids, &bodies, complete, repairs, proof, true)
        .await
        .map(|s| (s, can_crop))
}

/// The decoded copy per entry, or `None` when no provider has a usable one.
async fn positions(
    job: &Arc<Job>,
    ids: &[String],
    proof: Option<&Par2Proof>,
    // When checking only the interior, both ends have already been read.
    interior: Option<(u64, u64, u64)>,
) -> Result<(Vec<Option<Placed>>, bool), Error> {
    let mut positions = Vec::with_capacity(ids.len());
    let mut numbered = false;
    let mut ordered = true;
    let mut size = interior.map(|(_, _, f)| f);
    let mut end = interior.map_or(0, |(at, _, _)| at);
    let skip = usize::from(interior.is_some());
    let count = ids.len() + 2 * skip;
    let mut width = interior.map(|(w, _, _)| w);
    let mut can_crop = true;
    let slot = |i: usize| {
        proof
            .filter(|p| p.slice_md5.len() == count)
            .and_then(|p| Expect::at((i + skip) as u64 * u64::from(p.slice_size)).slice(p))
    };
    // At any count, offset 0 starts the first slice. A first copy chosen
    // there is reused once its bytes are proven to be that slice.
    let first = proof
        .filter(|_| skip == 0)
        .and_then(|p| Expect::at(0).slice(p));
    let mut reads = read_ahead((0..ids.len()).map(|i| {
        let (job, id) = (Arc::clone(job), ids[i].clone());
        let (slot, proven) = match slot(i) {
            None if i == 0 => (first, true),
            slot => (slot, false),
        };
        async move {
            if let Some(b) = slot.and_then(|e| {
                super::articles::verified(&job, &id, e).filter(|b| !proven || holds(e, b))
            }) {
                return Ok(Some(Sample::Placed(b)));
            }
            discover(&job, &id).await
        }
    }));
    while let Some(result) = reads.next().await {
        let i = positions.len();
        let Some(sample) = result? else {
            ordered = false;
            positions.push(None);
            continue;
        };
        let expected = slot(i)
            .filter(|_| proof.is_some_and(|p| width.is_none_or(|w| w == u64::from(p.slice_size))));
        // Whether a copy carries the run's numbering for this entry.
        let run = |part: Option<u32>, total: Option<u32>| {
            part.is_none_or(|p| p as usize == i + skip + 1)
                && total.is_none_or(|n| n as usize == count)
        };
        let e = Expect::at(end).measuring(i + skip, count, size, false, proof);
        // Once earlier parts were measured in order, any other place fails
        // the file. A copy its own slot does not hold right here can then
        // only be this entry's copy under the run numbering: measure it.
        let committed = numbered && ordered;
        // Until the run is committed, a copy the run numbering cannot place
        // here can still be the checked slice here, as when a surplus entry
        // follows the last slice. Ask for that slice after the run.
        let measure_here = async move |sample: Sample, provider: u16| {
            let measured = numbered::ordered(job, &ids[i], sample, e).await;
            let slice = proof
                .filter(|_| !committed)
                .and_then(|p| Expect::at(end).slice(p));
            match (measured, slice) {
                (Err(Error::Unresolved), Some(slice)) => {
                    match super::articles::alternate(job, &ids[i], provider, slice).await? {
                        Some(Sample::Placed(b)) if holds(slice, &b) => Ok(Sample::Placed(b)),
                        _ => Err(Error::Unresolved),
                    }
                }
                (measured, _) => measured,
            }
        };
        let sample = match sample {
            Sample::Numbered(p) if committed => {
                let slot = proof.and_then(|proof| p.slot(proof));
                match slot
                    .filter(|slot| slot.offset == end)
                    .map(|slot| p.clone().place(slot))
                {
                    Some(Ok(b)) => Sample::Placed(b),
                    _ => Sample::Numbered(p),
                }
            }
            sample => sample,
        };
        let sample = match sample {
            // Matching ends cannot prove the interior widths. Measure
            // parts that do not cover one slice at their ordered offset.
            // A whole slice still has to pass both checksums.
            Sample::Numbered(p)
                if committed
                    || (expected.is_none() && proof.and_then(|proof| p.slot(proof)).is_none())
                    || (ordered
                        && p.part as usize == i + skip + 1
                        && p.total.is_none_or(|n| n as usize == count)
                        && size.is_none_or(|s| s == p.file_size)
                        && proof
                            .and_then(|proof| p.slot(proof))
                            .is_none_or(|slot| slot.offset != end)) =>
            {
                let provider = p.provider;
                let alternate = if let Some(slot) = expected.filter(|slot| slot.offset == end) {
                    super::articles::alternate(job, &ids[i], provider, slot).await?
                } else {
                    None
                };
                measure_here(alternate.unwrap_or(Sample::Numbered(p)), provider).await?
            }
            Sample::Numbered(p) => {
                let proof = proof.ok_or(Error::Unresolved)?;
                let slot = p.slot(proof).filter(|_| ordered && expected.is_none());
                match slot.map(|slot| (slot, p.clone().place(slot))) {
                    Some((_, Ok(b))) => Sample::Placed(b),
                    // A copy that fails its own slot cannot restrict the retry
                    // to it. Ask for a valid copy of a slot elsewhere first, as
                    // a surplus entry repeats it, and then measure this entry
                    // in the run. Measuring at the slot covers both numberings.
                    Some((slot, Err(_))) => {
                        let provider = p.provider;
                        let elsewhere = if slot.offset == end {
                            None
                        } else {
                            super::articles::alternate(job, &ids[i], provider, slot).await?
                        };
                        match elsewhere {
                            Some(b @ Sample::Placed(_)) => b,
                            _ => measure_here(Sample::Numbered(p), provider).await?,
                        }
                    }
                    None => {
                        Sample::Placed(numbered::resolve(job, &ids[i], p, proof, expected).await?)
                    }
                }
            }
            placed @ Sample::Placed(_) => placed,
        };
        // A proven slice keeps its place under the slice numbering, whether
        // measured here, placed directly or posted with its range.
        let (offset, data, f, part, total) = match sample {
            Sample::Placed(b) => {
                // Dropping a number that fits the run changes nothing, so
                // skip hashing the slice then.
                let own = run(b.part, b.total) || !e.is_some_and(|e| e.measures_slice_body(&b));
                let (part, total) = (b.part.filter(|_| own), b.total.filter(|_| own));
                (b.offset, b.data, b.file_size, part, total)
            }
            Sample::Numbered(p) => {
                can_crop &= p.total.is_some();
                let own = !e.is_some_and(|e| e.measures_slice(&p));
                // A copy that is the checked slice here is placed by its
                // checksums, like one placed at its slot directly, even when
                // its number also fits the run. Only the run numbering of
                // other bytes commits to the run order.
                numbered |= own;
                let (part, total) = (own.then_some(p.part), p.total.filter(|_| own));
                (end, p.data, p.file_size, part, total)
            }
        };
        let len = data.len() as u64;
        let w = *width.get_or_insert(len);
        can_crop &= len == w || (i + skip + 1 == count && len <= w);
        ordered &= offset == end && len != 0 && *size.get_or_insert(f) == f && run(part, total);
        end = end.checked_add(len).ok_or(Error::Unresolved)?;
        if numbered && !ordered {
            return Err(Error::Unresolved);
        }
        // Hash the copy that was placed, not one an alternate replaced.
        positions.push(Some(Placed {
            offset,
            len,
            digest: Some(digest(&data)),
        }));
    }
    if numbered
        && (!ordered
            || Some(end) != interior.map(|(_, end, _)| end).or(size)
            || ids.iter().collect::<HashSet<_>>().len() != ids.len())
    {
        return Err(Error::Unresolved);
    }
    Ok((positions, !numbered || can_crop))
}

/// Whether `b` is proven to be the slice `e` checks: placed by that check,
/// or a ranged copy holding its bytes.
fn holds(e: Expect, b: &Body) -> bool {
    e.check()
        .is_some_and(|c| b.inferred.is_some_and(|i| i.check == Some(c)) || c.matches(&b.data))
}

/// [`arrange`], refusing a file whose surplus copies differ from the ones it uses:
/// the listing order does not say which posting is right.
#[allow(clippy::too_many_arguments)] // Passes all of them on to `arrange`.
async fn place(
    job: &Job,
    name: &str,
    ids: &[String],
    bodies: &[Option<Placed>],
    complete: impl Fn(u64) -> bool,
    repairs: &[Omitted],
    proof: Option<&Par2Proof>,
    probe_copies: bool,
) -> Result<Vec<(String, u64)>, Error> {
    let arranged = arrange(
        job,
        name,
        ids,
        bodies,
        complete,
        repairs,
        proof,
        probe_copies,
    );
    agreed(name, arranged.await?)
}

fn agreed(
    name: &str,
    (sizes, agreed): (Vec<(String, u64)>, bool),
) -> Result<Vec<(String, u64)>, Error> {
    if !agreed {
        return Err(Error::Missing(format!(
            "{name}: the NZB lists copies of a segment that disagree"
        )));
    }
    Ok(sizes)
}

/// The entries that make up the file, in decoded order, and whether every surplus
/// decoded copy repeats the exact range and bytes of one of them.
#[allow(clippy::too_many_arguments)] // The listing and all evidence for its places.
async fn arrange(
    job: &Job,
    name: &str,
    ids: &[String],
    bodies: &[Option<Placed>],
    complete: impl Fn(u64) -> bool,
    repairs: &[Omitted],
    proof: Option<&Par2Proof>,
    probe_copies: bool,
) -> Result<(Vec<(String, u64)>, bool), Error> {
    // Bytes without a range fill a gap only as the exact slice PAR2 has there.
    let placeable = |e: Expect| proof.map_or(e, |p| e.or_slice(p));
    // Only use neighboring offsets to resolve gaps or overlaps in a post
    // whose decoded order matches the listing and has no omitted repairs.
    let ordered = probe_copies
        && repairs.is_empty()
        && bodies
            .windows(2)
            .all(|w| matches!(w, [Some(a), Some(b)] if a.offset < b.offset));
    // The unused entries by decoded offset.
    let mut unused: HashMap<u64, BTreeSet<usize>> = HashMap::new();
    for (i, body) in bodies.iter().enumerate() {
        if let Some(body) = body {
            unused.entry(body.offset).or_default().insert(i);
        }
    }
    // Whether an unused entry reaches past `end`: bytes before it are lacking.
    let beyond = |unused: &HashMap<u64, BTreeSet<usize>>, end: u64| {
        unused.iter().any(|(&offset, at)| {
            at.iter()
                .any(|&i| bodies[i].is_some_and(|b| offset + b.len > end))
        })
    };
    let mut sizes = Vec::with_capacity(ids.len());
    // The copies used at an offset that other entries still claimed.
    let mut contested: HashSet<Placed> = HashSet::new();
    let (mut end, mut next) = (0, 0);
    // Whether a copy asked for the current gap could not be placed.
    let mut unresolved = false;
    loop {
        // Unused entries from the one listed after the last used, wrapping around.
        let listed = || {
            (next..ids.len()).chain(0..next).filter_map(|i| {
                let offset = bodies[i]?.offset;
                unused[&offset].contains(&i).then_some((i, offset))
            })
        };
        // The only entry claiming a later place: most likely right where it is.
        let alone = |offset: u64| offset >= end && unused[&offset].len() == 1;
        // An entry that holds these bytes, preferring the one listed next.
        let mut found = unused
            .get(&end)
            .and_then(|at| at.range(next..).next().or_else(|| at.first()))
            .and_then(|&i| bodies[i].map(|body| (i, body)));
        // A committed omission has no provider ID. At its exact boundaries
        // use the repaired bytes before trying a later article at this gap.
        let mut repair_error = None;
        if found.is_none()
            && let Some(key) = repairs.iter().find(|k| k.range.start == end)
        {
            let boundary = unused
                .iter()
                .filter(|(at, entries)| **at > end && !entries.is_empty())
                .map(|(&at, _)| at)
                .min()
                .unwrap_or(key.file_length);
            if key.range.end == boundary {
                match patch(job, name, key).await {
                    Ok(_) => {
                        sizes.push((String::new(), key.range.len()));
                        end = boundary;
                        continue;
                    }
                    Err(error) => repair_error = Some(error),
                }
            } else {
                repair_error = Some(lacks(name));
            }
        }
        // Else a provider served another part under some id; the others may hold the
        // right one. Asked in listed order: every entry whose place is in doubt, and of
        // those claiming a later place alone, only the first. A miss rules an entry out
        // at this place only; it may still hold the bytes of a later one. At the file's
        // end nothing is asked unless an unused entry reaches past it.
        if probe_copies
            && found.is_none()
            && (!complete(end) || beyond(&unused, end))
            && !(end == 0 && repairs.iter().any(|k| k.range.start == 0))
        {
            let mut spare = true;
            // An id listed twice names one article: asked once here.
            let mut asked = HashSet::new();
            for (i, offset) in listed() {
                if alone(offset) && !std::mem::take(&mut spare) {
                    continue;
                }
                if !asked.insert(ids[i].as_str()) {
                    continue;
                }
                match position(job, &ids[i], Some(placeable(Expect::at(end)))).await {
                    Ok(Some(copy)) => {
                        found = Some((i, copy));
                        break;
                    }
                    Ok(None) => {}
                    // A later entry may still have a copy for this place.
                    Err(Error::Unresolved) => unresolved = true,
                    Err(error) => return Err(error),
                }
            }
        }
        let Some((i, mut copy)) = found else {
            if let Some(error) = repair_error {
                return Err(error);
            }
            // With an article lost, a rejected copy says nothing: PAR2 can still
            // restore the lost one.
            if unresolved && bodies.iter().all(Option::is_some) {
                return Err(Error::Unresolved);
            }
            break;
        };
        unresolved = false;
        if ordered
            && !complete(end + copy.len)
            && !unused.contains_key(&(end + copy.len))
            && let Some(Some(after)) = bodies.get(i + 1)
            && let Some(span) = after.offset.checked_sub(end)
            && (1..=infinidysk_nntp::MAX_DECODED_LEN as u64).contains(&span)
            && let Ok(size) = u32::try_from(span)
        {
            match position(job, &ids[i], Some(placeable(Expect::exact(end, size)))).await {
                Ok(Some(fitting)) => copy = fitting,
                Ok(None) => {}
                // Keep the copy already read. It may still complete the file.
                Err(Error::Unresolved) => unresolved = true,
                Err(error) => return Err(error),
            }
        }
        if let Some(at) = bodies[i].and_then(|body| unused.get_mut(&body.offset)) {
            at.remove(&i);
        }
        if unused.get(&end).is_some_and(|at| !at.is_empty()) {
            contested.insert(copy);
        }
        end += copy.len;
        next = i + 1;
        sizes.push((ids[i].clone(), copy.len));
    }
    if beyond(&unused, end) || !complete(end) {
        let lost = bodies.iter().any(Option::is_none);
        return Err(if lost { missing(name) } else { lacks(name) });
    }
    let surplus: usize = unused.values().map(BTreeSet::len).sum();
    if surplus > 0 {
        tracing::debug!(
            target: "infinidysk_queue::import",
            file = name,
            segments = surplus,
            "the listing has more segments than the file needs"
        );
    }
    let agreed = unused
        .values()
        .flatten()
        .all(|&i| bodies[i].is_some_and(|copy| copy.digest.is_some() && contested.contains(&copy)));
    Ok((sizes, agreed))
}
