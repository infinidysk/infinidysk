//! Publishing a verified torrent: reserving its folder, writing the handoff, committing and
//! reading back.
//!
//! The reservation is stored before the first output is written, and names each output with
//! the fingerprint of its content. A restart plans the same handoff with the same item ids.
//! What is there already with that content counts as written.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use infinidysk_core::torrent::{Reservation, ReservedFile, ReservedOutput};
use infinidysk_core::{ItemId, ItemKind, JobId, media, name::fold};
use infinidysk_db::torrents::{PublishedFile, Reserved, TorrentJob, TorrentOutput, TorrentState};
use infinidysk_db::{Handoff, Item, now_ms};
use tokio::sync::MutexGuard;

use super::select::folder;
use super::verify::Copies;
use super::{Step, Stop, Torrents, moved, sentence};
use crate::handoff::{
    Answer, Existing, HandoffContent, HandoffError, HandoffFile, HandoffJob, HandoffPlan, Placed,
};
use crate::service::Tree;
use crate::{Queue, names};

/// Published files read back through their committed path. Their bytes were verified before;
/// this shows that the path leads to them.
const READ_BACK: usize = 3;
const READ_BACK_BYTES: u64 = 64 * 1024;

/// A committed file, to be read the way its consumer will.
#[derive(Clone, Debug)]
pub struct Committed<'a> {
    pub job: JobId,
    pub item: ItemId,
    /// Its path below `/content`, starting with `/content/`.
    pub path: &'a str,
    /// Whether `/completed-symlinks` lists it too. It does not once the client removed the
    /// job, and then only `path` works.
    pub offered: bool,
    /// The STRM an Arr imports instead of a link.
    pub strm: Option<CommittedStrm<'a>>,
    pub size: u64,
    /// The bytes to read, all of them.
    pub range: Range<u64>,
}

/// A STRM as it was written, whatever the settings say now.
#[derive(Clone, Copy, Debug)]
pub struct CommittedStrm<'a> {
    /// The completed STRM directory it is in.
    pub root: &'a str,
    pub path: &'a str,
}

/// Why a committed file could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ReadBackError {
    #[error(transparent)]
    Hosted(#[from] infinidysk_debrid::Error),
    /// The path itself does not lead to the file.
    #[error("{0}")]
    Path(String),
}

/// Reads published files through the path an Arr or a player uses. The application has the
/// mount and the signed links, so it provides this.
pub trait CommittedReader: Send + Sync {
    /// Opens `file` and reads its range. An error keeps the job unfinished, and it is tried
    /// again.
    fn read_back<'a>(&'a self, file: Committed<'a>) -> Answer<'a, (), ReadBackError>;
}

/// The outputs of a reservation that `keep` accepts, to take back.
fn placed(reservation: &Reservation, keep: impl Fn(&ReservedOutput) -> bool) -> Vec<Placed> {
    let outputs = reservation.outputs.iter().filter(|o| keep(o));
    outputs
        .map(|o| Placed {
            path: o.path.clone(),
            print: o.print,
        })
        .collect()
}

/// Whether `plan` is exactly what was reserved.
fn is_reserved(reservation: &Reservation, plan: &HandoffPlan) -> bool {
    reservation.storage == plan.storage
        && reservation.root == plan.root
        && reservation.outputs == outputs(plan)
}

fn outputs(plan: &HandoffPlan) -> Vec<ReservedOutput> {
    plan.files
        .iter()
        .map(|file| {
            let Placed { path, print } = file.placed();
            ReservedOutput {
                path,
                item: file.handoff.item,
                size: file.handoff.size,
                print,
            }
        })
        .collect()
}

impl Torrents {
    /// Takes a job from its finished item to a folder that works.
    pub(super) async fn publish(&self, job: &mut TorrentJob) -> Step {
        if job.is_published() {
            return self.finish(job).await;
        }
        if job.state == TorrentState::Publishing && !job.reserved {
            return Err(Stop::End(
                "Its download folder was deleted before it was checked. Try again to publish \
                 it anew."
                    .to_owned(),
            ));
        }
        let account = self.account(job)?;
        let (draft, copied) = if job.reserved {
            let mut reservation = self.reservation(job.id).await?;
            let copied = self.read(job, &account, &mut reservation, false).await?;
            (reservation, copied)
        } else {
            self.verify(job, &account).await?
        };
        self.place(job, draft, &copied).await
    }

