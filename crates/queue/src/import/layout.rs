//! Segment layouts: the decoded size and offset of every segment of a posted file, from
//! yEnc headers.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{StreamExt as _, stream};
use infinidysk_core::repair::Omitted;
use infinidysk_core::{ByteRange, FilePart, Par2Proof, Segment, Segments};
use infinidysk_nntp::{Articles, Body, Expect};

use super::articles::{Placed, digest, fetch, join_all, position, prove_body};
use super::par2::{Par2, proof};
use super::{
    CONCURRENCY, Error, First, HEAD, Held, Input, Job, Listing, Volume, lacks, missing, tail_from,
};

use crate::nzb;

/// Original NZB entry and decoded length. A local patch has no source entry.
/// Placement can reorder entries and the same message ID can occur more than once.
type Sizes = Vec<(Option<usize>, u64)>;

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
) -> Result<Option<[u64; 2]>, Error> {
    let (left, right) = tokio::try_join!(fetch(job, &ids[i], None), fetch(job, &ids[j], None))?;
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

#[derive(Clone, Copy)]
struct Coverage {
    end: u64,
    placed: usize,
    all_present: bool,
    unused_empty: bool,
    /// What the copies placed so far, and unused repeats of them, posted about the whole file.
    posted: Posted,
}

/// The `=ybegin size=` and `total=` that placed copies posted. A first part without them
/// says nothing, but a later part that has them still bounds the file.
#[derive(Clone, Copy, Default)]
struct Posted {
    /// Smallest and largest nonzero `size=`.
    size: Option<(u64, u64)>,
    /// Largest nonzero `total=`.
    total: Option<u32>,
}

impl Posted {
    fn add(&mut self, copy: &Placed) {
        if copy.file_size > 0 {
            let (low, high) = self.size.unwrap_or((copy.file_size, copy.file_size));
            self.size = Some((low.min(copy.file_size), high.max(copy.file_size)));
        }
        if let Some(total) = copy.total.filter(|&t| t > 0) {
            self.total = Some(self.total.map_or(total, |t| t.max(total)));
        }
    }
}

/// The layout of a file with committed repairs, and its first bytes, both proved.
pub(super) async fn repaired(
    job: &Job,
    name: String,
    listing: &Listing,
    proof: Option<Par2Proof>,
    repairs: &[Omitted],
) -> Result<(Volume, Vec<u8>), Error> {
    let proof = proof.ok_or_else(|| lacks(&name))?;
    let (sizes, head) =
        verified(job, &name, &listing.ids, &proof, repairs, Vec::new(), None).await?;
    Ok((volume(name, listing, sizes, true, Some(proof)), head))
}

/// Decoded segment sizes. Posters split files into equal parts, so the first part's size
/// and the file size give every offset; the last segment's yEnc header confirms it. Some
/// posters write a wrong `=ybegin size=` but right offsets: a last segment ending past it
/// counts when the file is a RAR volume or matches its PAR2 length. Skipped numbers, repeated
/// IDs or a conflicting read can expose a repost even when both ends fit. With offset
/// verification enabled, check the interior even without those signals.
#[allow(clippy::too_many_arguments)] // Each is separate evidence about the file.
pub(super) async fn layout(
    job: &Arc<Job>,
    name: String,
    listing: &Listing,
    pairs: &[[usize; 2]],
    first: First,
    proof: Option<Par2Proof>,
    gap: bool,
    conflict: bool,
    archive: bool,
) -> Result<Volume, Error> {
    let ids = &listing.ids;
    let n = ids.len() as u64;
    let part = first.len;
    let total = first.file_size;
    let last = total
        .checked_sub(part * (n - 1))
        .filter(|&last| first.offset == 0 && last > 0 && last <= part);
    let proven = proof.as_ref().map(|p| p.file_length);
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
    // listing. If the count fits, let the decoded offsets decide. Without a posted
    // size, a PAR2 proof binds only when the listed bytes cover its length, so measure:
    // `complete` then requires that exact length. The first article's width says nothing
    // about the others.
    let gap = gap && !repeated;
    let unordered = repeated || gap || conflict;
    let count_short = first.total.is_some_and(|t| u64::from(t) > n);
    let proof_decides = total == 0 && proven.is_some();
    let mut short =
        (gap || count_short) && !(last.is_some() && (gap || conflict)) && !proof_decides;
    let can_complete_without_size = !gap && !count_short;
    let complete = |c: Coverage| {
        if total > 0 {
            c.end == total || proven == Some(c.end) || (archive && c.end > total)
        } else if proven == Some(c.end) {
            true
        } else if proven.is_none() && c.all_present && can_complete_without_size {
            // Sizes that disagree leave no end to stop at, unless a RAR volume runs past them.
            let sized = c.posted.size.is_none_or(|(low, high)| {
                (low == high && c.end == high) || (archive && c.end > high)
            });
            sized
                // The largest count posted: a later part can show the first one's too low.
                && match first.total.filter(|&t| t > 0).max(c.posted.total) {
                    Some(t) => c.placed >= t as usize,
                    None => c.unused_empty,
                }
        } else {
            false
        }
    };
    let verify = job.verify_article_offsets && n > 2;
    // Taken before the body is cut. Only offset verification compares it.
    let placed = |b: &Body| Placed {
        offset: b.offset,
        len: b.data.len() as u64,
        digest: verify.then(|| digest(&b.data)),
        file_size: b.file_size,
        total: b.total,
    };
    // A fitting tail proves the combined length of the preceding articles,
    // but two interior lengths can change by opposite amounts. `last_copy`
    // is the decoded tail, or `None` when it is unavailable.
    let fit = async |last: u64, last_copy: Option<Placed>| {
        let fallback = async || {
            if last_copy.is_some() {
                return measure(job, &name, ids, complete, false).await;
            }
            // Infer only the unavailable tail. Prove every preceding byte.
            let prefix = |c: Coverage| c.end == total - last;
            let mut sizes = measure(job, &name, &ids[..tail], prefix, false).await?;
            sizes.push((Some(tail), last));
            Ok(sizes)
        };
        if unordered || (verify && last_copy.is_none()) {
            return fallback().await;
        }
        if verify {
            // STAT cannot distinguish a repost with a new ID. Reuse both ends
            // and place the interior by decoded offset before building outputs.
            // ponytail: each retry reads the file again. Persist verified ranges
            // per NZB generation if retries prove too costly.
            let mut bodies = positions(job, &ids[1..tail]).await?;
            bodies.insert(
                0,
                Some(Placed {
                    offset: 0,
                    len: part,
                    digest: first.digest,
                    file_size: first.file_size,
                    total: first.total,
                }),
            );
            bodies.push(last_copy);
            // A complete permutation needs no more requests. Before trying
            // individual gaps, check the listed order in bounded batches.
            match place(job, &name, ids, &bodies, complete, false).await {
                Err(Error::Missing(_)) => {}
                result => return result,
            }
            let len = u32::try_from(part).expect("MAX_DECODED_LEN fits in u32");
            let disputed = (1..tail)
                .filter(|&i| bodies[i].is_none_or(|b| (b.offset, b.len) != (part * i as u64, part)))
                .map(|i| {
                    let (job, id) = (Arc::clone(job), ids[i].clone());
                    async move {
                        let expected = Expect::exact(part * i as u64, len);
                        (i, position(&job, &id, Some(expected)).await)
                    }
                });
            let mut copies = HashMap::new();
            let mut fixed = Vec::new();
            for (i, copy) in join_all(disputed).await {
                if let Some(copy) = copy? {
                    copies.insert(copy.offset, (i, copy));
                } else {
                    fixed.push(i);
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
                match place(job, &name, ids, &fitted, complete, false).await {
                    Err(Error::Missing(_)) => {}
                    result => return result,
                }
            }
            return place(job, &name, ids, &bodies, complete, true).await;
        }
        let mut lengths = vec![part; ids.len()];
        lengths[tail] = last;
        for &[i, j] in pairs {
            let Some([a, b]) = check_pair(job, &name, ids, part, [i, j]).await? else {
                return fallback().await;
            };
            lengths[i] = a;
            lengths[j] = b;
        }
        Ok((0..ids.len()).map(Some).zip(lengths).collect())
    };
    // A RAR volume's last article: the headers closing the volume, from where its scan
    // resumes. Any other file's whole, since media structure reads (an MP4 `moov`) land
    // anywhere in it.
    let last_held = |b: Body| {
        match first.resume {
            Some(resume) if archive => {
                let tail = tail_from(resume, b.offset, b.data.len());
                Held::cut(b.offset, b.data, HEAD, tail)
            }
            _ => Held::whole(b.offset, b.data),
        }
        .with_part(b.part)
    };
    let mut cached = Vec::new();
    let mut trusted = false;
    let sizes: Sizes = match last {
        Some(last) if n == 1 => {
            trusted = true;
            vec![(Some(0), last)]
        }
        // Single-article file without `=ybegin size=`: accept `first` directly when PAR2
        // gives its exact length or, without PAR2, when nothing says more parts are missing.
        _ if n == 1
            && total == 0
            && first.offset == 0
            && proven.map_or(!short, |p| p == first.len) =>
        {
            trusted = true;
            vec![(Some(0), first.len)]
        }
        // No expected offset: a wrong part must reach `measure`, not look missing.
        _ if n > 1
            && first.offset == 0
            && (archive || proven.is_some() || (last.is_some() && !unordered)) =>
        {
            match (last, fetch(job, &ids[tail], None).await?) {
                (Some(last), Some(b))
                    if !unordered && b.offset == part * (n - 1) && b.data.len() as u64 == last =>
                {
                    let copy = placed(&b);
                    cached.push((ids[tail].clone(), last_held(b)));
                    trusted = true;
                    fit(last, Some(copy)).await?
                }
                // A tail can hold only closing headers. Keep the failed BODY probe
                // until check_articles knows which segments the outputs use.
                (Some(last), None) if !repeated => {
                    if !job.inspected() && !ids[tail].is_empty() {
                        job.bodies().unavailable_tails.insert(ids[tail].clone());
                    }
                    fit(last, None).await?
                }
                (_, Some(b))
                    if !unordered
                        && b.offset == part * (n - 1)
                        && (1..=part).contains(&(b.data.len() as u64))
                        && b.offset + b.data.len() as u64 > total
                        && complete(Coverage {
                            end: b.offset + b.data.len() as u64,
                            placed: 0,
                            all_present: false,
                            unused_empty: false,
                            posted: Posted::default(),
                        }) =>
                {
                    if total > 0 {
                        tracing::debug!(target: "infinidysk_queue::import", file = name, claimed = total, "posted size disproved");
                    }
                    let copy = placed(&b);
                    cached.push((ids[tail].clone(), last_held(b)));
                    trusted = true;
                    fit(copy.len, Some(copy)).await?
                }
                (_, b) => {
                    if (archive || proven.is_some())
                        && total > 0
                        && let Some(b) = b
                        && b.offset + b.data.len() as u64 > total
                    {
                        short = gap && b.offset > part * (n - 1);
                    }
                    measure(job, &name, ids, complete, short).await?
                }
            }
        }
        _ => measure(job, &name, ids, complete, short).await?,
    };
    for (id, held) in cached {
        job.hold(id, held);
    }
    // After measurement require the decoded offsets. Otherwise a read
    // could fall back to a copy posted elsewhere.
    let trusted = trusted || unordered || job.verify_article_offsets;
    Ok(volume(name, listing, sizes, trusted, proof))
}

/// Without a posted size a listing that lost its tail looks whole. If PAR2 describes sources
/// with this opening, the articles must add up to the length of one of them.
pub(super) async fn check_length(job: &Job, volume: &Volume, par2: &Par2) -> Result<(), Error> {
    if par2.files.is_empty() {
        return Ok(());
    }
    let hash = infinidysk_par2::hash_16k(&volume.read(job, 0, HEAD as u64).await?);
    let mut lengths = par2
        .files
        .iter()
        .filter(|(_, _, f)| f.hash_16k == hash)
        .map(|(_, _, f)| f.length)
        .peekable();
    if lengths.peek().is_some() && !lengths.any(|length| length == volume.size()) {
        return Err(lacks(&volume.name));
    }
    Ok(())
}

fn volume(
    name: String,
    listing: &Listing,
    sizes: Sizes,
    trusted: bool,
    proof: Option<Par2Proof>,
) -> Volume {
    let end = sizes.iter().map(|&(_, size)| size).sum();
    // When two occurrences of one ID trade places, a range proves which bytes
    // won, but cannot identify which occurrence supplied them.
    let mut moved = HashMap::new();
    for (slot, &(index, _)) in sizes.iter().enumerate() {
        if let Some(i) = index
            && slot != i
        {
            moved.insert(&listing.ids[i], 0_usize);
        }
    }
    if !moved.is_empty() {
        for id in &listing.ids {
            if let Some(count) = moved.get_mut(id) {
                *count += 1;
            }
        }
    }
    let segments: Vec<Segment> = sizes
        .into_iter()
        .map(|(index, size)| Segment {
            id: index.map_or_else(String::new, |i| listing.ids[i].clone()),
            size: u32::try_from(size).unwrap_or(u32::MAX),
            number: index
                .filter(|&i| moved.get(&listing.ids[i]).is_none_or(|&n| n <= 1))
                .and_then(|i| listing.numbers[i]),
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
) -> Result<(Volume, Vec<u8>), Error> {
    let name = &input.name;
    let ids = &input.listing.ids;
    // A leading spare may have expired since repair. Probe one more ID
    // for the posted size without scanning an unrelated expired listing.
    let mut read = Vec::with_capacity(2);
    let mut probes = ids.iter().take(2);
    let (first, mut hidden) = loop {
        let Some(id) = probes.next() else {
            let mut outages = read.into_iter().filter_map(|(_, hidden)| hidden);
            return Err(outages.next().unwrap_or_else(|| missing(name)));
        };
        let expect = (input.first.is_some() && read.is_empty()).then_some(Expect::at(0));
        let (body, hidden) = prove_body(job, id, expect, false).await?;
        if let Some(body) = body {
            break (body, hidden);
        }
        read.push((None, hidden));
    };
    // Nothing read or missed in an outage decides which posting this is.
    let probed = !read.is_empty();
    let mut refuse = |error| {
        let mut outages = read.iter_mut().filter_map(|(_, hidden)| hidden.take());
        hidden.take().or_else(|| outages.next()).unwrap_or(error)
    };
    let length = first.file_size;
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
        (None, _) if probed => return Err(refuse(missing(name))),
        _ => return Err(refuse(lacks(name))),
    };
    let header = if first.offset == 0 {
        None
    } else {
        Some(patch(job, name, start).await.map_err(&mut refuse)?)
    };
    let prefix = header.as_ref().unwrap_or(&first.data);
    // A short prefix has no hash to compare. The whole-file proof below still decides.
    let hash = (prefix.len() >= HEAD).then(|| infinidysk_par2::hash_16k(prefix));
    // Several sets can protect this one file, and one set can list files that share a
    // length and a prefix. The repair names the set and the file.
    let mut candidates = par2.files.iter().filter(|(set, _, f)| {
        (*set, f.id, f.length) == (Some(start.set), start.file, length)
            && hash.is_none_or(|h| h == f.hash_16k)
    });
    let (Some((Some(set), size, file)), None) = (candidates.next(), candidates.next()) else {
        return Err(refuse(lacks(name)));
    };
    let proof = proof(Some(*set), *size, file).ok_or_else(|| refuse(lacks(name)))?;
    read.push((Some(first), hidden));
    let (sizes, head) = verified(job, name, ids, &proof, omitted, read, header).await?;
    Ok((
        volume(file.name.clone(), &input.listing, sizes, true, Some(proof)),
        head,
    ))
}

/// The layout of a posting with committed omissions, and the start of its bytes. A
/// provider can serve other bytes under the same IDs since the repair, so the articles
/// and patches the layout uses must together pass the file's whole PAR2 proof.
/// `read` holds the leading entries already fetched. `header` is the patch for an
/// omitted first article when the posting was identified by it.
async fn verified(
    job: &Job,
    name: &str,
    ids: &[String],
    proof: &Par2Proof,
    omitted: &[Omitted],
    read: Vec<(Option<Body>, Option<Error>)>,
    header: Option<Bytes>,
) -> Result<(Sizes, Vec<u8>), Error> {
    let mut unread = None;
    let result = prove(job, name, ids, proof, omitted, read, header, &mut unread).await;
    match (result, unread) {
        // The patch may still complete the file once its storage answers, so a failed
        // attempt without it is no verdict.
        (Err(Error::Missing(_)), Some(error)) => Err(error),
        (result, _) => result,
    }
}

/// [`verified`], leaving in `unread` why a patch could not be read.
#[allow(clippy::too_many_arguments)] // The arguments of `verified` and its deferred error.
async fn prove(
    job: &Job,
    name: &str,
    ids: &[String],
    proof: &Par2Proof,
    omitted: &[Omitted],
    mut read: Vec<(Option<Body>, Option<Error>)>,
    header: Option<Bytes>,
    unread: &mut Option<Error>,
) -> Result<(Sizes, Vec<u8>), Error> {
    // An outage can pass, so it outranks a lost patch.
    let mut defer = |error: Option<Error>| {
        if error.is_some() && !matches!(unread, Some(Error::Retry(_))) {
            *unread = error;
        }
    };
    // The header is checked before these entries are.
    for (_, hidden) in &mut read {
        defer(hidden.take());
    }
    let length = proof.file_length;
    let mut repairs: Vec<_> = omitted
        .iter()
        .copied()
        .filter(|k| (Some(k.set), k.file, k.file_length) == (proof.set_id, proof.file_id, length))
        .collect();
    let slices: Vec<_> = proof
        .slice_md5
        .iter()
        .zip(&proof.slice_crc32)
        // PAR2 data without its Main packet gives no slice size. The whole-file hash decides.
        .filter(|_| proof.slice_size != 0)
        .map(|(&md5, &crc32)| infinidysk_par2::Slice { md5, crc32 })
        .collect();
    let mut verifier = infinidysk_par2::Verifier::new(
        length,
        proof.file_md5,
        u64::from(proof.slice_size),
        &slices,
    )
    .map_err(|_| lacks(name))?;
    let mut head = Vec::with_capacity(HEAD);
    let mut at = 0;
    let mut verify = |id: &str, data: &Bytes| {
        // Later steps read the bodies the job keeps. Replace one from before the proof.
        if let Some(held) = job.bodies().entries.get_mut(id) {
            *held = Held::whole(at, data.clone());
        }
        at += data.len() as u64;
        head.extend_from_slice(&data[..data.len().min(HEAD - head.len())]);
        verifier.push(data, || false).map_err(|_| lacks(name))
    };
    let mut checked = Vec::new();
    let begin = header.as_ref().map_or(0, |h| h.len() as u64);
    if let Some(header) = &header {
        verify("", header)?;
        checked.push((None, begin));
    }

    // Hash in posted order as we measure. A surplus entry ahead of its
    // offset can wait for its other copy. Keep only the placement of each
    // body, even for a listing that is entirely out of order.
    let mut end = begin;
    let mut hashing = true;
    let mut bodies = Vec::with_capacity(ids.len());
    // Finish each batch before using its bodies. Reads left pending here would keep
    // the job's slots, and two files could then wait forever for a slot in `patch`.
    let rest = stream::iter(ids[read.len()..].chunks(CONCURRENCY))
        .then(|batch| {
            let reads = batch
                .iter()
                .map(|id| prove_body(job, id, None, job.verify_article_offsets));
            futures_util::future::join_all(reads)
        })
        .flat_map(stream::iter);
    let mut reads = stream::iter(read).map(Ok).chain(rest).boxed();
    loop {
        let Some(result) = reads.next().await else {
            // Placement may use only readable patches. The second pass reads the ones it
            // needs again, so memory stays bounded.
            let ahead: Vec<_> = repairs.extract_if(.., |k| k.range.start >= end).collect();
            for key in ahead {
                match patch(job, name, &key).await {
                    Ok(_) => repairs.push(key),
                    Err(error) => defer(Some(error)),
                }
            }
            break;
        };
        let id = &ids[bodies.len()];
        let (body, hidden) = result?;
        defer(hidden);
        let Some(body) = body else {
            bodies.push(None);
            continue;
        };
        let len = body.data.len() as u64;
        if len == 0 || body.offset.checked_add(len).is_none() {
            return Err(lacks(name));
        }
        // This body lies in the gap or bounds it. Hash the patch now, or every article
        // after the gap would need a second read. Gaps can be adjacent.
        while hashing
            && let Some(key) = repairs
                .iter()
                .copied()
                .find(|k| k.range.start == end && (end..=k.range.end).contains(&body.offset))
        {
            match patch(job, name, &key).await {
                Ok(data) => {
                    verify("", &data)?;
                    checked.push((None, key.range.len()));
                    end = key.range.end;
                }
                // Placement can still find a provider copy of the gap. Only measure
                // from here on: the rest is hashed once every position is known.
                Err(error) => {
                    repairs.retain(|k| *k != key);
                    hashing = false;
                    defer(Some(error));
                }
            }
        }
        // A later ID may now supply the exact header we already verified.
        if body.offset == 0 && Some(&body.data) == header.as_ref() {
            checked[0].0 = Some(bodies.len());
        } else if hashing && body.offset == end && end + len <= length {
            verify(id, &body.data)?;
            checked.push((Some(bodies.len()), len));
            end += len;
        }
        // The whole-source hash below decides, not a comparison of copies.
        bodies.push(Some(Placed {
            offset: body.offset,
            len,
            digest: None,
            file_size: body.file_size,
            total: body.total,
        }));
    }
    let proved = Some((length, &repairs[..]));
    let (mut sizes, _) =
        arrange(job, name, ids, &bodies, |c| c.end == length, proved, true).await?;
    if sizes.len() < checked.len() || sizes.iter().zip(&checked).any(|(s, c)| s.1 != c.1) {
        return Err(lacks(name));
    }
    // Another ID can claim the same place as a verified one. Keep the ID
    // whose bytes were hashed: the other was never read at that place.
    for ((index, _), (verified, _)) in sizes.iter_mut().zip(&checked) {
        *index = *verified;
    }
    // Only a displaced suffix or an omission not yet bounded is read here.
    for (index, len) in &sizes[checked.len()..] {
        let id = index.map_or("", |i| &ids[i]);
        let data = if id.is_empty() {
            let key = repairs
                .iter()
                .find(|k| k.range.start == end)
                .ok_or_else(|| lacks(name))?;
            patch(job, name, key).await?
        } else {
            let size = u32::try_from(*len).map_err(|_| lacks(name))?;
            let (body, hidden) = prove_body(job, id, Some(Expect::exact(end, size)), false).await?;
            defer(hidden);
            let body = body.ok_or_else(|| missing(name))?;
            if body.data.len() as u64 != *len {
                return Err(lacks(name));
            }
            body.data
        };
        verify(id, &data)?;
        end += len;
    }
    verifier.finish(|| false).map_err(|_| lacks(name))?;
    if infinidysk_par2::hash_16k(&head) != proof.md5_16k {
        return Err(lacks(name));
    }
    Ok((sizes, head))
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
    complete: impl Fn(Coverage) -> bool,
    short: bool,
) -> Result<Sizes, Error> {
    if short {
        return Err(lacks(name));
    }
    let bodies = positions(job, ids).await?;
    place(job, name, ids, &bodies, complete, true).await
}

/// The decoded copy per entry, or `None` when no provider has a usable one.
async fn positions(job: &Arc<Job>, ids: &[String]) -> Result<Vec<Option<Placed>>, Error> {
    join_all(ids.iter().map(|id| {
        let (job, id) = (Arc::clone(job), id.clone());
        async move { position(&job, &id, None).await }
    }))
    .await
    .into_iter()
    .collect()
}

/// [`arrange`], refusing a file whose surplus copies differ from the ones it uses:
/// the listing order does not say which posting is right.
async fn place(
    job: &Job,
    name: &str,
    ids: &[String],
    bodies: &[Option<Placed>],
    complete: impl Fn(Coverage) -> bool,
    probe_copies: bool,
) -> Result<Sizes, Error> {
    let (sizes, agreed) = arrange(job, name, ids, bodies, complete, None, probe_copies).await?;
    if !agreed {
        return Err(Error::Missing(format!(
            "{name}: the NZB lists copies of a segment that disagree"
        )));
    }
    Ok(sizes)
}

/// The entries that make up the file, in decoded order, and whether every surplus
/// decoded copy repeats the exact range and bytes of one of them. `proved` holds the
/// length and patches of a file that the caller then checks as a whole. An entry past
/// that length is only surplus.
async fn arrange(
    job: &Job,
    name: &str,
    ids: &[String],
    bodies: &[Option<Placed>],
    complete: impl Fn(Coverage) -> bool,
    proved: Option<(u64, &[Omitted])>,
    probe_copies: bool,
) -> Result<(Sizes, bool), Error> {
    let (length, repairs) = proved.unwrap_or((u64::MAX, &[]));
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
        proved.is_none()
            && unused.iter().any(|(&offset, at)| {
                at.iter()
                    .any(|&i| bodies[i].is_some_and(|b| offset + b.len > end))
            })
    };
    let lost = bodies.iter().any(Option::is_none);
    let mut posted = Posted::default();
    let mut sizes = Vec::with_capacity(ids.len());
    // The copies used at an offset that other entries still claimed.
    let mut contested: HashSet<Placed> = HashSet::new();
    // What the used copies posted, plus the unused ones that repeat their bytes: a repeat
    // can show a higher part count. Counted when asked, as a probe can still replace a repeat.
    let claims = |mut posted: Posted,
                  unused: &HashMap<u64, BTreeSet<usize>>,
                  contested: &HashSet<Placed>| {
        for copy in unused.values().flatten().filter_map(|&i| bodies[i]) {
            if contested.contains(&copy) {
                posted.add(&copy);
            }
        }
        posted
    };
    let (mut end, mut next) = (0, 0);
    while end < length {
        // A committed patch fills its gap, whatever a provider now serves there. The id of
        // such a copy stays unused: it can still hold a later place. Only the range is
        // checked here. `verified` must read and hash the patch for every empty ID.
        if let Some(key) = repairs
            .iter()
            .find(|k| k.range.start == end && k.range.end > end)
        {
            sizes.push((None, key.range.len()));
            end = key.range.end;
            continue;
        }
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
        // Else a provider served another part under some id; the others may hold the
        // right one. Asked in listed order: every entry whose place is in doubt, and of
        // those claiming a later place alone, only the first. A miss rules an entry out
        // at this place only; it may still hold the bytes of a later one. At the file's
        // end nothing is asked unless an unused entry reaches past it.
        if probe_copies
            && found.is_none()
            && (!complete(Coverage {
                end,
                placed: sizes.len(),
                all_present: !lost,
                unused_empty: unused.values().all(BTreeSet::is_empty),
                posted: claims(posted, &unused, &contested),
            }) || beyond(&unused, end))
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
                if let Some(copy) = position(job, &ids[i], Some(Expect::at(end))).await? {
                    found = Some((i, copy));
                    break;
                }
            }
        }
        let Some((i, mut copy)) = found else {
            break;
        };
        if ordered
            && !complete(Coverage {
                end: end + copy.len,
                placed: sizes.len() + 1,
                all_present: false,
                unused_empty: false,
                posted,
            })
            && !unused.contains_key(&(end + copy.len))
            && let Some(Some(after)) = bodies.get(i + 1)
            && let Some(span) = after.offset.checked_sub(end)
            && (1..=infinidysk_nntp::MAX_DECODED_LEN as u64).contains(&span)
            && let Ok(size) = u32::try_from(span)
            && let Some(fitting) = position(job, &ids[i], Some(Expect::exact(end, size))).await?
        {
            copy = fitting;
        }
        if let Some(at) = bodies[i].and_then(|body| unused.get_mut(&body.offset)) {
            at.remove(&i);
        }
        if unused.get(&end).is_some_and(|at| !at.is_empty()) {
            contested.insert(copy);
        }
        end += copy.len;
        next = i + 1;
        posted.add(&copy);
        sizes.push((Some(i), copy.len));
    }
    if beyond(&unused, end)
        || !complete(Coverage {
            end,
            placed: sizes.len(),
            all_present: !lost,
            unused_empty: unused.values().all(BTreeSet::is_empty),
            posted: claims(posted, &unused, &contested),
        })
    {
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
