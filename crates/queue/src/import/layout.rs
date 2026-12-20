//! Segment layouts: the decoded size and offset of every segment of a posted file, from
//! yEnc headers.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use infinidysk_core::repair::Omitted;
use infinidysk_core::{ByteRange, FilePart, Par2Proof, Segment, Segments};
use infinidysk_nntp::{Articles, Body};

use super::articles::{fetch, join_all};
use super::{Error, First, HEAD, Held, Job, Volume, lacks, missing, tail_from};

/// Decoded segment sizes. Posters split files into equal parts, so the first part's size
/// and the file size give every offset; the last segment's yEnc header confirms it. Some
/// posters write a wrong `=ybegin size=` but right offsets: a last segment ending past it
/// counts when the file is a RAR volume or matches its PAR2 length. Skipped numbers, repeated
/// IDs or a conflicting read can expose a repost even when both ends fit.
#[allow(clippy::too_many_arguments)] // File evidence and the committed repairs for that file.
pub(super) async fn layout(
    job: &Arc<Job>,
    name: String,
    ids: Vec<String>,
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
    let count_short = first.total.is_some_and(|t| u64::from(t) > n);
    let mut short = (gap || count_short) && !(last.is_some() && (gap || conflict));
    let uniform = |ids: Vec<String>, last: u64| -> Vec<(String, u64)> {
        ids.into_iter()
            .zip(1..)
            .map(|(id, i)| (id, if i == n { last } else { part }))
            .collect()
    };
    // A RAR volume's last article: the headers closing the volume, from where its scan
    // resumes. Any other file's whole, since media structure reads (an MP4 `moov`) land
    // anywhere in it.
    let last_held = |b: Body| match first.resume {
        Some(resume) if archive => {
            let tail = tail_from(resume, b.offset, b.data.len());
            Held::cut(b.offset, b.data, HEAD, tail)
        }
        _ => Held::whole(b.offset, b.data),
    };
    let mut cached = Vec::new();
    let mut trusted = false;
    let sizes: Vec<(String, u64)> = match last {
        // The original listing can still have a plausible count and both ends.
        _ if !repairs.is_empty() => {
            trusted = true;
            measure(job, &name, &ids, complete, false, repairs).await?
        }
        Some(last) if n == 1 => {
            trusted = true;
            ids.into_iter().map(|id| (id, last)).collect()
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
                    cached.push((ids[tail].clone(), last_held(b)));
                    trusted = true;
                    uniform(ids, last)
                }
                // A tail can hold only closing headers. Keep the failed BODY probe
                // until check_articles knows which segments the outputs use.
                (Some(last), None) if !repeated => {
                    if !job.inspected() && !ids[tail].is_empty() {
                        job.bodies().unavailable_tails.insert(ids[tail].clone());
                    }
                    if unordered {
                        // Infer only the unavailable tail. Prove every preceding byte.
                        let prefix = |end| end == total - last;
                        let mut sizes =
                            measure(job, &name, &ids[..tail], prefix, false, &[]).await?;
                        sizes.push((ids[tail].clone(), last));
                        sizes
                    } else {
                        uniform(ids, last)
                    }
                }
                (_, Some(b))
                    if !unordered
                        && b.offset == part * (n - 1)
                        && (1..=part).contains(&(b.data.len() as u64))
                        && b.offset + b.data.len() as u64 > total
                        && complete(b.offset + b.data.len() as u64) =>
                {
                    tracing::debug!(target: "infinidysk_queue::import", file = name, claimed = total, "posted size disproved");
                    let last = b.data.len() as u64;
                    cached.push((ids[tail].clone(), last_held(b)));
                    trusted = true;
                    uniform(ids, last)
                }
                (_, b) => {
                    if (archive || proven.is_some())
                        && let Some(b) = b
                        && b.offset + b.data.len() as u64 > total
                    {
                        short = gap && b.offset > part * (n - 1);
                    }
                    measure(job, &name, &ids, complete, short, &[]).await?
                }
            }
        }
        _ => measure(job, &name, &ids, complete, short, &[]).await?,
    };
    for (id, held) in cached {
        job.hold(id, held);
    }
    // After measurement require the decoded offsets. Otherwise a read
    // could fall back to a copy posted elsewhere.
    let trusted = trusted || unordered;
    let end = sizes.iter().map(|&(_, size)| size).sum();
    let segments: Vec<Segment> = sizes
        .into_iter()
        .map(|(id, size)| Segment {
            id,
            size: u32::try_from(size).unwrap_or(u32::MAX),
            fallbacks: Vec::new(),
        })
        .collect();
    let prefix = proof
        .as_ref()
        .filter(|_| !repairs.is_empty() && first.len < HEAD as u64)
        .map(|p| p.md5_16k);
    let volume = Volume::new(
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
    );
    if let Some(hash) = prefix {
        let head = volume.read(job, 0, HEAD as u64).await?;
        if infinidysk_par2::hash_16k(&head) != hash {
            return Err(lacks(&volume.name));
        }
    }
    Ok(volume)
}

