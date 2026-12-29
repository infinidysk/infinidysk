//! Checks: one health check of one stored file and what it records, the damage playback
//! reports, and the first check an import runs.

use std::sync::PoisonError;

use infinidysk_core::{BlobId, FileMeta, ItemId, blob, media};
use infinidysk_db::{
    CheckVerdict, Defect, Finish, FirstCheck, HealthCheck, HealthMetadata, HealthResult,
    HealthState, HealthStatus, Item, Recheck, Repair, StepWrite, Structural, now_ms,
};
use infinidysk_nntp::Articles;

use crate::check::{self, Outcome};
use crate::repair::replacement_message;
use crate::schedule::{cadence, wants_analysis};
use crate::structure::{self, Verdict};
use crate::{
    DAY_MS, Error, HEALTHY, Health, INCONCLUSIVE, MINUTE_MS, SUSPECT_RECHECK_MS, Settings, TARGET,
    UNHEALTHY, Writing,
};

const INCONCLUSIVE_RECHECK_MS: i64 = 30 * MINUTE_MS;
/// Consecutive inconclusive checks of one file before a warning.
const INCONCLUSIVE_WARN: u32 = 3;
/// Probes in flight per file.
const CONCURRENCY_IDLE: usize = 16;
const CONCURRENCY_STREAMING: usize = 4;
/// Identical `action_needed` results before checks go weekly.
const ACTION_NEEDED_SETTLE: i64 = 3;

impl Health {
    /// Record playback damage and request a BODY recheck in the same write.
    pub async fn report(
        &self,
        id: ItemId,
        missing: &[usize],
        corrupt: &[usize],
    ) -> Result<(), Error> {
        let Some((item, _)) = self.db.health(id).await? else {
            return Ok(());
        };
        let read = self.meta_generation(&item).await?;
        self.save_holes(&item, read, missing, corrupt).await?;
        self.wake.notify_one();
        Ok(())
    }

    async fn save_holes(
        &self,
        item: &Item,
        mut read: Option<(BlobId, i64, FileMeta)>,
        missing: &[usize],
        corrupt: &[usize],
    ) -> Result<(), Error> {
        while let Some((id, generation, mut meta)) = read {
            let changed = check::mark(&mut meta, missing, corrupt)
                .then(|| blob::encode_meta(&meta))
                .transpose()?;
            let observed = HealthMetadata {
                id,
                generation,
                changed: changed.as_deref(),
            };
            if self.db.report_playback(item.id, Some(observed)).await? {
                return Ok(());
            }
            // A check or another report got there first. Only merge flat indices
            // into the same article layout. The VFS lease excludes publication.
            let Some((current, _)) = self.db.health(item.id).await? else {
                return Ok(());
            };
            read = self.meta_generation(&current).await?;
            if read.as_ref().is_none_or(|(new_id, _, new)| {
                *new_id != id || structure::source(new) != structure::source(&meta)
            }) {
                break;
            }
        }
        self.db.report_playback(item.id, None).await?;
        Ok(())
    }

