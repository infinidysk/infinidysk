//! Checks on the planned outputs: the STAT sample, the first health check and the media
//! container checks.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures_util::{StreamExt as _, stream};
use infinidysk_core::{BlobId, FileMeta, media, repair::Omitted, trace};
use infinidysk_db::FirstCheck;
use infinidysk_nntp::{Articles, ImportChecks};

use super::articles::{join_all, stat};
use super::progress::Step;
use super::{Error, Job, Output, Verifier, Volume, failed, missing};

/// Checks the outputs against failed layout reads and a STAT sample. A media miss
/// fails the import immediately. A sidecar miss drops the file and triggers follow-up
/// probes of the remaining outputs within the shared `import_sample_cap` below 100 %.
pub(super) async fn check_articles(
    job: &Arc<Job>,
    outputs: Vec<Output>,
    percent: u8,
) -> Result<Vec<Output>, Error> {
    // Each distinct segment once; archive members can share a volume's segments.
    let keys = outputs
        .iter()
        .map(|o| segment_keys(&o.meta, job.source))
        .collect::<Result<Vec<_>, _>>()?;
    let total = keys.iter().map(Vec::len).sum();
    let mut ids = Vec::with_capacity(total);
    let mut index = HashMap::with_capacity(total);
    let uses: Vec<Vec<usize>> = keys
        .into_iter()
        .map(|keys| {
            let mut used: Vec<usize> = keys
                .into_iter()
                .map(|id| {
                    *index.entry(id.clone()).or_insert_with(|| {
                        ids.push(id);
                        ids.len() - 1
                    })
                })
                .collect();
            used.dedup();
            used
        })
        .collect();
    // A volume tail can fall outside the sample, and STAT can find a corrupt
    // article. Count failed layout reads only where an output uses the article.
    let mut missed: HashSet<usize> = job
        .bodies()
        .unavailable_tails
        .iter()
        .filter_map(|id| index.get(&Checked::Named(id)).copied())
        .collect();
    drop(index);
    // Indexed by key: a set of every media segment cost more than the STATs.
    let mut fatal = vec![false; ids.len()];
    for (output, used) in outputs.iter().zip(&uses).filter(|(o, _)| is_media(o)) {
        if !missed.is_empty() && used.iter().any(|k| missed.contains(k)) {
            job.step(Step::Checking, 0);
            return Err(missing(&output.path.join("/")));
        }
        for &k in used {
            fatal[k] = true;
        }
    }
    // Below 100 %, both passes share one cap (`import_sample_cap`); when non-media
    // outputs exist, reserve a quarter of that cap so a sidecar miss still has room for
    // follow-up probes across the remaining outputs.
    let cap = media::import_sample_cap(percent);
    let has_sidecar = fatal.iter().any(|&f| !f);
    let mut first = if percent >= 100 {
        media::import_sample(ids.len(), percent)
    } else if has_sidecar {
        let first_cap = cap - cap / 4;
        let want = media::import_sample_len(ids.len(), percent).min(first_cap);
        media::spread(ids.len(), 3, 2, want)
    } else {
        media::import_sample(ids.len(), percent)
    };
    if !missed.is_empty() {
        first.retain(|k| !missed.contains(k));
    }
    let first_sampled = first.len();
    first.extend(ids.iter().enumerate().filter_map(|(i, key)| {
        (match key {
            Checked::Omitted(_) => true,
            Checked::Named(id) => id.is_empty(),
        })
        .then_some(i)
    }));
    first.sort_unstable();
    first.dedup();
    job.step(Step::Checking, first.len() + 2 * media_outputs(&outputs));
    missed.extend(stat_all(job, &ids, &first, &fatal).await?);
    if !missed.is_empty() && !missed.iter().any(|&k| fatal[k]) {
        let probed: HashSet<usize> = first.into_iter().collect();
        let budget = if percent >= 100 {
            usize::MAX
        } else {
            cap.saturating_sub(first_sampled)
        };
        let more = followup_probes(&outputs, &uses, &missed, &probed, budget);
        if !more.is_empty() {
            missed.extend(stat_all(job, &ids, &more, &fatal).await?);
        }
    }
    let mut kept = Vec::with_capacity(outputs.len());
    let mut dropped = None;
    for (output, used) in outputs.into_iter().zip(&uses) {
        if !used.iter().any(|k| missed.contains(k)) {
            kept.push(output);
            continue;
        }
        let name = output.path.join("/");
        if output.path.last().and_then(|n| media::kind(n)).is_some() {
            return Err(missing(&name));
        }
        tracing::warn!(target: "infinidysk_queue::import", file = %name, reason = "articles missing on every provider", "dropping file");
        dropped.get_or_insert_with(|| missing(&name));
    }
    match dropped {
        Some(error) if kept.is_empty() => Err(error),
        _ => Ok(kept),
    }
}

