//! PAR2 index files of a release: the names, sizes and hashes they give its files.

use std::collections::HashMap;

use infinidysk_core::Par2Proof;

use super::articles::fetch;
use super::{
    Error, First, Held, Job, PAR2_MAGIC, PAR2_MAX_ARTICLES, PAR2_MAX_BYTES, PAR2_TOTAL_ARTICLES,
    PAR2_TOTAL_BYTES,
};
use crate::nzb::Nzb;

/// Files described by every PAR2 index file of the release, with their set's slice size;
/// the smallest recovery volume stands in when no index file describes any.
pub(super) async fn read_par2(
    job: &Job,
    nzb: &Nzb,
    firsts: &[Option<First>],
) -> Result<Vec<(Option<infinidysk_par2::Id>, u64, infinidysk_par2::File)>, Error> {
    // PAR2 bodies are held whole.
    let par2 = |i: usize| {
        firsts[i].as_ref()?;
        job.bodies()
            .entries
            .get(&nzb.files[i].segments[0].id)
            .and_then(Held::data)
            .filter(|data| data.starts_with(PAR2_MAGIC))
            .cloned()
    };
    let mut candidates: Vec<usize> = (0..firsts.len()).filter(|&i| par2(i).is_some()).collect();
    candidates.sort_by_key(|&i| {
        let file = &nzb.files[i];
        (
            file.name().to_ascii_lowercase().contains(".vol"),
            file.segments.len(),
        )
    });
    let mut files: Vec<(Option<infinidysk_par2::Id>, u64, infinidysk_par2::File)> = Vec::new();
    let mut seen: HashMap<_, usize> = HashMap::new();
    let (mut articles, mut bytes) = (0, 0);
    let mut skipped = Vec::new();
    for i in candidates {
        let vol = nzb.files[i].name().to_ascii_lowercase().contains(".vol");
        if vol && !files.is_empty() {
            skipped.push(i);
            continue;
        }
        let mut reader = infinidysk_par2::Reader::default();
        let limit = PAR2_MAX_BYTES.min(PAR2_TOTAL_BYTES - bytes);
        if let Some(data) = par2(i)
            && !reader.push_bounded(&data, limit)
        {
            continue;
        }
        for segment in nzb.files[i]
            .segments
            .iter()
            .skip(1)
            .take(PAR2_MAX_ARTICLES - 1)
        {
            if reader.reached_recovery()
                || reader.buffered() >= PAR2_MAX_BYTES
                || articles >= PAR2_TOTAL_ARTICLES
            {
                break;
            }
            let Some(body) = fetch(job, &segment.id, None).await? else {
                break;
            };
            articles += 1;
            if !reader.push_bounded(&body.data, limit) {
                break;
            }
        }
        bytes += reader.buffered();
        let index = reader.index();
        for f in index.files {
            let key = (index.set_id, f.id);
            if let Some(&at) = seen.get(&key) {
                let previous = &mut files[at];
                // A copy without the IFSC or Main packet lacks slices or their size;
                // it does not disagree. The file ID binds the FileDesc name, so names
                // differ only by an optional UniFileN packet.
                let p = &previous.2;
                let compatible =
                    (previous.1 == index.slice_size || previous.1 == 0 || index.slice_size == 0)
                        && (p.hash, p.hash_16k, p.length) == (f.hash, f.hash_16k, f.length)
                        && (f.slices.is_empty() || p.slices.is_empty() || f.slices == p.slices);
                if compatible {
                    previous.1 = previous.1.max(index.slice_size);
                    if previous.2.slices.is_empty() {
                        previous.2.slices = f.slices;
                    }
                } else {
                    previous.0 = None;
                }
            } else {
                seen.insert(key, files.len());
                files.push((index.set_id, index.slice_size, f));
            }
        }
    }
    // A skipped recovery volume of a set no index described may describe a matching
    // file too; its already buffered header shows the set without a download.
    let known: Vec<_> = files.iter().filter_map(|f| f.0).collect();
    let unread = skipped.iter().any(|&i| {
        par2(i).is_some_and(|data| {
            data.get(32..48)
                .is_some_and(|set| !known.iter().any(|known| known[..] == *set))
        })
    });
    if unread {
        for file in &mut files {
            file.0 = None;
        }
    }
    Ok(files)
}

pub(super) fn proof(
    set_id: Option<infinidysk_par2::Id>,
    slice_size: u64,
    f: &infinidysk_par2::File,
) -> Option<Par2Proof> {
    Some(Par2Proof {
        set_id,
        file_length: f.length,
        slice_size: u32::try_from(slice_size).ok()?,
        slice_md5: f.slices.iter().map(|s| s.md5).collect(),
        slice_crc32: f.slices.iter().map(|s| s.crc32).collect(),
        file_id: f.id,
        file_md5: f.hash,
        md5_16k: f.hash_16k,
    })
}
