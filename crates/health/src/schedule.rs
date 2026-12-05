//! Scheduling: the worker loop that picks due work, the requests that queue a check, a
//! repair or a media analysis, and the cadence of routine checks.

use std::panic::AssertUnwindSafe;
use std::sync::PoisonError;
use std::time::Duration;

use futures_util::FutureExt as _;
use infinidysk_core::{ItemId, media};
use infinidysk_db::{
    Guarded, HealthState, HealthStatus, Item, MediaProbe, ProbeAttempt, ProbeOutcome, Recheck,
    UserAction, now_ms, replacements::REPLACEMENT_WINDOW_MS,
};

use crate::{Analysis, Analyzer, DAY_MS, Error, HOUR_MS, Health, TARGET, Writing, check};

/// Lets the mount and the first streams settle before checks compete for connections.
const STARTUP_DELAY: Duration = Duration::from_secs(20);
const IDLE_POLL: Duration = Duration::from_secs(60);
const CADENCE_CAP_MS: i64 = 90 * DAY_MS;
const RETENTION_MS: i64 = 30 * DAY_MS;

impl Health {
    pub async fn run(&self) {
        tokio::time::sleep(STARTUP_DELAY).await;
        // Checked every turn, so a steady stream of due work cannot hold it off.
        let mut reconcile_at = tokio::time::Instant::now();
        loop {
            if tokio::time::Instant::now() >= reconcile_at {
                self.forget_deleted().await;
                reconcile_at = tokio::time::Instant::now() + IDLE_POLL;
            }
            match self.step().await {
                Ok(true) => {}
                Ok(false) => {
                    self.housekeep().await;
                    let woken = self.wake.notified();
                    let _ = tokio::time::timeout(IDLE_POLL, woken).await;
                }
                Err(error) => {
                    tracing::warn!(target: TARGET, reason = %error, "health work failed");
                    tokio::time::sleep(IDLE_POLL).await;
                }
            }
        }
    }

    /// Drops the inconclusive streaks of items deleted since they were recorded. Item ids
    /// are never reused, so a missing item is gone for good.
    async fn forget_deleted(&self) {
        let ids: Vec<ItemId> = self
            .inconclusive
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect();
        let mut gone = Vec::new();
        for id in ids {
            match self.db.item(id).await {
                Ok(Some(_)) => {}
                Ok(None) => gone.push(id),
                Err(error) => {
                    tracing::warn!(target: TARGET, reason = %error, "could not check health bookkeeping against the library");
                    return;
                }
            }
        }
        if gone.is_empty() {
            return;
        }
        let mut inconclusive = self
            .inconclusive
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for id in &gone {
            inconclusive.remove(id);
        }
    }

    async fn housekeep(&self) {
        let _writing = self.db.write_permit().await;
        let now = now_ms();
        if let Err(error) = self.db.prune_health_checks(now - RETENTION_MS).await {
            tracing::warn!(target: TARGET, reason = %error, "could not prune health check results");
        }
        if let Err(error) = self.db.prune_rejected_releases(now).await {
            tracing::warn!(target: TARGET, reason = %error, "could not prune rejected releases");
        }
        let kept = RETENTION_MS.max(REPLACEMENT_WINDOW_MS);
        if let Err(error) = self.db.prune_replacements(now - kept).await {
            tracing::warn!(target: TARGET, reason = %error, "could not prune replacement attempts");
        }
    }