/// Sizes of unevenly split files, read from every segment's yEnc header and ordered by the
/// decoded offsets, not by the listing. Entries whose bytes others already hold (reposts,
/// extra entries), found or missing, are dropped: SABnzbd writes articles by offset and
/// ignores them too.
// ponytail: uneven splits and suspect listings can cost a full file per pass.
// Probe yEnc headers alone if these posts turn out to be common.
async fn measure(
    job: &Arc<Job>,
    name: &str,
    ids: &[String],
    complete: impl Fn(u64) -> bool,
    short: bool,
    repairs: &[Omitted],
) -> Result<Vec<(String, u64)>, Error> {
    if short {
        return Err(lacks(name));
    }
    // Where each entry's article decodes to; `None` when no provider has a usable one.
    let bodies = join_all(ids.iter().map(|id| {
        let (job, id) = (Arc::clone(job), id.clone());
        async move {
            fetch(&job, &id, None)
                .await
                .map(|b| b.map(|b| (b.offset, b.data.len() as u64)))
        }
    }))
    .await
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;
    // The unused entries by decoded offset.
    let mut unused: HashMap<u64, BTreeSet<usize>> = HashMap::new();
    for (i, body) in bodies.iter().enumerate() {
        if let Some((offset, _)) = *body {
            unused.entry(offset).or_default().insert(i);
        }
    }
    // Whether an unused entry reaches past `end`: bytes before it are lacking.
    let beyond = |unused: &HashMap<u64, BTreeSet<usize>>, end: u64| {
        unused.iter().any(|(&offset, at)| {
            at.iter()
                .any(|&i| bodies[i].is_some_and(|(_, len)| offset + len > end))
        })
    };
    let mut sizes = Vec::with_capacity(ids.len());
    let (mut end, mut next) = (0, 0);
    loop {
        // Unused entries from the one listed after the last used, wrapping around.
        let listed = || {
            (next..ids.len()).chain(0..next).filter_map(|i| {
                let (offset, len) = bodies[i]?;
                unused[&offset].contains(&i).then_some((i, offset, len))
            })
        };
        // The only entry claiming a later place: most likely right where it is.
        let alone = |offset: u64| offset >= end && unused[&offset].len() == 1;
        // An entry that holds these bytes, preferring the one listed next.
        let mut found = unused
            .get(&end)
            .and_then(|at| at.range(next..).next().or_else(|| at.first()))
            .and_then(|&i| bodies[i].map(|(_, len)| (i, len)));
        // Else a provider served another part under some id; the others may hold the
        // right one. Asked in listed order: every entry whose place is in doubt, and of
        // those claiming a later place alone, only the first. A miss rules an entry out
        // at this place only; it may still hold the bytes of a later one. At the file's
        // end nothing is asked unless an unused entry reaches past it.
        if found.is_none() && (!complete(end) || beyond(&unused, end)) {
            let mut spare = true;
            // An id listed twice names one article: asked once here.
            let mut asked = HashSet::new();
            for (i, offset, _) in listed() {
                if alone(offset) && !std::mem::take(&mut spare) {
                    continue;
                }
                if !asked.insert(ids[i].as_str()) {
                    continue;
                }
                if let Some(len) = copy_at(job, &ids[i], end).await? {
                    found = Some((i, len));
                    break;
                }
            }
        }
        let Some((i, len)) = found else {
            // A committed omission has no provider ID. Accept it only between
            // the same decoded boundaries the repair verified for this source.
            let Some(key) = repairs.iter().find(|key| key.range.start == end) else {
                break;
            };
            let boundary = unused
                .iter()
                .filter(|(at, entries)| **at > end && !entries.is_empty())
                .map(|(&at, _)| at)
                .min()
                .unwrap_or(key.file_length);
            if key.range.end != boundary {
                return Err(lacks(name));
            }
            match job.omitted(key).await {
                Ok(_) => {}
                Err(infinidysk_nntp::Error::NotFound) => return Err(lacks(name)),
                Err(error) => return Err(Error::Retry(error)),
            }
            sizes.push((String::new(), key.range.len()));
            end = boundary;
            continue;
        };
        if let Some(at) = bodies[i].and_then(|(offset, _)| unused.get_mut(&offset)) {
            at.remove(&i);
        }
        end += len;
        next = i + 1;
        sizes.push((ids[i].clone(), len));
    }
    if beyond(&unused, end) || !complete(end) {
        let lost = bodies.iter().any(Option::is_none);
        return Err(if lost { missing(name) } else { lacks(name) });
    }
    let repeats: usize = unused.values().map(BTreeSet::len).sum();
    if repeats > 0 {
        tracing::debug!(
            target: "infinidysk_queue::import",
            file = name,
            segments = repeats,
            "dropped segments that repeat other bytes"
        );
    }
    Ok(sizes)
}

/// The length of a copy of article `id` posted at `offset`, from any provider.
async fn copy_at(job: &Job, id: &str, offset: u64) -> Result<Option<u64>, Error> {
    Ok(fetch(job, id, Some(offset))
        .await?
        .filter(|b| b.offset == offset)
        .map(|b| b.data.len() as u64))
}
