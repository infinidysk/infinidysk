//! The live connection to the bound bucket (`infinidysk-lab:plans/issue-2236.md` §§2, 8).
//!
//! One [`Runtime`] per [`crate::repair::Repairs`]. It decides when the bucket may be used
//! and publishes that as a [`Session`]: the binding, a client, the write mode and a
//! cancellation token. Workers take the current session, do their I/O under its token and
//! commit only through database calls that carry its [`Binding`], so a reply that arrives
//! after a change commits nothing.
//!
//! - Activation goes through the settings save. A save that turns the bucket on or changes
//!   where or as whom it connects needs a passed connection test of exactly those settings
//!   at the current settings revision. The first activation writes and verifies a marker
//!   outside `probe/` and binds it; a later one rereads the bound marker.
//! - At startup the bound marker is read again before a session is published. Nothing is
//!   written. Failures retry in the background with backoff; startup never waits.
//! - A destination never changes while bound. Settings or variables that point elsewhere
//!   leave the binding as it is and the bucket unavailable.
//! - Network I/O never runs under the settings lock or `Repairs::lifecycle`. Commits take
//!   the lifecycle lock, so they never interleave with staging.
//! - A detach ([`super::detach`]) pauses uploads, blocks their resume while it brings
//!   repairs back, and clears the binding. It also forgets the last connection test, so
//!   only a new test and save binds a bucket again.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use infinidysk_db::Db;
use infinidysk_db::repair_bucket::{Binding, Detach, Mode};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    Bucket, Key, Lane, Marker, Problem, WriteMode,
    api::{connection_tag, fingerprint},
};
use crate::admin::Fail;
use crate::config::{Destination, Par2Bucket};

/// Settings-table key of the write mode the last passed test found for a destination.
/// Not a setting: the settings API never shows it.
const WRITE_MODE_KEY: &str = "repair_bucket.write_mode";
/// First wait before a failed reconnection is tried again; it doubles up to [`RETRY_MAX`].
const RETRY_MIN: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(30)
};
const RETRY_MAX: Duration = Duration::from_mins(15);

/// Builds a client for checked settings; tests swap in their own TLS roots.
pub(crate) type Connect = Arc<dyn Fn(&Par2Bucket) -> Result<Bucket, Problem> + Send + Sync>;

/// What workers may do with the bucket now. Replaced, never changed: a new binding
/// revision, client or mode publishes a new session and cancels the old one.
pub(crate) struct Session {
    /// One outage state and set of in-flight reads per connection revision.
    pub(crate) reads: Arc<super::read::Reads>,
    /// Carry this into every database write that follows bucket I/O.
    pub(crate) binding: Binding,
    pub(crate) client: Bucket,
    /// `None` while uploads are paused or no test has found a safe write mode. Reads
    /// work either way.
    pub(crate) write_mode: Option<WriteMode>,
    /// Resume may restore only a mode tested with this session's actual settings.
    pub(super) tested_mode: Option<WriteMode>,
    /// Cancelled when this session is replaced, the bucket is turned off, or at shutdown.
    pub(crate) cancel: CancellationToken,
    /// Keep PAR2 recovery data: the bucket and the `par2-repair` experiment are both on.
    pub(crate) save_recovery: bool,
    /// One background transfer at a time, shared by every session of this runtime.
    pub(crate) background: Arc<Semaphore>,
}

/// Where the bucket stands, for status displays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
#[schema(as = RepairBucketState)]
pub enum State {
    /// The `par2-bucket` experiment is off: no bucket I/O.
    Disabled,
    /// Off in settings. With `bound`, saved references wait for reconnection and repairs
    /// kept only in the bucket cannot be read.
    Off { bound: bool },
    /// On in settings, but no destination is bound: test the connection and save.
    Unbound,
    /// Bound, but turned off since: test the connection and save to reconnect.
    Reconnect,
    /// Reading the bound marker.
    Connecting,
    /// Connected; `uploads` is false while uploads are paused or need a new test.
    Ready { uploads: bool },
    /// The bound marker cannot be read; retried with backoff.
    Unavailable { problem: Problem },
    /// The settings point somewhere other than the bound destination. Nothing is read or
    /// written until they point back.
    Mismatch,
}