    async fn reservation(&self, id: JobId) -> Step<Reservation> {
        let stored = self.db.torrent_reservation(id).await?;
        let reservation = stored.and_then(|data| Reservation::decode(&data).ok());
        reservation.ok_or_else(|| {
            Stop::End("The stored record of what this job was publishing is damaged.".to_owned())
        })
    }

    /// Reserves the folder unless it is, writes the handoff and commits. All of it under the
    /// publish lock, and nothing here waits for a service.
    async fn place(&self, job: &mut TorrentJob, mut draft: Reservation, copied: &Copies) -> Step {
        // First the permit: an import holds one while it waits for the lock.
        let _writing = self.db.write_permit().await;
        let _hold = self.queue.hold_publishing().await;
        let now = self.db.torrent_job(job.id).await?.ok_or(Stop::Stale)?;
        if now.stamp() != job.stamp() || now.paused {
            return Err(Stop::Stale);
        }
        let content = self.db.item(ItemId::CONTENT).await?;
        let content = content.ok_or(infinidysk_db::Error::Corrupt("/content is missing"))?;
        let mut plan = None;
        if job.reserved {
            let again = self.plan(job, &draft, copied).await?;
            if is_reserved(&draft, &again) {
                plan = Some(again);
            } else {
                // The settings changed since. The old outputs go before others take their
                // place in the record.
                self.withdraw(&draft).await?;
            }
        } else if now.category != job.category {
            // Another category can want other files.
            return Err(Stop::Wait(
                std::time::Duration::ZERO,
                "The category changed.".to_owned(),
            ));
        } else {
            draft.category = names::sanitize(&job.category).unwrap_or_else(|| "default".to_owned());
            // Somebody deleted the folder this job published before. Its outputs go before
            // their record does.
            let old = self.db.torrent_reservation(job.id).await?;
            if let Some(old) = old.and_then(|data| Reservation::decode(&data).ok()) {
                self.withdraw(&old).await?;
            }
        }
        let category = self.queue.dir(&content, &draft.category).await?;
        let plan = match plan {
            Some(plan) => plan,
            None => self.reserve(job, &category, &mut draft, copied).await?,
        };
        #[cfg(test)]
        self.crash.at(super::tests::Point::Reserved).await;

        let storage = plan.storage.clone();
        let handoffs = self.write(plan).await?;
        #[cfg(test)]
        self.crash.at(super::tests::Point::Written).await;
        self.commit(job, &category, &draft, &handoffs, &storage)
            .await?;
        #[cfg(test)]
        self.crash.committed()?;
        Ok(())
    }

    /// Chooses a free folder, plans the handoff for it and stores both.
    async fn reserve(
        &self,
        job: &mut TorrentJob,
        category: &Item,
        draft: &mut Reservation,
        copied: &Copies,
    ) -> Step<HandoffPlan> {
        let own = job.reserved.then(|| draft.folder.clone());
        loop {
            let name = folder(&job.name);
            let dir = self.queue.free_dir(category, &name, own.as_deref()).await?;
            let Some(mut dir) = dir else {
                return Err(Stop::End(
                    "There are 99 download folders of this name already.".to_owned(),
                ));
            };
            dir.id = draft.folder_id;
            draft.folder.clone_from(&dir.name);
            let plan = self.plan(job, draft, copied).await?;
            draft.storage.clone_from(&plan.storage);
            draft.root.clone_from(&plan.root);
            draft.outputs = outputs(&plan);
            let mut paths = HashSet::new();
            if !draft.outputs.iter().all(|o| paths.insert(fold(&o.path))) {
                return Err(Stop::End(
                    "Two files of this torrent would get the same name in the completed STRM \
                     directory."
                        .to_owned(),
                ));
            }
            let blob = draft.encode();
            let blob = blob.map_err(|e| Stop::End(sentence(&e.to_string())))?;
            let stamp = job.stamp();
            let reserved = self
                .db
                .reserve_torrent_folder(&stamp, &dir, &blob, now_ms());
            match reserved.await? {
                Reserved::Done(stamp) => {
                    moved(job, stamp);
                    job.reserved = true;
                    self.warn_left_out(job, draft);
                    return Ok(plan);
                }
                // Taken since the look, by something that does not hold the lock.
                Reserved::Taken => {}
                Reserved::Stale => return Err(Stop::Stale),
            }
        }
    }