    /// Does the most urgent due piece of health work; `false` when none is due or an
    /// import is running, which gets the connections first.
    pub async fn step(&self) -> Result<bool, Error> {
        if (self.importing)() {
            return Ok(false);
        }
        let mut writing = Some(self.db.write_permit().await);
        if let Some(analyzer) = &self.analyzer
            && !(self.streaming)()
            && let Some((item, requested)) = self.db.next_media_probe().await?
        {
            self.analyze(analyzer, item, requested, &mut writing)
                .await?;
            return Ok(true);
        }
        let settings = *self.settings.borrow();
        let Some((item, status)) = self
            .db
            .due_health_work(now_ms(), settings.enabled, 1)
            .await?
            .pop()
        else {
            return Ok(false);
        };
        let request = status.repair_request;
        let work = async {
            match status.state {
                HealthState::Repairing => self.repair(&item, status, &settings, &mut writing).await,
                HealthState::Hidden => self.reconcile(&item, status, &settings, &mut writing).await,
                _ if !media::is_checkable(&item.name) => {
                    let ignored = HealthStatus {
                        state: HealthState::Ignored,
                        next_check: None,
                        ..status
                    };
                    // Not written when the user asked for a repair meanwhile; it runs next.
                    self.db
                        .set_health(item.id, &ignored, status.recheck)
                        .await?;
                    Ok(())
                }
                _ => self.check(&item, status, &settings, &mut writing).await,
            }
        };
        // One file's failure must not keep it first in line and starve the rest.
        let reason = match AssertUnwindSafe(work).catch_unwind().await {
            Ok(Ok(())) => return Ok(true),
            Ok(Err(error)) => {
                std::iter::successors(Some(&error as &dyn std::error::Error), |e| e.source())
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(": ")
            }
            Err(panic) => panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_owned()),
        };
        tracing::warn!(target: TARGET, item = %item.id, path = %item.path, reason = %reason, "health work on a file failed; retrying in an hour");
        // A panic during network work leaves `writing` released.
        drop(writing);
        let _writing = self.db.write_permit().await;
        // A repair the user asked for since the step read the file stays due.
        self.db
            .postpone_health(item.id, now_ms() + HOUR_MS, request)
            .await?;
        Ok(true)
    }

    /// The next `limit` files with health work, in the order [`Self::step`] takes them.
    pub async fn schedule(
        &self,
        limit: i64,
    ) -> Result<Vec<(Item, HealthStatus)>, infinidysk_db::Error> {
        let routine = self.settings.borrow().enabled;
        self.db.health_schedule(now_ms(), routine, limit).await
    }

    /// Asks for a check of `id` soon; an `action_needed` file starts over as unchecked, as
    /// [`Self::recheck_action_needed`] starts it, without recording the request (an earlier
    /// one from the Health page is cleared). `false` if there is no such file.
    pub async fn request_check(&self, id: ItemId) -> Result<bool, Error> {
        let Some((_, status)) = self.db.health(id).await? else {
            return Ok(false);
        };
        if status.state == HealthState::ActionNeeded {
            // The restart queues the check itself; asking again could make the file due
            // twice. A file that left the state meanwhile still gets the check below.
            match self.db.restart_action_needed(id, None).await? {
                Guarded::Applied => {
                    self.wake.notify_one();
                    return Ok(true);
                }
                Guarded::NotFound => return Ok(false),
                Guarded::LeftState => {}
            }
        }
        self.db.request_recheck(id, Recheck::User).await?;
        self.wake.notify_one();
        Ok(true)
    }

    /// Starts a repair of `id` now, whatever its checks found. It may ask the Arr for one
    /// replacement past the per-media limit (§7.4); the file's repair budget still
    /// applies. `false` if there is no such file.
    pub async fn request_repair(&self, id: ItemId) -> Result<bool, Error> {
        let found = self.db.request_repair(id, now_ms()).await?;
        if found {
            self.wake.notify_one();
        }
        Ok(found)
    }

    /// Starts `id` over as unchecked, its repair budget reset and a check due soon, as
    /// [`Self::request_check`] does for a file that needs action, only while it still does.
    pub async fn recheck_action_needed(&self, id: ItemId) -> Result<Guarded, Error> {
        let done = self
            .db
            .restart_action_needed(id, Some(UserAction::Recheck))
            .await?;
        if done == Guarded::Applied {
            self.wake.notify_one();
        }
        Ok(done)
    }

    /// [`Self::request_repair`] only while `id` still needs action.
    pub async fn repair_action_needed(&self, id: ItemId) -> Result<Guarded, Error> {
        let done = self
            .db
            .request_repair_in_state(id, now_ms(), HealthState::ActionNeeded)
            .await?;
        if done == Guarded::Applied {
            self.wake.notify_one();
        }
        Ok(done)
    }

    /// Asks for a media analysis of `id` soon. `false` if there is no such file.
    pub async fn request_analysis(&self, id: ItemId) -> Result<bool, Error> {
        let accepted = self.db.request_media_probe(id, now_ms()).await?;
        if accepted {
            self.wake.notify_one();
        }
        Ok(accepted)
    }

    async fn analyze(
        &self,
        analyzer: &Analyzer,
        item: Item,
        requested: i64,
        writing: &mut Writing,
    ) -> Result<(), Error> {
        let (id, path) = (item.id, item.path.clone());
        let (outcome, reason, info) = match self.released(writing, analyzer(item)).await {
            Analysis::Preempted => {
                tracing::debug!(target: TARGET, path = %path, "media analysis yielded to foreground work");
                return Ok(());
            }
            Analysis::Discovered(info) => (ProbeOutcome::Discovered, None, Some(info)),
            Analysis::NoStreams => (
                ProbeOutcome::NoStreams,
                Some("no audio or video stream".to_owned()),
                None,
            ),
            Analysis::Unsupported(reason) => (ProbeOutcome::Unsupported, Some(reason), None),
            Analysis::Inconclusive(reason) => {
                tracing::debug!(target: TARGET, path = %path, reason = %reason, "media analysis inconclusive");
                (ProbeOutcome::Inconclusive, Some(reason), None)
            }
        };
        let attempt = ProbeAttempt {
            at: now_ms(),
            outcome,
            reason: reason.as_deref(),
            info: info.as_deref(),
        };
        Ok(self.db.finish_media_probe(id, requested, &attempt).await?)
    }
}

