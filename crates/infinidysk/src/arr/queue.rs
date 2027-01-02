//! Automatic queue management (import policy §10.3): every few seconds, read the queue of
//! each Arr holding one of our verified clients and clear the downloads whose import is
//! stuck for a reason we know how to settle. Torrents are only reported: a finished torrent
//! can hold files the Arr still has to take, so nothing is removed, blocklisted or searched
//! for one.

use std::collections::BTreeMap;
use std::time::Duration;

use infinidysk_arr::queue::{self as arr_queue, Action, Completeness, Entry};
use infinidysk_arr::{self as arr, Arr, Profile};
use infinidysk_core::JobId;
use infinidysk_db::torrents::TorrentState;
use infinidysk_db::{Db, now_ms};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{ArrBinding, Discovery, downloads};

const POLL: Duration = Duration::from_secs(10);
/// Without queue management, the queues of Arrs with a torrent client are read every so many
/// polls.
const REPORT_EVERY: u32 = 6;
/// How long a download must have been finished here before its queue entry is touched,
/// so the Arr gets its own chance at importing it.
const GRACE_MS: i64 = 5 * 60 * 1000;
/// Tracking states where the Arr is done trying; anything else is still in motion.
const SETTLED: &[&str] = &["importBlocked", "importPending", "importFailed", "imported"];

/// Something in an Arr's queue only the user can settle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArrQueueIssue {
    /// A download the Arr will not import for a reason only the user can settle.
    Download {
        title: String,
        messages: Vec<String>,
    },
    /// The queue is longer than one poll reads: stuck downloads past the first `read`
    /// entries are not settled, nor is a download split across their end (only on APIs
    /// that list one download as several records). `total` is `None` when the Arr does
    /// not say how many it lists.
    PartialQueue { read: usize, total: Option<usize> },
}

impl Discovery {
    /// Polls the queues while `arr.queue_management` is on, and those with torrents of ours
    /// also while it is off. Instances are polled one after another, so two polls of one
    /// instance never overlap.
    pub async fn manage_queues(&self) {
        let db = self.queue.db().clone();
        let mut polls: u32 = 0;
        loop {
            tokio::time::sleep(POLL).await;
            polls = polls.wrapping_add(1);
            let on = self.config.read().await.settings().arr.queue_management;
            let known: Vec<(Arr, Vec<String>, Vec<String>)> = self
                .lock()
                .values_mut()
                // Both settle their own queues; Scryer has no call to remove an entry.
                .filter(|k| !matches!(k.arr.profile, Profile::HolyArrs | Profile::Scryer))
                .map(|k| {
                    let torrents: Vec<String> = k
                        .torrents
                        .iter()
                        .filter(|c| c.login.is_some())
                        .map(|c| c.name.clone())
                        .collect();
                    if !on && torrents.is_empty() {
                        k.queue_issues.clear();
                    }
                    let ours = k
                        .clients
                        .iter()
                        .filter(|c| c.binding == ArrBinding::Verified)
                        .map(|c| c.name.clone())
                        .collect();
                    (k.arr.clone(), if on { ours } else { Vec::new() }, torrents)
                })
                .collect();
            for (arr, ours, torrents) in known {
                if !on && (torrents.is_empty() || !polls.is_multiple_of(REPORT_EVERY)) {
                    continue;
                }
                let (issues, completeness) = if ours.is_empty() && torrents.is_empty() {
                    (Vec::new(), None)
                } else {
                    match arr_queue::queue(&self.http, &arr).await {
                        Ok(queue) => {
                            let mut issues = self
                                .stuck_torrents(&db, &arr, &torrents, &queue.entries)
                                .await;
                            let settled = self
                                .settle(&db, &arr, &ours, queue.entries, queue.cut)
                                .await;
                            issues.extend(settled);
                            (issues, Some(queue.completeness))
                        }
                        Err(error) => {
                            tracing::debug!(arr = %arr.name, reason = %error, "reading the Arr queue failed");
                            continue;
                        }
                    }
                };
                if let Some(k) = self.lock().get_mut(&arr.id) {
                    k.queue_issues = issues;
                    if let Some(completeness) = completeness {
                        let partial = partial_queue(&arr, &mut k.queue_partial, completeness);
                        k.queue_issues.extend(partial);
                    }
                }
            }
        }
    }

