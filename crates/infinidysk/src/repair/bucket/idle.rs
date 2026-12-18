//! The supervised caller of idle trim (`infinidysk-lab:plans/issue-2236.md` §4).
//!
//! [`follow`] runs [`run`] for each session that may upload: an active binding with a
//! tested write mode. A round does nothing while the local store has room for one repair
//! batch ([`Room`]). Otherwise it:
//!
//! 1. runs [`Repairs::cleanup`], so unused files go before live copies;
//! 2. calls [`trim::trim`] again while a pass frees files, until there is room, a pass
//!    frees nothing, or [`PASSES`] passes ran;
//! 3. records a bucket copy as lost only when two rounds in a row read the same absence
//!    or the same wrong bytes, and the destination marker still reads back. The local
//!    file stays, and the copy loop uploads it again.
//!
//! A round starts when the session starts, after a confirmed upload, on
//! [`Repairs::wake_cleanup`] (staging shortfall, retired rollback database) and at least
//! every 15 minutes. A round that leaves the store short pauses with backoff. During the
//! pause only [`Repairs::wake_cleanup`] starts a round early, so uploads never start one
//! cleanup each. An outage warns once and logs one event when trim works again. Nothing
//! here deletes a bucket object or touches the repair worker.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use infinidysk_core::PatchId;
use infinidysk_db::now_ms;
use infinidysk_db::repair_bucket::Binding;
use infinidysk_vfs::Vfs;
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

use super::trim::{self, Room, Stop};
use super::{Bucket, Lane, Problem, Session, copy, runtime};
use crate::repair::Repairs;

#[cfg(test)]
mod tests;

/// Live eviction stays off until the integration checks of #2236 pass: [`follow`]
/// returns at once. Flip this to start idle trim in the server.
pub(crate) const LIVE: bool = false;

/// With room, look again this often even without a wake.
const IDLE: Duration = Duration::from_mins(15);
/// First pause after a round that left the store short, doubled per round without
/// progress up to [`PAUSE_MAX`].
const PAUSE_MIN: Duration = if cfg!(test) {
    Duration::from_secs(10)
} else {
    Duration::from_secs(30)
};
const PAUSE_MAX: Duration = Duration::from_mins(30);
/// Trim passes one round runs at most: up to 4,096 object reads.
const PASSES: usize = 64;

/// A replaced session cancels its own loop. Read the newest revision before restarting,
/// so two loops never trim at once.
pub(crate) async fn follow(
    repairs: Arc<Repairs>,
    vfs: Arc<Vfs>,
    mut changes: watch::Receiver<Option<Arc<Session>>>,
    shutdown: CancellationToken,
) {
    if !LIVE {
        return;
    }
    loop {
        let current = changes.borrow_and_update().clone();
        if let Some(session) = current
            && session.write_mode.is_some()
        {
            run(
                &repairs,
                &vfs,
                &session.binding,
                &session.client,
                &session.background,
                &session.cancel,
                Room::STORE,
            )
            .await;
        }
        tokio::select! {
            () = shutdown.cancelled() => return,
            changed = changes.changed() => if changed.is_err() { return; }
        }
    }
}

/// Keeps `room` free in the local store until `cancel`. Call it for an active `binding`
/// whose session has a tested write mode, with that session's client, shared background
/// slot and token.
pub(crate) async fn run(
    repairs: &Arc<Repairs>,
    vfs: &Vfs,
    binding: &Binding,
    bucket: &Bucket,
    slot: &Arc<Semaphore>,
    cancel: &CancellationToken,
    room: Room,
) {
    let mut idler = Idler {
        repairs,
        vfs,
        binding,
        bucket,
        slot,
        cancel,
        room,
        suspects: HashMap::new(),
        failures: 0,
        troubled: false,
    };
    // The first round catches up after a restart or a new session.
    let mut next = Next::Pause(Duration::ZERO);
    loop {
        match next {
            Next::Wake => tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(IDLE) => {}
                () = repairs.trim_wake.notified() => {}
            },
            Next::Pause(wait) => {
                if !idler.pause(wait).await {
                    return;
                }
            }
            Next::Stop => return,
        }
        // A wake during the round starts the next one early.
        repairs.trim_urgent.store(false, Ordering::Release);
        next = idler.round().await;
    }
}

/// What to wait for before the next round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// The store has room: a wake or [`IDLE`].
    Wake,
    /// The store is still short: this long, or less after [`Repairs::wake_cleanup`].
    Pause(Duration),
    Stop,
}

struct Idler<'a> {
    repairs: &'a Arc<Repairs>,
    vfs: &'a Vfs,
    binding: &'a Binding,
    bucket: &'a Bucket,
    slot: &'a Arc<Semaphore>,
    cancel: &'a CancellationToken,
    room: Room,
    /// Copies the last round read as missing or wrong, with that problem.
    suspects: HashMap<PatchId, Problem>,
    /// Rounds in a row that freed nothing and left the store short.
    failures: u32,
    /// A warning is out and no round has worked since.
    troubled: bool,
}

