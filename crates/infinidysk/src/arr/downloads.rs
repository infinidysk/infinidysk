//! Which of our jobs an Arr means by a download id.
//!
//! An NZB job's id is its download id. A torrent's is the info hash, in upper case, and every
//! job that Arr ever had for the torrent shares it. The path the Arr took the file from
//! tells them apart. When that leaves no single job, nothing is changed for it.

use std::collections::{HashMap, HashSet};

use infinidysk_arr::Import;
use infinidysk_core::{InfoHash, JobId};
use infinidysk_db::Db;
use uuid::Uuid;

/// The info hash a torrent client's download id is.
pub(super) fn info_hash(download: &str) -> Option<InfoHash> {
    let download = download.trim();
    // Shorter ids that parse as base32 are another client's.
    (download.len() == 40).then(|| download.parse().ok())?
}

/// The job behind `download`, which Arr `arr` imported from `dropped`. A torrent counts only
/// for the Arr its client was proved to be.
pub(super) async fn job_of(
    db: &Db,
    arr: Uuid,
    download: &str,
    dropped: Option<&str>,
) -> Result<Option<JobId>, infinidysk_db::Error> {
    if let Ok(job) = Uuid::parse_str(download).map(JobId) {
        // The Arr never sees the id of a torrent job, so this one means nothing.
        return Ok(db.torrent_job(job).await?.is_none().then_some(job));
    }
    let Some(hash) = info_hash(download) else {
        return Ok(None);
    };
    let job = db.torrent_for_arr(arr, hash, dropped).await?;
    Ok(job.map(|job| job.id))
}

/// Puts the id of the job in place of each info hash that means one job of `arr`, so that
/// import history compares by job for both kinds. A hash that is not ours, or could mean
/// several jobs, stays: it then counts as another download. So does an id of a torrent job,
/// which the Arr cannot know.
pub(super) async fn name_jobs(
    db: &Db,
    arr: Uuid,
    mut imports: Vec<Import>,
) -> Result<Vec<Import>, infinidysk_db::Error> {
    if imports.is_empty() {
        return Ok(imports);
    }
    let (jobs, ours): (HashSet<JobId>, HashSet<InfoHash>) =
        db.arr_torrents(arr).await?.into_iter().unzip();
    if jobs.is_empty() {
        return Ok(imports);
    }
    let mut known: HashMap<(InfoHash, String), Option<JobId>> = HashMap::new();
    for import in &mut imports {
        if Uuid::parse_str(&import.download_id).is_ok_and(|id| jobs.contains(&JobId(id))) {
            import.download_id.insert_str(0, "not a job: ");
            continue;
        }
        let Some(hash) = info_hash(&import.download_id).filter(|hash| ours.contains(hash)) else {
            continue;
        };
        let key = (hash, import.dropped.clone());
        let job = if let Some(job) = known.get(&key) {
            *job
        } else {
            let job = db.torrent_for_arr(arr, hash, Some(&import.dropped)).await?;
            let job = job.map(|job| job.id);
            known.insert(key, job);
            job
        };
        if let Some(job) = job {
            import.download_id = job.to_string();
        }
    }
    Ok(imports)
}
