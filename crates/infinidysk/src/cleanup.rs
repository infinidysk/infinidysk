//! The daily cleanup (import policy §8, §9, §10.4): forgets expired history,
//! deletes NZBs past their retention window, reconciles with each Arr's library and
//! removes handed-off STRM files no Arr imported. Downloads always stay.

use std::sync::Arc;
use std::time::Duration;

use infinidysk_arr::Arr;
use infinidysk_db::{Db, now_ms};
use infinidysk_queue::Queue;
use tokio::sync::{RwLock, watch};
use tokio::time::Instant;
use tracing::{info, warn};
use uuid::Uuid;

use crate::arr::Discovery;
use crate::config::ConfigStore;
use crate::handoff::Writer;

const FAILED_HISTORY_MS: i64 = 30 * DAY_MS;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const RETRY: Duration = Duration::from_hours(1);
const REPEAT_RETRY: Duration = Duration::from_hours(4);
/// When the last full run finished, so a restart does not run it again early.
const LAST_KEY: &str = "cleanup.last_run";

/// Runs when due, then daily. Only NZB expiry also runs on settings saves.
pub async fn run(
    db: Db,
    config: Arc<RwLock<ConfigStore>>,
    mut history_days: watch::Receiver<Option<u32>>,
    discovery: Arc<Discovery>,
    arrs: watch::Receiver<Vec<Arr>>,
    handoff: Arc<Writer>,
    queue: Arc<Queue>,
) {
    let mut last = match db.config().await {
        Ok(config) => config
            .iter()
            .find(|(k, _)| k == LAST_KEY)
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0),
        Err(error) => {
            warn!(reason = %error, "could not read when cleanup last ran");
            0
        }
    };
    // Retry failed reconciliations after one hour, then every four hours.
    let mut retry = Vec::new();
    // Requested runs outside the daily retry list cannot complete the backfill.
    let mut retry_asked: Vec<Uuid> = Vec::new();
    let mut retry_at = RetryClock::default();
    loop {
        let wait = last + DAY_MS - now_ms();
        if wait <= 0 {
            // Sample once per run without taking the settings lock under a write permit.
            let clients = config.read().await.settings().torrents.clients.clone();
            let logins: Vec<Uuid> = clients.iter().map(|client| client.id).collect();
            let writing = db.write_permit().await;
            let days = *history_days.borrow();
            daily(&db, &logins, days).await;
            drop(writing);
            let enabled = arrs.borrow().clone();
            // Takes a permit around each of its writes: an Arr can take long to answer.
            retry = discovery.reconcile(enabled).await;
            retry_asked.clear();
            retry_at.restart();
            let writing = db.write_permit().await;
            handoff.sweep(&db).await;
            drop(writing);
            if let Err(error) = queue.sweep_torrent_handoffs().await {
                warn!(reason = %error, "could not sweep the handed-off files of torrents");
            }
            last = now_ms();
            continue;
        }
        // ponytail: discovery and retries run independently. Wake on recovery if the
        // longer wait proves too slow.
        let now = Instant::now();
        retry_at.track(!retry.is_empty() || !retry_asked.is_empty(), now);
        let daily_at = now + Duration::from_millis(wait.cast_unsigned());
        let until = retry_at.0.map_or(daily_at, |at| at.min(daily_at));
        tokio::select! {
            () = tokio::time::sleep_until(until) => {
                if retry_at.due(Instant::now()) && last + DAY_MS > now_ms() {
                    let pick = |ids: &[Uuid]| -> Vec<Arr> {
                        arrs.borrow().iter().filter(|a| ids.contains(&a.id)).cloned().collect()
                    };
                    let due = pick(&retry);
                    let asked = pick(&retry_asked);
                    retry = discovery.reconcile(due).await;
                    retry_asked = discovery.reconcile_each(asked, &mut retry).await;
                    retry_at.retried(Instant::now());
                }
            }
            changed = history_days.changed() => {
                if changed.is_err() {
                    return;
                }
                let _writing = db.write_permit().await;
                expire(&db).await;
            }
            asked = discovery.requested_reconciles() => {
                let due: Vec<Arr> = arrs
                    .borrow()
                    .iter()
                    .filter(|a| asked.contains(&a.id))
                    .cloned()
                    .collect();
                let failed = discovery.reconcile_each(due, &mut retry).await;
                retry_asked.retain(|id| !asked.contains(id));
                retry_asked.extend(failed.into_iter().filter(|id| !retry.contains(id)));
            }
        }
    }
}

