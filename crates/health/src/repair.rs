//! Repair: getting a broken file replaced through the Arr that imported it, following
//! the replacement until it is imported, and the PAR2 and delete fallbacks.

use infinidysk_arr as arr;
use infinidysk_core::{BlobId, FileMeta, ItemId, JobId, blob, media};
use infinidysk_db::{
    ArrClaim, Blocklisted, Db, Finish, HealthResult, HealthState, HealthStatus, Item, Recheck,
    Repair, now_ms,
    replacements::{Admission, REPLACEMENT_LIMIT, REPLACEMENT_WINDOW_MS, RepairStep},
};

use crate::checks::history_row;
use crate::{
    Arr, BACKFILLED_KEY, DAY_MS, Error, HOUR_MS, Health, MINUTE_MS, REPAIRED, Settings, TARGET,
    UnownedAction, Writing,
};

const HIDDEN_WAIT_MS: i64 = DAY_MS;
/// Slack for the Arr's clock when telling grabs made after a replacement request.
const GRAB_SLACK_MS: i64 = 10 * MINUTE_MS;
const ARR_RETRY_MS: i64 = HOUR_MS;
/// Retry delay for a repair held back by the shared search limit.
const SEARCH_WAIT_MS: i64 = infinidysk_db::SEARCH_WINDOW_MS;
const REPAIR_BUDGET: i16 = 3;
const BUDGET_SPENT: &str = "repeated replacements brought no working copy";
const REJECT_FOR_MS: i64 = 14 * DAY_MS;
const REJECT_IDS: usize = 200;

/// Who can replace a broken file.
enum Lookup {
    Found {
        arr: Arr,
        owner: Box<arr::Owner>,
        /// Other instances that also confirmed a replacement. Each may
        /// have a grab waiting to be linked before the download goes.
        other_replacements: Vec<(Arr, arr::Owner)>,
        /// The download it came from, when known.
        job: Option<JobId>,
        job_name: String,
    },
    /// No Arr imported it; the reason why.
    Unowned(String),
    /// An Arr owns it but cannot be asked for a replacement; the reason why.
    Unrepairable(String),
    /// An Arr failed; `transient` when retrying later may work.
    Failed { message: String, transient: bool },
}