/// The `par2-bucket` and `par2-repair` experiments, as the process started with them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Experiments {
    pub bucket: bool,
    pub repair: bool,
}

impl Experiments {
    pub(crate) fn current() -> Self {
        Self {
            bucket: infinidysk_core::experiment(super::EXPERIMENT),
            repair: infinidysk_core::experiment("par2-repair"),
        }
    }
}

/// A passed connection test, as the server recorded it.
#[derive(Clone, Debug)]
struct Tested {
    revision: Uuid,
    fingerprint: String,
    write_mode: WriteMode,
}

struct Shared {
    state: State,
    tested: Option<Tested>,
    /// Bumped by every commit, so a reconnection that started before one drops its result.
    epoch: u64,
    /// Fires at shutdown; every session token is its child.
    root: CancellationToken,
    /// The running reconnection, cancelled when another change starts.
    reconnect: Option<CancellationToken>,
    save_recovery: bool,
    /// The running or last detach of this process, for status.
    detach: Option<super::detach::Progress>,
}

pub(crate) struct Runtime {
    db: Db,
    lifecycle: Arc<tokio::sync::Mutex<Option<infinidysk_db::repair_jobs::Claim>>>,
    connect: Connect,
    experiments: Experiments,
    session: watch::Sender<Option<Arc<Session>>>,
    shared: Mutex<Shared>,
    /// Orders commits. Held across a settings save that changes the bucket, never
    /// across network I/O.
    transition: tokio::sync::Mutex<()>,
    background: Arc<Semaphore>,
}

/// A bucket change a settings save makes, prepared before the settings lock.
#[must_use]
pub(crate) struct Planned {
    /// The settings revision the plan and its test were made against.
    revision: Uuid,
    change: Change,
}

impl Planned {
    /// The settings revision to require under the settings lock.
    pub(crate) const fn revision(&self) -> Uuid {
        self.revision
    }
}

enum Change {
    Disable,
    /// Only `save_recovery` changed.
    Recovery,
    Connect(Box<Prepared>),
}

struct Prepared {
    fingerprint: String,
    client: Bucket,
    write_mode: WriteMode,
    destination: [u8; 32],
    step: Step,
}

enum Step {
    /// A new marker, written and read back.
    Bind(Marker),
    /// The bound marker, read back.
    Revise(Binding),
}

/// SHA-256 of a domain and the length-prefixed normalized endpoint, bucket and prefix.
/// Region, addressing and keys are not part of it: they may change without moving.
pub(crate) fn destination_id(destination: &Destination) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"infinidysk/bucket/v1/destination\0");
    for part in [
        &destination.endpoint,
        &destination.bucket,
        &destination.prefix,
    ] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().into()
}

#[derive(Serialize, Deserialize)]
struct SavedMode {
    connection: String,
    write_mode: WriteMode,
}

pub(super) fn marker(binding: &Binding) -> Result<Marker, Problem> {
    Ok(Marker {
        key: Key::new(binding.marker_key.clone()).ok_or(Problem::Settings)?,
        sha256: binding.marker_sha256,
    })
}

fn not_saved(error: &infinidysk_db::Error) -> Fail {
    tracing::warn!(reason = %error, "repair bucket binding could not be stored");
    Fail::Failed(
        "The bucket binding could not be stored. Test the connection and save again.".into(),
    )
}