    /// The finished torrents of ours that `arr` does not import, with what it says, and those
    /// that failed after it took them, with the reason of the job: the Arr keeps such a row for
    /// good, and searches for nothing else. Changes nothing: a person settles them in the Arr.
    pub(super) async fn stuck_torrents(
        &self,
        db: &Db,
        arr: &Arr,
        ours: &[String],
        entries: &[Entry],
    ) -> Vec<ArrQueueIssue> {
        let mut found: BTreeMap<&str, (&str, Vec<String>)> = BTreeMap::new();
        for entry in entries {
            let finished = entry.status.eq_ignore_ascii_case("completed")
                && SETTLED.iter().any(|s| s.eq_ignore_ascii_case(&entry.state));
            // How an Arr shows a torrent whose client reports an error, without a message.
            let broken = entry.status.eq_ignore_ascii_case("warning");
            if ours.iter().any(|c| c.eq_ignore_ascii_case(&entry.client)) && (finished || broken) {
                let (_, messages) = found
                    .entry(&entry.download_id)
                    .or_insert_with(|| (&entry.title, Vec::new()));
                for message in &entry.messages {
                    if !messages.contains(message) {
                        messages.push(message.clone());
                    }
                }
            }
        }
        let mut issues = Vec::new();
        for (download, (title, messages)) in found {
            let Some(hash) = downloads::info_hash(download) else {
                continue;
            };
            let job = match db.torrent_in_queue(arr.id, hash).await {
                Ok(job) => job,
                Err(error) => {
                    tracing::warn!(reason = %error, "reading a torrent job failed");
                    return issues;
                }
            };
            let Some(job) = job else { continue };
            let waited = |at| now_ms().saturating_sub(at) >= GRACE_MS;
            let messages = match job.state {
                TorrentState::Failed => job.last_error.into_iter().collect(),
                TorrentState::Completed if job.finished_at.is_some_and(waited) => messages,
                _ => Vec::new(),
            };
            if !messages.is_empty() {
                issues.push(ArrQueueIssue::Download {
                    title: title.to_owned(),
                    messages,
                });
            }
        }
        issues
    }

    /// Acts on the stuck downloads of one queue; returns those left to the user. The
    /// download `cut` may have entries the read did not reach, so nothing is done to it
    /// until a later poll reads all of them: removing it, blocklisting it or taking it for
    /// a ghost needs every entry. It is still shown when the entries read already leave
    /// it to the user: a message without a rule does that whatever the other entries say.
    pub(super) async fn settle(
        &self,
        db: &Db,
        arr: &Arr,
        ours: &[String],
        entries: Vec<Entry>,
        cut: Option<String>,
    ) -> Vec<ArrQueueIssue> {
        let _writing = db.write_permit().await;
        let mut downloads: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
        for entry in entries {
            if ours.iter().any(|c| c.eq_ignore_ascii_case(&entry.client)) {
                downloads
                    .entry(entry.download_id.clone())
                    .or_default()
                    .push(entry);
            }
        }
        let mut issues = Vec::new();
        for (download_id, entries) in downloads {
            let whole = cut.as_ref() != Some(&download_id);
            if !entries.iter().all(|e| {
                e.status.eq_ignore_ascii_case("completed")
                    && SETTLED.iter().any(|s| s.eq_ignore_ascii_case(&e.state))
            }) {
                continue;
            }
            let Some(job) = Uuid::try_parse(&download_id).ok().map(JobId) else {
                continue;
            };
            match db.history_entry(job).await {
                Ok(Some(h)) if now_ms().saturating_sub(h.created_at) >= GRACE_MS => {}
                Ok(_) => continue,
                Err(error) => {
                    tracing::warn!(reason = %error, "reading history failed");
                    continue;
                }
            }
            // On Sonarr's v3 API a season pack has one entry per episode, each repeating
            // the same messages.
            let mut messages: Vec<String> = Vec::new();
            for m in entries.iter().flat_map(|e| &e.messages) {
                if !messages.contains(m) {
                    messages.push(m.clone());
                }
            }
            let action = if messages.is_empty() {
                (whole && self.ghost(arr, &download_id).await).then_some(Action::Remove)
            } else {
                arr_queue::action(&messages)
            };
            match action {
                Some(_) if !whole => tracing::debug!(
                    arr = %arr.name, download = %download_id,
                    "a download at the end of a partly read Arr queue waits for a full read"
                ),
                Some(action) => self.act(db, arr, &entries, action).await,
                None if !messages.is_empty() => issues.push(ArrQueueIssue::Download {
                    title: entries[0].title.clone(),
                    messages,
                }),
                None => {}
            }
        }
        issues
    }

    /// The Arr imported from this download, so a lingering entry for it is a leftover.
    async fn ghost(&self, arr: &Arr, download_id: &str) -> bool {
        match arr::imports(&self.http, arr, download_id).await {
            Ok(imports) => !imports.is_empty(),
            Err(error) => {
                tracing::debug!(arr = %arr.name, reason = %error, "reading Arr history failed");
                false
            }
        }
    }