impl Health {
    /// Check the live sessions again after each Arr or database wait. No
    /// playback lock is kept while waiting for the network.
    pub(super) fn playback_retry(&self, item: &Item, status: HealthStatus) -> Option<i64> {
        let delay = (self.repair_delay)(item.id, status.manual_repair)?;
        let ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX).max(1);
        Some(now_ms().saturating_add(ms))
    }

    fn arr_delay(&self, arr: &Arr, item: &Item, status: HealthStatus) -> Option<i64> {
        self.playback_retry(item, status).or_else(|| {
            (!(self.eligible)(arr) || !self.arr.borrow().contains(arr))
                .then(|| now_ms() + ARR_RETRY_MS)
        })
    }

    async fn defer_repair(
        &self,
        item: &Item,
        status: HealthStatus,
        until: i64,
    ) -> Result<(), Error> {
        tracing::debug!(target: TARGET, path = %item.path, reason = "playback hold", retry_at = until, "repair waits");
        self.db
            .postpone_health(item.id, until, status.repair_request)
            .await?;
        Ok(())
    }

    /// One step of §7.1 for a `repairing` file. `status` may be older than a reset of the
    /// file, so its blocklist marker is never written back; see [`Db::set_blocklisted`].
    pub(super) async fn repair(
        &self,
        item: &Item,
        status: HealthStatus,
        settings: &Settings,
        writing: &mut Writing,
    ) -> Result<(), Error> {
        if !settings.auto_repair {
            return self.give_up(item, status, "automatic repair is off").await;
        }
        let exhausted = status.repair_attempts >= REPAIR_BUDGET;
        // A repair that succeeded after the last check makes its verdict stale, also with
        // PAR2 off. A replacement a user asked for or already under way continues.
        if !status.manual_repair
            && status.hidden_until.is_none()
            && status.blocklisted.is_none()
            && let Some((2 | 3, ended)) = self.db.par2_last(item.id).await?
            && status.last_check.unwrap_or(0) <= ended
        {
            if exhausted {
                return self.check_again(item, status).await;
            }
            // An Arr that already deleted its file still needs the search it was not sent.
            // One that already imported another file ends this repair below.
            let instances = self.arr.borrow().clone();
            match self.released(writing, self.owner(item, &instances)).await? {
                Lookup::Found { owner, .. } if !owner.holds_file() || owner.replaced() => {}
                Lookup::Failed {
                    message,
                    transient: true,
                } => return self.retry(item, status, &message, true).await,
                _ => return self.check_again(item, status).await,
            }
        }
        if !self.par2 && exhausted && status.hidden_until.is_none() {
            return self.give_up(item, status, BUDGET_SPENT).await;
        }
        let now = now_ms();
        // PAR2 can still repair the item without removing the viewer's file.
        if !self.par2
            && let Some(until) = self.playback_retry(item, status)
        {
            return self.defer_repair(item, status, until).await;
        }
        let claims = self.db.item_claims(item.id).await?;
        if claims.iter().any(|claim| claim.pending) {
            let reason = "its Arr is rescanning a converted library file";
            return self.retry(item, status, reason, true).await;
        }
        // An accepted replacement can still be in the queue after playback
        // confirms the damage. Only a new request needs room in the budget.
        if exhausted && status.hidden_until.is_none() {
            return self.budget_spent(item, status).await;
        }
        let instances = self.arr.borrow().clone();
        let lookup = self.released(writing, self.owner(item, &instances)).await?;
        // A conversion can retire the old Arr file ID during a read. Neither
        // a different ID nor a missing old ID then proves replacement or loss.
        if self.db.item_claims(item.id).await? != claims {
            return self.postpone_lookup(item, status).await;
        }
        if !matches!(lookup, Lookup::Unowned(_) | Lookup::Unrepairable(_))
            && let Some(until) = self.playback_retry(item, status)
        {
            return self.defer_repair(item, status, until).await;
        }
        let (arr, owner, job, job_name) = match lookup {
            Lookup::Found {
                arr,
                owner,
                job,
                job_name,
                ..
            } => (arr, owner, job, job_name),
            Lookup::Failed { message, transient } => {
                if exhausted && !transient {
                    return self.budget_spent(item, status).await;
                }
                return self.retry(item, status, &message, transient).await;
            }
            _ if exhausted => return self.budget_spent(item, status).await,
            Lookup::Unowned(_) | Lookup::Unrepairable(_) if self.try_par2(item, status).await? => {
                return Ok(());
            }
            // A file PAR2 worked on is never deleted automatically.
            Lookup::Unowned(reason)
                if let Some((state, _)) = self.db.par2_last(item.id).await? =>
            {
                let paused = !self.par2 && matches!(state, 0 | 1 | 4);
                let reason = if paused {
                    "PAR2 repair is paused"
                } else {
                    &reason
                };
                return self.give_up(item, status, reason).await;
            }
            Lookup::Unowned(reason) => {
                return match settings.unowned_action {
                    UnownedAction::Delete => {
                        if let Some(until) = self.playback_retry(item, status) {
                            return self.defer_repair(item, status, until).await;
                        }
                        let check = history_row(
                            item,
                            HealthResult::Missing,
                            Repair::Deleted,
                            &format!("{reason}; deleted"),
                        );
                        let removed = self
                            .finish_delete(item, status, &check, (&instances, claims), None)
                            .await?;
                        if removed {
                            tracing::warn!(target: TARGET, path = %item.path, reason = %reason, "deleted a broken file no Arr can replace");
                        }
                        Ok(())
                    }
                    UnownedAction::ActionNeeded => self.give_up(item, status, &reason).await,
                };
            }
            Lookup::Unrepairable(reason) => {
                return self.give_up(item, status, &reason).await;
            }
        };
        if !(self.eligible)(&arr) || !self.arr.borrow().contains(&arr) {
            return self
                .retry(item, status, "waiting for Arr identity verification", true)
                .await;
        }
        let (kind, ids) = owner.searches();
        let job_id = job.map(|j| j.to_string());
        let resume = status
            .blocklisted
            .and_then(|b| (b.arr == arr.id).then_some(b.since));
        // A file the Arr already replaced asks for nothing and counts against no limit.
        if owner.replaced() {
            if status.hidden_until.is_some() {
                return self.resume_wait(item, status).await;
            }
            // An unread history leaves the attempt waiting; the hourly look reads it again.
            let attempt = self
                .end_grab_wait(item, &arr, &owner, writing)
                .await?
                .linked();
            if self.db.item_claims(item.id).await? != claims {
                return self.postpone_lookup(item, status).await;
            }
            self.hide(item, status, &arr, &job_name, attempt, now)
                .await?;
            return match attempt {
                Some(attempt) => self.report_linked(attempt).await,
                None => Ok(()),
            };
        }
        // A fallback whose search may not have reached the Arr is finished on the attempt
        // that paid for it; it is not a new replacement.
        if !exhausted && let Some(attempt) = self.db.pending_fallback(item.id, arr.id).await? {
            let finished = self
                .finish_fallback(
                    (item, &claims),
                    status,
                    &arr,
                    &owner,
                    job_id.as_deref(),
                    attempt,
                    writing,
                )
                .await?;
            return match finished {
                Fallback::Sent(attempt) => {
                    self.hide(item, status, &arr, &job_name, Some(attempt), now_ms())
                        .await
                }
                Fallback::Deferred(until) => self.defer_repair(item, status, until).await,
                Fallback::Capped(until) => self.give_up(item, status, &capped(until)).await,
                Fallback::SearchLimited => self.search_limited(item, &arr, status).await,
                Fallback::Failed(error) => {
                    let message = format!("{}: {error}", arr.name);
                    self.retry(item, status, &message, error.is_transient())
                        .await
                }
            };
        }
        // What the Arr already has and what a request would send are read before anything
        // is charged, so a failed read costs no slot. Neither limit keeps the file visible
        // while a replacement the Arr already has arrives (health policy §7.1 step 1).
        let checked = self
            .released(writing, async {
                let replacement = arr::Replacement::open(
                    &self.http,
                    &arr,
                    job_id.as_deref(),
                    &owner,
                    self.arr_wait,
                )
                .await?;
                let next = match replacement.underway().await? {
                    Some(underway) => Next::Underway(underway),
                    None if exhausted || status.hidden_until.is_some() => Next::Resume,
                    None => Next::Ask(replacement.plan(resume).await?),
                };
                Ok::<_, arr::Error>((replacement, next))
            })
            .await;
        if self.db.item_claims(item.id).await? != claims {
            return self.postpone_lookup(item, status).await;
        }
        let (replacement, plan) = match checked {
            Ok((replacement, Next::Ask(plan))) => (replacement, plan),
            // Only an accepted wait gets here. Its download left the queue,
            // so the hidden look checks whether it failed and searches on the same attempt.
            Ok((_, Next::Resume)) => return self.resume_wait(item, status).await,
            Ok((_, Next::Underway(underway))) => {
                let download = match &underway {
                    arr::Underway::Queued { download } => download.as_deref(),
                    arr::Underway::Imported => None,
                };
                if let Some(until) = status.hidden_until
                    && let Some(attempt) = self
                        .db
                        .queued_replacement(
                            item.id,
                            arr.id,
                            kind,
                            until.saturating_sub(HIDDEN_WAIT_MS),
                            download,
                        )
                        .await?
                {
                    self.resume_wait(item, status).await?;
                    return self.report_linked(attempt).await;
                }
                if exhausted {
                    return self.budget_spent(item, status).await;
                }
                if let Some(until) = self.playback_retry(item, status) {
                    return self.defer_repair(item, status, until).await;
                }
                let attempt = self.awaiting(item, &arr, kind, ids, download, now).await?;
                self.hide(item, status, &arr, &job_name, Some(attempt), now)
                    .await?;
                return self.report_linked(attempt).await;
            }
            Err(error) => {
                if exhausted && !error.is_transient() {
                    return self.budget_spent(item, status).await;
                }
                let message = format!("{}: {error}", arr.name);
                return self
                    .retry(item, status, &message, error.is_transient())
                    .await;
            }
        };
        // A blocklist or delete counts against the replacement limit; either makes the Arr
        // search, so the shared search limit applies in the same decision. A resumed
        // blocklist sends nothing until its wait ends without a grab, so it is admitted
        // only then: media the file newly covers is charged only by a call that covers it.
        let defer = || self.arr_delay(&arr, item, status);
        let (attempt, mut unsent) = if matches!(plan, arr::Plan::Resume { .. }) {
            (None, None)
        } else {
            let step = if matches!(plan, arr::Plan::Blocklist { since: Some(_), .. }) {
                RepairStep::Wait
            } else {
                RepairStep::Replace(None)
            };
            let admission = self
                .db
                .admit_repair(item, arr.id, kind, ids, step, defer)
                .await?;
            match admission {
                Admission::Allowed {
                    attempt,
                    reservation,
                    ..
                } => (Some(attempt), reservation),
                limited => return self.limited(item, status, &arr, limited).await,
            }
        };
        let mut stored = Ok(false);
        let mut admitted = Ok(None);
        let mut ended = Ok(());
        let asked: Result<Asked, arr::Error> = self
            .released(writing, async {
                if let Some(until) = defer() {
                    return Ok(Asked::Deferred(until));
                }
                let since = replacement.blocklist(plan).await?;
                // A blocklist itself triggers a search. Even if playback stops
                // the following delete, the Arr has already used this slot.
                if matches!(plan, arr::Plan::Blocklist { .. }) {
                    unsent = None;
                }
                if since != resume {
                    // Stored before the wait, so a restart during it does not blocklist again.
                    // The permit is held for this write only. A publish or patch eviction
                    // since `status` was read has reset the repair; the write then stores
                    // nothing, so the reset stands.
                    let marker = since.map(|since| Blocklisted { arr: arr.id, since });
                    let _writing = self.db.write_permit().await;
                    stored = self.db.set_blocklisted(item.id, marker).await;
                    if stored.is_err() {
                        // Returned below, before the result counts.
                        return Ok(Asked::Stopped);
                    }
                }
                if let Some(grabbed) = replacement.grabbed(since).await? {
                    return Ok(Asked::Grabbed(grabbed));
                }
                if since.is_some()
                    && let Some(until) = defer()
                {
                    return Ok(Asked::Deferred(until));
                }
                let attempt = if let Some(attempt) = attempt {
                    attempt
                } else {
                    // The delete is the resumed repair's first call; the permit is held for
                    // its admission only.
                    let _writing = self.db.write_permit().await;
                    admitted = self
                        .db
                        .admit_repair(item, arr.id, kind, ids, RepairStep::Replace(None), defer)
                        .await
                        .map(Some);
                    let Ok(Some(Admission::Allowed {
                        attempt,
                        reservation,
                        ..
                    })) = admitted
                    else {
                        return Ok(Asked::Stopped);
                    };
                    unsent = reservation;
                    attempt
                };
                if since.is_some() {
                    // The wait found no grab; only a file the delete's search brings
                    // replaces this one. The permit is held for this write only.
                    let _writing = self.db.write_permit().await;
                    ended = self.db.found_no_grab(attempt, now_ms()).await;
                    if ended.is_err() {
                        // Returned below, before the result counts.
                        return Ok(Asked::Stopped);
                    }
                }
                if let Some(until) = defer() {
                    // A blocklist with no grab wait has no 'since' marker.
                    // Resume at the delete instead of sending it again.
                    if matches!(plan, arr::Plan::Blocklist { since: None, .. }) {
                        let _writing = self.db.write_permit().await;
                        ended = self.db.start_fallback(attempt, now_ms()).await;
                    }
                    return Ok(Asked::Deferred(until));
                }
                replacement.delete().await?;
                if let Some(until) = defer() {
                    // The delete reached the Arr. Its search still belongs to this attempt.
                    let _writing = self.db.write_permit().await;
                    ended = self.db.start_fallback(attempt, now_ms()).await;
                    return Ok(Asked::Deferred(until));
                }
                replacement.search().await?;
                Ok(Asked::Deleted(attempt))
            })
            .await;
        stored?;
        let admitted = admitted?;
        ended?;
        let asked = match asked {
            Ok(asked) => asked,
            Err(error) => {
                let message = format!("{}: {error}", arr.name);
                return self
                    .retry(item, status, &message, error.is_transient())
                    .await;
            }
        };
        let now = now_ms();
        match asked {
            Asked::Grabbed(grabbed) => {
                // The Arr's own search brought a replacement, so nothing more is sent. Only
                // a file from the download it grabbed replaces this one, when that is known.
                let download = grabbed.download.as_deref();
                let attempt = match attempt {
                    Some(attempt) => {
                        self.db.await_download(attempt, download).await?;
                        attempt
                    }
                    None => self.awaiting(item, &arr, kind, ids, download, now).await?,
                };
                self.hide(item, status, &arr, &job_name, Some(attempt), now)
                    .await?;
                self.report_linked(attempt).await
            }
            Asked::Deleted(attempt) => {
                self.hide(item, status, &arr, &job_name, Some(attempt), now)
                    .await
            }
            Asked::Deferred(until) => {
                if let Some(reservation) = unsent {
                    self.db.release_unsent_search(reservation).await?;
                }
                self.defer_repair(item, status, until).await
            }
            Asked::Stopped => match admitted {
                Some(limited) => self.limited(item, status, &arr, limited).await,
                // Only a failed write stops without an admission; returned above.
                None => Ok(()),
            },
        }
    }

    /// The Arr already accepted this request. Keep its deadline, charge and history.
    async fn resume_wait(&self, item: &Item, status: HealthStatus) -> Result<(), Error> {
        let next = HealthStatus {
            state: HealthState::Hidden,
            next_check: Some(now_ms()),
            ..status
        };
        self.wait(item, &next, status.recheck).await
    }

    async fn budget_spent(&self, item: &Item, status: HealthStatus) -> Result<(), Error> {
        if self.try_par2(item, status).await? {
            return Ok(());
        }
        self.give_up(item, status, BUDGET_SPENT).await
    }

    /// Checks the file now: a PAR2 result is newer than its verdict.
    async fn check_again(&self, item: &Item, status: HealthStatus) -> Result<(), Error> {
        let next = HealthStatus {
            state: HealthState::Unchecked,
            next_check: Some(now_ms()),
            ..status
        };
        let finish = Finish::default();
        self.finish(item, &next, status.recheck, Recheck::User, finish)
            .await?;
        Ok(())
    }

    /// Whether the PAR2 fallback scheduled another step for the file.
    async fn try_par2(&self, item: &Item, status: HealthStatus) -> Result<bool, Error> {
        if !self.par2 {
            return Ok(false);
        }
        let now = now_ms();
        let owner = infinidysk_db::repair::Owner::Item(item.id);
        let result = self.db.par2_result(owner, false).await?;
        let pending = match result {
            Some(job) if job.pending() => true,
            Some(job)
                if matches!(job.state, 2 | 3 | 5 | 6)
                    && status.last_check.unwrap_or(0) <= job.updated_at =>
            {
                self.check_again(item, status).await?;
                return Ok(true);
            }
            // New damage changes the file's metadata, which clears this result.
            Some(_) => false,
            None => match self.db.request_par2(owner, false, now).await {
                Ok(job) => job.is_some(),
                Err(infinidysk_db::Error::RepairQueueFull) => true,
                Err(error) => return Err(error.into()),
            },
        };
        if pending {
            let next = HealthStatus {
                next_check: Some(now + MINUTE_MS),
                ..status
            };
            self.wait(item, &next, status.recheck).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Ends a repair step that a limit stopped: `action_needed` at the replacement limit,
    /// a wait at the search limit.
    async fn limited(
        &self,
        item: &Item,
        status: HealthStatus,
        arr: &Arr,
        admission: Admission,
    ) -> Result<(), Error> {
        match admission {
            Admission::Allowed { .. } => Ok(()),
            Admission::Deferred { until } => self.defer_repair(item, status, until).await,
            Admission::Capped { until } => self.give_up(item, status, &capped(until)).await,
            Admission::SearchLimited => self.search_limited(item, arr, status).await,
        }
    }

    /// The repair waits for the search limit.
    async fn search_limited(
        &self,
        item: &Item,
        arr: &Arr,
        status: HealthStatus,
    ) -> Result<(), Error> {
        tracing::info!(target: TARGET, path = %item.path, arr = %arr.name, "search limit reached; repair waits");
        let next = HealthStatus {
            next_check: Some(now_ms() + SEARCH_WAIT_MS),
            ..status
        };
        self.wait(item, &next, status.recheck).await
    }

    /// Finishes the fallback of `attempt`, whose search may not have reached the Arr
    /// ([`infinidysk_db::Db::pending_fallback`]): deletes the file if the Arr still holds
    /// it, then searches. A search alone is not destructive, so it charges nothing and
    /// needs only the search limit; a delete needs room for media the attempt has not
    /// charged, as any continued attempt does. Every read, the session's included, is done
    /// before anything is charged, so a failed read costs no slot, and nothing is charged
    /// while the Arr already searches the media or has a replacement queued.
    #[allow(clippy::too_many_arguments)] // The owner and its pending attempt share the playback guard.
    async fn finish_fallback(
        &self,
        (item, claims): (&Item, &[ArrClaim]),
        status: HealthStatus,
        arr: &Arr,
        owner: &arr::Owner,
        job: Option<&str>,
        attempt: uuid::Uuid,
        writing: &mut Writing,
    ) -> Result<Fallback, Error> {
        let read = arr::resume_search(&self.http, arr, job, owner);
        let pending = self.released(writing, read).await;
        if self.db.item_claims(item.id).await? != claims {
            return Ok(Fallback::Deferred(now_ms() + ARR_RETRY_MS));
        }
        let pending = match pending {
            Ok(Some(pending)) => pending,
            Ok(None) => {
                tracing::info!(target: TARGET, path = %item.path, arr = %arr.name, "the Arr already searches for a fallback that had not reached it");
                return Ok(Fallback::Sent(attempt));
            }
            Err(error) => return Ok(Fallback::Failed(error)),
        };
        let (kind, ids) = owner.searches();
        let defer = || self.arr_delay(arr, item, status);
        let step = if owner.holds_file() {
            RepairStep::Replace(Some(attempt))
        } else {
            RepairStep::Search(attempt)
        };
        let admission = self
            .db
            .admit_repair(item, arr.id, kind, ids, step, defer)
            .await?;
        self.send_fallback(writing, &pending, admission, defer)
            .await
    }

    /// A hold leaves a new or resumed fallback pending. Only the search
    /// reservation is returned. On resume the Arr tells us if the file is gone.
    async fn send_fallback(
        &self,
        writing: &mut Writing,
        pending: &arr::FailedReplacement<'_>,
        admission: Admission,
        defer: impl Fn() -> Option<i64>,
    ) -> Result<Fallback, Error> {
        let (attempt, reservation) = match admission {
            Admission::Allowed {
                attempt,
                reservation,
                ..
            } => (attempt, reservation),
            Admission::Deferred { until } => return Ok(Fallback::Deferred(until)),
            Admission::Capped { until } => return Ok(Fallback::Capped(until)),
            Admission::SearchLimited => return Ok(Fallback::SearchLimited),
        };
        let sent = self
            .released(writing, async {
                if let Some(until) = defer() {
                    return Ok(Some(until));
                }
                pending.delete().await?;
                if let Some(until) = defer() {
                    return Ok(Some(until));
                }
                pending.search().await?;
                Ok(None)
            })
            .await;
        Ok(match sent {
            Ok(Some(until)) => {
                if let Some(reservation) = reservation {
                    self.db.release_unsent_search(reservation).await?;
                }
                Fallback::Deferred(until)
            }
            Ok(None) => Fallback::Sent(attempt),
            Err(error) => Fallback::Failed(error),
        })
    }

    /// The attempt that waits for the replacement Arr `arr` already has for `item`. A
    /// request this repair sent earlier may have caused it, even one whose reply was lost
    /// before its blocklist marker was stored, so the repair's unfinished attempt is
    /// finished: its charge is spent, and no later repair continues it. Media the file
    /// covers since is added uncharged, as no call covered it. Otherwise the replacement
    /// is tracked without a charge, so the file it brings still reports to `item`.
    /// Neither charges anything. `download` is the replacement's download, when known.
    #[allow(clippy::too_many_arguments)] // One decision; the arguments name what it covers.
    async fn awaiting(
        &self,
        item: &Item,
        arr: &Arr,
        kind: &str,
        ids: &[i64],
        download: Option<&str>,
        now: i64,
    ) -> Result<uuid::Uuid, Error> {
        if let Some(attempt) = self
            .db
            .resume_replacement(item.id, arr.id, kind, ids, download, now)
            .await?
        {
            return Ok(attempt);
        }
        Ok(self
            .db
            .track_replacement(item.id, &item.path, arr.id, kind, ids, download, now)
            .await?)
    }

    /// Hides `item` while `arr` brings its replacement, and finishes `attempt`, the
    /// replacement attempt that asked for it, if one did.
    ///
    /// The state is not written when the user asked for a repair since `status` was read,
    /// which the Arr calls before this can outlast: the request keeps its state and due
    /// time, and its repair runs next. That repair finds what this step left at the Arr
    /// (a queued or imported replacement, a deleted file) and goes on from there;
    /// `attempt` stays unfinished for it, as after a restart. If playback took over
    /// after a patch reset, the attempt and its history still commit once and
    /// the file stays visible for the recheck. The release is remembered once
    /// however often it is rejected ([`Db::reject_release`]).
    async fn hide(
        &self,
        item: &Item,
        status: HealthStatus,
        arr: &Arr,
        job_name: &str,
        attempt: Option<uuid::Uuid>,
        now: i64,
    ) -> Result<(), Error> {
        // The Arr was asked, so the release is refused from now on, whoever hides the file.
        self.reject(item, job_name).await?;
        let message = format!("{} is searching for a replacement", arr.name);
        let check = history_row(
            item,
            HealthResult::Missing,
            Repair::ReplacementRequested,
            &message,
        );
        let next = HealthStatus {
            state: HealthState::Hidden,
            next_check: Some(now + HOUR_MS),
            repair_attempts: status.repair_attempts + 1,
            hidden_until: Some(now + HIDDEN_WAIT_MS),
            ..status
        };
        let finish = Finish {
            check: Some(&check),
            replaced: attempt.map(|attempt| (attempt, now)),
            ..Finish::default()
        };
        if self
            .finish(item, &next, status.recheck, Recheck::None, finish)
            .await?
        {
            self.count(REPAIRED);
            tracing::info!(target: TARGET, path = %item.path, arr = %arr.name, "replacement requested");
        } else {
            tracing::debug!(target: TARGET, path = %item.path, arr = %arr.name, "newer health work superseded the replacement request");
        }
        Ok(())
    }

    /// Ends the grab wait of the attempt to replace `item` through `arr`, whose owner now
    /// holds another file. A repair that stopped after its blocklist (a search that
    /// outlasted the wait, a restart) left the attempt waiting, so the import of the file
    /// the Arr holds now was recorded but not linked. The Arr's history names the download
    /// that file came from, and only a file from that download is linked. When no attempt
    /// waits, or the Arr does not name the download, no other import of the media is
    /// accepted in its place, and the outcome stays unknown. A history that could not be
    /// read leaves the attempt waiting.
    async fn end_grab_wait(
        &self,
        item: &Item,
        arr: &Arr,
        owner: &arr::Owner,
        writing: &mut Writing,
    ) -> Result<GrabWait, Error> {
        let Some(attempt) = self.db.waiting_replacement(item.id, arr.id).await? else {
            return Ok(GrabWait::Unknown);
        };
        let read = arr::current_download(&self.http, arr, owner);
        let download = match self.released(writing, read).await {
            Ok(Some(download)) => download,
            Ok(None) => {
                tracing::debug!(target: TARGET, path = %item.path, arr = %arr.name, "the Arr does not name the download of its replacement; its health stays unknown");
                return Ok(GrabWait::Unknown);
            }
            Err(error) => {
                tracing::debug!(target: TARGET, path = %item.path, arr = %arr.name, reason = %error, "could not read the download of the Arr's replacement");
                return Ok(GrabWait::Unread(error));
            }
        };
        self.db.await_download(attempt, Some(&download)).await?;
        Ok(GrabWait::Linked(attempt))
    }

    /// Reports the first check of the file linked as `attempt`'s successor, if one is
    /// linked and its check ran: it may have been imported before `attempt` was recorded.
    async fn report_linked(&self, attempt: uuid::Uuid) -> Result<(), Error> {
        let Some(successor) = self.db.replacement_successor(attempt).await? else {
            return Ok(());
        };
        if let Some(result) = self.db.replacement_result(successor).await?
            && let Some(file) = self.db.item(successor).await?
        {
            report_replacement(&self.db, &file, result).await?;
        }
        Ok(())
    }

    /// Reports to `item` the first check of every file linked as its successor whose
    /// outcome it has not got yet, where that check ran. Safe to repeat: each outcome is
    /// claimed once.
    async fn report_successors(&self, item: &Item) -> Result<(), Error> {
        for successor in self.db.unreported_successors(item.id).await? {
            if let Some(result) = self.db.replacement_result(successor).await?
                && let Some(file) = self.db.item(successor).await?
            {
                report_replacement(&self.db, &file, result).await?;
            }
        }
        Ok(())
    }

    /// Stores repair step result `next` without a history row, unless the user asked for
    /// a repair since the step read the file; see [`Self::finish`].
    async fn wait(&self, item: &Item, next: &HealthStatus, handled: Recheck) -> Result<(), Error> {
        let finish = Finish::default();
        self.finish(item, next, handled, Recheck::None, finish)
            .await?;
        Ok(())
    }

    /// After an Arr failure: a transient one retries in an hour for free, others spend
    /// budget and back off. Nothing is written if the user asked for a repair since
    /// `status` was read; that repair runs next instead.
    async fn retry(
        &self,
        item: &Item,
        status: HealthStatus,
        message: &str,
        transient: bool,
    ) -> Result<(), Error> {
        let now = now_ms();
        let mut next = status;
        let mut check = None;
        if transient {
            tracing::warn!(target: TARGET, path = %item.path, reason = %message, "Arr unavailable for repair; retrying in an hour");
            next.next_check = Some(now + ARR_RETRY_MS);
        } else {
            next.repair_attempts += 1;
            if next.repair_attempts >= REPAIR_BUDGET && !self.par2 {
                return self.give_up(item, next, message).await;
            }
            if next.repair_attempts >= REPAIR_BUDGET {
                // Kept in history; the PAR2 fallback may replace the current reason.
                tracing::warn!(target: TARGET, path = %item.path, reason = %message, "repair request failed; trying PAR2");
                next.next_check = Some(now);
            } else {
                let backoff = (HOUR_MS << (next.repair_attempts - 1)).min(DAY_MS);
                tracing::warn!(target: TARGET, path = %item.path, reason = %message, "repair request failed");
                next.next_check = Some(now + backoff);
            }
            check = Some(history_row(
                item,
                HealthResult::Missing,
                Repair::None,
                message,
            ));
        }
        let finish = Finish {
            check: check.as_ref(),
            ..Finish::default()
        };
        self.finish(item, &next, status.recheck, Recheck::None, finish)
            .await?;
        Ok(())
    }

    /// Moves `item` to `action_needed`, ending its repair, unless the user asked for a
    /// repair since `status` was read; see [`Db::finish_health`].
    async fn give_up(&self, item: &Item, status: HealthStatus, reason: &str) -> Result<(), Error> {
        let next = HealthStatus {
            state: HealthState::ActionNeeded,
            next_check: Some(now_ms() + DAY_MS),
            hidden_until: None,
            ..status
        };
        let check = history_row(item, HealthResult::Missing, Repair::ActionNeeded, reason);
        let finish = Finish {
            check: Some(&check),
            ends_repair: true,
            ..Finish::default()
        };
        if self
            .finish(item, &next, status.recheck, Recheck::None, finish)
            .await?
        {
            tracing::warn!(target: TARGET, path = %item.path, reason = %reason, "broken file needs action");
        }
        Ok(())
    }

    /// Hourly look at a `hidden` file: gone once the Arr has its replacement, searched
    /// again once that replacement failed, back to repairing (or `action_needed`) when the
    /// wait runs out.
    pub(super) async fn reconcile(
        &self,
        item: &Item,
        status: HealthStatus,
        settings: &Settings,
        writing: &mut Writing,
    ) -> Result<(), Error> {
        let now = now_ms();
        let mut next = HealthStatus {
            next_check: Some(now + HOUR_MS),
            ..status
        };
        let instances = self.arr.borrow().clone();
        let claims = self.db.item_claims(item.id).await?;
        // A conversion can change the Arr file id without replacing the
        // download. Keep the original deadline until the rescan settles.
        if claims.iter().any(|claim| claim.pending) {
            return self.postpone_lookup(item, status).await;
        }
        let lookup = self.released(writing, self.owner(item, &instances)).await?;
        // The move may even have started and settled during the lookup.
        if self.db.item_claims(item.id).await? != claims {
            return self.postpone_lookup(item, status).await;
        }
        let again = match &lookup {
            Lookup::Found {
                arr, owner, job, ..
            } if !owner.replaced()
                && settings.auto_repair
                && (self.eligible)(arr)
                && self.arr.borrow().contains(arr) =>
            {
                self.search_again((item, &claims), status, arr, owner, *job, writing)
                    .await?
            }
            _ => Again::No,
        };
        match (again, lookup) {
            (Again::Searched, _) => return Ok(()),
            (Again::Deferred(until), _) => next.next_check = Some(until),
            (
                _,
                Lookup::Found {
                    arr,
                    owner,
                    other_replacements,
                    ..
                },
            ) if owner.replaced() => {
                // A file imported while the attempt still waited for the Arr's grab is
                // linked now, so its outcome is known. A history the Arr could not give
                // now is read again in an hour; until then the file stays hidden, so its
                // outcome is not lost with it.
                let mut replaced_by = Vec::new();
                for (instance, file) in std::iter::once((&arr, owner.as_ref()))
                    .chain(other_replacements.iter().map(|(a, o)| (a, o)))
                {
                    match self.end_grab_wait(item, instance, file, writing).await? {
                        GrabWait::Linked(attempt) => {
                            self.db.requested_replacement(attempt, now).await?;
                        }
                        GrabWait::Unread(error) if error.is_transient() => {
                            tracing::debug!(target: TARGET, path = %item.path, arr = %instance.name, "deleting the replaced file waits for the Arr's history");
                            return self.postpone_lookup(item, status).await;
                        }
                        GrabWait::Unread(_) | GrabWait::Unknown => {}
                    }
                    replaced_by.push(instance.id);
                }
                // Every linked successor reports before the file goes, also one whose
                // report an earlier step or its webhook did not finish after the link.
                self.report_successors(item).await?;

                let message = if self.db.replacement_linked(item.id).await? {
                    format!("{} imported a replacement", arr.name)
                } else {
                    format!("{} imported a replacement; its health is unknown", arr.name)
                };
                let check = history_row(item, HealthResult::Missing, Repair::Replaced, &message);
                if self
                    .finish_delete(
                        item,
                        status,
                        &check,
                        (&instances, claims),
                        Some(&replaced_by),
                    )
                    .await?
                {
                    tracing::info!(target: TARGET, path = %item.path, arr = %arr.name, "replacement imported and broken file removed");
                }
                return Ok(());
            }
            // An Arr that could not be asked is asked again in an hour, whichever call
            // failed. So is a fallback that started: the wait running out does not end
            // the repair under it, as its delete may have gone through, and giving up
            // would leave the Arr without the file and without a search.
            (Again::Pending, _)
            | (
                _,
                Lookup::Failed {
                    transient: true, ..
                },
            ) => {}
            _ if status.hidden_until.is_some_and(|t| now >= t) => {
                let exhausted = status.repair_attempts >= REPAIR_BUDGET;
                if exhausted && !(self.par2 && settings.auto_repair) {
                    return self
                        .give_up(
                            item,
                            status,
                            "no replacement arrived after repeated requests",
                        )
                        .await;
                }
                self.record(
                    item,
                    HealthResult::Missing,
                    Repair::None,
                    if exhausted {
                        "no replacement arrived after repeated requests; checking PAR2 repair"
                    } else {
                        "no replacement arrived in time; asking again"
                    },
                )
                .await?;
                next.state = HealthState::Repairing;
                next.next_check = Some(now);
                next.hidden_until = None;
            }
            _ => {}
        }
        // Rechecks wait until the file is visible again.
        self.db.set_health(item.id, &next, Recheck::None).await?;
        Ok(())
    }

    /// When the replacement the Arr accepted for hidden `item` has since failed, deletes
    /// the file in the Arr and searches, the fallback the request would have taken had the
    /// Arr found nothing. The same attempt, so it spends no budget. A fallback whose search
    /// may not have reached the Arr is finished first, and stays pending while the search
    /// limit holds it. An Arr call that fails for now is tried again at the next look.
    async fn search_again(
        &self,
        (item, claims): (&Item, &[ArrClaim]),
        status: HealthStatus,
        arr: &Arr,
        owner: &arr::Owner,
        job: Option<JobId>,
        writing: &mut Writing,
    ) -> Result<Again, Error> {
        let Some(hidden_until) = status.hidden_until else {
            return Ok(Again::No);
        };
        let pending = self.db.pending_fallback(item.id, arr.id).await?;
        let defer = || self.arr_delay(arr, item, status);
        if let Some(until) = defer() {
            return Ok(Again::Deferred(until));
        }
        if self.db.item_remap_pending(item.id).await? {
            return Ok(Again::Pending);
        }
        let job = job.map(|j| j.to_string());
        if let Some(attempt) = pending {
            let finished = self
                .finish_fallback(
                    (item, claims),
                    status,
                    arr,
                    owner,
                    job.as_deref(),
                    attempt,
                    writing,
                )
                .await?;
            return match finished {
                Fallback::Sent(attempt) => {
                    self.searched_again(item, status, arr, attempt).await?;
                    Ok(Again::Searched)
                }
                // Its delete needs room, so nothing was sent; the file waits (§7.1).
                Fallback::Deferred(until) => Ok(Again::Deferred(until)),
                Fallback::Capped(_) => {
                    tracing::info!(target: TARGET, path = %item.path, arr = %arr.name, "replacement limit reached; not searching again");
                    Ok(Again::No)
                }
                Fallback::SearchLimited => {
                    tracing::info!(target: TARGET, path = %item.path, arr = %arr.name, "search limit reached; searching again waits");
                    Ok(Again::Pending)
                }
                Fallback::Failed(error) => {
                    tracing::warn!(target: TARGET, path = %item.path, arr = %arr.name, reason = %error, "could not search again after a failed replacement");
                    Ok(Again::retry(&error))
                }
            };
        }
        // The Arr's search may grab during the wait before hiding; its clock may drift.
        let wait_ms = i64::try_from(self.arr_wait.as_millis()).unwrap_or(i64::MAX);
        let since = hidden_until
            .saturating_sub(HIDDEN_WAIT_MS)
            .saturating_sub(wait_ms)
            .saturating_sub(GRAB_SLACK_MS);
        // Every read, the session's included, is done before anything is charged.
        let failed = arr::replacement_failed(&self.http, arr, job.as_deref(), owner, since);
        let failed = self.released(writing, failed).await;
        if self.db.item_claims(item.id).await? != claims {
            return Ok(Again::Pending);
        }
        let failed = match failed {
            Ok(Some(failed)) => failed,
            Ok(None) => return Ok(Again::No),
            Err(error) => {
                tracing::debug!(target: TARGET, path = %item.path, arr = %arr.name, reason = %error, "could not tell whether the replacement failed");
                return Ok(Again::retry(&error));
            }
        };
        let (kind, ids) = owner.searches();
        // Deleting is destructive. It continues the attempt that hid the file, which
        // charged nothing when the Arr had queued that replacement by itself; media the
        // file covers that the attempt has not charged needs room first (§7.4), or the
        // user's unused grant.
        let requested = hidden_until.saturating_sub(HIDDEN_WAIT_MS);
        // The search limit is part of the same decision.
        let prior = self
            .db
            .hiding_replacement(item.id, arr.id, requested)
            .await?;
        let admission = self
            .db
            .admit_repair(item, arr.id, kind, ids, RepairStep::Fallback(prior), defer)
            .await?;
        let attempt = match self
            .send_fallback(writing, &failed, admission, defer)
            .await?
        {
            Fallback::Sent(attempt) => attempt,
            Fallback::Deferred(until) => return Ok(Again::Deferred(until)),
            Fallback::Capped(_) => {
                tracing::info!(target: TARGET, path = %item.path, arr = %arr.name, "replacement limit reached; not searching again");
                return Ok(Again::No);
            }
            Fallback::SearchLimited => {
                tracing::info!(target: TARGET, path = %item.path, arr = %arr.name, "search limit reached; searching again waits");
                return Ok(Again::No);
            }
            Fallback::Failed(error) => {
                tracing::warn!(target: TARGET, path = %item.path, arr = %arr.name, reason = %error, "could not search again after a failed replacement");
                return Ok(Again::retry(&error));
            }
        };
        tracing::info!(target: TARGET, path = %item.path, arr = %arr.name, "replacement failed; deleted the file in the Arr and searching again");
        self.searched_again(item, status, arr, attempt).await?;
        Ok(Again::Searched)
    }

    /// Records that hidden `item` is searched again through `arr` as `attempt`, and
    /// restarts its wait.
    async fn searched_again(
        &self,
        item: &Item,
        status: HealthStatus,
        arr: &Arr,
        attempt: uuid::Uuid,
    ) -> Result<(), Error> {
        let now = now_ms();
        let message = format!("{}'s replacement failed; searching again", arr.name);
        let check = history_row(
            item,
            HealthResult::Missing,
            Repair::ReplacementRequested,
            &message,
        );
        let next = HealthStatus {
            next_check: Some(now + HOUR_MS),
            hidden_until: Some(now + HIDDEN_WAIT_MS),
            ..status
        };
        let finish = Finish {
            check: Some(&check),
            replaced: Some((attempt, now)),
            ..Finish::default()
        };
        // Rechecks wait until the file is visible again.
        self.finish(item, &next, Recheck::None, Recheck::None, finish)
            .await?;
        Ok(())
    }

    /// Retry the lookup without consuming a repair attempt or overwriting a newer request.
    async fn postpone_lookup(&self, item: &Item, status: HealthStatus) -> Result<(), Error> {
        self.db
            .postpone_health(item.id, now_ms() + ARR_RETRY_MS, status.repair_request)
            .await?;
        Ok(())
    }

    /// Only an unchanged set of claims disproved by this lookup can retire.
    async fn finish_delete(
        &self,
        item: &Item,
        status: HealthStatus,
        check: &infinidysk_db::HealthCheck,
        (instances, claims): (&[Arr], Vec<ArrClaim>),
        replaced_by: Option<&[uuid::Uuid]>,
    ) -> Result<bool, Error> {
        use infinidysk_db::CheckedDelete;
        let Some(guard) = (self.guard_deletion)(instances) else {
            self.postpone_lookup(item, status).await?;
            return Ok(false);
        };
        // A check in flight must not end an otherwise successful repair.
        if let Some(Lookup::Failed { message, transient }) = self.category_fallback(item) {
            drop(guard);
            if !transient && status.repair_attempts >= REPAIR_BUDGET {
                self.budget_spent(item, status).await?;
            } else {
                self.retry(item, status, &message, transient).await?;
            }
            return Ok(false);
        }
        let safe = || {
            *self.arr.borrow() == instances
                && self.category_fallback(item).is_none()
                && claims.iter().all(|c| {
                    instances.iter().any(|a| {
                        a.id == c.instance
                            && a.profile.repairs()
                            && (self.eligible)(a)
                            && replaced_by.is_none_or(|ids| ids.contains(&a.id))
                    })
                })
        };
        let result = if safe() {
            self.db
                .delete_checked(check, status.state, status.repair_request, &claims, || {
                    self.playback_retry(item, status)
                        .or_else(|| (!safe()).then(|| now_ms() + HOUR_MS))
                })
                .await?
        } else {
            CheckedDelete::Protected
        };
        drop(guard);
        if result == CheckedDelete::Protected {
            // A late move invalidates both unowned and replacement decisions.
            if self.db.item_claims(item.id).await? == claims {
                self.give_up(item, status, "an Arr may still use this file")
                    .await?;
            } else {
                self.postpone_lookup(item, status).await?;
            }
        }
        Ok(result == CheckedDelete::Deleted)
    }

    /// Finds the Arr instance and media that imported this item.
    async fn owner(&self, item: &Item, configured: &[Arr]) -> Result<Lookup, Error> {
        // `/content/<category>/<job>/<file…>`; the Arr saw it under `<category>/<job>/<file…>`.
        let Some(dropped) = item.path.strip_prefix("/content") else {
            return Ok(Lookup::Unowned("not part of a download".to_owned()));
        };
        let folder = dropped
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap_or_default();
        // A video handed off as a STRM was imported under `<stem>.strm` or `<name>.strm`.
        let mut dropped = vec![dropped.to_owned()];
        if media::is_video(&item.name) {
            if let Some((stem, _)) = dropped[0].rsplit_once('.') {
                dropped.push(format!("{stem}.strm"));
            }
            dropped.push(format!("{}.strm", dropped[0]));
        }
        let job_dir: String = item.path.split_inclusive('/').take(4).collect();
        let job_dir = job_dir.trim_end_matches('/');
        let stamped = self.db.job_at(job_dir).await?;
        // Files carried over from another install may know their download only from an Arr.
        let recorded_jobs = match stamped {
            Some(_) => Vec::new(),
            None => self.db.owner_jobs(item.id).await?,
        };
        let recorded = self.db.owner_instances(item.id).await?;
        let (mut instances, skipped): (Vec<Arr>, Vec<Arr>) = configured
            .iter()
            .filter(|a| a.profile.repairs() || recorded.contains(&a.id))
            .cloned()
            .partition(|a| a.profile.repairs() && (self.eligible)(a));
        let dir_name = job_dir.rsplit('/').next().unwrap_or_default();
        // Instances whose webhook told us they own it go first.
        instances.sort_by_key(|a| !recorded.contains(&a.id));
        let (mut failures, mut transient) = (Vec::new(), true);
        let mut replacement = None;
        for instance in instances {
            let job = stamped.clone().or_else(|| {
                let own = recorded_jobs.iter().find(|(i, _)| *i == instance.id);
                own.or_else(|| recorded_jobs.first())
                    .map(|&(_, job)| (job, dir_name.to_owned()))
            });
            let recorded_file = self.db.owner_file(instance.id, item.id).await?;
            let found = match &job {
                Some((job, _)) => {
                    let job_id = job.to_string();
                    arr::owner(&self.http, &instance, &job_id, &dropped, recorded_file).await
                }
                None => Ok(None),
            };
            // Without the download in its history, the file id we recorded names the media.
            let found = match (found, recorded_file) {
                (Ok(None), Some(file)) => arr::owner_of_file(&self.http, &instance, file).await,
                (found, _) => found,
            };
            match found {
                Ok(Some(owner)) => {
                    let replaced = owner.replaced();
                    if replaced
                        && let Some(Lookup::Found {
                            other_replacements, ..
                        }) = &mut replacement
                    {
                        other_replacements.push((instance, owner));
                        continue;
                    }
                    let (job, job_name) = job.unzip();
                    let found = Lookup::Found {
                        arr: instance,
                        owner: Box::new(owner),
                        other_replacements: Vec::new(),
                        job,
                        job_name: job_name.unwrap_or_else(|| dir_name.to_owned()),
                    };
                    // Another Arr may still need the original even without a
                    // recorded claim. Only a complete lookup can retire it.
                    if !replaced {
                        return Ok(found);
                    }
                    replacement = Some(found);
                }
                Ok(None) => {}
                Err(error) => {
                    transient &= error.is_transient();
                    failures.push(format!("{}: {error}", instance.name));
                }
            }
        }
        // A peer skipped during discovery may still have import history,
        // even if a link-only Arr owns the file or shares its category.
        // Keep permanent discovery failures on the normal repair budget.
        for arr in skipped.iter().filter(|a| a.profile.repairs()) {
            if let crate::CategoryMatch::Failed(reason) = (self.category_owner)(arr, folder)
                && !(self.eligible)(arr)
            {
                failures.push(format!("{} discovery failed: {reason}", arr.name));
                transient = false;
                continue;
            }
            return Ok(Lookup::Failed {
                message: format!("waiting to check {} import history", arr.name),
                transient: true,
            });
        }
        if !failures.is_empty() {
            return Ok(Lookup::Failed {
                message: failures.join("; "),
                transient,
            });
        }
        if let Some(found) = replacement {
            return Ok(found);
        }
        if let Some(arr) = skipped.iter().find(|a| recorded.contains(&a.id)) {
            return Ok(Lookup::Unrepairable(format!(
                "{} owns it but cannot be asked for a replacement",
                arr.name
            )));
        }
        if let Some(result) = self.category_fallback(item) {
            return Ok(result);
        }
        if configured.is_empty() {
            return Ok(Lookup::Unowned(
                "no Arr instance is configured to replace it".to_owned(),
            ));
        }
        if stamped.is_none() && recorded_jobs.is_empty() {
            // The owner backfill may still adopt it.
            let backfilled = self.db.config().await?;
            if !backfilled.iter().any(|(k, _)| k == BACKFILLED_KEY) {
                return Ok(Lookup::Failed {
                    message: "waiting for the Arrs to report which files they imported".to_owned(),
                    transient: true,
                });
            }
            return Ok(Lookup::Unowned(
                "the download it came from is unknown".to_owned(),
            ));
        }
        Ok(Lookup::Unowned(
            "no Arr instance imported this file".to_owned(),
        ))
    }

    /// Protect a download before its webhook or when the library is not mounted.
    /// This fallback never records an import.
    fn category_fallback(&self, item: &Item) -> Option<Lookup> {
        let folder = item.path.strip_prefix("/content/")?.split_once('/')?.0;
        let mut failure = None;
        for arr in self
            .arr
            .borrow()
            .iter()
            .filter(|a| a.profile.link_only() || !(self.eligible)(a))
        {
            match (self.category_owner)(arr, folder) {
                crate::CategoryMatch::Owned => {
                    return Some(Lookup::Unrepairable(format!(
                        "{} uses this category but cannot be asked for a replacement",
                        arr.name
                    )));
                }
                crate::CategoryMatch::Other => {}
                crate::CategoryMatch::Pending => {
                    failure.get_or_insert_with(|| Lookup::Failed {
                        message: format!("waiting to check {} category ownership", arr.name),
                        // A link-only HolyArrs lookup cannot initiate replacement.
                        // Give it the bounded backoff and local PAR2 fallback.
                        transient: arr.profile != arr::Profile::HolyArrs,
                    });
                }
                crate::CategoryMatch::Failed(reason) => {
                    failure = Some(Lookup::Failed {
                        message: format!("{} discovery failed: {reason}", arr.name),
                        transient: false,
                    });
                }
            }
        }
        failure
    }

    /// Remembers the release so the queue refuses it if the Arr grabs it again.
    async fn reject(&self, item: &Item, job_name: &str) -> Result<(), Error> {
        let ids: Vec<String> = match self.meta(item).await? {
            Some((_, FileMeta::Nzb(f))) => f
                .segments
                .items
                .into_iter()
                .take(REJECT_IDS)
                .map(|s| s.id)
                .collect(),
            Some((_, meta @ (FileMeta::Multipart(_) | FileMeta::Sliced(_)))) => {
                // Each volume's first article, which the queue compares.
                let parts = meta.file_parts();
                let firsts = parts.iter().filter_map(|p| p.segments.items.first());
                let rest = parts.iter().flat_map(|p| &p.segments.items);
                firsts
                    .chain(rest)
                    .take(REJECT_IDS)
                    .map(|s| s.id.clone())
                    .collect()
            }
            None => Vec::new(),
        };
        let ids: Vec<&str> = ids
            .iter()
            .map(String::as_str)
            .filter(|id| !id.is_empty())
            .collect();
        let now = now_ms();
        self.db
            .reject_release(job_name, &ids, now, now + REJECT_FOR_MS)
            .await?;
        Ok(())
    }

    /// The NZB and generation that omitted placeholders in `meta` read from; `None` when
    /// the item's metadata or NZB was replaced while reading.
    pub(super) async fn omitted_source(
        &self,
        item: &Item,
        metadata: BlobId,
        meta: &FileMeta,
    ) -> Result<Option<Option<(BlobId, i64)>>, Error> {
        if !self.db.may_have_repairs() || !meta.has_placeholders() {
            return Ok(Some(None));
        }
        let Some(nzb) = item.nzb_blob else {
            return Ok(Some(None));
        };
        let Some((generation, raw)) = self.db.repair_metadata(item.id, metadata, nzb).await? else {
            return Ok(None);
        };
        if blob::decode_meta(&raw)? != *meta {
            return Ok(None);
        }
        Ok(Some(Some((nzb, generation))))
    }
}

/// How [`Health::end_grab_wait`] ended.
enum GrabWait {
    /// The waiting attempt is linked to the file of the download the Arr names.
    Linked(uuid::Uuid),
    /// No attempt waits, or the Arr does not name the download.
    Unknown,
    /// The Arr's history could not be read; the attempt still waits.
    Unread(arr::Error),
}

impl GrabWait {
    /// The attempt the wait linked, if it did.
    const fn linked(&self) -> Option<uuid::Uuid> {
        match self {
            Self::Linked(attempt) => Some(*attempt),
            Self::Unknown | Self::Unread(_) => None,
        }
    }
}

/// What a repair does after its reads: ask the Arr as planned, or wait for the
/// replacement it already has.
enum Next {
    /// The Arr has no replacement queued for the accepted wait; the hidden look goes on.
    Resume,
    Ask(arr::Plan),
    Underway(arr::Underway),
}

/// How a repair's calls after its admission ended.
enum Asked {
    Deferred(i64),
    /// The Arr's own search grabbed or queued a replacement.
    Grabbed(arr::Grabbed),
    /// The file was deleted in the Arr and searched, as this attempt.
    Deleted(uuid::Uuid),
    /// A failed write or a limit stopped the repair before its delete.
    Stopped,
}

/// What [`Health::search_again`] did for a hidden file.
enum Again {
    Deferred(i64),
    /// It searched again, and wrote the file's state.
    Searched,
    /// It could not tell or could not finish, and looks again in an hour: the Arr was
    /// unavailable for one of its calls, or a fallback that started waits for the search
    /// limit or for the file to close. The file's wait running out does not end the
    /// repair meanwhile: the replacement may have failed, or the fallback's delete may
    /// have gone through.
    Pending,
    /// Nothing to do.
    No,
}

impl Again {
    /// After a failed Arr call: pending while a retry can help.
    fn retry(error: &arr::Error) -> Self {
        if error.is_transient() {
            Self::Pending
        } else {
            Self::No
        }
    }
}

/// How [`Health::finish_fallback`] ended.
enum Fallback {
    Deferred(i64),
    /// The search reached the Arr, or the Arr already searches; as this attempt.
    Sent(uuid::Uuid),
    /// Its delete needed room past the replacement limit; allowed from this time on.
    Capped(i64),
    SearchLimited,
    Failed(arr::Error),
}

/// Why a repair stopped at the per-media replacement limit; `until` is when the next
/// automatic attempt is allowed (Unix ms).
fn capped(until: i64) -> String {
    let days = REPLACEMENT_WINDOW_MS / DAY_MS;
    let when = jiff::Timestamp::from_millisecond(until).map_or_else(
        |_| until.to_string(),
        |t| t.strftime("%Y-%m-%d %H:%M UTC").to_string(),
    );
    format!(
        "{REPLACEMENT_LIMIT} automatic replacements in {days} days; the next automatic one \
         is allowed after {when}. Try another replacement allows one more now"
    )
}

/// Adds the outcome of `successor`'s health check to the history of each file it replaced
/// that has none yet. `result` is `Missing` or `Damaged` once its damage is confirmed.
async fn report_replacement(db: &Db, successor: &Item, result: HealthResult) -> Result<(), Error> {
    let message = |result| replacement_message(&successor.path, result);
    db.report_replacement(successor.id, result, message, now_ms())
        .await?;
    Ok(())
}

/// The history message of replacement `path`'s check outcome `result`. The verdict comes
/// before the path, so a row cut to its width still shows it. Rows written before this
/// order keep their old text.
pub(super) fn replacement_message(path: &str, result: HealthResult) -> String {
    let outcome = match result {
        HealthResult::Healthy => "passed its sampled health check",
        HealthResult::Degraded => "passed its sampled health check with playable damage",
        _ => "failed its health check",
    };
    format!("Replacement {outcome}: {path}")
}

/// Links `successor`, which Arr `instance` imported from `download` for media `ids` of
/// `kind`, to the files recent automatic replacements of that media removed, and reports
/// its first conclusive health check if one already ran. Safe to repeat: a retried
/// delivery finishes a report an earlier one did not.
pub async fn replacement_imported(
    db: &Db,
    instance: uuid::Uuid,
    kind: &str,
    ids: &[i64],
    successor: ItemId,
    download: &str,
) -> Result<(), Error> {
    // ponytail: an album or book has several files and repairs are counted per album or
    // book, so its id cannot tell which file replaced which; their outcome stays unknown.
    // Linking them needs the replaced file's track or part recorded with the attempt.
    if matches!(kind, "album" | "book") {
        return Ok(());
    }
    let Some(item) = db.item(successor).await? else {
        return Ok(());
    };
    // The file's own creation time, not this delivery's: a webhook delivered again later
    // must not link attempts that started after the file arrived.
    db.link_replacement(instance, kind, ids, successor, item.created_at, download)
        .await?;
    // Read after the link commits: a check that ran before it found nothing to report to.
    // The kept result is the check's own, never a state the user caused, and each outcome
    // is claimed once, so both may report.
    match db.replacement_result(successor).await? {
        Some(result) => report_replacement(db, &item, result).await,
        None => Ok(()),
    }
}