impl Runtime {
    pub(crate) fn new(
        db: Db,
        lifecycle: Arc<tokio::sync::Mutex<Option<infinidysk_db::repair_jobs::Claim>>>,
        connect: Connect,
        experiments: Experiments,
    ) -> Self {
        Self {
            db,
            lifecycle,
            connect,
            experiments,
            session: watch::Sender::new(None),
            shared: Mutex::new(Shared {
                state: if experiments.bucket {
                    State::Off { bound: false }
                } else {
                    State::Disabled
                },
                tested: None,
                epoch: 0,
                root: CancellationToken::new(),
                reconnect: None,
                save_recovery: false,
                detach: None,
            }),
            transition: tokio::sync::Mutex::new(()),
            background: Arc::new(Semaphore::new(1)),
        }
    }

    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The current session; `None` while the bucket may not be used.
    pub(crate) fn session(&self) -> Option<Arc<Session>> {
        self.session.borrow().clone()
    }

    /// Wakes on every published or withdrawn session.
    pub(crate) fn changes(&self) -> watch::Receiver<Option<Arc<Session>>> {
        self.session.subscribe()
    }

    pub(crate) fn state(&self) -> State {
        self.shared().state.clone()
    }

    fn set_state(&self, next: State) {
        self.set_state_at(None, next);
    }

    /// [`Self::set_state`] unless a commit happened after `epoch`.
    fn set_state_at(&self, epoch: Option<u64>, next: State) {
        let mut shared = self.shared();
        if shared.state == next || epoch.is_some_and(|epoch| epoch != shared.epoch) {
            return;
        }
        match &next {
            State::Unavailable { problem } => {
                tracing::warn!(reason = %problem, "repair bucket unavailable");
            }
            State::Mismatch => tracing::warn!(
                reason = "the bucket settings point to another destination than the bound one",
                "repair bucket unavailable"
            ),
            State::Ready { .. } if matches!(shared.state, State::Unavailable { .. }) => {
                tracing::info!("repair bucket reconnected");
            }
            _ => {}
        }
        shared.state = next;
    }

    /// Replaces the session and cancels the old one's I/O. Returns the new session.
    pub(super) fn publish(
        &self,
        binding: Option<(Binding, Bucket, Option<WriteMode>)>,
    ) -> Option<Arc<Session>> {
        let mut shared = self.shared();
        shared.epoch += 1;
        let next = binding.map(|(binding, client, write_mode)| {
            let cancel = shared.root.child_token();
            Arc::new(Session {
                reads: Arc::new(super::read::Reads::new(
                    binding.clone(),
                    client.clone(),
                    cancel.clone(),
                )),
                tested_mode: write_mode,
                write_mode: write_mode.filter(|_| binding.mode == Mode::Active),
                binding,
                client,
                cancel,
                save_recovery: shared.save_recovery,
                background: Arc::clone(&self.background),
            })
        });
        drop(shared);
        if let Some(old) = self.session.send_replace(next.clone()) {
            old.cancel.cancel();
        }
        next
    }

    /// Records a passed connection test of `settings` at settings `revision`. Only the
    /// latest counts.
    pub(crate) fn record_test(&self, revision: Uuid, fingerprint: String, write_mode: WriteMode) {
        self.shared().tested = Some(Tested {
            revision,
            fingerprint,
            write_mode,
        });
    }

    fn tested(&self, revision: Uuid, fingerprint: &str) -> Option<WriteMode> {
        self.shared()
            .tested
            .as_ref()
            .filter(|t| t.revision == revision && t.fingerprint == fingerprint)
            .map(|t| t.write_mode)
    }