    /// Plans the handoff of what `draft` holds, with the settings as they are now.
    async fn plan(
        &self,
        job: &TorrentJob,
        draft: &Reservation,
        copied: &Copies,
    ) -> Step<HandoffPlan> {
        let Some(writer) = self.queue.handoff() else {
            return Ok(HandoffPlan {
                storage: format!("/completed-symlinks/{}/{}", draft.category, draft.folder),
                ..HandoffPlan::default()
            });
        };
        let kinds = self.kinds(&job.category);
        let needed = self.copied(job, draft);
        let mut files = Vec::with_capacity(draft.files.len());
        for ((file, bytes), needed) in draft.files.iter().zip(copied).zip(needed) {
            if bytes.is_none() && needed {
                // Reading it here would hold up every other import.
                return Err(Stop::Wait(
                    std::time::Duration::ZERO,
                    "The import settings changed.".to_owned(),
                ));
            }
            files.push(HandoffFile {
                item: file.item,
                path: &file.path,
                content: HandoffContent::Hosted(bytes.as_deref()),
            });
        }
        let request = HandoffJob {
            job: job.id,
            repair_source: None,
            category: &draft.category,
            folder: &draft.folder,
            kinds: &kinds,
            files,
        };
        writer.plan(request).await.map_err(|e| not_written(&e))
    }

    async fn write(&self, plan: HandoffPlan) -> Step<Vec<Handoff>> {
        let Some(writer) = self.queue.handoff() else {
            return Ok(Vec::new());
        };
        match writer.write(plan, Existing::Keep).await {
            Ok(written) => Ok(written.files),
            Err(HandoffError::Occupied(path)) => Err(Stop::End(format!(
                "Another file is at {path}. Move it away, then try again."
            ))),
            Err(HandoffError::Failed(error)) => Err(not_written(&error)),
        }
    }

    /// Makes the reserved folder and its files visible.
    async fn commit(
        &self,
        job: &TorrentJob,
        category: &Item,
        draft: &Reservation,
        handoffs: &[Handoff],
        storage: &str,
    ) -> Step {
        let mut dir = Item::child(category, &draft.folder, ItemKind::Directory)?;
        dir.id = draft.folder_id;
        let mut tree = Tree::new(dir);
        let mut files = Vec::with_capacity(draft.files.len());
        for file in &draft.files {
            let Some(item) = tree.add(&file.path, ItemKind::TorrentFile)? else {
                continue;
            };
            item.id = file.item;
            item.size = Some(file.size);
            files.push(published(draft, file));
        }
        let output = TorrentOutput {
            items: &tree.items,
            files: &files,
            handoffs,
            storage,
        };
        // After an error the outputs stay. The next step sees in the job whether they are
        // committed.
        if self
            .db
            .publish_torrent(&job.stamp(), &output, now_ms())
            .await?
        {
            Ok(())
        } else {
            Err(Stop::Stale)
        }
    }

    /// Reads a published job back through the paths its consumer uses, and completes it.
    async fn finish(&self, job: &TorrentJob) -> Step {
        #[cfg(test)]
        self.crash.at(super::tests::Point::Committed).await;
        self.account(job)?;
        let mut files = self.db.torrent_job_files(job.id).await?;
        let count = files.len();
        let reservation = self.reservation(job.id).await?;
        let written: HashMap<ItemId, &ReservedOutput> =
            reservation.outputs.iter().map(|o| (o.item, o)).collect();
        // A copy holds the bytes itself.
        files.retain(|f| written.get(&f.item).is_none_or(|o| o.size.is_none()));
        // With STRMs, a file without one lies beside the videos and no Arr imports it.
        if files.iter().any(|f| written.contains_key(&f.item)) {
            files.retain(|f| written.contains_key(&f.item));
        }
        // The links of the files that were read before are still at hand.
        if files.iter().any(|f| f.access.proof.is_some()) {
            files.retain(|f| f.access.proof.is_some());
        }
        for at in media::spread(files.len(), 1, 1, READ_BACK) {
            let file = &files[at];
            // Deleted since the commit: nobody will read it.
            let Some(item) = self.db.item(file.item).await? else {
                continue;
            };
            let start = file.size / 2;
            let committed = Committed {
                job: job.id,
                item: file.item,
                path: &item.path,
                offered: job.client_visible,
                strm: written.get(&file.item).map(|o| CommittedStrm {
                    root: &reservation.root,
                    path: &o.path,
                }),
                size: file.size,
                range: start..file.size.min(start + READ_BACK_BYTES),
            };
            let read = tokio::time::timeout(self.timing.sample, self.reader.read_back(committed));
            let late = ReadBackError::Hosted(infinidysk_debrid::Error::Timeout);
            match read.await.unwrap_or(Err(late)) {
                Ok(()) => {}
                Err(ReadBackError::Hosted(
                    error @ (infinidysk_debrid::Error::Gone | infinidysk_debrid::Error::Refused(_)),
                )) => return Err(Stop::Backoff(sentence(&error.to_string()))),
                Err(ReadBackError::Hosted(error)) => return Err(self.on_error(job, &error)),
                Err(ReadBackError::Path(why)) => {
                    return Err(Stop::Backoff(format!(
                        "The published files cannot be read yet: {why}"
                    )));
                }
            }
        }
        #[cfg(test)]
        self.crash.at(super::tests::Point::ReadBack).await;
        let _writing = self.db.write_permit().await;
        if !self.db.finish_torrent(&job.stamp(), now_ms()).await? {
            return Err(Stop::Stale);
        }
        tracing::info!(job = %job.id, files = count, "torrent completed");
        {
            let mut stats = self.counted();
            stats.completed += 1;
            stats.bytes += job.total_bytes;
        }
        self.report(job, Ok(count));
        Ok(())
    }