/// Picks up to `budget` unprobed segment indices across outputs that have not yet missed,
/// prioritizing media outputs and interleaving round-robin so every output's edges are
/// checked before any single output exhausts the budget.
fn followup_probes(
    outputs: &[Output],
    uses: &[Vec<usize>],
    missed: &HashSet<usize>,
    probed: &HashSet<usize>,
    budget: usize,
) -> Vec<usize> {
    if budget == 0 {
        return Vec::new();
    }
    let mut lists: Vec<(bool, Vec<usize>)> = outputs
        .iter()
        .zip(uses)
        .filter(|(_, u)| !u.iter().any(|k| missed.contains(k)))
        .map(|(o, u)| {
            let n = u.len();
            // Allow +2 for head/tail that pass 1 may already have probed; the outer loop
            // still caps total probes across all outputs at `budget`.
            let count = (2 + n / 100).min(budget.saturating_add(2));
            // Put both edge indices first before filtering already-probed segments, so an
            // unchecked tail edge stays ahead of interior segments even when the head was
            // already probed in pass 1.
            let mut spread = media::spread(n, 1, 1, count);
            if spread.len() > 2 {
                let last = spread.pop().expect("spread has at least 3 elements");
                spread.insert(1, last);
            }
            let picks: Vec<usize> = spread
                .into_iter()
                .map(|s| u[s])
                .filter(|k| !probed.contains(k))
                .collect();
            (is_media(o), picks)
        })
        .filter(|(_, picks)| !picks.is_empty())
        .collect();
    lists.sort_by_key(|(media, _)| !*media);
    let mut seen = HashSet::new();
    let mut more = Vec::new();
    let max_len = lists.iter().map(|(_, p)| p.len()).max().unwrap_or(0);
    'outer: for step in 0..max_len {
        for (_, picks) in &lists {
            if let Some(&k) = picks.get(step)
                && seen.insert(k)
            {
                more.push(k);
                if more.len() == budget {
                    break 'outer;
                }
            }
        }
    }
    more.sort_unstable();
    more
}

/// A segment as the check names it, borrowed from the outputs: a release can list tens of
/// thousands of segments, and owning each id cost more than the few STATs it samples.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Checked<'a> {
    Named(&'a str),
    /// Boxed: omitted articles are rare, and a small key keeps the index small.
    Omitted(Box<Omitted>),
}

fn segment_keys(meta: &FileMeta, source: Option<(BlobId, i64)>) -> Result<Vec<Checked<'_>>, Error> {
    let spans: Vec<_> = meta
        .runs()
        .into_iter()
        .map(|r| (r.segments, r.offset, r.proof))
        .collect();
    let mut keys = Vec::with_capacity(spans.iter().map(|(s, _, _)| s.items.len()).sum());
    for (segments, mut at, proof) in spans {
        for segment in &segments.items {
            let key =
                Omitted::for_segment(source, segment, segments.sizes_trusted.then_some(at), proof)
                    .map_err(|_| {
                        Error::Retry(infinidysk_nntp::Error::Repair(
                            "invalid omitted article layout",
                        ))
                    })?;
            keys.push(key.map_or_else(
                || Checked::Named(&segment.id),
                |key| Checked::Omitted(Box::new(key)),
            ));
            at = at
                .checked_add(u64::from(segment.size))
                .ok_or_else(|| failed("segment range overflow"))?;
        }
    }
    Ok(keys)
}