    async fn saved_mode(&self, settings: &Par2Bucket, binding: &Binding) -> Option<WriteMode> {
        let rows = match self.db.config().await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(reason = %error, "repair bucket write mode could not be read");
                return None;
            }
        };
        let (_, value) = rows.into_iter().find(|(key, _)| key == WRITE_MODE_KEY)?;
        serde_json::from_str::<SavedMode>(&value)
            .ok()
            .filter(|saved| saved.connection == connection_tag(settings, &binding.marker_sha256))
            .map(|saved| saved.write_mode)
    }

    async fn save_mode(
        &self,
        settings: &Par2Bucket,
        binding: &Binding,
        write_mode: WriteMode,
    ) -> Result<(), infinidysk_db::Error> {
        let value = serde_json::to_string(&SavedMode {
            connection: connection_tag(settings, &binding.marker_sha256),
            write_mode,
        })
        .map_err(|_| infinidysk_db::Error::Corrupt("repair bucket write mode"))?;
        self.db
            .write_config_durable(&[(WRITE_MODE_KEY, &value)], &[])
            .await
    }

    /// Starts using the saved settings: reads the binding, rereads the bound marker in the
    /// background and publishes a session. Returns at once.
    pub(crate) fn start(self: &Arc<Self>, settings: &Par2Bucket, shutdown: CancellationToken) {
        self.shared().root = shutdown;
        self.reconcile(settings.clone());
    }

    /// Cancels any running reconnection and starts one for `settings`.
    fn reconcile(self: &Arc<Self>, settings: Par2Bucket) {
        if !self.experiments.bucket {
            return;
        }
        let (token, epoch) = {
            let mut shared = self.shared();
            shared.save_recovery = settings.saves_recovery() && self.experiments.repair;
            if let Some(old) = shared.reconnect.take() {
                old.cancel();
            }
            let token = shared.root.child_token();
            shared.reconnect = Some(token.clone());
            (token, shared.epoch)
        };
        let runtime = Arc::clone(self);
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = token.cancelled() => {}
                () = runtime.reconnect(&settings, epoch) => {}
            }
        });
    }

    async fn reconnect(&self, settings: &Par2Bucket, epoch: u64) {
        let mut wait = RETRY_MIN;
        let binding = loop {
            match self.db.repair_bucket().await {
                Ok(binding) => break binding,
                Err(error) => {
                    tracing::warn!(reason = %error, "repair bucket binding could not be read");
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(RETRY_MAX);
                }
            }
        };
        if !settings.enabled {
            if let Some(binding) = binding.as_ref().filter(|b| b.mode != Mode::Off) {
                // Forced off, or saved off before a crash: keep the references, stop I/O.
                let _transition = self.transition.lock().await;
                let _lifecycle = self.lifecycle.lock().await;
                if self.shared().epoch != epoch {
                    return;
                }
                if let Err(error) = self.db.revise_repair_bucket(binding, Mode::Off).await {
                    tracing::warn!(reason = %error, "repair bucket could not be turned off");
                }
                self.publish(None);
                self.set_state(State::Off { bound: true });
                return;
            }
            self.set_state_at(
                Some(epoch),
                State::Off {
                    bound: binding.is_some(),
                },
            );
            return;
        }
        let at = Some(epoch);
        let Some(binding) = binding else {
            self.set_state_at(at, State::Unbound);
            return;
        };
        if binding.destination != destination_id(&settings.destination()) {
            self.set_state_at(at, State::Mismatch);
            return;
        }
        if binding.mode == Mode::Off {
            self.set_state_at(at, State::Reconnect);
            return;
        }
        self.set_state_at(at, State::Connecting);
        let client = loop {
            match self.check(settings, &binding).await {
                Ok(client) => break client,
                Err(problem) => {
                    self.set_state_at(at, State::Unavailable { problem });
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(RETRY_MAX);
                }
            }
        };
        let write_mode = self.saved_mode(settings, &binding).await;
        let _transition = self.transition.lock().await;
        let _lifecycle = self.lifecycle.lock().await;
        if self.shared().epoch != epoch {
            return;
        }
        match self.db.repair_bucket().await {
            Ok(Some(current)) if current == binding => {}
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(reason = %error, "repair bucket binding could not be read");
                return;
            }
        }
        let uploads = binding.mode == Mode::Active && write_mode.is_some();
        self.publish(Some((binding, client, write_mode)));
        self.set_state(State::Ready { uploads });
    }

    /// Connects with `settings` and reads the bound marker.
    async fn check(&self, settings: &Par2Bucket, binding: &Binding) -> Result<Bucket, Problem> {
        let settings = super::checked(settings).map_err(|_| Problem::Settings)?;
        let client = (self.connect)(&settings)?;
        client
            .check_marker(Lane::Background, &marker(binding)?)
            .await?;
        Ok(client)
    }

    /// The bucket change saving `next` over `current` at settings `revision` makes,
    /// with its network part done. Holds no lock. `None` when the bucket is unaffected or
    /// the save will reject `next` itself.
    pub(crate) async fn prepare(
        &self,
        current: &Par2Bucket,
        next: &Par2Bucket,
        revision: Uuid,
    ) -> Result<Option<Planned>, Fail> {
        let planned = |change| Ok(Some(Planned { revision, change }));
        if !next.enabled {
            return if current.enabled && self.experiments.bucket {
                planned(Change::Disable)
            } else {
                Ok(None)
            };
        }
        let mut next = next.clone();
        if next.restore_keys(current).is_err() {
            return Ok(None);
        }
        let Ok(next) = super::checked(&next) else {
            return Ok(None);
        };
        let print = fingerprint(&next);
        let changed = !current.enabled || fingerprint(current) != print;
        if !self.experiments.bucket {
            return if changed {
                Err(Fail::Conflict(
                    "Enable S3-compatible storage for PAR2 repairs in Settings → Experiments and restart first."
                        .into(),
                ))
            } else {
                Ok(None)
            };
        }
        let destination = destination_id(&next.destination());
        let bound = self.db.repair_bucket().await?;
        if let Some(bound) = &bound
            && bound.destination != destination
        {
            return if changed {
                Err(Fail::Setting(
                    "par2_bucket.endpoint".into(),
                    "Repairs are bound to another bucket destination. Keep its endpoint, bucket \
                     and prefix; keys, region and addressing may change."
                        .into(),
                ))
            } else {
                Ok(None)
            };
        }
        // A passed test of these settings connects, also to recover from an outage.
        let tested = self
            .tested(revision, &print)
            .filter(|_| changed || self.state() != (State::Ready { uploads: true }));
        let Some(write_mode) = tested else {
            if changed {
                return Err(Fail::Conflict(
                    "Test the connection with these bucket settings, then save again.".into(),
                ));
            }
            return if current.save_recovery == next.save_recovery {
                Ok(None)
            } else {
                planned(Change::Recovery)
            };
        };
        let client = (self.connect)(&next).map_err(|p| Fail::Bad(p.to_string()))?;
        let step = match bound {
            None => Step::Bind(client.write_marker(write_mode).await.map_err(|problem| {
                tracing::warn!(reason = %problem, "repair bucket marker could not be written");
                Fail::Failed(problem.to_string())
            })?),
            Some(bound) => {
                let marker = marker(&bound).map_err(|p| Fail::Failed(p.to_string()))?;
                client
                    .check_marker(Lane::Background, &marker)
                    .await
                    .map_err(|problem| {
                        tracing::warn!(reason = %problem, "repair bucket marker could not be read");
                        Fail::Failed(problem.to_string())
                    })?;
                Step::Revise(bound)
            }
        };
        planned(Change::Connect(Box::new(Prepared {
            fingerprint: print,
            client,
            write_mode,
            destination,
            step,
        })))
    }

    /// Orders a settings save that changes the bucket with every other commit. Take it
    /// before the settings lock.
    pub(crate) async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.transition.lock().await
    }

    /// Applies `planned` after its settings were saved as `saved`. Call under [`Self::lock`]
    /// and only if the settings revision was still the planned one when they were saved.
    pub(crate) async fn commit(&self, planned: Planned, saved: &Par2Bucket) -> Result<(), Fail> {
        match planned.change {
            Change::Disable => {
                if let Some(token) = self.shared().reconnect.take() {
                    token.cancel();
                }
                // Cancel I/O before waiting for staging or a local backup.
                self.publish(None);
                let _lifecycle = self.lifecycle.lock().await;
                let bound = self.db.repair_bucket().await.map_err(|e| not_saved(&e))?;
                if let Some(binding) = bound.as_ref().filter(|b| b.mode != Mode::Off) {
                    self.db
                        .revise_repair_bucket(binding, Mode::Off)
                        .await
                        .map_err(|e| not_saved(&e))?;
                }
                self.set_state(State::Off {
                    bound: bound.is_some(),
                });
                Ok(())
            }
            Change::Recovery => {
                let save_recovery = saved.saves_recovery() && self.experiments.repair;
                self.shared().save_recovery = save_recovery;
                if let Some(session) = self.session()
                    && session.save_recovery != save_recovery
                {
                    let _lifecycle = self.lifecycle.lock().await;
                    if let Some(session) = self.session() {
                        self.publish(Some((
                            session.binding.clone(),
                            session.client.clone(),
                            session.tested_mode,
                        )));
                    }
                }
                Ok(())
            }
            Change::Connect(prepared) => self.activate(*prepared, saved).await,
        }
    }

    async fn activate(&self, prepared: Prepared, saved: &Par2Bucket) -> Result<(), Fail> {
        let Ok(checked) = super::checked(saved) else {
            return Err(Fail::Conflict(
                "The bucket settings changed during the save.".into(),
            ));
        };
        if !saved.enabled || fingerprint(&checked) != prepared.fingerprint {
            return Err(Fail::Conflict(
                "The bucket settings changed during the save. Test the connection and save again."
                    .into(),
            ));
        }
        if let Some(token) = self.shared().reconnect.take() {
            token.cancel();
        }
        self.shared().save_recovery = saved.saves_recovery() && self.experiments.repair;
        let _lifecycle = self.lifecycle.lock().await;
        let now = infinidysk_db::now_ms();
        let binding = match prepared.step {
            Step::Bind(marker) => self
                .db
                .bind_repair_bucket(
                    prepared.destination,
                    marker.key.as_str(),
                    marker.sha256,
                    Mode::Active,
                    now,
                )
                .await
                .map_err(|e| not_saved(&e))?,
            // Back on after being turned off; otherwise uploads stay as paused as they were.
            Step::Revise(expected) => {
                let mode = if expected.mode == Mode::Off {
                    Mode::Active
                } else {
                    expected.mode
                };
                self.db
                    .revise_repair_bucket(&expected, mode)
                    .await
                    .map_err(|e| not_saved(&e))?
            }
        };
        let Some(binding) = binding else {
            return Err(Fail::Conflict(
                "The bucket binding changed during the save. Test the connection and save again."
                    .into(),
            ));
        };
        let persisted = self
            .save_mode(&checked, &binding, prepared.write_mode)
            .await;
        let mode = persisted.as_ref().ok().map(|()| prepared.write_mode);
        let uploads = binding.mode == Mode::Active && mode.is_some();
        self.publish(Some((binding, prepared.client, mode)));
        self.shared().tested = None;
        self.set_state(State::Ready { uploads });
        persisted.map_err(|e| not_saved(&e))
    }

    /// Pauses or resumes uploads, eviction and collection. Reads go on either way. The
    /// choice is saved with the binding and survives restarts.
    pub(crate) async fn set_uploads(&self, on: bool) -> Result<(), Fail> {
        let not_ready = || Fail::Conflict("The bucket is not connected.".into());
        let _transition = self.transition.lock().await;
        if on && self.detaching() {
            return Err(Fail::Conflict(
                "Repairs are coming back from the bucket for a detach. Uploads stay paused until it ends."
                    .into(),
            ));
        }
        let session = self.session().ok_or_else(not_ready)?;
        if on && session.tested_mode.is_none() {
            return Err(Fail::Conflict(
                "Test the connection and save the bucket settings to resume uploads.".into(),
            ));
        }
        let mode = if on { Mode::Active } else { Mode::Paused };
        if session.binding.mode == mode {
            return Ok(());
        }
        let _lifecycle = self.lifecycle.lock().await;
        let current = self.session().ok_or_else(not_ready)?;
        if current.binding != session.binding {
            return Err(Fail::Conflict("The bucket changed; try again.".into()));
        }
        let binding = self
            .db
            .revise_repair_bucket(&session.binding, mode)
            .await
            .map_err(|e| not_saved(&e))?
            .ok_or_else(|| Fail::Conflict("The bucket changed; try again.".into()))?;
        self.publish(Some((binding, session.client.clone(), session.tested_mode)));
        self.set_state(State::Ready { uploads: on });
        Ok(())
    }

    /// Takes the settings-transition and lifecycle locks, in the order every commit
    /// takes them. Never hold it across network I/O.
    pub(super) async fn hold(&self) -> Hold<'_> {
        let transition = self.transition.lock().await;
        let lifecycle = self.lifecycle.lock().await;
        Hold {
            _transition: transition,
            _lifecycle: lifecycle,
        }
    }

    pub(super) fn detach_progress(&self) -> Option<super::detach::Progress> {
        self.shared().detach.clone()
    }

    pub(super) fn set_detach(&self, progress: super::detach::Progress) {
        self.shared().detach = Some(progress);
    }

    pub(super) fn update_detach(&self, change: impl FnOnce(&mut super::detach::Progress)) {
        if let Some(progress) = self.shared().detach.as_mut() {
            change(progress);
        }
    }

    /// A detach is bringing repairs back: uploads may not resume.
    pub(super) fn detaching(&self) -> bool {
        self.shared()
            .detach
            .as_ref()
            .is_some_and(super::detach::Progress::running)
    }

    /// Pauses uploads, eviction and collection for a detach and returns the session to
    /// read with. Reads go on. Saved with the binding, so a restart stays paused.
    pub(super) async fn pause_for_detach(&self, _hold: &Hold<'_>) -> Result<Arc<Session>, Fail> {
        let not_ready = || Fail::Conflict("The bucket is not connected.".into());
        let session = self.session().ok_or_else(not_ready)?;
        if session.binding.mode == Mode::Paused {
            return Ok(session);
        }
        let binding = self
            .db
            .revise_repair_bucket(&session.binding, Mode::Paused)
            .await
            .map_err(|e| not_saved(&e))?
            .ok_or_else(|| Fail::Conflict("The bucket changed; try again.".into()))?;
        let paused = self
            .publish(Some((binding, session.client.clone(), session.tested_mode)))
            .ok_or_else(not_ready)?;
        self.set_state(State::Ready { uploads: false });
        Ok(paused)
    }

    /// Clears `expected` once no repair is kept only in the bucket. Ends every session
    /// and reconnection and forgets the last connection test, so only a new test and save
    /// can bind a bucket again. Saved references and bucket objects stay.
    pub(super) async fn detach(
        &self,
        _hold: &Hold<'_>,
        expected: &Binding,
    ) -> Result<Detach, infinidysk_db::Error> {
        let detached = self.db.detach_repair_bucket(expected).await?;
        if detached != Detach::Detached {
            return Ok(detached);
        }
        {
            let mut shared = self.shared();
            if let Some(token) = shared.reconnect.take() {
                token.cancel();
            }
            shared.tested = None;
        }
        self.publish(None);
        // Off stays off; anything else had the bucket on in settings.
        let next = match self.state() {
            State::Off { .. } => State::Off { bound: false },
            State::Disabled => State::Disabled,
            _ => State::Unbound,
        };
        self.set_state(next);
        tracing::info!("repair bucket detached; its objects stay in the bucket");
        Ok(detached)
    }

    /// Publishes a session for `binding` through `client`, as a reconnection would.
    #[cfg(test)]
    pub(super) fn connect_for_test(&self, binding: Binding, client: Bucket, mode: WriteMode) {
        let uploads = binding.mode == Mode::Active;
        self.publish(Some((binding, client, Some(mode))));
        self.set_state(State::Ready { uploads });
    }
}

/// Both locks of a commit; see [`Runtime::hold`].
pub(super) struct Hold<'a> {
    _transition: tokio::sync::MutexGuard<'a, ()>,
    _lifecycle: tokio::sync::MutexGuard<'a, Option<infinidysk_db::repair_jobs::Claim>>,
}
