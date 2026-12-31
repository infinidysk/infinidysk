//! Getting a torrent into the account: adding it, choosing its files, waiting for it.
//!
//! An add or a selection is stored before it is sent. After a restart or an answer that says
//! nothing, the account is searched first. So one job never makes a second remote item, and
//! never changes one the user added.

use std::collections::HashMap;

use infinidysk_core::torrent::{Manifest, Source};
use infinidysk_db::now_ms;
use infinidysk_db::torrents::{
    TorrentChange, TorrentClaim, TorrentIntent, TorrentJob, TorrentState, TorrentStep, TorrentWork,
};
use infinidysk_debrid::{
    Account, Added, Error, Lookup, Remote, RemoteFileId, RemoteId, Service, match_files,
};

use super::select::Choice;
use super::submit::{is_unnamed, layout_from};
use super::{Phase, Step, Stop, Torrents, doubled, moved, ms, phase, sentence};

/// Whether an answer to an add or a selection leaves open what the service did.
const fn is_unclear(error: &Error) -> bool {
    matches!(
        error,
        Error::Timeout | Error::Unavailable(_) | Error::Malformed(_) | Error::Gone | Error::Changed
    )
}

impl Torrents {
    /// Gets the torrent into the account, or finds it there.
    pub(super) async fn acquire(&self, job: &mut TorrentJob, layout: Option<&Manifest>) -> Step {
        let account = self.account(job)?;
        let service = account.service();
        let source = self.source(job.id).await?;
        let layout = layout_from(layout, &source).await;
        if let Some(layout) = &layout {
            // Refused before anything is sent.
            let choice = self.choose(job, layout, service).await;
            choice.map_err(Stop::End)?;
        }
        let sent = match job.intent {
            Some((TorrentIntent::Add, at)) => Some(at),
            _ => None,
        };
        let mut known = Vec::new();
        // Without permission nothing can be running, so a first add needs no search.
        if job.downloads || sent.is_some() {
            let found = account
                .find(job.info_hash)
                .await
                .map_err(|e| self.on_error(&e))?;
            let fitting = self.fitting(job, &account, &found, layout.as_ref(), sent.is_some());
            if let Some(remote) = fitting.await? {
                return self.have(job, &remote.id, layout.as_ref()).await;
            }
            // TorBox answers a repeated add with the item it has. Real-Debrid makes another.
            if let Some(at) = sent.filter(|_| job.downloads && service == Service::RealDebrid) {
                return Err(self.search_on(job, at, service));
            }
            known = found.iter().map(|r| r.id.as_str().to_owned()).collect();
        }
        self.add(job, &account, &source, &known, layout.as_ref())
            .await
    }

    /// An add that nobody can find yet.
    fn search_on(&self, job: &TorrentJob, sent: i64, service: Service) -> Stop {
        let service = service.title();
        if now_ms() - sent < ms(self.timing.search) {
            return Stop::Wait(
                self.glance(job),
                format!(
                    "{service} did not answer clearly. Looking in the account for the torrent \
                     before adding it again."
                ),
            );
        }
        Stop::End(format!(
            "{service} did not answer clearly when the torrent was added, and it does not show \
             up in the account. Check the account, then try again."
        ))
    }

    /// A short wait that grows with every attempt.
    pub(super) fn glance(&self, job: &TorrentJob) -> std::time::Duration {
        const MOST: std::time::Duration = std::time::Duration::from_mins(1);
        doubled(self.timing.glance, job.attempts, MOST)
    }

