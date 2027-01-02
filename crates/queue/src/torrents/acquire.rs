//! Getting a torrent into the account: adding it, choosing its files, waiting for it.
//!
//! An add or a selection is stored before it is sent. After a restart or an answer that says
//! nothing, the account is searched first. So one job never makes a second remote item, and
//! never changes one the user added.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use infinidysk_core::torrent::{Manifest, Source};
use infinidysk_db::now_ms;
use infinidysk_db::torrents::{
    TorrentChange, TorrentClaim, TorrentIntent, TorrentJob, TorrentState, TorrentStep, TorrentWork,
};
use infinidysk_debrid::{
    Account, Added, Error, Lookup, Remote, RemoteFileId, RemoteId, RemoteState, Service,
    match_files,
};
use uuid::Uuid;

use super::select::{Choice, NEEDS_FILE};
use super::submit::{is_unnamed, layout_from};
use super::{Step, Stop, Torrents, doubled, moved, ms, sentence};

/// What a person can do about an item with other files than a job needs. The library may play
/// from that very item.
const OTHER_FILES: &str = "If no file in your library plays from it, remove it there and try \
     again. Otherwise take another release.";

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
        } else if job.selection.is_some() {
            return Err(Stop::End(NEEDS_FILE.to_owned()));
        }
        let sent = match job.intent {
            Some((TorrentIntent::Add, at)) => Some(at),
            _ => None,
        };
        // TorBox answers an add with the item it has. Real-Debrid makes another one each time.
        let makes_items = job.downloads && service == Service::RealDebrid;
        // Whatever ends this before something is sent, the turn is for the next job then.
        let turn = if makes_items && sent.is_none() {
            Some(self.take_turn(job.account)?)
        } else {
            None
        };
        let mut known = Vec::new();
        if makes_items || sent.is_some() {
            match self.search(job, &account, layout.as_ref(), sent).await? {
                Some(ids) => known = ids,
                None => return Ok(()),
            }
        }
        let ids: Vec<&str> = known.iter().map(String::as_str).collect();
        self.begin(job, TorrentChange::Add { known: &ids }).await?;
        self.add(job, &account, &source, turn, layout.as_ref())
            .await
    }

    /// Looks for the torrent in the account and takes an item that fits: then it returns
    /// `None`. Otherwise it returns the ids of what is there, and an add may follow.
    async fn search(
        &self,
        job: &mut TorrentJob,
        account: &Account,
        layout: Option<&Manifest>,
        sent: Option<i64>,
    ) -> Step<Option<Vec<String>>> {
        let service = account.service();
        let found = account.find(job.info_hash).await;
        let found = found.map_err(|e| self.on_error(job, &e))?;
        let fitting = self.fitting(job, account, &found, layout, sent.is_some());
        if let Some(remote) = fitting.await? {
            self.have(job, &remote.id, layout).await?;
            return Ok(None);
        }
        if let Some(at) = sent.filter(|_| job.downloads && service == Service::RealDebrid) {
            if now_ms() - at < ms(self.timing.search) {
                return Err(Stop::Wait(
                    self.glance(job),
                    "Real-Debrid did not answer clearly. Looking in the account whether the \
                     torrent arrived."
                        .to_owned(),
                ));
            }
            return Err(Stop::End(
                "Real-Debrid did not answer clearly when the torrent was added, and it does not \
                 show up in the account. Check the account, then try again."
                    .to_owned(),
            ));
        }
        let ids = found.iter().map(|r| r.id.as_str().to_owned());
        Ok(Some(ids.collect()))
    }

    /// Takes the account's turn to add at Real-Debrid. Every other job waits without asking.
    fn take_turn(&self, account: Uuid) -> Step<Turn<'_>> {
        let now = now_ms();
        let between = ms(self.timing.between_adds);
        let after = now.saturating_add(between);
        let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        let first = self.started.saturating_add(between);
        let next = *turns.get(&account).unwrap_or(&first);
        if next <= now {
            turns.insert(account, after);
        }
        drop(turns);
        if next <= now {
            return Ok(Turn {
                turns: &self.turns,
                account,
                next: 0,
            });
        }
        Err(Stop::Wait(
            Duration::from_millis((next - now).cast_unsigned()),
            "Real-Debrid takes a new torrent every 20 seconds. Waiting for its turn.".to_owned(),
        ))
    }

    /// Sends the recorded add once and records the answer.
    async fn add(
        &self,
        job: &mut TorrentJob,
        account: &Account,
        source: &Source,
        mut turn: Option<Turn<'_>>,
        layout: Option<&Manifest>,
    ) -> Step {
        #[cfg(test)]
        self.crash.at(super::tests::Point::AddRecorded).await;
        let between = ms(self.timing.between_adds);
        if let Some(turn) = &mut turn {
            turn.next = now_ms().saturating_add(between);
        }
        let answer = account.add(source, job.downloads).await;
        #[cfg(test)]
        self.crash.at(super::tests::Point::AddAnswered).await;
        if let Some(turn) = &mut turn {
            // The time between two adds counts from the end of the first.
            let after = match &answer {
                Err(Error::Throttled { after }) => ms(*after),
                _ => between,
            };
            turn.next = now_ms().saturating_add(after);
        }
        drop(turn);
        let refused = match answer {
            Ok(Added::Item(id)) => return self.have(job, &id, layout).await,
            Ok(Added::Existing(found)) => {
                // Nothing was sent: these are items of the user or of other jobs.
                self.nothing_changed(job).await?;
                match self.fitting(job, account, &found, layout, false).await? {
                    Some(remote) => return self.have(job, &remote.id, layout).await,
                    None => Error::NotCached,
                }
            }
            Err(error) => {
                self.refused_change(job, &error).await?;
                error
            }
        };
        Err(match refused {
            Error::NotCached => Stop::End(not_ready(job, account.service(), source)),
            error => self.on_error(job, &error),
        })
    }

    /// Forgets the change of a job, because the service did nothing.
    async fn nothing_changed(&self, job: &mut TorrentJob) -> Step {
        let _writing = self.db.write_permit().await;
        if !self.db.settle_torrent_change(&job.stamp()).await? {
            return Err(Stop::Stale);
        }
        job.intent = None;
        Ok(())
    }

    /// Stores a change before it is sent.
    async fn begin(&self, job: &mut TorrentJob, change: TorrentChange<'_>) -> Step {
        let _writing = self.db.write_permit().await;
        let (stamp, sent) = (job.stamp(), now_ms());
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
                self.glance(job),
                "Another job is adding the same torrent to this account.".to_owned(),
            )),
            TorrentClaim::Stale => Err(Stop::Stale),
        }
    }

    /// What an answer other than success means for the change just sent. Returns when it is
    /// clear that the service did nothing. An unclear one stays recorded, and the next step
    /// looks what came of it.
    async fn refused_change(&self, job: &mut TorrentJob, error: &Error) -> Step {
        let reason = sentence(&error.to_string());
        if is_unclear(error) {
            return Err(Stop::Backoff(reason));
        }
        self.nothing_changed(job).await?;
        let hold = match error {
            Error::Quota { until } => self.until(*until),
            Error::Busy => self.timing.full,
            _ => return Ok(()),
        };
        // Its other new downloads wait too. The hold ends by itself.
        let _writing = self.db.write_permit().await;
        let (account, now) = (job.account, now_ms());
        let until = Some(now.saturating_add(ms(hold)));
        self.db
            .hold_account_for_quota(account, &reason, until, now)
            .await?;
        Ok(())
    }

    /// Records the remote item of a job.
    pub(super) async fn have(
        &self,
        job: &mut TorrentJob,
        id: &RemoteId,
        layout: Option<&Manifest>,
    ) -> Step {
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
        let _writing = self.db.write_permit().await;
        let stored = self
            .db
            .advance_torrent(&job.stamp(), step, now_ms())
            .await?;
        if let Some(stamp) = stored {
            moved(job, stamp);
            job.intent = None;
            (job.last_error, job.attempts) = (None, 0);
            return Ok(());
        }
        if let (Some((_, sent)), Some(made)) = (job.intent, made) {
            let made = Some(made.as_str());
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
            let ready = match remote.state {
                RemoteState::Expired | RemoteState::Failed(_) => continue,
                RemoteState::Complete => true,
                _ => false,
            };
            // Without permission only what is there already counts.
            if !ready && !job.downloads {
                continue;
            }
            let id = remote.id.as_str();
            let ours = self.db.remote_is_ours(job.account, id).await?;
            // Without permission to download, Real-Debrid was not asked to make one.
            let new = sent && job.downloads && !job.known_remotes.iter().any(|known| known == id);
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
                     {OTHER_FILES}",
                    service.title()
                )));
            }
            return Ok(None);
        }
        // Items of one torrent end up with the same bytes, so any of them will do.
        fit.sort_by_key(|(r, ready, ours, new)| (*ready, *new, *ours, r.added_at, r.id.as_str()));
        let (mut other, mut unsure) = (None, None);
        for (remote, ready, _, new) in fit.into_iter().rev() {
            // A finished one can have lost its files long ago.
            if !ready || new {
                other = Some(remote);
                break;
            }
            match account.delivers(&remote.id).await {
                Ok(true) => return Ok(Some(remote)),
                Ok(false) => {}
                // Another finished one may serve.
                Err(error) => unsure = Some(error),
            }
        }
        unsure.map_or(Ok(other), |error| Err(self.on_error(job, &error)))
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

    /// Asks the service about the job's item. What it returns has not ended, and lists files
    /// when it is complete.
    pub(super) async fn look(&self, job: &mut TorrentJob, account: &Account) -> Step<Remote> {
        let Some(id) = job.remote_id.clone() else {
            return Err(Stop::End(
                "The remote item of this job is unknown.".to_owned(),
            ));
        };
        let id = RemoteId::from(id);
        self.watched().entry(job.id).or_default().alone = false;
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
            Err(error) => return Err(self.on_error(job, &error)),
        };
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
            // Only now it can make progress.
            job.progress_at = Some(now_ms());
        }
        // These are the only bad ends. Anything else can still become ready, also when it
        // went back.
        match &remote.state {
            RemoteState::Expired => {
                return Err(Stop::Lost(format!(
                    "{service} no longer keeps the files of this torrent."
                )));
            }
            RemoteState::Failed(why) => return Err(Stop::Lost(sentence(why))),
            RemoteState::Complete if remote.files.is_empty() => {
                let why = format!("{service} does not list the finished files yet.");
                return Err(match self.standing(job, &why) {
                    Stop::Rest => Stop::Backoff(why),
                    ended => ended,
                });
            }
            _ => {}
        }
        if remote.id.is_queued() {
            // No stall: the service starts it when it likes, and looks only every few hours.
            let why = format!(
                "{service} keeps this torrent in its own queue until a download slot is free. \
                 It looks every few hours."
            );
            return Err(Stop::Queued(why));
        }
        Ok(remote)
    }

    /// Rests, unless the job stood still for a day: then it ends for this reason.
    fn standing(&self, job: &TorrentJob, why: &str) -> Stop {
        let since = job.progress_at.unwrap_or(job.generation);
        if now_ms() - since < ms(self.timing.stall) {
            return Stop::Rest;
        }
        Stop::End(format!("{why} It stayed so for 24 hours."))
    }

    /// The file layout of a job: the torrent's own, or what the service lists. `None` while
    /// neither is known.
    pub(super) async fn layout(
        &self,
        job: &TorrentJob,
        service: Service,
        given: Option<&Manifest>,
        remote: &Remote,
    ) -> Step<Option<Manifest>> {
        if let Some(id) = job.manifest {
            let stored = self.db.torrent_manifest(id).await?;
            let manifest = stored.and_then(|(_, data)| Manifest::decode(&data).ok());
            return manifest.map(Some).ok_or_else(|| {
                Stop::End("The stored file list of this torrent is damaged.".to_owned())
            });
        }
        let source = self.source(job.id).await?;
        if let Some(layout) = layout_from(given, &source).await {
            return Ok(Some(layout));
        }
        if remote.files.is_empty() {
            return Ok(None);
        }
        listed(job, service, remote).map(Some)
    }

    /// The service has the torrent. Finds out its files and has them fetched.
    pub(super) async fn resolve(&self, job: &mut TorrentJob, given: Option<&Manifest>) -> Step {
        let account = self.account(job)?;
        let remote = self.look(job, &account).await?;
        self.resolve_as(job, &account, &remote, given).await
    }

    pub(super) async fn resolve_as(
        &self,
        job: &mut TorrentJob,
        account: &Account,
        remote: &Remote,
        given: Option<&Manifest>,
    ) -> Step {
        const NO_DETAILS: &str =
            "The debrid service finds no details of this torrent. Nobody may be sharing it.";
        let service = account.service();
        let running = TorrentStep {
            // What an earlier item had says nothing about this one.
            done_bytes: Some(0),
            ..TorrentStep::to(TorrentWork::Downloading)
        };
        let Some(layout) = self.layout(job, service, given, remote).await? else {
            if matches!(remote.state, RemoteState::Downloading { .. }) {
                // It comes back here once its files are listed.
                return self.advance(job, &running, None).await;
            }
            return Err(self.standing(job, NO_DETAILS));
        };
        let choice = self
            .choose(job, &layout, service)
            .await
            .map_err(Stop::End)?;
        if service == Service::RealDebrid && !remote.files.iter().any(|f| f.selected) {
            if remote.state != RemoteState::NeedsSelection {
                return Err(self.standing(job, NO_DETAILS));
            }
            if !job.downloads {
                return Err(Stop::End(
                    "No files of this torrent are selected in the Real-Debrid account. \
                     Selecting them would start a download, which is not allowed here."
                        .to_owned(),
                ));
            }
            self.choose_there(job, account, remote, &layout, &choice)
                .await?;
        } else if service == Service::RealDebrid && !covered(remote, &layout, &choice) {
            return Err(Stop::Lost(format!(
                "This torrent has other files selected in the Real-Debrid account. {OTHER_FILES}"
            )));
        }
        let encoded = layout.encode();
        let encoded = encoded.map_err(|e| Stop::End(sentence(&e.to_string())))?;
        let total = choice.fetch.iter().map(|&at| layout.files[at].size).sum();
        let mut step = TorrentStep {
            manifest: Some(&encoded),
            name: is_unnamed(job).then_some(layout.name.as_str()),
            total_bytes: Some(total),
            ..running
        };
        if remote.state == RemoteState::Complete {
            (step.to, step.done_bytes) = (TorrentWork::Verifying, Some(total));
        }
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
        let all = match_files(remote, &layout.files).map_err(|e| self.on_error(job, &e))?;
        let files: Vec<RemoteFileId> = choice.fetch.iter().map(|&at| all[at].clone()).collect();
        self.begin(job, TorrentChange::Select).await?;
        #[cfg(test)]
        self.crash.at(super::tests::Point::SelectRecorded).await;
        let answer = account.select(&remote.id, &files, job.downloads).await;
        #[cfg(test)]
        self.crash.at(super::tests::Point::SelectAnswered).await;
        let Err(error) = answer else { return Ok(()) };
        self.refused_change(job, &error).await?;
        Err(self.on_error(job, &error))
    }

    /// Looks how far the service's download got.
    pub(super) async fn watch(&self, job: &mut TorrentJob) -> Step {
        let account = self.account(job)?;
        let remote = self.look(job, &account).await?;
        self.note(job, &remote).await
    }

    /// Stores what the service says about a download. Returns when that takes it further.
    pub(super) async fn note(&self, job: &mut TorrentJob, remote: &Remote) -> Step {
        const STILL: &str =
            "The debrid service makes no progress with this download. Nobody may be sharing it.";
        let step = match remote.state {
            // Now it is known what is in it, so that decides first.
            _ if job.manifest.is_none() && !remote.files.is_empty() => {
                TorrentStep::to(TorrentWork::Resolving)
            }
            RemoteState::Complete => TorrentStep {
                done_bytes: Some(job.total_bytes),
                ..TorrentStep::to(TorrentWork::Verifying)
            },
            RemoteState::NeedsSelection => {
                // It was just selected, and the item can take a moment to show it.
                let since = job.progress_at.unwrap_or(job.generation);
                if now_ms() - since < ms(self.timing.settle) {
                    return Err(Stop::Rest);
                }
                return Err(Stop::End(
                    "Real-Debrid did not start this download although its files were selected. \
                     Try again."
                        .to_owned(),
                ));
            }
            RemoteState::Downloading {
                done,
                total,
                speed,
                seeds,
            } => {
                // A service can go back, for example while it moves the finished files. Only
                // new bytes are progress.
                let done = done.max(job.done_bytes);
                let total = if total == 0 { job.total_bytes } else { total };
                let grew = done > job.done_bytes;
                let now = now_ms();
                self.show(job.id, |live| {
                    (live.speed, live.seeds) = (speed, seeds);
                    // Real-Debrid counts in whole percents, so a slow download can go on without
                    // new bytes. The time a job was held does not count.
                    let since = live.still_since.unwrap_or(now);
                    let since = since.max(job.progress_at.unwrap_or(0)).min(now);
                    live.still_since = (!grew && speed == 0).then_some(since);
                    live.idle_ms = live.still_since.map_or(0, |at| (now - at).cast_unsigned());
                });
                if (done, total) != (job.done_bytes, job.total_bytes) {
                    let _writing = self.db.write_permit().await;
                    let stamp = job.stamp();
                    self.db
                        .note_torrent_progress(&stamp, done, total, now_ms())
                        .await?;
                    (job.last_error, job.attempts) = (None, 0);
                }
                return Err(if grew {
                    Stop::Rest
                } else {
                    self.standing(job, STILL)
                });
            }
            // `look` ends a job for the last two.
            RemoteState::Resolving | RemoteState::Expired | RemoteState::Failed(_) => {
                return Err(self.standing(job, STILL));
            }
        };
        self.show(job.id, |live| *live = super::Live::default());
        self.advance(job, &step, None).await
    }

    /// Looks after the downloads of one account with a listing instead of a request each. It
    /// is read until it told about every job of `due`, and the others profit from what was
    /// read. What it does not settle is looked up by itself.
    pub(super) async fn ask_together(&self, due: Vec<TorrentJob>, others: Vec<TorrentJob>) {
        let Some(account) = due.first().and_then(|job| self.account(job).ok()) else {
            return self.all_rest(&due, self.timing.held);
        };
        let mut seen: HashMap<String, Remote> = HashMap::new();
        let mut cursor = None;
        // New items come first, and new jobs are due most often, so the first page is usually
        // enough. More pages than this would cost more than asking about each.
        for _ in 0..due.len().div_ceil(super::LISTING_FROM) {
            let page = match account.page(cursor).await {
                Ok(page) => page,
                Err(error) => {
                    let after = self.listing_failed(&account, &due[0], &error).await;
                    return self.all_rest(&due, after);
                }
            };
            let items = page.items.into_iter();
            seen.extend(items.map(|r| (r.id.as_str().to_owned(), r)));
            cursor = page.next;
            let listed = |job: &TorrentJob| {
                job.remote_id
                    .as_ref()
                    .is_some_and(|id| seen.contains_key(id))
            };
            if cursor.is_none() || due.iter().all(listed) {
                break;
            }
        }
        self.listings().remove(&account.id());
        let due = due.into_iter().map(|job| (job, true));
        for (mut job, is_due) in due.chain(others.into_iter().map(|job| (job, false))) {
            let remote = job.remote_id.as_ref().and_then(|id| seen.get(id));
            match remote.map(|r| (r, &r.state)) {
                Some((remote, RemoteState::Downloading { .. } | RemoteState::Resolving)) => {
                    match self.note(&mut job, remote).await {
                        Ok(()) => self.watched().entry(job.id).or_default().next = 0,
                        Err(stop) => self.stopped(&job, stop, None).await,
                    }
                }
                None if !is_due => {}
                _ => {
                    let alone = super::Watched {
                        alone: true,
                        live: self.live(job.id),
                        next: 0,
                    };
                    self.watched().insert(job.id, alone);
                }
            }
        }
    }

    /// How long the downloads of an account wait after a listing failed: longer each time.
    /// After some failures in a row `job` is looked up by itself. When that works, only the
    /// list is broken, and for a while each download is looked up so. What is finished must
    /// not hide behind it.
    async fn listing_failed(&self, account: &Account, job: &TorrentJob, error: &Error) -> Duration {
        match error {
            Error::Throttled { after } => return *after,
            Error::Suspended(_) | Error::Unauthorized | Error::Plan(_) => return self.timing.held,
            _ => {}
        }
        let known = self.listings().get(&account.id()).copied();
        let mut listing = known.unwrap_or_default();
        listing.failures = listing.failures.saturating_add(1);
        let failures = listing.failures;
        if failures == 1 {
            tracing::warn!(reason = %error, "could not list the downloads of a debrid account; trying again later");
        }
        let most = self.timing.backoff_most;
        if failures >= super::LISTING_TRIES
            && let Some(id) = job.remote_id.clone()
            && account.remote(&id.into()).await.is_ok()
        {
            listing.next = now_ms().saturating_add(ms(most));
            self.listings().insert(account.id(), listing);
            return Duration::ZERO;
        }
        self.listings().insert(account.id(), listing);
        doubled(self.timing.backoff, failures - 1, most)
    }

    pub(super) fn all_rest(&self, jobs: &[TorrentJob], after: Duration) {
        let next = now_ms().saturating_add(ms(after));
        let mut watched = self.watched();
        for job in jobs {
            watched.entry(job.id).or_default().next = next;
        }
    }

    /// Looks what came of a change whose job ended. It only reads. `true` when that is
    /// known, or the search is over.
    pub(super) async fn settle(&self, job: &TorrentJob) -> bool {
        let Some((intent, sent)) = job.intent else {
            return true;
        };
        let over = now_ms() - sent >= ms(self.timing.search);
        // A question that gets no answer settles nothing, however late it is.
        let (known, made) = match self.accounts.get(job.account) {
            // A strict add leaves nothing running.
            _ if intent == TorrentIntent::Add && !job.downloads => (true, None),
            None => (over, None),
            Some(account) if intent == TorrentIntent::Add => {
                let Ok(found) = account.find(job.info_hash).await else {
                    return false;
                };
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
                (answered, None)
            }
        };
        if !known {
            return false;
        }
        let _writing = self.db.write_permit().await;
        let settled = self
            .db
            .settle_ended_torrent(job.id, sent, made.as_deref())
            .await;
        if let Err(error) = &settled {
            tracing::warn!(job = %job.id, reason = %error, "could not settle an ended torrent job");
        }
        settled.is_ok()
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
fn not_ready(job: &TorrentJob, service: Service, source: &Source) -> String {
    let missing = match service {
        Service::TorBox => "TorBox does not have this torrent ready",
        Service::RealDebrid => "This torrent is not finished in the Real-Debrid account",
    };
    let why = if source.magnet().lost_trackers {
        "it cannot be downloaded: none of its trackers is a plain public announce address, so \
         they are not passed on"
    } else if job.client.is_none() {
        "downloads are not allowed for this torrent"
    } else {
        "this download client may not start downloads"
    };
    format!("{missing}, and {why}.")
}

/// The turn of one job to add at Real-Debrid. When it ends, `next` says when the account
/// takes the next add: at once, unless something was sent.
struct Turn<'a> {
    turns: &'a Mutex<HashMap<Uuid, i64>>,
    account: Uuid,
    next: i64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        turns.insert(self.account, self.next);
    }
}