    /// Takes the outputs of a cancelled publication back and frees its folder. The caller
    /// holds the publish lock. `false` when that has to be tried again.
    pub(super) async fn undo(&self, job: &TorrentJob) -> bool {
        let undone = async {
            let reservation = self.reservation(job.id).await?;
            self.withdraw(&reservation).await?;
            self.db
                .clear_torrent_reservation(&job.stamp(), now_ms())
                .await?;
            Step::Ok(())
        };
        match undone.await {
            Ok(()) => true,
            Err(stop) => {
                let reason = match stop {
                    Stop::Db(error) => error.to_string(),
                    Stop::Backoff(why) | Stop::End(why) => why,
                    _ => "the job changed".to_owned(),
                };
                tracing::warn!(job = %job.id, %reason, "could not take back the files of a cancelled torrent job; trying again later");
                false
            }
        }
    }

    async fn withdraw(&self, reservation: &Reservation) -> Step {
        let outputs = placed(reservation, |_| true);
        match self.queue.handoff() {
            Some(writer) if !outputs.is_empty() => {
                let withdrawn = writer.withdraw(reservation.root.clone(), outputs);
                withdrawn.await.map_err(|e| not_written(&e))
            }
            _ => Ok(()),
        }
    }
}

fn not_written(error: &str) -> Stop {
    Stop::Backoff(format!("Could not write the files for the Arr: {error}"))
}

fn published(draft: &Reservation, file: &ReservedFile) -> PublishedFile {
    PublishedFile {
        item: file.item,
        info_hash: draft.hash,
        index: file.index,
        path: file.source.join("/"),
        remote_id: draft.remote_id.clone(),
        remote_file_id: file.remote_file_id.clone(),
        proof: (!file.proof.is_empty()).then(|| file.proof.clone()),
    }
}

impl Queue {
    /// Waits until no job of either kind is choosing its folder, writing its handoff or
    /// committing, and keeps it so.
    pub(super) async fn hold_publishing(&self) -> MutexGuard<'_, ()> {
        self.serial.lock().await
    }

    /// Removes the handoff files of torrent jobs that no Arr can import any more, where they
    /// still hold what was written.
    pub async fn sweep_torrent_handoffs(&self) -> Result<(), infinidysk_db::Error> {
        let stale = self.db().stale_torrent_handoffs(None).await?;
        let jobs: BTreeSet<JobId> = stale.iter().filter_map(|h| h.job).collect();
        for job in jobs {
            // For each job by itself, so an import waits for one of them at most.
            let _writing = self.db().write_permit().await;
            let _hold = self.hold_publishing().await;
            // Read again: another job may have taken a path over since. None can under the
            // lock.
            let handoffs = self.db().stale_torrent_handoffs(Some(job)).await?;
            let stored = self.db().torrent_reservation(job).await?;
            let Some(reservation) = stored.and_then(|data| Reservation::decode(&data).ok()) else {
                continue;
            };
            let outputs = placed(&reservation, |o| {
                handoffs
                    .iter()
                    .any(|h| h.path == o.path && h.item == o.item)
            });
            if let Some(writer) = self.handoff().filter(|_| !outputs.is_empty())
                && let Err(reason) = writer.withdraw(reservation.root, outputs).await
            {
                // The records stay for the next sweep.
                tracing::warn!(%job, %reason, "could not remove the handed-off files of a torrent job");
                continue;
            }
            self.db().forget_exact_handoffs(&handoffs).await?;
        }
        Ok(())
    }
}