    /// Records the add, sends it once and records the answer.
    async fn add(
        &self,
        job: &mut TorrentJob,
        account: &Account,
        source: &Source,
        known: &[String],
        layout: Option<&Manifest>,
    ) -> Step {
        let ids: Vec<&str> = known.iter().map(String::as_str).collect();
        let sent = now_ms();
        self.begin(job, TorrentChange::Add { known: &ids }, sent)
            .await?;
        #[cfg(test)]
        self.crash.at(super::tests::Point::AddRecorded).await;
        let answer = account.add(source, job.downloads).await;
        #[cfg(test)]
        self.crash.at(super::tests::Point::AddAnswered).await;
        let refused = match answer {
            Ok(Added::Item(id)) => return self.have(job, &id, layout).await,
            Ok(Added::Existing(found)) => {
                match self.fitting(job, account, &found, layout, true).await? {
                    Some(remote) => return self.have(job, &remote.id, layout).await,
                    None => Error::NotCached,
                }
            }
            Err(error) => error,
        };
        self.refused_change(job, sent, &refused).await?;
        Err(match refused {
            Error::NotCached => Stop::End(not_ready(account.service(), source)),
            error => self.on_error(&error),
        })
    }

    /// Stores a change before it is sent.
    async fn begin(&self, job: &mut TorrentJob, change: TorrentChange<'_>, sent: i64) -> Step {
        let stamp = job.stamp();
        match self.db.begin_torrent_change(&stamp, change, sent).await? {
            TorrentClaim::Taken(stamp) => {
                moved(job, stamp);
                job.intent = Some(match change {
                    TorrentChange::Add { .. } => (TorrentIntent::Add, sent),
                    TorrentChange::Select => (TorrentIntent::Select, sent),
                });
                Ok(())
            }
            TorrentClaim::Held(_) => Err(Stop::Wait(
                self.timing.glance,
                "Another job is adding the same torrent to this account.".to_owned(),
            )),
            TorrentClaim::Stale => Err(Stop::Stale),
        }
    }

    /// What an answer other than success means for the change sent at `sent`. Returns when
    /// it is clear that the service did nothing.
    async fn refused_change(&self, job: &mut TorrentJob, sent: i64, error: &Error) -> Step {
        if is_unclear(error) {
            // The change stays recorded, and the next step looks what came of it. That step
            // can repeat an add, which costs some of an hourly allowance.
            let after = doubled(self.timing.glance, job.attempts, self.timing.backoff_most);
            return Err(Stop::Wait(after, sentence(&error.to_string())));
        }
        if !self.db.settle_torrent_change(&job.stamp()).await? {
            // The job ended while this was under way.
            self.db.settle_ended_torrent(job.id, sent, None).await?;
            return Err(Stop::Stale);
        }
        job.intent = None;
        let hold = match error {
            Error::Quota { until } => self.until(*until),
            Error::Busy => self.timing.full,
            _ => return Ok(()),
        };
        let reason = sentence(&error.to_string());
        self.hold_account(job.account, hold, &reason).await
    }

    /// Records the remote item of a job.
    async fn have(&self, job: &mut TorrentJob, id: &RemoteId, layout: Option<&Manifest>) -> Step {
        let encoded = layout.map(Manifest::encode).transpose();
        let encoded = encoded.map_err(|e| Stop::End(sentence(&e.to_string())))?;
        let step = TorrentStep {
            remote_id: Some(id.as_str()),
            manifest: encoded.as_deref(),
            ..TorrentStep::to(TorrentWork::Resolving)
        };
        self.advance(job, &step, Some(id)).await
    }

    /// Stores a step. When the job ended meanwhile, what an add made is kept for later jobs.
    async fn advance(
        &self,
        job: &mut TorrentJob,
        step: &TorrentStep<'_>,
        made: Option<&RemoteId>,
    ) -> Step {
        let stored = self
            .db
            .advance_torrent(&job.stamp(), step, now_ms())
            .await?;
        if let Some(stamp) = stored {
            moved(job, stamp);
            job.intent = None;
            return Ok(());
        }
        if let Some((_, sent)) = job.intent {
            let made = made.map(RemoteId::as_str);
            self.db.settle_ended_torrent(job.id, sent, made).await?;
        }
        Err(Stop::Stale)
    }