    pub(super) async fn check(
        &self,
        item: &Item,
        status: HealthStatus,
        settings: &Settings,
        writing: &mut Writing,
    ) -> Result<(), Error> {
        let Some((blob_id, generation, mut meta)) = self.meta_generation(item).await? else {
            tracing::warn!(target: TARGET, item = %item.id, path = %item.path, reason = "its stored metadata is gone", "cannot check a file; retrying tomorrow");
            self.db
                .postpone_health(item.id, now_ms() + DAY_MS, status.repair_request)
                .await?;
            return Ok(());
        };
        let opts = check::Options {
            percent: settings.sample_percent,
            tolerant: settings.degraded_tolerance,
            concurrency: if (self.streaming)() {
                CONCURRENCY_STREAMING
            } else {
                CONCURRENCY_IDLE
            },
            proven: false,
        };
        let repair_epoch = self.db.repair_epoch();
        // Replaced metadata is stale work: the pending recheck stays for the next step.
        let Some(source) = self.omitted_source(item, blob_id, &meta).await? else {
            return Ok(());
        };
        let original = source.map(|source| (source, meta.clone()));
        let client = check::Direct {
            client: &self.client,
            source,
            meter: None,
        };
        let (outcome, changed, head, misplaced) = self
            .released(
                writing,
                check::check_placement(&client, &mut meta, &item.name, &opts),
            )
            .await;
        // Publication can change a patch without changing the metadata blob. A newer
        // write of the blob, such as a playback report, makes this check stale: skip the
        // container walk. The step's write still rejects a write that lands after this.
        // The epoch is read after the query, so an eviction during it is seen.
        if self.db.item_meta_generation(item.id).await? != Some((blob_id, generation))
            || self.db.repair_epoch() != repair_epoch
        {
            return Ok(());
        }
        if let Some((source, original)) = original {
            let current = self.meta(item).await?;
            if current
                .as_ref()
                .is_none_or(|(id, meta)| *id != blob_id || *meta != original)
                || self.omitted_source(item, blob_id, &original).await? != Some(Some(source))
            {
                return Ok(());
            }
        }
        let changed = changed.then(|| blob::encode_meta(&meta)).transpose()?;
        let metadata = Some(HealthMetadata {
            id: blob_id,
            generation,
            changed: changed.as_deref(),
        });
        let probe = self.db.media_probe(item.id).await?;
        let mut pending = Recheck::None;
        // The conclusive result, kept and reported to the files this one replaced in the
        // step's write.
        let mut kept = None;
        let mut history = None;
        // The container evidence the step leaves, written with its state.
        let mut structural = None;
        let now = now_ms();
        let mut next = HealthStatus {
            last_check: Some(now),
            ..status
        };
        let counter = match &outcome {
            Outcome::Inconclusive(_) => {
                next.next_check = Some(now + INCONCLUSIVE_RECHECK_MS);
                // A request stays until a check answers it, even with routine checks off.
                if status.recheck != Recheck::None {
                    pending = Recheck::Deferred;
                }
                INCONCLUSIVE
            }
            Outcome::Missing(message) => {
                // The second miss counts only 15 minutes after the first; `None` predates
                // the record and is old enough.
                let confirm_at = status.suspect_since.unwrap_or(0) + SUSPECT_RECHECK_MS;
                let message = match status.state {
                    HealthState::ActionNeeded => {
                        next.next_check = Some(now + self.action_needed_interval(item).await?);
                        Some(message.clone())
                    }
                    HealthState::Suspect if !probe.structural_hold && now < confirm_at => {
                        tracing::debug!(target: TARGET, path = %item.path, "miss confirmed too soon after the first; confirming again later");
                        next.next_check = Some(confirm_at);
                        None
                    }
                    HealthState::Suspect if !probe.structural_hold => {
                        kept = Some(HealthResult::Missing);
                        next.state = HealthState::Repairing;
                        next.next_check = Some(now);
                        Some(format!("{message}; confirmed, repairing"))
                    }
                    _ => {
                        if probe.structural_hold {
                            structural = Some(Structural {
                                defect: probe.defect,
                                hold: false,
                            });
                        }
                        next.state = HealthState::Suspect;
                        next.suspect_since = Some(now);
                        next.next_check = Some(now + SUSPECT_RECHECK_MS);
                        Some(format!("{message}; re-checking in 15 minutes"))
                    }
                };
                // Written with the state, so a superseded step publishes no message.
                history =
                    message.map(|m| history_row(item, HealthResult::Missing, Repair::None, &m));
                UNHEALTHY
            }
            Outcome::Healthy | Outcome::Degraded(_) => {
                let found = self
                    .released(writing, structure::walk(&client, &meta, &item.name, head))
                    .await;
                if self.db.repair_epoch() != repair_epoch {
                    return Ok(());
                }
                let source = structure::source(&meta);
                let verdict =
                    match structure::judge(probe.defect, &found, source, now, SUSPECT_RECHECK_MS) {
                        // Repair publication forgets the defect but leaves its hold.
                        Verdict::Nothing
                            if probe.structural_hold
                                && matches!(found, structure::Structure::Sound) =>
                        {
                            Verdict::Clear
                        }
                        verdict => verdict,
                    };
                if verdict == Verdict::Clear {
                    structural = Some(Structural {
                        defect: None,
                        hold: false,
                    });
                }
                if let Some(decided) = self
                    .structural(item, status, &mut next, verdict, now)
                    .await?
                {
                    structural = decided.structural;
                    history = decided.check;
                    kept = decided.verdict;
                    if structural.is_some() {
                        UNHEALTHY
                    } else {
                        INCONCLUSIVE
                    }
                } else {
                    let (state, result, message) = match &outcome {
                        Outcome::Degraded(m) => {
                            (HealthState::Degraded, HealthResult::Degraded, m.as_str())
                        }
                        _ => (HealthState::Healthy, HealthResult::Healthy, ""),
                    };
                    next.state = state;
                    next.repair_attempts = 0;
                    next.hidden_until = None;
                    next.next_check =
                        Some(cadence(item.release_date.unwrap_or(item.created_at), now));
                    history = Some(history_row(item, result, Repair::None, message));
                    kept = Some(result);
                    HEALTHY
                }
            }
        };
        // A file that passes needs no repair, so the repair it had (none was asked for
        // since this check read the file) has ended.
        let passed = matches!(kept, Some(HealthResult::Healthy | HealthResult::Degraded));
        // A shifted run can exceed playback tolerance even if only one part is
        // absent. Start verification now. The normal confirmation deadline still applies.
        let wants_par2 = (kept == Some(HealthResult::Degraded)
            || (misplaced && next.state == HealthState::Suspect))
            && self.par2
            && settings.auto_repair
            && item.nzb_blob.is_some();
        // Analysis commits with the verdict. PAR2 admission follows it, so keep a
        // retry until admission succeeds even with routine checks off.
        let routine = next.next_check;
        if wants_par2 {
            pending = Recheck::Deferred;
            // The retry is due soon, so a restart before the work is queued does not
            // wait for the routine check. The routine date returns once it is queued.
            // Timed from now, not from before the container walk, so it is not due
            // already when it is written.
            next.next_check = Some(now_ms() + MINUTE_MS);
        }
        let finish = Finish {
            metadata,
            analyze: passed
                && settings.media_probe
                && self.analyzer.is_some()
                && media::is_analyzable(&item.name)
                && wants_analysis(&probe),
            check: history.as_ref(),
            ends_repair: passed,
            verdict: kept.map(check_verdict),
            structural,
            ..Finish::default()
        };
        if !self
            .finish(item, &next, status.recheck, pending, finish)
            .await?
        {
            return Ok(());
        }
        self.count(counter);
        self.log_check(item, &outcome, next.state, history.as_ref());
        if wants_par2 {
            let owner = infinidysk_db::repair::Owner::Item(item.id);
            let check = infinidysk_db::repair_jobs::DegradedCheck {
                repair_request: status.repair_request,
                metadata: (blob_id, generation + i64::from(changed.is_some())),
            };
            let (date, retry) = match self.db.queue_repair(owner, now, Some(check)).await {
                Ok(Some(_)) => (routine, Recheck::None),
                // The source or check changed. Leave its retry or newer wake-up intact.
                Ok(None) => return Ok(()),
                Err(infinidysk_db::Error::RepairQueueFull) => {
                    let later = now_ms() + 60 * MINUTE_MS;
                    let date = routine.map_or(later, |routine| routine.min(later));
                    (Some(date), Recheck::Deferred)
                }
                Err(error) => return Err(error.into()),
            };
            // Restore only the schedule so a newer report or eviction stays due.
            self.db
                .reschedule_health(item.id, &next, date, retry)
                .await?;
        }
        Ok(())
    }