/// Resolve admission separately from running the probe, so a waiting
/// job only has one place in the FIFO regardless of its sample size.
async fn admission<'a>(
    job: &'a Job,
    checks: &'a ImportChecks<'_>,
    ids: &'a [Checked<'a>],
    (position, index): (usize, usize),
) -> impl Future<Output = (usize, usize, Result<bool, Error>)> + 'a {
    enum Admitted<'a, Slot> {
        Named(&'a str, Slot, trace::Probe),
        Omitted(&'a Omitted),
    }

    let check = match &ids[index] {
        Checked::Named(id) => {
            let probe = job.probe();
            let _wait = job.progress.wait_for_check();
            let slot = checks.acquire().await;
            probe.step(trace::Step::Budgeted);
            Admitted::Named(id, slot, probe)
        }
        Checked::Omitted(key) => Admitted::Omitted(key),
    };
    async move {
        let found = match check {
            Admitted::Named(id, _slot, probe) => stat(job, id, &probe).await,
            Admitted::Omitted(key) => match job.omitted(key).await {
                Ok(_) => Ok(true),
                Err(infinidysk_nntp::Error::NotFound) => Ok(false),
                Err(error) => Err(Error::Retry(error)),
            },
        };
        (position, index, found)
    }
}

/// Which of `probes`, indices into `ids`, are missing on every provider. Returns at the
/// first miss in `fatal`, which fails the import whatever the other probes find.
async fn stat_all(
    job: &Arc<Job>,
    ids: &[Checked<'_>],
    probes: &[usize],
    fatal: &[bool],
) -> Result<HashSet<usize>, Error> {
    let checks = job.client.begin_import_checks();
    // One FIFO waiter per job. While it waits, buffer_unordered keeps
    // polling the admitted probes whose completion can free that very slot.
    let admissions = probes
        .iter()
        .copied()
        .enumerate()
        .map(|item| admission(job, &checks, ids, item));
    let pending = stream::iter(admissions)
        .buffered(1)
        .buffer_unordered(ImportChecks::MAX);
    tokio::pin!(pending);
    let mut missed = HashSet::new();
    let mut inconclusive: Option<(usize, Error)> = None;
    while let Some((position, index, found)) = pending.next().await {
        match found {
            Ok(true) => {}
            Ok(false) => {
                missed.insert(index);
                if fatal[index] {
                    return Ok(missed);
                }
            }
            Err(error) => {
                if inconclusive
                    .as_ref()
                    .is_none_or(|(first, _)| position < *first)
                {
                    inconclusive = Some((position, error));
                }
            }
        }
    }
    if let Some((_, error)) = inconclusive {
        return Err(error);
    }
    Ok(missed)
}

pub(super) fn media_outputs(outputs: &[Output]) -> usize {
    outputs.iter().filter(|o| is_media(o)).count()
}

fn is_media(output: &Output) -> bool {
    output.path.last().and_then(|n| media::kind(n)).is_some()
}

/// Each output's first health check, by output index. Damage fails the import only for
/// media; another damaged file just gets no check.
pub(super) async fn verify(
    job: &Job,
    outputs: &[Output],
    verifier: &dyn Verifier,
    posted: Option<i64>,
) -> Result<Vec<Option<FirstCheck>>, Error> {
    futures_util::future::try_join_all(outputs.iter().map(|output| async move {
        match verifier.verify(job, output, posted).await {
            Err(Error::Missing(_) | Error::Failed(_)) if !is_media(output) => Ok(None),
            result => result,
        }
    }))
    .await
}

/// Checks each media file's last segment and the container signature at its start.
pub(super) async fn ready(job: &Arc<Job>, outputs: &[Output]) -> Result<(), Error> {
    let checks = join_all(
        outputs
            .iter()
            .filter(|o| o.path.last().and_then(|n| media::kind(n)).is_some())
            .map(|o| {
                let job = Arc::clone(job);
                let file = Volume::of(o.path.join("/"), &o.meta);
                async move { check_ready(&job, &file).await }
            }),
    )
    .await;
    checks.into_iter().collect()
}

pub(super) async fn check_ready(job: &Job, file: &Volume) -> Result<(), Error> {
    let name = &file.name;
    if let Some((need, valid)) = signature(name)
        && !valid(&file.read(job, 0, need).await?)
    {
        let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
        if file.crypt.is_some() {
            return Err(failed(format!(
                "Not a valid {ext} file after decryption; the archive password is likely \
                 wrong: {name}"
            )));
        }
        return Err(failed(format!("Not a valid {ext} file: {name}")));
    }
    let size = file.plain_size();
    if size > 0 {
        file.read(job, size - 1, 1).await?;
    }
    Ok(())
}

/// How many leading bytes show a container's signature, and the check on them.
fn signature(name: &str) -> Option<(u64, Signature)> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "mkv" | "mk3d" | "mka" | "webm" => (4, |b| b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])),
        "mp4" | "m4v" | "mov" | "m4a" | "m4b" => (8, |b| {
            b.len() == 8 && {
                let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                (size >= 8 || size <= 1) && b[4..].iter().all(|c| (0x20..=0x7E).contains(c))
            }
        }),
        "ts" => (189, |b| b.len() == 189 && b[0] == 0x47 && b[188] == 0x47),
        "m2ts" | "mts" => (197, |b| b.len() == 197 && b[4] == 0x47 && b[196] == 0x47),
        _ => return None,
    })
}