    /// The item of `found` that this job can use without changing anything of the user's.
    /// `sent`: the search is for what an add of this job may have made.
    async fn fitting<'a>(
        &self,
        job: &TorrentJob,
        account: &Account,
        found: &'a [Remote],
        layout: Option<&Manifest>,
        sent: bool,
    ) -> Step<Option<&'a Remote>> {
        let service = account.service();
        let (mut fit, mut unfit) = (Vec::new(), false);
        for remote in found {
            let ready = match phase(&remote.state) {
                Phase::Ended(_) => continue,
                Phase::Ready => true,
                _ => false,
            };
            // Without permission only what is there already counts.
            if !ready && !job.downloads {
                continue;
            }
            let id = remote.id.as_str();
            let ours = self.db.remote_is_ours(job.account, id).await?;
            let new = sent && !job.known_remotes.iter().any(|known| known == id);
            if service == Service::TorBox || remote.files.iter().any(|f| f.selected) {
                if self.covers(job, service, remote, layout).await? {
                    fit.push((remote, ready, ours, new));
                } else {
                    unfit = true;
                }
            } else if ours || new {
                fit.push((remote, ready, ours, new));
            }
        }
        if fit.is_empty() {
            if unfit && !sent {
                return Err(Stop::End(format!(
                    "This torrent is in the {} account already, with other files selected. \
                     Remove it there, then try again.",
                    service.title()
                )));
            }
            return Ok(None);
        }
        // Finished items of one torrent hold the same bytes, so any of them will do.
        let ready = fit.iter().filter(|(_, ready, ..)| *ready);
        let best = ready.max_by_key(|(r, _, ours, _)| (*ours, r.added_at, r.id.as_str()));
        if let Some((remote, ..)) = best {
            return Ok(Some(remote));
        }
        let made: Vec<_> = fit.iter().filter(|(.., new)| *new).collect();
        match (&fit[..], &made[..]) {
            ([(remote, ..)], _) | (_, [(remote, ..)]) => Ok(Some(remote)),
            _ => Err(Stop::End(format!(
                "This torrent is in the {} account more than once. Remove all but one there, \
                 then try again.",
                service.title()
            ))),
        }
    }

    /// Whether the files selected in `remote` are enough for the job, and deliverable.
    async fn covers(
        &self,
        job: &TorrentJob,
        service: Service,
        remote: &Remote,
        layout: Option<&Manifest>,
    ) -> Step<bool> {
        if service == Service::TorBox {
            return Ok(true);
        }
        let layout = match layout {
            Some(layout) => layout.clone(),
            None => listed(job, service, remote)?,
        };
        let choice = self
            .choose(job, &layout, service)
            .await
            .map_err(Stop::End)?;
        Ok(covered(remote, &layout, &choice))
    }

    /// Asks the service about the job's item.
    pub(super) async fn look(&self, job: &mut TorrentJob, account: &Account) -> Step<Remote> {
        let Some(id) = job.remote_id.clone() else {
            return Err(Stop::End(
                "The remote item of this job is unknown.".to_owned(),
            ));
        };
        let id = RemoteId::from(id);
        self.watched().entry(job.id).or_default().direct = now_ms();
        // A generation starts with the time of its add. A new item can be unknown for a
        // moment to the service that just made it.
        let new = now_ms() - job.generation < ms(self.timing.settle);
        let service = account.service().title();
        let remote = match account.remote(&id).await {
            Ok(Lookup::Found(remote)) => remote,
            Err(Error::Unavailable(why)) if new => {
                return Err(Stop::Wait(self.glance(job), sentence(&why)));
            }
            Ok(Lookup::Gone) | Err(Error::Gone) if new => {
                let why = format!("{service} does not show the new torrent yet.");
                return Err(Stop::Wait(self.glance(job), why));
            }
            Ok(Lookup::Gone) | Err(Error::Gone) => {
                return Err(Stop::Lost(format!(
                    "The torrent is no longer in the {service} account."
                )));
            }
            Err(error) => return Err(self.on_error(&error)),
        };
        if let Phase::Ended(why) = phase(&remote.state) {
            return Err(Stop::Lost(sentence(&why)));
        }
        if remote.id != id {
            // It waited in the service's own queue under another id.
            let to = match job.state {
                TorrentState::Verifying => TorrentWork::Verifying,
                TorrentState::Downloading => TorrentWork::Downloading,
                _ => TorrentWork::Resolving,
            };
            let step = TorrentStep {
                remote_id: Some(remote.id.as_str()),
                ..TorrentStep::to(to)
            };
            self.advance(job, &step, None).await?;
            job.remote_id = Some(remote.id.as_str().to_owned());
        }
        Ok(remote)
    }

    /// The file layout of a job: the torrent's own, or what the service lists. It waits
    /// while neither is known.
    pub(super) async fn layout(
        &self,
        job: &TorrentJob,
        service: Service,
        given: Option<&Manifest>,
        remote: &Remote,
    ) -> Step<Manifest> {
        if let Some(id) = job.manifest {
            let stored = self.db.torrent_manifest(id).await?;
            let manifest = stored.and_then(|(_, data)| Manifest::decode(&data).ok());
            return manifest.ok_or_else(|| {
                Stop::End("The stored file list of this torrent is damaged.".to_owned())
            });
        }
        let source = self.source(job.id).await?;
        if let Some(layout) = layout_from(given, &source).await {
            return Ok(layout);
        }
        if remote.files.is_empty() {
            return Err(self.waiting(job));
        }
        listed(job, service, remote)
    }

    /// The service has the torrent. Finds out its files and has them fetched.
    pub(super) async fn resolve(&self, job: &mut TorrentJob, given: Option<&Manifest>) -> Step {
        if job.remote_id.is_none() {
            // Its item was lost, and somebody tries again.
            return self.acquire(job, given).await;
        }
        let account = self.account(job)?;
        let remote = self.look(job, &account).await?;
        let service = account.service();
        let layout = self.layout(job, service, given, &remote).await?;
        let choice = self
            .choose(job, &layout, service)
            .await
            .map_err(Stop::End)?;
        if service == Service::RealDebrid && !remote.files.iter().any(|f| f.selected) {
            if !matches!(phase(&remote.state), Phase::Unselected) {
                return Err(self.waiting(job));
            }
            if !job.downloads {
                return Err(Stop::End(
                    "No files of this torrent are selected in the Real-Debrid account. \
                     Selecting them would start a download, which is not allowed here."
                        .to_owned(),
                ));
            }
            self.choose_there(job, &account, &remote, &layout, &choice)
                .await?;
        } else if service == Service::RealDebrid && !covered(&remote, &layout, &choice) {
            return Err(Stop::End(
                "This torrent has other files selected in the Real-Debrid account. Remove it \
                 there, then try again."
                    .to_owned(),
            ));
        }
        let encoded = layout.encode();
        let encoded = encoded.map_err(|e| Stop::End(sentence(&e.to_string())))?;
        let ready = matches!(phase(&remote.state), Phase::Ready);
        let total = choice.fetch.iter().map(|&at| layout.files[at].size).sum();
        let step = TorrentStep {
            manifest: Some(&encoded),
            name: is_unnamed(job).then_some(layout.name.as_str()),
            total_bytes: Some(total),
            done_bytes: ready.then_some(total),
            ..TorrentStep::to(if ready {
                TorrentWork::Verifying
            } else {
                TorrentWork::Downloading
            })
        };
        self.advance(job, &step, None).await
    }

    /// Selects a job's files at Real-Debrid, which starts the download.
    async fn choose_there(
        &self,
        job: &mut TorrentJob,
        account: &Account,
        remote: &Remote,
        layout: &Manifest,
        choice: &Choice,
    ) -> Step {
        let all = match_files(remote, &layout.files).map_err(|e| self.on_error(&e))?;
        let files: Vec<RemoteFileId> = choice.fetch.iter().map(|&at| all[at].clone()).collect();
        let sent = now_ms();
        self.begin(job, TorrentChange::Select, sent).await?;
        #[cfg(test)]
        self.crash.at(super::tests::Point::SelectRecorded).await;
        let answer = account.select(&remote.id, &files, job.downloads).await;
        #[cfg(test)]
        self.crash.at(super::tests::Point::SelectAnswered).await;
        let Err(error) = answer else { return Ok(()) };
        self.refused_change(job, sent, &error).await?;
        Err(self.on_error(&error))
    }

    /// The service is still looking for the torrent. Fails it after a day without a change.
    fn waiting(&self, job: &TorrentJob) -> Stop {
        if now_ms() - job.updated_at.max(job.generation) < ms(self.timing.stall) {
            return Stop::Rest;
        }
        Stop::End(
            "The debrid service found no details of this torrent for 24 hours. Nobody may be \
             sharing it."
                .to_owned(),
        )
    }

    /// Looks how far the service's download got.
    pub(super) async fn watch(&self, job: &mut TorrentJob) -> Step {
        let account = self.account(job)?;
        let remote = self.look(job, &account).await?;
        self.note(job, &remote).await
    }

    /// Stores what the service says about a download. Returns when it finished.
    async fn note(&self, job: &mut TorrentJob, remote: &Remote) -> Step {
        let to = match phase(&remote.state) {
            Phase::Ready => TorrentWork::Verifying,
            Phase::Unselected => TorrentWork::Resolving,
            Phase::Unknown => return Err(self.standing(job, job.done_bytes)),
            Phase::Ended(why) => return Err(Stop::Lost(sentence(&why))),
            Phase::Running {
                done,
                total,
                speed,
                seeds,
            } => {
                self.show(job.id, |live| (live.speed, live.seeds) = (speed, seeds));
                // A service can go back, for example while it moves the finished files. Only
                // new bytes are progress.
                let done = done.max(job.done_bytes);
                let total = if total == 0 { job.total_bytes } else { total };
                if (done, total) != (job.done_bytes, job.total_bytes) {
                    let stamp = job.stamp();
                    self.db
                        .note_torrent_progress(&stamp, done, total, now_ms())
                        .await?;
                }
                return Err(self.standing(job, done));
            }
        };
        self.show(job.id, |live| (live.speed, live.seeds) = (0, 0));
        let step = TorrentStep {
            done_bytes: matches!(to, TorrentWork::Verifying).then_some(job.total_bytes),
            ..TorrentStep::to(to)
        };
        self.advance(job, &step, None).await
    }

    /// Rests, unless the download stood still for a day.
    fn standing(&self, job: &TorrentJob, done: u64) -> Stop {
        let since = job.progress_at.unwrap_or(job.generation);
        if done > job.done_bytes || now_ms() - since < ms(self.timing.stall) {
            return Stop::Rest;
        }
        Stop::End(
            "The debrid service made no progress with this download for 24 hours. Nobody may \
             be sharing it."
                .to_owned(),
        )
    }

    /// Looks after many downloads of one account with a listing instead of a request each.
    pub(super) async fn ask_together(&self, jobs: Vec<TorrentJob>) {
        let mut seen: HashMap<String, Remote> = HashMap::new();
        if let Some(account) = jobs.first().and_then(|job| self.account(job).ok()) {
            let mut cursor = None;
            // New items come first, so the jobs' own are usually on the first page. More pages
            // than this would cost more than asking about each.
            for _ in 0..jobs.len().div_ceil(super::LISTING_FROM) {
                let Ok(page) = account.page(cursor).await else {
                    break;
                };
                seen.extend(
                    page.items
                        .into_iter()
                        .map(|r| (r.id.as_str().to_owned(), r)),
                );
                let listed = |job: &TorrentJob| {
                    job.remote_id
                        .as_ref()
                        .is_some_and(|id| seen.contains_key(id))
                };
                cursor = page.next;
                if cursor.is_none() || jobs.iter().all(listed) {
                    break;
                }
            }
        }
        for mut job in jobs {
            let listed = job.remote_id.as_ref().and_then(|id| seen.get(id));
            // Everything but plain progress is looked up: a listing can be old.
            match listed.filter(|r| matches!(phase(&r.state), Phase::Running { .. })) {
                Some(remote) => {
                    let _writing = self.db.write_permit().await;
                    if let Err(stop) = self.note(&mut job, remote).await {
                        self.stopped(&job, stop, None).await;
                    }
                }
                None => self.drive(job, None, None).await,
            }
        }
    }

    /// Looks what came of a change whose job ended. It only reads. `true` when that is
    /// known, or the search is over.
    pub(super) async fn settle(&self, job: &TorrentJob) -> bool {
        let Some((intent, sent)) = job.intent else {
            return true;
        };
        let over = now_ms() - sent >= ms(self.timing.search);
        let (known, made) = match self.accounts.get(job.account) {
            // A strict add leaves nothing running.
            _ if intent == TorrentIntent::Add && !job.downloads => (true, None),
            None => (over, None),
            Some(account) if intent == TorrentIntent::Add => {
                let found = account.find(job.info_hash).await.unwrap_or_default();
                let mut new = found
                    .iter()
                    .map(|r| r.id.as_str())
                    .filter(|id| !job.known_remotes.iter().any(|known| known == id));
                match (new.next(), new.next()) {
                    (Some(id), None) => (true, Some(id.to_owned())),
                    (first, _) => (over || first.is_some(), None),
                }
            }
            Some(account) => {
                let id = job.remote_id.clone().map(RemoteId::from);
                let answered = match id {
                    Some(id) => account.remote(&id).await.is_ok(),
                    None => true,
                };
                (over || answered, None)
            }
        };
        if !known {
            return false;
        }
        let settled = self.db.settle_ended_torrent(job.id, sent, made.as_deref());
        match settled.await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(job = %job.id, reason = %error, "could not settle an ended torrent job");
                false
            }
        }
    }
}