    /// Only committed checks contribute to the warning streak.
    fn log_check(
        &self,
        item: &Item,
        outcome: &Outcome,
        state: HealthState,
        history: Option<&HealthCheck>,
    ) {
        let streak = {
            let mut map = self
                .inconclusive
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if matches!(outcome, Outcome::Inconclusive(_)) {
                let n = map.entry(item.id).or_default();
                *n += 1;
                *n
            } else {
                map.remove(&item.id);
                0
            }
        };
        if let Outcome::Inconclusive(error) = outcome {
            if streak == INCONCLUSIVE_WARN {
                tracing::warn!(target: TARGET, path = %item.path, reason = %error, "cannot confirm file availability; retrying every 30 minutes");
            } else {
                tracing::debug!(target: TARGET, path = %item.path, reason = %error, "health check inconclusive");
            }
        } else if state == HealthState::Suspect
            && let Some(reason) = history.and_then(|h| h.message.as_deref())
        {
            tracing::warn!(target: TARGET, path = %item.path, reason, "file needs a confirming health check");
        }
    }

    /// Stores the step unless a newer observation or request superseded it.
    /// A verdict is reported to the files this one replaced in the same write.
    /// A successor linked after this reads
    /// the kept verdict in [`replacement_imported`].
    pub(super) async fn finish(
        &self,
        item: &Item,
        next: &HealthStatus,
        handled: Recheck,
        pending: Recheck,
        mut finish: Finish<'_>,
    ) -> Result<bool, Error> {
        finish.from_repair = item.health_state == HealthState::Repairing;
        let written = self
            .db
            .finish_health_unless_playing(item.id, next, handled, pending, finish, || {
                self.playback_retry(item, *next)
            })
            .await?;
        match written {
            StepWrite::Superseded => {
                tracing::debug!(target: TARGET, path = %item.path, "newer work superseded this health step");
            }
            StepWrite::Stored { before, after } => {
                if let (Some(observer), Some(needed)) =
                    (&self.action_observer, action_change(before, after))
                {
                    observer(item, needed);
                }
            }
            StepWrite::Acknowledged | StepWrite::Gone => {}
        }
        Ok(written.committed())
    }