type Signature = fn(&[u8]) -> bool;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::{NameSource, Origin};
    use infinidysk_core::{NzbFile, Segments};

    fn output(name: &str) -> Output {
        Output {
            path: vec![name.to_owned()],
            meta: FileMeta::Nzb(NzbFile {
                segments: Segments::default(),
                proof: None,
            }),
            origin: Origin {
                source: NameSource::Subject,
                set: None,
            },
        }
    }

    #[test]
    fn followup_probes_prioritize_media_and_unchecked_edges_within_budget() {
        let outputs = [output("Keep.srt"), output("Drop.srt"), output("Clip.mkv")];
        let uses = vec![
            (0..100).collect(),
            (100..104).collect(),
            (104..204).collect(),
        ];
        // `Drop.srt` already missed (`102`); `Clip.mkv`'s head (`104`) was probed in pass 1.
        let missed = HashSet::from([102]);
        let probed = HashSet::from([102, 104]);

        // Budget 1: media's unchecked tail edge (`203`) beats both media's interior (`154`)
        // and non-media's head (`0`).
        assert_eq!(followup_probes(&outputs, &uses, &missed, &probed, 1), [203]);
        // Budget 2: round-robin reaches `Keep.srt`'s head edge (`0`) before `Clip.mkv`'s
        // interior (`154`).
        assert_eq!(
            followup_probes(&outputs, &uses, &missed, &probed, 2),
            [0, 203]
        );
        // Budget 3: next round visits media (`154`) ahead of `Keep.srt`'s tail (`99`).
        assert_eq!(
            followup_probes(&outputs, &uses, &missed, &probed, 3),
            [0, 154, 203]
        );
        // Budget 4: includes `Keep.srt`'s tail (`99`) and skips already-missed `Drop.srt`.
        assert_eq!(
            followup_probes(&outputs, &uses, &missed, &probed, 4),
            [0, 99, 154, 203]
        );
        // When both media edges (`104`, `203`) were already probed, a tight budget of 1
        // still reaches media's interior (`154`) instead of starving on edge-only spread.
        let both_edges = HashSet::from([102, 104, 203]);
        assert_eq!(
            followup_probes(&outputs, &uses, &missed, &both_edges, 1),
            [154]
        );
        assert_eq!(
            followup_probes(&outputs, &uses, &missed, &probed, 0),
            Vec::<usize>::new()
        );
    }
}