/// Whether what is selected in `remote` holds every file the job needs and nothing that
/// makes Real-Debrid pack the selection into an archive.
fn covered(remote: &Remote, layout: &Manifest, choice: &Choice) -> bool {
    let Ok(all) = match_files(remote, &layout.files) else {
        return false;
    };
    let selected = |id: &RemoteFileId| remote.files.iter().any(|f| f.selected && f.id == *id);
    let served = remote.files.iter().filter(|f| f.selected).all(|f| {
        f.path
            .last()
            .is_some_and(|name| Service::RealDebrid.streams(name))
    });
    served && choice.picks.iter().all(|pick| selected(&all[pick.at]))
}

/// The layout a service lists for a torrent we have no file for.
fn listed(job: &TorrentJob, service: Service, remote: &Remote) -> Step<Manifest> {
    // TorBox can call an item like one of its files. The folder that holds all of them is
    // the torrent's own name.
    let top = remote.files.first().filter(|f| f.path.len() > 1);
    let top = top.and_then(|f| f.path.first());
    let shared = remote.files.iter().all(|f| f.path.first() == top);
    let name = match top {
        Some(top) if shared && service == Service::TorBox => top,
        _ => &remote.name,
    };
    let files = remote.files.iter().map(|f| (f.path.clone(), f.size));
    Manifest::from_listing(job.info_hash, name, files)
        .map_err(|e| Stop::End(sentence(&e.to_string())))
}

/// Why a job without permission to download ends when the service does not have the torrent.
fn not_ready(service: Service, source: &Source) -> String {
    let missing = match service {
        Service::TorBox => "TorBox does not have this torrent ready",
        Service::RealDebrid => "This torrent is not finished in the Real-Debrid account",
    };
    if source.magnet().lost_trackers {
        return format!(
            "{missing}, and it cannot be downloaded: its trackers are private addresses, which \
             are never passed on."
        );
    }
    format!("{missing}, and this download client may not start downloads.")
}