    /// Applies container evidence to a file whose articles are fine; `Some` when the
    /// evidence decided `next`, with what to write with it. A cleared defect decides
    /// nothing; the caller writes it with the state. A confirmed defect is a conclusive
    /// result in every state, also in `action_needed`, where it changes neither the state
    /// nor its cadence.
    async fn structural(
        &self,
        item: &Item,
        status: HealthStatus,
        next: &mut HealthStatus,
        verdict: Verdict,
        now: i64,
    ) -> Result<Option<Decided>, Error> {
        let defect = match verdict {
            Verdict::Nothing | Verdict::Clear => return Ok(None),
            Verdict::Keep(_) => {
                next.next_check = Some(now + INCONCLUSIVE_RECHECK_MS);
                return Ok(Some(Decided::default()));
            }
            Verdict::First(d) | Verdict::Wait(d) | Verdict::Confirm(d) => d,
        };
        let message = broken(&defect);
        let mut decided = Decided::default();
        if matches!(verdict, Verdict::Confirm(_)) {
            decided.verdict = Some(HealthResult::Damaged);
        }
        let (hold, message) = match (status.state, &verdict) {
            (HealthState::ActionNeeded, _) => {
                next.next_check = Some(now + self.action_needed_interval(item).await?);
                (false, Some(message))
            }
            (_, Verdict::Confirm(_)) => {
                next.state = HealthState::Repairing;
                next.next_check = Some(now);
                (false, Some(format!("{message}; confirmed, repairing")))
            }
            _ => {
                next.state = HealthState::Suspect;
                next.next_check = Some(defect.seen_at + SUSPECT_RECHECK_MS);
                let first = matches!(verdict, Verdict::First(_));
                (
                    true,
                    first.then(|| format!("{message}; re-checking in 15 minutes")),
                )
            }
        };
        decided.structural = Some(Structural {
            defect: Some(defect),
            hold,
        });
        decided.check = message.map(|m| history_row(item, HealthResult::Damaged, Repair::None, &m));
        Ok(Some(decided))
    }

    /// Daily, weekly once the last few results were identical.
    async fn action_needed_interval(&self, item: &Item) -> Result<i64, Error> {
        let recent = self.db.item_checks(item.id, ACTION_NEEDED_SETTLE).await?;
        let settled = i64::try_from(recent.len()) == Ok(ACTION_NEEDED_SETTLE)
            && recent
                .windows(2)
                .all(|w| (w[0].result, &w[0].message) == (w[1].result, &w[1].message));
        Ok(if settled { 7 * DAY_MS } else { DAY_MS })
    }

