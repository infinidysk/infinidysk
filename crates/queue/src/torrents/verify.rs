//! Proof that the service delivers what a job is about to publish: every wanted file maps
//! to one remote file, and small reads of it succeed.

use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use infinidysk_core::torrent::{Reservation, ReservedFile};
use infinidysk_core::{ItemId, media};
use infinidysk_db::now_ms;
use infinidysk_db::torrents::TorrentJob;
use infinidysk_debrid::{Account, Error, FileRef, ReadEvent, ReadMode, RemoteState, match_files};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use super::select::folder;
use super::{Step, Stop, Torrents, ms, sentence};
use crate::handoff::MAX_SUBTITLE_BYTES;

/// Verification reads at once, over all jobs. The file hosts advise at most four
/// connections, and players need theirs.
pub(super) const AT_ONCE: usize = 4;
/// Files of one job whose bytes are read. Each needs a delivery link and three requests.
/// `TorBox` gives 40 links at once and then one every five seconds, and Real-Debrid 75 a
/// minute, so this leaves most of both to players. The rest of a large pack is checked by
/// name, size and selection, which one request shows for all of them.
pub(super) const PROBED: usize = 12;
/// Bytes read at each place.
const PIECE: u64 = 64 * 1024;
/// The most that the copies of one job take in memory together. Handoffs of a pack with more
/// go without the rest.
const MAX_COPIED: u64 = 128_000_000;
/// The most files a handoff copies for one job. Each costs a link, and in the long run
/// `TorBox` gives one every five seconds.
const MAX_COPIES: usize = 100;
/// How often one read waits for the service's own limits before the job does.
const PAUSES: u32 = 5;
/// The longest pause a service was seen to ask for is 61 seconds.
const MAX_PAUSE: Duration = Duration::from_secs(65);

/// The bytes of the files a handoff copies, by their place in [`Reservation::files`].
pub(super) type Copies = Vec<Option<Vec<u8>>>;

/// The head, the middle and the tail of a file of `size` bytes; all of a short one.
pub fn places(size: u64) -> Vec<Range<u64>> {
    if size == 0 {
        return Vec::new();
    }
    if size <= 3 * PIECE {
        return vec![Range {
            start: 0,
            end: size,
        }];
    }
    let middle = size / 2 - PIECE / 2;
    [0, middle, size - PIECE]
        .map(|start| start..start + PIECE)
        .to_vec()
}

impl Torrents {
    /// Checks a finished item and reads from its files. What it returns has no folder and no
    /// outputs yet.
    pub(super) async fn verify(
        &self,
        job: &mut TorrentJob,
        account: &Account,
    ) -> Step<(Reservation, Copies)> {
        let remote = self.look(job, account).await?;
        let service = account.service();
        if remote.state != RemoteState::Complete {
            return Err(Stop::Backoff(format!(
                "{} does not have the finished files right now.",
                service.title()
            )));
        }
        let layout = self.layout(job, service, None, &remote).await?;
        let layout = layout.ok_or_else(|| Stop::Backoff("Its files are not known yet.".into()))?;
        let choice = self
            .choose(job, &layout, service)
            .await
            .map_err(Stop::End)?;
        // Every file of the torrent has to match, not only the wanted ones.
        let ids = match_files(&remote, &layout.files).map_err(|e| self.on_error(job, &e))?;
        let mut files = Vec::with_capacity(choice.picks.len());
        for pick in choice.picks {
            let id = &ids[pick.at];
            let found = remote.files.iter().find(|f| f.id == *id && f.selected);
            let Some(file) = found else {
                return Err(Stop::Lost(format!(
                    "A wanted file is not selected in the {} account. If no file in your library \
                     plays from the torrent, remove it there and try again. Otherwise take another \
                     release.",
                    service.title()
                )));
            };
            files.push(ReservedFile {
                item: ItemId::new(),
                path: pick.path,
                size: pick.size,
                index: layout.indexed.then_some(layout.files[pick.at].index),
                remote_file_id: file.id.as_str().to_owned(),
                source: layout.files[pick.at].path.clone(),
                proof: String::new(),
            });
        }
        let mut draft = Reservation {
            category: String::new(),
            folder: folder(&job.name),
            folder_id: ItemId::new(),
            storage: String::new(),
            root: String::new(),
            remote_id: remote.id.as_str().to_owned(),
            hash: remote.hash,
            files,
            outputs: Vec::new(),
        };
        let copies = self.read(job, account, &mut draft, true).await?;
        Ok((draft, copies))
    }