    async fn act(&self, db: &Db, arr: &Arr, entries: &[Entry], action: Action) {
        let blocklist = match action {
            Action::Remove => None,
            Action::Replace(reason) => Some(reason),
        };
        let first = &entries[0];
        let reserve = self.reserve(db, arr, entries);
        match arr_queue::remove(&self.http, arr, first.id, blocklist, reserve).await {
            Ok(search) => tracing::info!(
                arr = %arr.name, download = %first.download_id, blocklist = blocklist.is_some(),
                search, "removed a stuck download from the Arr queue"
            ),
            Err(error) => tracing::warn!(
                arr = %arr.name, download = %first.download_id, reason = %error,
                "removing a stuck download from the Arr queue failed"
            ),
        }
    }

    /// Takes the shared search budget for the download's media; `false` (blocklist only)
    /// when it is spent, unknown, or the Arr cannot search.
    async fn reserve(&self, db: &Db, arr: &Arr, entries: &[Entry]) -> bool {
        if arr.profile.link_only() || entries.iter().any(|e| e.media.is_empty()) {
            return false;
        }
        let mut media: Vec<(&str, i64)> = entries
            .iter()
            .flat_map(|e| e.media.iter().copied())
            .collect();
        media.sort_unstable();
        media.dedup();
        let Some(&(kind, _)) = media.first() else {
            return false;
        };
        if media.iter().any(|(k, _)| *k != kind) {
            return false;
        }
        let ids: Vec<i64> = media.iter().map(|(_, id)| *id).collect();
        match db.reserve_searches(arr.id, kind, &ids, now_ms()).await {
            Ok(reserved) => reserved,
            Err(error) => {
                tracing::warn!(reason = %error, "reserving Arr searches failed");
                false
            }
        }
    }
}

/// The issue to show while a poll reads only part of `arr`'s queue. Logs one warning when
/// that starts and one note when a poll reads the whole queue again, nothing in between;
/// `partial` keeps which of the two the last poll saw.
fn partial_queue(
    arr: &Arr,
    partial: &mut bool,
    completeness: Completeness,
) -> Option<ArrQueueIssue> {
    let issue = match completeness {
        Completeness::Complete => None,
        Completeness::Incomplete { total, read } => Some(ArrQueueIssue::PartialQueue {
            read,
            total: Some(total),
        }),
        Completeness::PossiblyIncomplete { read } => {
            Some(ArrQueueIssue::PartialQueue { read, total: None })
        }
    };
    match (&issue, *partial) {
        (
            Some(ArrQueueIssue::PartialQueue {
                read,
                total: Some(total),
            }),
            false,
        ) => tracing::warn!(
            arr = %arr.name, read, total,
            reason = "the queue is longer than one poll reads",
            "reading only part of the Arr queue; stuck downloads past it, and any download split at its end, are not settled"
        ),
        (Some(ArrQueueIssue::PartialQueue { read, total: None }), false) => tracing::warn!(
            arr = %arr.name, read,
            reason = "the queue may be longer than one poll reads",
            "the Arr queue may be read only in part; stuck downloads past it, and any download split at its end, may not be settled"
        ),
        (None, true) => tracing::info!(arr = %arr.name, "reading the whole Arr queue again"),
        _ => {}
    }
    *partial = issue.is_some();
    issue
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    /// Counts warnings and notes.
    #[derive(Clone, Default)]
    struct Count(Arc<[AtomicUsize; 2]>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Count {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            match *event.metadata().level() {
                tracing::Level::WARN => self.0[0].fetch_add(1, Ordering::Relaxed),
                tracing::Level::INFO => self.0[1].fetch_add(1, Ordering::Relaxed),
                _ => 0,
            };
        }
    }

    #[test]
    fn warns_once_while_the_queue_is_read_in_part() {
        let arr = Arr {
            id: Uuid::nil(),
            name: "series".to_owned(),
            profile: Profile::Sonarr,
            url: "http://x".to_owned(),
            api_key: "k".to_owned(),
        };
        let count = Count::default();
        let subscriber = tracing_subscriber::registry().with(count.clone());
        let seen = || count.0.each_ref().map(|n| n.load(Ordering::Relaxed));
        let mut partial = false;
        tracing::subscriber::with_default(subscriber, || {
            let mut poll = |completeness| partial_queue(&arr, &mut partial, completeness);
            assert_eq!(poll(Completeness::Complete), None);
            let over = Completeness::Incomplete {
                total: 10_001,
                read: 10_000,
            };
            assert_eq!(
                poll(over),
                Some(ArrQueueIssue::PartialQueue {
                    read: 10_000,
                    total: Some(10_001)
                })
            );
            assert_eq!(
                poll(Completeness::PossiblyIncomplete { read: 10_000 }),
                Some(ArrQueueIssue::PartialQueue {
                    read: 10_000,
                    total: None
                })
            );
            assert_eq!(seen(), [1, 0], "one warning while it lasts");
            assert_eq!(poll(Completeness::Complete), None, "cleared");
            assert_eq!(poll(Completeness::Complete), None);
            assert_eq!(seen(), [1, 1], "one note on recovery");
        });
    }
}