    /// Like [`Self::meta`], with the blob generation its bytes were read at.
    async fn meta_generation(&self, item: &Item) -> Result<Option<(BlobId, i64, FileMeta)>, Error> {
        let Some(id) = item.meta_blob else {
            return Ok(None);
        };
        let Some((generation, bytes)) = self.db.blob_with_generation(id).await? else {
            return Ok(None);
        };
        Ok(Some((id, generation, blob::decode_meta(&bytes)?)))
    }

    pub(super) async fn meta(&self, item: &Item) -> Result<Option<(BlobId, FileMeta)>, Error> {
        let Some(id) = item.meta_blob else {
            return Ok(None);
        };
        // `None` when deleted between the query and the read.
        let Some(bytes) = self.db.blob(id).await? else {
            return Ok(None);
        };
        Ok(Some((id, blob::decode_meta(&bytes)?)))
    }

    pub(super) async fn record(
        &self,
        item: &Item,
        result: HealthResult,
        repair: Repair,
        message: &str,
    ) -> Result<(), Error> {
        let check = history_row(item, result, repair, message);
        Ok(self.db.record_health_check(&check).await?)
    }
}

/// The history row of a health result for `item`, now.
pub(super) fn history_row(
    item: &Item,
    result: HealthResult,
    repair: Repair,
    message: &str,
) -> HealthCheck {
    HealthCheck {
        created_at: now_ms(),
        item_id: item.id,
        path: item.path.clone(),
        result,
        repair,
        message: (!message.is_empty()).then(|| message.to_owned()),
    }
}

/// What a stored step from `before` to `after` tells the action observer: `true` for a
/// file that now needs action, `false` for one a check found usable again, `None` when
/// neither changed. Only [`Health::check`] writes a usable state.
const fn action_change(before: HealthState, after: HealthState) -> Option<bool> {
    match (before, after) {
        (HealthState::ActionNeeded, HealthState::ActionNeeded) => None,
        (_, HealthState::ActionNeeded) => Some(true),
        (HealthState::ActionNeeded, HealthState::Healthy | HealthState::Degraded) => Some(false),
        _ => None,
    }
}

/// What container evidence decided, to write with the file's state.
#[derive(Default)]
struct Decided {
    check: Option<HealthCheck>,
    verdict: Option<HealthResult>,
    structural: Option<Structural>,
}

/// Conclusive check result `result`, to keep and report with the step's write.
fn check_verdict(result: HealthResult) -> CheckVerdict {
    CheckVerdict {
        result,
        message: replacement_message,
    }
}

fn broken(defect: &Defect) -> String {
    format!(
        "the container is broken: the box at byte {} claims {} bytes",
        defect.offset, defect.size
    )
}

/// Why an import's check of a file cannot count as its first health check.
#[derive(Debug)]
pub enum Unverified {
    /// Confirmed missing or corrupt articles; what was found.
    Damaged(String),
    /// A provider failed, so the check proved nothing.
    Inconclusive(infinidysk_nntp::Error),
}