    /// Reads the files whose bytes the handoff copies, and with `probe` a little of others.
    /// Every read file gets its proof.
    pub(super) async fn read(
        &self,
        job: &TorrentJob,
        account: &Account,
        draft: &mut Reservation,
        probe: bool,
    ) -> Step<Copies> {
        let copied = self.copied(job, draft);
        let probed: Vec<usize> = if probe {
            let others: Vec<usize> = (0..copied.len()).filter(|&at| !copied[at]).collect();
            let spread = media::spread(others.len(), 1, 1, PROBED);
            spread.into_iter().map(|n| others[n]).collect()
        } else {
            Vec::new()
        };
        let whole = (0..copied.len())
            .filter(|&at| copied[at])
            .map(|at| (at, true));
        let wanted: Vec<(usize, bool)> = whole
            .chain(probed.into_iter().map(|at| (at, false)))
            .collect();
        self.show(job.id, |live| {
            (live.checked, live.to_check) = (0, wanted.len());
        });

        let (hash, remote) = (draft.hash, &draft.remote_id);
        let reads = wanted.into_iter().map(|(at, whole)| {
            let file = &draft.files[at];
            let file = FileRef {
                hash,
                remote: remote.clone().into(),
                file: file.remote_file_id.clone().into(),
                path: below_top(&file.source).to_vec(),
                size: file.size,
            };
            async move {
                let read = self.read_file(account, file, whole).await?;
                self.show(job.id, |live| live.checked += 1);
                Ok::<_, Error>((at, read))
            }
        });
        let read: Vec<(usize, Read)> = stream::iter(reads)
            .buffer_unordered(AT_ONCE)
            .try_collect()
            .await
            .map_err(|e| self.unread(job, &e))?;
        let mut copies: Copies = vec![None; draft.files.len()];
        for (at, read) in read {
            draft.files[at].proof = read.proof;
            copies[at] = read.bytes;
        }
        Ok(copies)
    }

    /// Which files of `draft` the handoff holds a copy of: those the writer copies, as long as
    /// they are small enough, each and together.
    pub(super) fn copied(&self, job: &TorrentJob, draft: &Reservation) -> Vec<bool> {
        let kinds = self.kinds(&job.category);
        let writer = self.queue.handoff();
        let copies = |name: &str| writer.is_some_and(|w| w.copies(&kinds, name));
        within_limits(draft.files.iter().map(|f| (copies(name(f)), f.size)))
    }

    /// Says once for a publication which files its handoff goes without.
    pub(super) fn warn_left_out(&self, job: &TorrentJob, draft: &Reservation) {
        let kinds = self.kinds(&job.category);
        let copied = self.copied(job, draft);
        let left_out = draft.files.iter().zip(copied).filter(|(file, copied)| {
            let writer = self.queue.handoff();
            !copied && writer.is_some_and(|w| w.copies(&kinds, name(file)))
        });
        let files = left_out.count();
        if files > 0 {
            tracing::warn!(
                job = %job.id,
                files,
                reason = "larger than 10 MB, or more than 100 files or 128 MB together",
                "subtitles left out of the handoff"
            );
        }
    }

    /// A file that cannot be read may be readable later: an item is not lost before the
    /// service says so about the item itself. Real-Debrid still fills in its links for a
    /// while after it calls an item complete.
    fn unread(&self, job: &TorrentJob, error: &Error) -> Stop {
        match error {
            Error::Unavailable(why)
                if job
                    .progress_at
                    .is_some_and(|at| now_ms() - at < ms(self.timing.settle)) =>
            {
                Stop::Wait(self.glance(job), format!("Waiting for the files: {why}"))
            }
            Error::Gone | Error::NotCached => Stop::Backoff(sentence(&error.to_string())),
            error => self.on_error(job, error),
        }
    }