/// Whether a good file should be analyzed: metadata is missing and no attempt is pending
/// or found a lasting answer.
// ponytail: analysis runs once per file; re-analysis is a user action.
pub(super) const fn wants_analysis(probe: &MediaProbe) -> bool {
    probe.info.is_none()
        && probe.requested_at.is_none()
        && !matches!(
            probe.outcome,
            Some(ProbeOutcome::NoStreams | ProbeOutcome::Unsupported)
        )
}

/// When a good file is next checked: after as long again as it has been posted (Unix ms),
/// at least an hour and at most 90 days, ±10 %.
pub(super) fn cadence(posted: i64, now: i64) -> i64 {
    let age = (now - posted).clamp(HOUR_MS, CADENCE_CAP_MS);
    let jitter = check::random_below((age / 5).cast_unsigned()).cast_signed() - age / 10;
    now + age + jitter
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use infinidysk_core::ItemKind;
    use infinidysk_db::Db;
    use infinidysk_nntp::Client;
    use tokio::sync::watch;

    use super::*;
    use crate::Settings;

    // Compile-time guard: borrowed iterators in `stream::iter` once made this future `!Send`.
    #[allow(dead_code, reason = "only needs to type-check")]
    fn run_is_spawnable(health: Arc<Health>) {
        tokio::spawn(async move { health.run().await });
    }

    #[tokio::test]
    async fn deleted_items_leave_no_health_bookkeeping() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let kept = Item::child(&content, "kept.mkv", ItemKind::NzbFile).unwrap();
        let gone = Item::child(&content, "gone.mkv", ItemKind::NzbFile).unwrap();
        db.insert(&[kept.clone(), gone.clone()], &[]).await.unwrap();
        db.delete_item(gone.id).await.unwrap();
        let (_arr, arr) = watch::channel(Vec::new());
        let (_settings, settings) = watch::channel(Settings::default());
        let health = Health::new(db, Arc::new(Client::new([])), arr, settings).unwrap();
        for id in [kept.id, gone.id] {
            health.inconclusive.lock().unwrap().insert(id, 1);
        }

        health.forget_deleted().await;

        let inconclusive: Vec<ItemId> = health
            .inconclusive
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();
        assert_eq!(inconclusive, [kept.id]);
        assert!(!health.request_analysis(gone.id).await.unwrap());
        assert!(health.request_analysis(kept.id).await.unwrap());
    }

    #[test]
    fn cadence_follows_age_within_jitter() {
        let now = 400 * DAY_MS;
        let next = cadence(now - 10 * DAY_MS, now) - now;
        assert!((9 * DAY_MS..=11 * DAY_MS).contains(&next));
        assert!(cadence(0, now) - now <= CADENCE_CAP_MS * 11 / 10);
        assert!(cadence(now, now) - now >= HOUR_MS * 9 / 10);
    }
}