async fn daily(db: &Db, logins: &[Uuid], history_days: Option<u32>) {
    let now = now_ms();
    let completed_before = history_days.map(|days| now - i64::from(days) * DAY_MS);
    match db
        .prune_history(completed_before, now - FAILED_HISTORY_MS)
        .await
    {
        Ok(0) => {}
        Ok(n) => info!(jobs = n, "removed expired download history entries"),
        Err(error) => warn!(reason = %error, "could not prune history"),
    }
    match db.withdraw_torrents_without_login(logins, now).await {
        Ok(0) => {}
        Ok(n) => info!(
            torrents = n,
            "torrents of removed logins are no longer offered"
        ),
        Err(error) => warn!(reason = %error, "could not end the offers of removed logins"),
    }
    match db
        .prune_torrents(completed_before, now - FAILED_HISTORY_MS)
        .await
    {
        Ok(0) => {}
        Ok(n) => info!(torrents = n, "removed expired torrents from the history"),
        Err(error) => warn!(reason = %error, "could not prune the torrent history"),
    }
    expire(db).await;
    let now = now_ms().to_string();
    if let Err(error) = db.write_config(&[(LAST_KEY, &now)], &[]).await {
        warn!(reason = %error, "could not record the cleanup run");
    }
}

async fn expire(db: &Db) {
    match db.delete_expired_nzbs().await {
        Ok(0) => {}
        Ok(n) => info!(nzbs = n, "deleted NZBs past their retention"),
        Err(error) => warn!(reason = %error, "could not delete expired NZBs"),
    }
}

/// Both retry lists share a deadline. Other wakes must not push it back.
#[derive(Default)]
struct RetryClock(Option<Instant>);

impl RetryClock {
    /// Start the first hour when retries appear. Keep the deadline until both lists clear.
    fn track(&mut self, pending: bool, now: Instant) {
        if !pending {
            self.0 = None;
        } else if self.0.is_none() {
            self.0 = Some(now + RETRY);
        }
    }

    /// The next loop clears this deadline if both retry lists are empty.
    fn retried(&mut self, now: Instant) {
        self.0 = Some(now + REPEAT_RETRY);
    }

    fn restart(&mut self) {
        self.0 = None;
    }

    fn due(&self, now: Instant) -> bool {
        self.0.is_some_and(|at| at <= now)
    }
}

#[cfg(test)]
mod tests {
    use infinidysk_core::JobId;
    use infinidysk_db::torrents::{NewTorrentJob, TorrentOrigin, TorrentSubmission};

    use super::*;

    #[tokio::test]
    async fn the_daily_run_ends_the_offers_of_removed_logins() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let (kept, removed) = (Uuid::now_v7(), Uuid::now_v7());
        let mut ids = Vec::new();
        for client in [kept, removed] {
            let id = JobId::new();
            ids.push(id);
            let new = NewTorrentJob {
                id,
                created_at: 1,
                origin: TorrentOrigin::Client,
                client: Some(client),
                arr_instance: None,
                info_hash: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
                account: Uuid::now_v7(),
                downloads: true,
                category: "tv",
                name: "Pack",
                selection: None,
                total_bytes: 0,
                source: b"source",
            };
            let TorrentSubmission::Created(job) = db.submit_torrent(&new).await.unwrap() else {
                panic!("a new job")
            };
            let failed = db.fail_torrent(&job.stamp(), "no", false, 2).await;
            assert!(failed.unwrap());
        }
        daily(&db, &[kept], Some(1)).await;
        let job = db.torrent_job(ids[0]).await.unwrap().unwrap();
        assert!(job.client_visible && job.history_visible);
        assert_eq!(db.torrent_job(ids[1]).await.unwrap(), None);
    }

    #[test]
    fn wakes_for_other_work_do_not_postpone_a_retry() {
        let start = Instant::now();
        let hour = Duration::from_hours(1);
        let mut clock = RetryClock::default();
        clock.track(true, start);
        clock.track(true, start + hour / 2);
        assert!(!clock.due(start + hour - Duration::from_secs(1)));
        assert!(clock.due(start + hour));

        let finished = start + hour + Duration::from_mins(10);
        clock.retried(finished);
        clock.track(true, finished + hour);
        assert!(!clock.due(finished + 4 * hour - Duration::from_secs(1)));
        assert!(clock.due(finished + 4 * hour));

        clock.track(false, finished + 4 * hour);
        assert!(!clock.due(finished + 5 * hour));
        clock.track(true, finished + 5 * hour);
        assert!(clock.due(finished + 6 * hour));

        clock.retried(finished + 6 * hour);
        clock.restart();
        clock.track(true, finished + 7 * hour);
        assert!(clock.due(finished + 8 * hour));
    }
}