    /// Reads a file as a whole, or a little at three places. Waits out short pauses the
    /// service asks for, so a pack with many files does not start over each time.
    async fn read_file(
        &self,
        account: &Account,
        file: FileRef,
        whole: bool,
    ) -> Result<Read, Error> {
        // A host that sends a byte now and then would keep its place for hours.
        let limit = if whole {
            self.timing.copy
        } else {
            self.timing.sample
        };
        let mut pauses = 0;
        loop {
            let place = self.probes.acquire().await;
            let read = tokio::time::timeout(limit, read_once(account, file.clone(), whole)).await;
            drop(place);
            let result = read.unwrap_or(Err(Error::Timeout));
            match result {
                Err(Error::Throttled { after }) if after <= MAX_PAUSE && pauses < PAUSES => {
                    pauses += 1;
                    tokio::time::sleep(after).await;
                }
                result => return result,
            }
        }
    }
}

/// A file's path without the torrent's top folder, which only one of the services lists. The
/// account compares the end of the path, and the id and the size.
fn below_top(path: &[String]) -> &[String] {
    path.get(1..)
        .filter(|below| !below.is_empty())
        .unwrap_or(path)
}

/// Which of the files a handoff wants to copy it can, given whether it wants each and its
/// size.
fn within_limits(files: impl Iterator<Item = (bool, u64)>) -> Vec<bool> {
    let (mut bytes, mut count) = (MAX_COPIED, MAX_COPIES);
    let fits = files.map(|(wanted, size)| {
        let fits = wanted && count > 0 && size <= bytes.min(MAX_SUBTITLE_BYTES);
        if fits {
            (bytes, count) = (bytes - size, count - 1);
        }
        fits
    });
    fits.collect()
}

fn name(file: &ReservedFile) -> &str {
    file.path.last().map_or("", String::as_str)
}

struct Read {
    proof: String,
    /// All of the file, when that was asked for.
    bytes: Option<Vec<u8>>,
}

async fn read_once(account: &Account, file: FileRef, whole: bool) -> Result<Read, Error> {
    let size = file.size;
    let proof = Arc::new(Mutex::new(String::new()));
    let seen = Arc::clone(&proof);
    let mut reader = account.open(
        file,
        ReadMode::Probe,
        Some(Arc::new(move |event| {
            if let ReadEvent::Verified { proof, .. } = event {
                let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
                proof.as_str().clone_into(&mut seen);
            }
        })),
    )?;
    let places = if whole {
        vec![Range {
            start: 0,
            end: size,
        }]
    } else {
        places(size)
    };
    let mut bytes = Vec::new();
    for place in places {
        let len = usize::try_from(place.end - place.start).unwrap_or(usize::MAX);
        bytes.resize(len, 0);
        reader.set_end(place.end);
        let read = async {
            reader.seek(std::io::SeekFrom::Start(place.start)).await?;
            reader.read_exact(&mut bytes).await
        };
        read.await.map_err(|error| {
            let known = Error::of(&error).cloned();
            known.unwrap_or_else(|| Error::Unavailable(format!("a read stopped early: {error}")))
        })?;
    }
    // The last bytes are reported when it closes.
    drop(reader);
    let proof = std::mem::take(&mut *proof.lock().unwrap_or_else(PoisonError::into_inner));
    Ok(Read {
        proof,
        bytes: whole.then_some(bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_both_ends_and_the_middle_and_all_of_a_short_file() {
        assert_eq!(places(0), []);
        assert_eq!(places(1), [Range { start: 0, end: 1 }]);
        assert_eq!(
            places(3 * PIECE),
            [Range {
                start: 0,
                end: 3 * PIECE
            }]
        );
        let size = 10 * PIECE + 1;
        assert_eq!(
            places(size),
            [
                0..PIECE,
                size / 2 - PIECE / 2..size / 2 + PIECE / 2,
                size - PIECE..size
            ]
        );
    }

    #[test]
    fn copied_subtitles_stay_within_limits() {
        let left_out = |files: &[(bool, u64)]| -> Vec<usize> {
            let fits = within_limits(files.iter().copied());
            let wanted = files
                .iter()
                .zip(fits)
                .map(|((wanted, _), fits)| *wanted && !fits);
            wanted
                .enumerate()
                .filter_map(|(at, out)| out.then_some(at))
                .collect()
        };
        // One is too large by itself, and one no longer fits. A small one after it does.
        let mut files = vec![(true, 9_500_000); 14];
        files.extend([(true, 10_000_001), (false, 900_000_000), (true, 1_000)]);
        assert_eq!(left_out(&files), [13, 14]);
        assert_eq!(
            left_out(&[(true, 10); MAX_COPIES + 2]),
            [MAX_COPIES, MAX_COPIES + 1]
        );
    }
}