impl Idler<'_> {
    /// Waits `wait`, or less after [`Repairs::wake_cleanup`]. False when cancelled.
    async fn pause(&self, wait: Duration) -> bool {
        let until = tokio::time::Instant::now() + wait;
        loop {
            tokio::select! {
                () = self.cancel.cancelled() => return false,
                () = tokio::time::sleep_until(until) => return true,
                () = self.repairs.trim_wake.notified() => {
                    if self.repairs.trim_urgent.load(Ordering::Acquire) {
                        return true;
                    }
                }
            }
        }
    }

    async fn round(&mut self) -> Next {
        if self.cancel.is_cancelled() {
            return Next::Stop;
        }
        match self.repairs.used_bytes().await {
            Ok(used) if self.room.short(used) == 0 => return self.settled(),
            Ok(_) => {}
            Err(error) => return self.failed(&error),
        }
        if let Err(error) = self.repairs.cleanup(self.vfs, self.cancel).await {
            if self.cancel.is_cancelled() {
                return Next::Stop;
            }
            return self.failed(&error);
        }
        let (mut freed, mut seen, mut stop) = (0u64, HashMap::new(), Stop::Candidates);
        for _ in 0..PASSES {
            let trimmed = match trim::trim(
                self.repairs,
                self.vfs,
                self.binding,
                self.bucket,
                self.slot,
                self.cancel,
                self.room,
            )
            .await
            {
                Ok(trimmed) => trimmed,
                Err(_) if self.cancel.is_cancelled() => return Next::Stop,
                Err(error) => return self.failed(&error),
            };
            freed += trimmed.files;
            seen.extend(trimmed.unconfirmed);
            stop = trimmed.stop;
            if trimmed.files == 0 || !matches!(stop, Stop::Budget | Stop::Candidates) {
                break;
            }
        }
        match stop {
            Stop::Cancelled => return Next::Stop,
            Stop::Outage(problem) => return self.outage(problem),
            Stop::Room | Stop::Budget | Stop::Candidates => {
                if let Err(problem) = self.losses(seen).await {
                    return if self.cancel.is_cancelled() {
                        Next::Stop
                    } else {
                        self.outage(problem)
                    };
                }
            }
            // The binding changed: its session ends this loop. A rollback database is
            // shown as a cleanup pause; retiring it wakes a round.
            Stop::Inactive | Stop::Rollback => {}
        }
        if self.troubled && matches!(stop, Stop::Room | Stop::Budget | Stop::Candidates) {
            self.troubled = false;
            tracing::info!("repair trim resumed");
        }
        if stop == Stop::Room {
            return self.settled();
        }
        if freed > 0 {
            self.failures = 0;
            return Next::Pause(PAUSE_MIN);
        }
        tracing::debug!(?stop, "repair trim found no local copy to remove for now");
        self.paused()
    }

    /// Promotes copies read wrong the same way in two rounds in a row to lost, once the
    /// destination marker reads back. Their local files stay and upload again.
    async fn losses(&mut self, seen: HashMap<PatchId, Problem>) -> Result<(), Problem> {
        let previous = std::mem::take(&mut self.suspects);
        let (lost, suspects): (Vec<_>, Vec<_>) = seen
            .into_iter()
            .partition(|(id, problem)| previous.get(id) == Some(problem));
        self.suspects = suspects.into_iter().collect();
        if lost.is_empty() {
            return Ok(());
        }
        // A marker that does not read back means a lost destination, not lost objects.
        let checked = async {
            let marker = runtime::marker(self.binding)?;
            let _slot = self.slot.acquire().await.map_err(|_| Problem::Ambiguous)?;
            self.bucket.check_marker(Lane::Background, &marker).await
        };
        let checked = tokio::select! {
            checked = checked => checked,
            () = self.cancel.cancelled() => Err(Problem::Ambiguous),
        };
        if let Err(problem) = checked {
            self.suspects.extend(lost);
            return Err(problem);
        }
        let now = now_ms();
        let mut recorded = 0u64;
        for (id, problem) in lost {
            match self
                .repairs
                .db
                .fail_patch_copy(self.binding, id, &copy::category(problem), now, true)
                .await
            {
                Ok(true) => recorded += 1,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(reason = %error, "a lost repair copy could not be recorded; it is checked again later");
                    break;
                }
            }
        }
        if recorded > 0 {
            tracing::warn!(
                count = recorded,
                "repair copies are missing or changed in the bucket; their local files stay and upload again"
            );
            self.repairs.copy_wake.notify_one();
        }
        Ok(())
    }

    const fn settled(&mut self) -> Next {
        self.failures = 0;
        Next::Wake
    }

    fn paused(&mut self) -> Next {
        let wait = backoff(self.failures);
        self.failures = self.failures.saturating_add(1);
        Next::Pause(wait)
    }

    fn outage(&mut self, problem: Problem) -> Next {
        if !self.troubled {
            self.troubled = true;
            tracing::warn!(reason = %problem, "repair trim paused; local copies stay until the bucket answers");
        }
        self.paused()
    }

    fn failed(&mut self, error: &anyhow::Error) -> Next {
        if !self.troubled {
            self.troubled = true;
            tracing::warn!(reason = %format!("{error:#}"), "repair trim paused; retrying with backoff");
        }
        self.paused()
    }
}

/// [`PAUSE_MIN`] × 2^`failures`, at most [`PAUSE_MAX`].
fn backoff(failures: u32) -> Duration {
    PAUSE_MIN
        .saturating_mul(1_u32 << failures.min(16))
        .min(PAUSE_MAX)
}