/// The first health check of file `name`, run by its import right after every article
/// answered STAT (a 100 % sample): the routine check's BODY reads and container walk,
/// through the import's `articles`. `posted` is when it was posted (Unix ms), and
/// `analyze` asks for a media analysis of a good file. `None` for files health never
/// checks.
pub async fn first_check(
    articles: &dyn Articles,
    meta: &FileMeta,
    name: &str,
    posted: Option<i64>,
    analyze: bool,
) -> Result<Option<FirstCheck>, Unverified> {
    if !media::is_checkable(name) {
        return Ok(None);
    }
    let opts = check::Options {
        percent: 100,
        tolerant: false,
        concurrency: CONCURRENCY_IDLE,
        proven: true,
    };
    let (outcome, _, head) = check::run(articles, &mut meta.clone(), name, &opts).await;
    match outcome {
        Outcome::Healthy => {}
        Outcome::Degraded(message) | Outcome::Missing(message) => {
            return Err(Unverified::Damaged(message));
        }
        Outcome::Inconclusive(error) => return Err(Unverified::Inconclusive(error)),
    }
    let found = structure::walk(articles, meta, name, head).await;
    let now = now_ms();
    let verdict = structure::judge(
        None,
        &found,
        structure::source(meta),
        now,
        SUSPECT_RECHECK_MS,
    );
    let mut status = HealthStatus {
        last_check: Some(now),
        ..HealthStatus::default()
    };
    Ok(Some(if let Verdict::First(defect) = verdict {
        let message = broken(&defect);
        tracing::warn!(target: TARGET, file = %name, reason = %message, "imported file has a broken container; re-checking in 15 minutes");
        status.state = HealthState::Suspect;
        status.next_check = Some(defect.seen_at + SUSPECT_RECHECK_MS);
        FirstCheck {
            status,
            result: HealthResult::Damaged,
            message: Some(format!("{message}; re-checking in 15 minutes")),
            defect: Some(defect),
            analyze: false,
        }
    } else {
        status.state = HealthState::Healthy;
        status.next_check = Some(cadence(posted.unwrap_or(now), now));
        FirstCheck {
            status,
            result: HealthResult::Healthy,
            message: None,
            defect: None,
            analyze: analyze && media::is_analyzable(name),
        }
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use infinidysk_core::ItemKind;
    use infinidysk_db::Db;
    use infinidysk_nntp::Client;
    use tokio::sync::watch;

    use super::*;

    #[tokio::test]
    async fn concurrent_playback_reports_merge_only_on_the_same_layout() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let mut item = Item::child(&content, "a.mkv", ItemKind::NzbFile).unwrap();
        let blob_id = BlobId::new();
        item.meta_blob = Some(blob_id);
        let segment = infinidysk_core::Segment {
            id: "a@loopback".into(),
            size: 1,
            number: None,
            fallbacks: Vec::new(),
        };
        let meta = FileMeta::Nzb(infinidysk_core::NzbFile {
            segments: infinidysk_core::Segments {
                items: vec![segment; 3],
                sizes_trusted: true,
                missing: Vec::new(),
                corrupt: Vec::new(),
            },
            proof: None,
        });
        let encoded = blob::encode_meta(&meta).unwrap();
        db.insert(std::slice::from_ref(&item), &[(blob_id, &encoded)])
            .await
            .unwrap();
        let (_arr, arr) = watch::channel(Vec::new());
        let (_settings, settings) = watch::channel(Settings::default());
        let health = Health::new(db.clone(), Arc::new(Client::new([])), arr, settings).unwrap();

        let report_read = health.meta_generation(&item).await.unwrap();
        // Both reports read the same version. One commits before the other.
        health.report(item.id, &[0], &[]).await.unwrap();
        health
            .save_holes(&item, report_read, &[1], &[2])
            .await
            .unwrap();

        let (_, _, FileMeta::Nzb(saved)) = health.meta_generation(&item).await.unwrap().unwrap()
        else {
            panic!("a plain file")
        };
        assert_eq!(saved.segments.missing, [0, 1]);
        assert_eq!(saved.segments.corrupt, [2]);

        let old = health.meta_generation(&item).await.unwrap();
        let FileMeta::Nzb(mut replacement) = meta else {
            panic!("plain file")
        };
        replacement.segments.items[1].id = "different@loopback".into();
        let bytes = blob::encode_meta(&FileMeta::Nzb(replacement)).unwrap();
        db.update_blob(blob_id, &bytes).await.unwrap();
        let (_, mut status) = db.health(item.id).await.unwrap().unwrap();
        status.state = HealthState::Healthy;
        db.set_health(item.id, &status, Recheck::Playback)
            .await
            .unwrap();
        health.save_holes(&item, old, &[2], &[]).await.unwrap();
        assert_eq!(db.blob(blob_id).await.unwrap().unwrap(), bytes);
        let (_, pending) = db.health(item.id).await.unwrap().unwrap();
        assert_eq!(pending.state, HealthState::Healthy);
        assert_eq!(pending.suspect_since, None);
        assert_eq!(pending.recheck, Recheck::Playback);
    }
}
