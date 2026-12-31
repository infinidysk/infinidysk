//! Library conversion (`infinidysk-lab:docs/strm-support-proposal.md` §4.4-§4.5 and §5):
//! moves the pointers in the library folders to the confirmed form (symlinks or STRM files, the
//! STRM key, the public URL, the mount directory), tells the Arrs, and retires C#'s
//! earlier STRM key form and replaced keys once nothing uses them.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::ops::Range;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use infinidysk_arr::Arr;
use infinidysk_arr::library::{self as arr_library, Media};
use infinidysk_core::{ItemId, media};
use infinidysk_db::{Conversion, ConversionOwner, Db, Item, now_ms};
use infinidysk_vfs::Vfs;
use infinidysk_webdav::WebDav;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt as _;
use tokio::sync::{Notify, RwLock, RwLockReadGuard};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::admin::{Admin, ApiError, Fail};
use crate::arr::Discovery;
use crate::config::{self, ConfigStore, ImportStrategy, Settings};
use crate::confined::{Entry, Publish, Root};
use crate::handoff::{self, MAX_STRM_BYTES, MAX_SUBTITLE_BYTES};
use crate::upgrade::{LEGACY_STRM_KEY, LegacyStrm, PathSource};
use gate::{Gated, Gates, folder_of};

mod altmount;
mod gate;
#[cfg(test)]
mod stall;

pub(crate) use altmount::{PointerResolver, RollbackOptions, rollback_imported};

/// Config key: the [`Confirmed`] form.
const FORM_KEY: &str = "library.form";
/// Config key: a [`Run`] that must finish.
const RUN_KEY: &str = "library.run";
/// Config key: [`PreviousKey`]s still accepted.
const KEYS_KEY: &str = "library.previous_keys";
/// Config key: the [`Sweep`] of C#'s earlier key form.
const SWEEP_KEY: &str = "library.sweep";
/// How long a replaced key or C#'s earlier form keeps working once unused.
const GRACE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const TICK: Duration = Duration::from_secs(60);
const HOUR_MS: i64 = 60 * 60 * 1000;
/// Problems listed in full; the rest are counted.
const LISTED: usize = 200;
const RESCAN_POLL: Duration = Duration::from_secs(2);
const RESCAN_TIMEOUT: Duration = Duration::from_mins(30);
const MAPPING_CHANGED: &str = "Arr instances or library folders changed during conversion";
/// Pause between sweep rewrites, so the sweep never competes with playback.
const SWEEP_PACE: Duration = Duration::from_millis(20);

/// Journal steps (§4.5): recorded, target written, owners moved, then waiting for the
/// Arr rescan. Rows are forgotten once done.
const INTENT: i16 = 1;
const WRITTEN: i16 = 2;
const MOVED: i16 = 3;
const CONVERTED: i16 = 4;

/// What library pointers look like in one form. The STRM key is kept as an id only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Form {
    strategy: ImportStrategy,
    public_url: String,
    key_id: String,
    mount_dir: String,
}

impl Form {
    fn of(s: &Settings) -> Self {
        Self {
            strategy: s.imports.strategy,
            public_url: s.network.public_url.clone(),
            key_id: infinidysk_webdav::strm_key(&s.imports.strm_key.0, "library-form")[..16]
                .to_owned(),
            mount_dir: s.mount.dir.trim_end_matches('/').to_owned(),
        }
    }

    /// Whether a library in the `confirmed` form already suits `self`; symlinks ignore
    /// the STRM address and key.
    fn fits(&self, confirmed: &Self) -> bool {
        if self.strategy == ImportStrategy::Symlinks
            && confirmed.strategy == ImportStrategy::Symlinks
        {
            self.mount_dir == confirmed.mount_dir
        } else {
            self == confirmed
        }
    }
}

/// The form confirmed through a preview, plus every mount directory library symlinks
/// pointed into before.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Confirmed {
    form: Option<Form>,
    mount_dirs: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Run {
    cancelled: bool,
    /// Library folders the preview found unusable and the admin left out.
    excluded: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PreviousKey {
    key: String,
    added_ms: i64,
    uses: u64,
    last_used_ms: Option<i64>,
    /// When the library was rewritten away from it; its grace period starts then.
    rewritten_ms: Option<i64>,
}

impl PreviousKey {
    fn retires_ms(&self) -> Option<i64> {
        let quiet = self.rewritten_ms?.max(self.last_used_ms.unwrap_or(0));
        Some(quiet + GRACE_MS)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Sweep {
    /// Last path rewritten per root in the current pass.
    positions: BTreeMap<String, String>,
    /// Earlier-form STRMs found in the current pass.
    found: u64,
    /// Total rewritten.
    rewritten: u64,
    /// When a pass first found none.
    clean_ms: Option<i64>,
    /// No pass before this.
    next_ms: i64,
}

/// A pointer to one of our items.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Pointer {
    /// A symlink and its link text.
    Link(String),
    /// A STRM file and its exact content.
    Strm(String),
}

impl Pointer {
    const fn is_link(&self) -> bool {
        matches!(self, Self::Link(_))
    }

    fn text(&self) -> &str {
        match self {
            Self::Link(t) | Self::Strm(t) => t,
        }
    }

    const fn new(link: bool, text: String) -> Self {
        if link {
            Self::Link(text)
        } else {
            Self::Strm(text)
        }
    }
}

/// What counts as one of our pointers.
#[derive(Clone, Debug, Default)]
struct Known {
    /// Discovery accepts old addresses. A destination must use these current ones.
    mount_dir: String,
    public_url: String,
    mount_dirs: Vec<String>,
    keys: Vec<String>,
    /// C#'s earlier key form is still accepted.
    legacy: bool,
    /// Folders a walk does not enter: the mount and the completed STRM directory, which
    /// may sit inside a library folder.
    skip: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub(crate) struct Found {
    pub(crate) path: PathBuf,
    pub(crate) item: ItemId,
    pointer: Pointer,
    /// A STRM signed in C#'s earlier key form.
    legacy: bool,
}

/// The form pointers are converted to.
#[derive(Clone, Debug)]
struct Target {
    strategy: ImportStrategy,
    public_url: String,
    key: String,
    mount_dir: String,
}

impl Target {
    fn of(s: &Settings) -> Self {
        Self {
            strategy: s.imports.strategy,
            public_url: s.network.public_url.clone(),
            key: s.imports.strm_key.0.clone(),
            mount_dir: s.mount.dir.trim_end_matches('/').to_owned(),
        }
    }

    fn link(&self, item: ItemId) -> Pointer {
        Pointer::Link(format!("{}/{}", self.mount_dir, item.ids_path()))
    }

    fn strm(&self, item: ItemId, name: &str) -> Pointer {
        let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
        Pointer::Strm(handoff::strm_url(&self.public_url, &self.key, item, ext))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Keep,
    /// Same path, new content.
    Rewrite(Pointer),
    /// A subtitle pointer becomes the subtitle's bytes.
    Copy,
    /// A new name in the other form.
    Move(PathBuf, Pointer),
    Skip(&'static str),
    /// Its item no longer exists.
    Dangling,
}

/// An Arr file a converted pointer was, as journalled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Owned {
    instance: Uuid,
    /// Arr-side paths.
    from: String,
    to: String,
    file_id: Option<i64>,
    /// Absent where the Arr takes no rescans.
    media: Option<Media>,
    /// What its rescan resets.
    details: Value,
    /// Episodes or the movie to monitor again.
    monitor: Vec<i64>,
    settled: bool,
    /// Whether it still waited for an earlier restore before this move; a
    /// rollback keeps it waiting. Rows journaled before this field read `false`.
    #[serde(default)]
    was_pending: bool,
}

impl Owned {
    fn at_target<'a>(
        &self,
        current: &'a [(Uuid, infinidysk_db::ArrOwner)],
    ) -> Option<&'a infinidysk_db::ArrOwner> {
        current.iter().find_map(|(id, file)| {
            (*id == self.instance && file.path == self.to && file.file_id == self.file_id)
                .then_some(file)
        })
    }
}

/// Why a job stopped early.
#[derive(Debug)]
enum Stop {
    Cancelled,
    Wait(String),
    /// A folder did not answer; the others go on.
    Stalled(String),
}

/// `result`, with a folder that did not answer noted in `waiting` instead.
fn defer(result: Result<(), Stop>, waiting: &mut Option<String>) -> Result<(), Stop> {
    match result {
        Err(Stop::Stalled(reason)) => {
            waiting.get_or_insert(reason);
            Ok(())
        }
        other => other,
    }
}

/// What the job loop does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// Nothing to convert: sweep, then sleep.
    Idle,
    /// Look again at once.
    Again,
    /// Sleep until woken or the next tick.
    Later,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ConversionState {
    #[default]
    Idle,
    Running,
    Waiting,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PreviewState {
    #[default]
    None,
    Running,
    Ready,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct Problem {
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize, ToSchema)]
pub struct Progress {
    /// `walking`, `converting`, `rescanning`, `sweeping`.
    pub phase: String,
    pub folder: Option<String>,
    /// Pointers to look at and looked at.
    pub total: u64,
    pub done: u64,
    pub converted: u64,
    pub rewritten: u64,
    pub copied: u64,
    pub rescans_total: u64,
    pub rescans_done: u64,
    /// Pointers to items that no longer exist; never deleted.
    pub dangling: u64,
    pub problems: Vec<Problem>,
    pub problems_total: u64,
}

impl Progress {
    fn problem(&mut self, path: &Path, reason: impl Into<String>) {
        let (path, reason) = (path.display().to_string(), reason.into());
        if self
            .problems
            .iter()
            .any(|p| p.path == path && p.reason == reason)
        {
            return;
        }
        self.problems_total += 1;
        if self.problems.len() < LISTED {
            self.problems.push(Problem { path, reason });
        }
    }
}

/// A change to preview: what is not given stays as saved.
#[derive(Clone, Debug, Default, Deserialize, ToSchema)]
#[serde(default)]
pub struct PreviewRequest {
    pub strategy: Option<ImportStrategy>,
    pub public_url: Option<String>,
    pub mount_dir: Option<String>,
    /// Generate a new STRM key.
    pub new_key: bool,
}

impl PreviewRequest {
    fn apply(&self, s: &mut Settings, key: Option<&str>) {
        if let Some(strategy) = self.strategy {
            s.imports.strategy = strategy;
        }
        if let Some(url) = &self.public_url {
            url.clone_into(&mut s.network.public_url);
        }
        if let Some(dir) = &self.mount_dir {
            dir.clone_into(&mut s.mount.dir);
        }
        if let Some(key) = key {
            key.clone_into(&mut s.imports.strm_key.0);
        }
    }
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct FolderCheck {
    pub path: String,
    pub arr_path: String,
    /// Usable; otherwise left out with `reason`.
    pub ok: bool,
    pub reason: Option<String>,
    pub convert: u64,
    pub rewrite: u64,
    /// Arr root folders inside it, as `<Arr>: <root>`.
    pub arr_roots: Vec<String>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct ArrCount {
    pub name: String,
    pub files: u64,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct Preview {
    pub strategy: ImportStrategy,
    pub public_url: String,
    pub mount_dir: String,
    pub new_key: bool,
    pub folders: Vec<FolderCheck>,
    /// STRMs in the completed STRM directory rewritten in place.
    pub strm_dir_rewrite: u64,
    pub convert: u64,
    pub rewrite: u64,
    /// Subtitle pointers that become real files.
    pub copy: u64,
    pub dangling: u64,
    pub arrs: Vec<ArrCount>,
    pub skipped: Vec<Problem>,
    pub skipped_total: u64,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct KeyView {
    pub added_ms: i64,
    pub uses: u64,
    pub last_used_ms: Option<i64>,
    /// Absent until the library was rewritten away from it.
    pub retires_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct LegacyView {
    pub uses: u64,
    pub last_used_ms: Option<i64>,
    pub rewritten: u64,
    /// When a full sweep first found none left.
    pub clean_ms: Option<i64>,
    pub retires_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct LibraryView {
    pub state: ConversionState,
    /// Why it waits.
    pub reason: Option<String>,
    /// The strategy the running or cancelled conversion converts to.
    pub target: Option<ImportStrategy>,
    pub progress: Progress,
    pub preview_state: PreviewState,
    pub preview: Option<Preview>,
    /// The saved settings are the confirmed form; otherwise a preview applies them.
    pub form_current: bool,
    /// Arr files waiting for a rescan.
    pub pending_remaps: u64,
    pub previous_keys: Vec<KeyView>,
    /// On installs imported from C#, while its earlier STRM key form is accepted.
    pub legacy: Option<LegacyView>,
    /// On installs imported from altmount, while its old path-based symlinks are accepted.
    pub altmount_paths: Option<LegacyView>,
    /// While symlinks imported from Decypharr are accepted.
    pub decypharr_paths: Option<LegacyView>,
    /// On installs imported from altmount, while its `/api/files/stream` STRM URLs are accepted.
    pub altmount_strm: Option<LegacyView>,
    /// While signed Decypharr STRM links are accepted.
    pub decypharr_strm: Option<LegacyView>,
}

#[derive(Default)]
struct Job {
    state: ConversionState,
    reason: Option<String>,
    target: Option<ImportStrategy>,
    progress: Progress,
    preview_state: PreviewState,
    /// Requested, or finished with its result; the generated key stays here.
    preview: Option<(PreviewRequest, Option<String>, Option<Preview>)>,
    /// Counts preview requests, so a confirm knows its preview was not replaced.
    preview_gen: u64,
    cancel: CancellationToken,
    /// Last attempt at pending Arr rescans.
    remapped_ms: i64,
}

impl Job {
    fn request_preview(&mut self, req: PreviewRequest, key: Option<String>) {
        self.preview = Some((req, key, None));
        self.preview_state = PreviewState::Running;
        self.preview_gen += 1;
    }

    /// The finished preview to confirm, left in place, with its generation.
    fn finished_preview(&self) -> Option<(u64, PreviewRequest, Option<String>, Preview)> {
        let (req, key, Some(preview)) = self.preview.as_ref()? else {
            return None;
        };
        Some((self.preview_gen, req.clone(), key.clone(), preview.clone()))
    }

    /// Stores `result` unless a newer request replaced the one it was computed for.
    fn finish_preview(&mut self, generation: u64, result: Preview) {
        if self.preview_gen != generation {
            return;
        }
        if let Some((_, _, done)) = self.preview.as_mut() {
            *done = Some(result);
            self.preview_state = PreviewState::Ready;
        }
    }

    fn preview_ready(&self, generation: u64) -> bool {
        self.preview_gen == generation && matches!(self.preview, Some((_, _, Some(_))))
    }

    /// Drops the confirmed preview unless a newer one replaced it.
    fn confirmed_preview(&mut self, generation: u64) {
        if self.preview_ready(generation) {
            self.preview = None;
            self.preview_state = PreviewState::None;
        }
    }
}

/// What the converter needs from the rest of the app.
pub struct Parts {
    /// The same config snapshot that installed the VFS lookup counter.
    pub(crate) path_source: PathSource,
    pub db: Db,
    pub vfs: Arc<Vfs>,
    pub handoff: Arc<handoff::Writer>,
    pub dav: Arc<WebDav>,
    pub config: Arc<RwLock<ConfigStore>>,
    pub discovery: Arc<Discovery>,
    /// What FUSE mounted.
    pub mount_dir: String,
    pub busy: Box<dyn Fn() -> bool + Send + Sync>,
}

pub struct Library {
    parts: Parts,
    job: Mutex<Job>,
    wake: Notify,
    /// Every filesystem call goes through these.
    gates: Gates,
    /// Held while the saved run is written. `start` and `cancel` save under it and then
    /// cancel the pass in flight, so a finishing pass that finds its pass not cancelled
    /// under it clears only the run it ran.
    saving: tokio::sync::Mutex<()>,
    /// Held while the replaced keys are read, changed and saved, so one change does not
    /// save over another: keys revoked meanwhile stay revoked. Taken after a write
    /// permit, never before one, so revoking does not wait behind a write pause.
    keys: tokio::sync::Mutex<()>,
    /// Held while C#'s earlier STRM key form or its sweep state is retired or cleared,
    /// so stopping it never races with a sweep or key check. Taken after a write permit,
    /// never before one, so manual stop does not wait behind a write pause.
    legacy: tokio::sync::Mutex<()>,
    /// Held while import compatibility flags or sweep states are retired or saved, so a
    /// sweep in flight never resurrects a retired flag and concurrent stops serialize
    /// `legacy_paths` cleanup. Taken after a write permit, never before one.
    altmount: tokio::sync::Mutex<()>,
    /// Set when deleting `legacy_paths` after the last import flag retired failed or was
    /// interrupted by a restart; the tick retries it.
    altmount_cleanup: std::sync::atomic::AtomicBool,
    /// Bumped on every manual sweep wake so an in-flight sweep never overwrites a newer
    /// wake with a 24-hour `next_ms` delay.
    altmount_wake_gen: AtomicU64,
    /// Per-mode verification state of altmount sweep retirement in this process:
    /// `0` = unverified since boot (blocks retirement until a fresh complete sweep
    /// succeeds), `1` = verified clean and saved, `2` = clearing `clean_ms` failed to
    /// save (blocks retirement, hides stale `clean_ms` in views, and forces a fresh
    /// quiet clock on the next sweep).
    altmount_paths_sweep: std::sync::atomic::AtomicU8,
    altmount_strm_sweep: std::sync::atomic::AtomicU8,
}

impl Library {
    /// Loads the confirmed form (the saved settings on first start) and the replaced keys
    /// `/view` still accepts. The mounted folder and the stored one (before environment
    /// overrides; a C# install's mount folder after an upgrade) join the former mount
    /// folders, so links into them stay ours when the mount moves.
    pub async fn load(parts: Parts) -> Self {
        let library = Self {
            parts,
            job: Mutex::default(),
            wake: Notify::new(),
            gates: Gates::new(gate::STALL),
            saving: tokio::sync::Mutex::new(()),
            keys: tokio::sync::Mutex::new(()),
            legacy: tokio::sync::Mutex::new(()),
            altmount: tokio::sync::Mutex::new(()),
            altmount_cleanup: std::sync::atomic::AtomicBool::new(false),
            altmount_wake_gen: AtomicU64::new(0),
            altmount_paths_sweep: std::sync::atomic::AtomicU8::new(0),
            altmount_strm_sweep: std::sync::atomic::AtomicU8::new(0),
        };
        if !library.altmount_paths_accepted()
            && !library.altmount_strm_accepted()
            && library.parts.db.has_legacy_paths().await.unwrap_or(true)
        {
            library.altmount_cleanup.store(true, Ordering::Relaxed);
        }
        let mut confirmed: Confirmed = library.stored(FORM_KEY).await.unwrap_or_default();
        let settings = library.settings().await;
        let mut mount_dirs = confirmed.mount_dirs.clone();
        let stored_mount = library
            .stored::<crate::config::Mount>("mount")
            .await
            .unwrap_or_default();
        for dir in [
            &settings.mount.dir,
            &library.parts.mount_dir,
            &stored_mount.dir,
        ] {
            mount_dirs.push(dir.trim_end_matches('/').to_owned());
        }
        mount_dirs.retain(|d| !d.is_empty());
        mount_dirs.sort();
        mount_dirs.dedup();
        if confirmed.form.is_none() || mount_dirs != confirmed.mount_dirs {
            confirmed.form.get_or_insert_with(|| Form::of(&settings));
            confirmed.mount_dirs = mount_dirs;
            library.store(FORM_KEY, &confirmed).await;
        }
        let keys: Vec<PreviousKey> = library.stored(KEYS_KEY).await.unwrap_or_default();
        library.publish_keys(&keys);
        if let Some(run) = library.stored::<Run>(RUN_KEY).await {
            library.lock().state = if run.cancelled {
                ConversionState::Cancelled
            } else {
                ConversionState::Running
            };
        }
        library
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Job> {
        self.job.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn settings(&self) -> Settings {
        self.parts.config.read().await.settings().clone()
    }

    async fn conversion_settings(&self) -> (Settings, Mapping) {
        let store = self.parts.config.read().await;
        let settings = store.settings().clone();
        let config = store.library_mapping.clone();
        drop(store);
        let discovery = &self.parts.discovery;
        let mapping = Mapping {
            config,
            revision: discovery.identity.try_read().ok().map(|id| *id),
            discovery: Arc::clone(discovery),
            arrs: crate::app::arr_instances(&settings.arr_instances).into(),
        };
        (settings, mapping)
    }

    async fn stored<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        stored(&self.parts.db, key).await
    }

    async fn try_store<T: Serialize>(&self, key: &str, value: &T) -> bool {
        let Ok(value) = serde_json::to_string(value) else {
            warn!(key, "could not serialize library state");
            return false;
        };
        if let Err(error) = self.parts.db.write_config(&[(key, &value)], &[]).await {
            warn!(reason = %error, key, "could not save library state");
            return false;
        }
        true
    }

    async fn store<T: Serialize>(&self, key: &str, value: &T) {
        let _ = self.try_store(key, value).await;
    }

    async fn forget(&self, key: &str) {
        if let Err(error) = self.parts.db.write_config(&[], &[key]).await {
            warn!(reason = %error, key, "could not save library state");
        }
    }

    /// Lets `/view` accept `keys` beside the current one.
    fn publish_keys(&self, keys: &[PreviousKey]) {
        let mut access = self
            .parts
            .dav
            .access
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let counters: HashMap<String, Arc<AtomicU64>> = access.previous_strm.drain(..).collect();
        access.previous_strm = keys
            .iter()
            .map(|k| {
                let uses = counters.get(&k.key).cloned().unwrap_or_default();
                (k.key.clone(), uses)
            })
            .collect();
    }

    /// Starts the grace period of the replaced keys a run rewrote the library away from:
    /// those of `seen`, the keys it read STRMs with when it started, that are still saved.
    async fn rewritten(&self, seen: &[PreviousKey]) {
        // The write permit first: revoking saves without one.
        let _writing = self.parts.db.write_permit().await;
        let _saving = self.keys.lock().await;
        // Read again: the permit may have waited behind a write pause. A key revoked or
        // retired since stays gone, and one replaced since was not rewritten by this run.
        let mut keys: Vec<PreviousKey> = self.stored(KEYS_KEY).await.unwrap_or_default();
        let now = now_ms();
        let mut changed = false;
        for k in keys.iter_mut().filter(|k| k.rewritten_ms.is_none()) {
            if seen
                .iter()
                .any(|s| s.key == k.key && s.added_ms == k.added_ms)
            {
                k.rewritten_ms = Some(now);
                changed = true;
            }
        }
        if changed {
            self.store(KEYS_KEY, &keys).await;
        }
    }

    /// Cancel retirement durably before unlinking or closing a move. When the
    /// signature is unreadable, any still accepted key could be in use.
    async fn keep_keys(&self, key: Option<&str>) -> Result<(), String> {
        let db = &self.parts.db;
        let _writing = db.write_permit().await;
        let _saving = self.keys.lock().await;
        let mut keys: Vec<PreviousKey> = try_stored(db, KEYS_KEY).await?.unwrap_or_default();
        if key.is_some_and(|key| !keys.iter().any(|k| k.key == key)) {
            return Err("a STRM key changed during conversion".into());
        }
        let mut changed = false;
        for saved in keys
            .iter_mut()
            .filter(|k| key.is_none_or(|key| k.key == key))
        {
            changed |= saved.rewritten_ms.take().is_some();
        }
        if changed {
            let value = serde_json::to_string(&keys).map_err(|e| e.to_string())?;
            db.write_config_durable(&[(KEYS_KEY, &value)], &[])
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Cancel C#'s earlier STRM form retirement durably before unlinking or closing a move.
    async fn keep_legacy(&self) -> Result<(), String> {
        let db = &self.parts.db;
        let _writing = db.write_permit().await;
        let _legacy = self.legacy.lock().await;
        let Some(mut sweep) = try_stored::<Sweep>(db, SWEEP_KEY).await? else {
            return Ok(());
        };
        if sweep.clean_ms.take().is_some() {
            sweep.next_ms = 0;
            let value = serde_json::to_string(&sweep).map_err(|e| e.to_string())?;
            db.write_config_durable(&[(SWEEP_KEY, &value)], &[])
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Stops accepting every replaced key, now and after a restart.
    async fn revoke_keys(&self) {
        let _saving = self.keys.lock().await;
        self.store(KEYS_KEY, &Vec::<PreviousKey>::new()).await;
        self.publish_keys(&[]);
    }

    fn legacy_accepted(&self) -> bool {
        self.parts
            .dav
            .access
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .legacy_strm
            .is_some()
    }

    async fn known(&self, settings: &Settings) -> Known {
        let keys: Vec<PreviousKey> = self.stored(KEYS_KEY).await.unwrap_or_default();
        let confirmed: Confirmed = self.stored(FORM_KEY).await.unwrap_or_default();
        self.known_from(settings, keys, confirmed).await
    }

    /// Missing a saved key or former mount could make a valid pointer look
    /// foreign. Recovery and strict library reads must wait on a read error.
    async fn saved_forms(&self) -> Result<(Vec<PreviousKey>, Confirmed), String> {
        let keys: Vec<PreviousKey> = try_stored(&self.parts.db, KEYS_KEY)
            .await?
            .unwrap_or_default();
        let confirmed: Confirmed = try_stored(&self.parts.db, FORM_KEY)
            .await?
            .unwrap_or_default();
        Ok((keys, confirmed))
    }

    /// Checking a journaled STRM needs only its signature. Probing the mount
    /// or completed folder here could delay recovery on an unrelated stall.
    fn strm_signatures(&self, settings: &Settings, keys: Vec<PreviousKey>) -> Known {
        Known {
            keys: std::iter::once(settings.imports.strm_key.0.clone())
                .chain(keys.into_iter().map(|k| k.key))
                .collect(),
            legacy: self.legacy_accepted(),
            ..Known::default()
        }
    }

    async fn known_from(
        &self,
        settings: &Settings,
        keys: Vec<PreviousKey>,
        confirmed: Confirmed,
    ) -> Known {
        let mut mount_dirs = mount_dirs_of(confirmed, settings);
        mount_dirs.push(self.parts.mount_dir.trim_end_matches('/').to_owned());
        mount_dirs.sort();
        mount_dirs.dedup();
        let mut skip: Vec<PathBuf> = mount_dirs
            .iter()
            .chain(std::iter::once(&settings.imports.strm_dir))
            .map(PathBuf::from)
            .collect();
        for raw in skip.clone() {
            let path = raw.clone();
            if let Ok(resolved) = self.gates.run(&raw, move |_| fs::canonicalize(path)).await {
                skip.push(resolved);
            }
        }
        Known {
            mount_dir: settings.mount.dir.trim_end_matches('/').to_owned(),
            public_url: settings.network.public_url.clone(),
            mount_dirs,
            skip,
            ..self.strm_signatures(settings, keys)
        }
    }

    /// Prove the reserved roots cannot also be reached through another
    /// mapping. A stalled folder must fail this check just like a read error.
    pub(crate) async fn reserved_roots(&self, settings: &Settings) -> Result<Vec<PathBuf>, String> {
        let paths = self.parts.discovery.holy_roots(settings).await?;
        if !paths.is_empty() {
            // The settings check catches lexical overlap. Catch a second
            // spelling of the same directory through a configured alias too.
            let mut resolved: Vec<PathBuf> = Vec::new();
            for dir in &settings.imports.library_dirs {
                let raw = PathBuf::from(&dir.path);
                let path = self
                    .gates
                    .run(Path::new(&dir.path), move |_| fs::canonicalize(raw))
                    .await
                    .map_err(|e| format!("cannot resolve library folder {}: {e}", dir.path))?;
                if resolved
                    .iter()
                    .any(|p| p.starts_with(&path) || path.starts_with(p))
                {
                    return Err("library folder aliases overlap a second mapping".into());
                }
                resolved.push(path);
            }
        }
        Ok(paths)
    }

    /// Our pointers in the library folders, in path order; any unreadable folder or file,
    /// or a folder that stops answering, fails. A pointer left unread would pass for one
    /// that is not there. With `strict`, so does a saved key or former mount folder that
    /// cannot be read.
    pub(crate) async fn pointers(
        &self,
        settings: &Settings,
        strict: bool,
    ) -> Result<Vec<Found>, String> {
        let known = if strict {
            let (keys, confirmed) = self.saved_forms().await?;
            self.known_from(settings, keys, confirmed).await
        } else {
            self.known(settings).await
        };
        let mut all = Vec::new();
        for dir in &settings.imports.library_dirs {
            let walked = walked(&self.gates, &dir.path, &known)
                .await
                .map_err(|e| match e {
                    Gated::Failed(e) => format!("library folder {}: {e}", dir.path),
                    Gated::Stalled(reason) => reason,
                })?;
            if let Some(reason) = walked.reason {
                return Err(format!(
                    "library folder {}: {} files could not be read: {reason}",
                    dir.path, walked.unread
                ));
            }
            all.extend(walked.found);
        }
        Ok(all)
    }

    /// Runs previews, conversions, rescans and the C# key sweep, one at a time.
    pub async fn run(self: Arc<Self>) {
        loop {
            // Subscribe before checking identity so a pass that finishes
            // between the check and the wait still wakes this conversion.
            let mut discovery = self.parts.discovery.subscribe_passes();
            self.tick().await;
            let cancel = {
                let mut job = self.lock();
                job.cancel = CancellationToken::new();
                job.cancel.clone()
            };
            let preview = {
                let job = self.lock();
                job.preview
                    .as_ref()
                    .filter(|(_, _, done)| done.is_none())
                    .map(|(req, key, _)| (job.preview_gen, req.clone(), key.clone()))
            };
            let next = if let Some((generation, req, key)) = preview {
                self.preview(generation, &req, key.as_deref(), &cancel)
                    .await;
                Next::Again
            } else {
                self.convert(&cancel).await
            };
            if next == Next::Idle {
                self.sweep(&cancel).await;
            } else if next == Next::Later && self.lock().state != ConversionState::Running {
                // Even when a conversion waits on the mount or an Arr, an altmount STRM
                // sweep does not need the mount and should not stall behind it.
                self.sweep_altmount(&cancel).await;
            }
            if next != Next::Again || cancel.is_cancelled() {
                tokio::select! {
                    () = self.wake.notified() => {}
                    _ = discovery.changed(), if next == Next::Later => {}
                    () = tokio::time::sleep(TICK) => {}
                }
            }
        }
    }

    fn interrupt(&self) {
        self.lock().cancel.cancel();
        self.wake.notify_one();
    }

    /// Runs one unit of database writes under a write permit, so a write pause waits for
    /// that unit only. Filesystem and Arr calls stay outside: a hung mount or a slow
    /// rescan would hold every new permit back behind the waiting pause.
    async fn writing<F: Future>(&self, write: F) -> F::Output {
        let _writing = self.parts.db.write_permit().await;
        write.await
    }

    /// Wait out a write pause before pinning the mapping. An Arr may
    /// change while the database is paused or a rescan is in flight.
    async fn write_mapped<T>(
        &self,
        mapping: &Mapping,
        write: impl Future<Output = Result<T, infinidysk_db::Error>>,
    ) -> Result<T, String> {
        let _writing = self.parts.db.write_permit().await;
        let _pin = mapping.pin().ok_or(MAPPING_CHANGED)?;
        write.await.map_err(|e| e.to_string())
    }

    /// Why library pointers may be between two places now: a conversion runs or left
    /// moves unfinished.
    pub(crate) async fn moving(&self) -> Result<Option<&'static str>, infinidysk_db::Error> {
        if self.lock().state == ConversionState::Running {
            return Ok(Some("a library conversion is running"));
        }
        let journal = self.parts.db.conversions().await?;
        // A row outside every configured folder waits for its folder to come back;
        // the folders maintenance walks are not part of it.
        let folders = folders(&self.settings().await);
        Ok(journal
            .iter()
            .any(|c| {
                c.state < CONVERTED && folders.iter().any(|f| Path::new(&c.source).starts_with(f))
            })
            .then_some("a library conversion left moves unfinished"))
    }

    fn imports(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.parts
            .discovery
            .imported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The first tick after downtime can precede recovery. Even rows waiting
    /// for a manual retry can hold a restored STRM with an expired deadline.
    async fn check_journal_signatures(
        &self,
        keys: Vec<PreviousKey>,
        check_keys: bool,
        check_legacy: bool,
    ) -> Result<(), String> {
        let rows = self
            .parts
            .db
            .conversions()
            .await
            .map_err(|e| e.to_string())?;
        let paths: Vec<&str> = rows.iter().flat_map(journal_strm_paths).flatten().collect();
        if paths.is_empty() {
            return Ok(());
        }
        let (settings, mapping) = self.conversion_settings().await;
        let pass = Pass::new(&settings, mapping, self.strm_signatures(&settings, keys));
        let mut kept_all_keys = !check_keys;
        let mut kept_legacy = !check_legacy;
        for path in paths {
            if kept_all_keys && kept_legacy {
                break;
            }
            match pass.retiring_signature(&self.gates, Path::new(path)).await {
                Err(_) => {
                    if !kept_all_keys {
                        self.keep_keys(None).await?;
                        kept_all_keys = true;
                    }
                    if !kept_legacy {
                        self.keep_legacy().await?;
                        kept_legacy = true;
                    }
                }
                Ok(Some(retiring)) => {
                    if check_keys
                        && !kept_all_keys
                        && let Some(index) = retiring.key
                    {
                        self.keep_keys(Some(&pass.known.keys[index])).await?;
                    }
                    if check_legacy && !kept_legacy && retiring.legacy {
                        self.keep_legacy().await?;
                        kept_legacy = true;
                    }
                }
                Ok(None) => {}
            }
        }
        Ok(())
    }

    /// Saves replaced-key use and retires keys and C#'s earlier form when due.
    async fn tick(&self) {
        let now = now_ms();
        // Keep filesystem waits outside the write permit and key locks. Reread
        // the keys and sweep under both locks so a concurrent stop stays final.
        let (seen, mut keys_due, mut legacy_due) = match try_stored::<Vec<PreviousKey>>(
            &self.parts.db,
            KEYS_KEY,
        )
        .await
        {
            Ok(saved) => {
                let seen = saved.unwrap_or_default();
                let keys_due = seen
                    .iter()
                    .any(|k| k.retires_ms().is_some_and(|at| at <= now));
                let legacy_due = match self.try_legacy_retires_ms().await {
                    Ok(Some(at)) => at <= now,
                    Ok(None) => false,
                    Err(reason) => {
                        warn!(%reason, "could not read C#'s legacy STRM state before retirement");
                        false
                    }
                };
                (seen, keys_due, legacy_due)
            }
            Err(reason) => {
                warn!(%reason, "could not read replaced STRM keys before retirement");
                (Vec::new(), false, false)
            }
        };
        if (keys_due || legacy_due)
            && let Err(reason) = self
                .check_journal_signatures(seen, keys_due, legacy_due)
                .await
        {
            warn!(%reason, "could not check library moves before retiring STRM keys");
            keys_due = false;
            legacy_due = false;
        }
        let _writing = self.parts.db.write_permit().await;
        // The worker ticks before a queued check or late import can find old signatures.
        let inspected = self.imports().is_empty();
        let idle = !matches!(
            self.lock().state,
            ConversionState::Running | ConversionState::Waiting
        );
        let saving = self.keys.lock().await;
        match try_stored::<Vec<PreviousKey>>(&self.parts.db, KEYS_KEY).await {
            Ok(saved) => {
                let mut keys = saved.unwrap_or_default();
                let mut changed = false;
                {
                    let access = self
                        .parts
                        .dav
                        .access
                        .read()
                        .unwrap_or_else(PoisonError::into_inner);
                    for (key, uses) in &access.previous_strm {
                        let n = uses.swap(0, Ordering::Relaxed);
                        if let Some(k) = keys.iter_mut().find(|k| k.key == *key)
                            && n > 0
                        {
                            k.uses += n;
                            k.last_used_ms = Some(now);
                            changed = true;
                        }
                    }
                }
                let before = keys.len();
                if keys_due && inspected && idle {
                    keys.retain(|k| k.retires_ms().is_none_or(|at| at > now));
                }
                if keys.len() != before {
                    info!(
                        keys = before - keys.len(),
                        "retired replaced STRM keys nothing used for 7 days"
                    );
                    changed = true;
                }
                // A failed save keeps the keys `/view` accepts: a later check may still
                // find a journaled STRM that uses one and keep it from retiring.
                if changed && self.try_store(KEYS_KEY, &keys).await {
                    self.publish_keys(&keys);
                }
            }
            Err(reason) => {
                warn!(%reason, "could not read replaced STRM keys before retirement");
            }
        }
        drop(saving);
        if legacy_due && inspected && idle {
            let _legacy = self.legacy.lock().await;
            match self.try_legacy_retires_ms().await {
                Ok(Some(at)) if at <= now => {
                    if let Err(error) = self
                        .parts
                        .db
                        .write_config(&[], &[LEGACY_STRM_KEY, SWEEP_KEY])
                        .await
                    {
                        warn!(reason = %error, "could not save the retired C# STRM key form");
                    } else {
                        info!(
                            "retired C#'s earlier STRM key form: no library STRM and no player used it for 7 days"
                        );
                        self.parts
                            .dav
                            .access
                            .write()
                            .unwrap_or_else(PoisonError::into_inner)
                            .legacy_strm = None;
                    }
                }
                Ok(_) => {}
                Err(reason) => {
                    warn!(%reason, "could not read C#'s legacy STRM state before retirement");
                }
            }
        }
        self.tick_altmount(now).await;
    }

    async fn retire_legacy(&self) {
        let _legacy = self.legacy.lock().await;
        self.parts
            .dav
            .access
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .legacy_strm = None;
        if let Err(error) = self
            .parts
            .db
            .write_config(&[], &[LEGACY_STRM_KEY, SWEEP_KEY])
            .await
        {
            warn!(reason = %error, "could not save the retired C# STRM key form");
        }
    }

    /// When C#'s earlier STRM key form may retire, or `None` if it is not accepted,
    /// not yet clean, or was used since the last counter flush. Read errors fail
    /// instead of retiring on missing state.
    async fn try_legacy_retires_ms(&self) -> Result<Option<i64>, String> {
        let unflushed = self
            .parts
            .dav
            .access
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .legacy_strm
            .as_ref()
            .map(|uses| uses.load(Ordering::Relaxed));
        if !matches!(unflushed, Some(0)) {
            return Ok(None);
        }
        let state: LegacyStrm = try_stored(&self.parts.db, LEGACY_STRM_KEY)
            .await?
            .unwrap_or_default();
        let sweep: Sweep = try_stored(&self.parts.db, SWEEP_KEY)
            .await?
            .unwrap_or_default();
        Ok(sweep
            .clean_ms
            .map(|clean| clean.max(state.last_used_ms.unwrap_or(0)) + GRACE_MS))
    }

    async fn legacy_view(&self) -> Option<LegacyView> {
        if !self.legacy_accepted() {
            return None;
        }
        let state: LegacyStrm = self.stored(LEGACY_STRM_KEY).await.unwrap_or_default();
        let sweep: Sweep = self.stored(SWEEP_KEY).await.unwrap_or_default();
        Some(LegacyView {
            uses: state.uses,
            last_used_ms: state.last_used_ms,
            rewritten: sweep.rewritten,
            clean_ms: sweep.clean_ms,
            retires_ms: sweep
                .clean_ms
                .map(|clean| clean.max(state.last_used_ms.unwrap_or(0)) + GRACE_MS),
        })
    }

    /// The state the UI shows.
    async fn view(&self) -> Result<LibraryView, Fail> {
        let settings = self.settings().await;
        let confirmed: Confirmed = self.stored(FORM_KEY).await.unwrap_or_default();
        let keys: Vec<PreviousKey> = self.stored(KEYS_KEY).await.unwrap_or_default();
        let pending_remaps = self.parts.db.remap_pending().await?;
        let legacy = self.legacy_view().await;
        let (altmount_paths, decypharr_paths) = match self.parts.path_source {
            PathSource::Altmount => (self.altmount_paths_view().await, None),
            PathSource::Decypharr => (None, self.altmount_paths_view().await),
        };
        let (altmount_strm, decypharr_strm) = match self.parts.path_source {
            PathSource::Altmount => (self.altmount_strm_view().await, None),
            PathSource::Decypharr => (None, self.altmount_strm_view().await),
        };
        let job = self.lock();
        Ok(LibraryView {
            state: job.state,
            reason: job.reason.clone(),
            target: job.target,
            progress: job.progress.clone(),
            preview_state: job.preview_state,
            preview: job.preview.as_ref().and_then(|(_, _, p)| p.clone()),
            form_current: confirmed
                .form
                .as_ref()
                .is_some_and(|f| Form::of(&settings).fits(f)),
            pending_remaps,
            previous_keys: keys
                .iter()
                .map(|k| KeyView {
                    added_ms: k.added_ms,
                    uses: k.uses,
                    last_used_ms: k.last_used_ms,
                    retires_ms: k.retires_ms(),
                })
                .collect(),
            legacy,
            altmount_paths,
            decypharr_paths,
            altmount_strm,
            decypharr_strm,
        })
    }

    /// Starts a preview of `req`, replacing any earlier one.
    fn request_preview(&self, req: PreviewRequest) {
        let key = req.new_key.then(|| Uuid::new_v4().simple().to_string());
        self.lock().request_preview(req, key);
        self.interrupt();
    }

    fn drop_preview(&self) {
        let mut job = self.lock();
        let running = job.preview_state == PreviewState::Running;
        job.preview = None;
        job.preview_state = PreviewState::None;
        if running {
            job.cancel.cancel();
        }
    }

    /// Records `after` as the confirmed form and starts converting the library to it.
    async fn confirm(&self, before: &Settings, after: &Settings, excluded: Vec<String>) {
        let now = now_ms();
        let (old, new) = (&before.imports.strm_key.0, &after.imports.strm_key.0);
        if old != new && !old.is_empty() {
            let _saving = self.keys.lock().await;
            let mut keys: Vec<PreviousKey> = self.stored(KEYS_KEY).await.unwrap_or_default();
            keys.retain(|k| k.key != *new);
            keys.push(PreviousKey {
                key: old.clone(),
                added_ms: now,
                uses: 0,
                last_used_ms: None,
                rewritten_ms: None,
            });
            self.store(KEYS_KEY, &keys).await;
            self.publish_keys(&keys);
        }
        let mut confirmed: Confirmed = self.stored(FORM_KEY).await.unwrap_or_default();
        let old_mount = before.mount.dir.trim_end_matches('/').to_owned();
        if !confirmed.mount_dirs.contains(&old_mount) {
            confirmed.mount_dirs.push(old_mount);
        }
        confirmed.form = Some(Form::of(after));
        self.store(FORM_KEY, &confirmed).await;
        self.start(Run {
            cancelled: false,
            excluded,
        })
        .await;
    }

    async fn start(&self, run: Run) {
        let _saving = self.saving.lock().await;
        self.store(RUN_KEY, &run).await;
        {
            let mut job = self.lock();
            job.state = ConversionState::Running;
            job.reason = None;
            job.progress = Progress::default();
            // With the state, so the pass in flight does not publish over it.
            job.cancel.cancel();
        }
        self.wake.notify_one();
    }

    async fn cancel(&self) -> bool {
        let _saving = self.saving.lock().await;
        let Some(mut run) = self.stored::<Run>(RUN_KEY).await else {
            return false;
        };
        run.cancelled = true;
        self.store(RUN_KEY, &run).await;
        {
            let mut job = self.lock();
            job.state = ConversionState::Cancelled;
            job.reason = None;
            // With the state, so the pass in flight does not publish over it.
            job.cancel.cancel();
        }
        self.wake.notify_one();
        true
    }

    /// Converts the library when a run is due, finishes interrupted steps, converts
    /// what Arrs imported in the old form and retries pending rescans.
    async fn convert(&self, cancel: &CancellationToken) -> Next {
        let run: Option<Run> = self.stored(RUN_KEY).await;
        let run = run.filter(|r| !r.cancelled);
        let journal = match self.parts.db.conversions().await {
            Ok(rows) => rows,
            Err(error) => {
                warn!(reason = %error, "could not read the library conversion journal");
                return Next::Later;
            }
        };
        let mut imported = std::mem::take(&mut *self.imports());
        let unfinished = journal.iter().any(|c| c.state < CONVERTED);
        let remaps = journal
            .iter()
            .any(|c| c.state == CONVERTED && c.reason.is_none())
            && now_ms() - self.lock().remapped_ms > HOUR_MS;
        if run.is_none() && imported.is_empty() && !unfinished && !remaps {
            return Next::Idle;
        }
        let (settings, mapping) = self.conversion_settings().await;
        {
            let mut job = self.lock();
            job.target = Some(settings.imports.strategy);
            // `start` and `cancel` set the state and cancel under this lock: a run they
            // cancelled since it was read keeps their state.
            if run.is_some() && !cancel.is_cancelled() {
                job.state = ConversionState::Running;
                job.reason = None;
            }
        }
        let result = self
            .convert_once(&settings, mapping, run.as_ref(), &mut imported, cancel)
            .await;
        // A cancelled or stalled pass may not have inspected every import.
        if !imported.is_empty() {
            self.imports().extend(imported);
        }
        let mut job = self.lock();
        match result {
            Ok(left) => {
                // A pass `start` or `cancel` cancelled leaves their state alone.
                if run.is_some() && !cancel.is_cancelled() {
                    job.state = ConversionState::Idle;
                    job.reason = None;
                }
                // Rows that could not finish wait for the next tick instead of spinning.
                if left { Next::Later } else { Next::Again }
            }
            Err(Stop::Cancelled) => Next::Again,
            Err(Stop::Wait(reason) | Stop::Stalled(reason)) => {
                if run.is_none() {
                    warn!(%reason, "converting newly imported library files waits");
                } else if !cancel.is_cancelled() {
                    // `start` and `cancel` set the state and cancel under this lock: a
                    // pass they cancelled leaves their state alone.
                    warn!(%reason, "the library conversion waits");
                    job.state = ConversionState::Waiting;
                    job.reason = Some(reason);
                }
                Next::Later
            }
        }
    }

    /// One pass. Takes from `imported` the Arr-side paths it is done with: what is left
    /// still needs converting, which is all of them when the pass stops before it looks.
    async fn convert_once(
        &self,
        settings: &Settings,
        mapping: Mapping,
        run: Option<&Run>,
        imported: &mut Vec<String>,
        cancel: &CancellationToken,
    ) -> Result<bool, Stop> {
        let target = Target::of(settings);
        if target.mount_dir != self.parts.mount_dir.trim_end_matches('/') {
            return Err(Stop::Wait(format!(
                "restart to move the mount to {}",
                target.mount_dir
            )));
        }
        if target.strategy == ImportStrategy::Symlinks
            && !matches!(mount_up(&self.gates, &target.mount_dir).await, Ok(true))
        {
            return Err(Stop::Wait(
                "symlinks need the mount, which is not up".to_owned(),
            ));
        }
        // The replaced keys this pass reads STRMs with, and so the only ones it can rewrite
        // the library away from. A key replaced after this read signs what the pass writes.
        let (keys, confirmed) = self.saved_forms().await.map_err(Stop::Wait)?;
        let known = self.known_from(settings, keys.clone(), confirmed).await;
        let keys: Vec<PreviousKey> = keys
            .into_iter()
            .filter(|k| k.key != settings.imports.strm_key.0 && k.rewritten_ms.is_none())
            .collect();
        let mut pass = Pass::new(settings, mapping, known);
        pass.reserved = cancel
            .run_until_cancelled(self.reserved_roots(settings))
            .await
            .ok_or(Stop::Cancelled)?
            .map_err(Stop::Wait)?;
        if run.is_some() {
            self.progress(|p| *p = Progress::default());
        }
        // A folder that does not answer waits; the others go on, and the run stays.
        let mut waiting = None;
        // Library files the run could not read, and why the first could not be.
        let (mut unread, mut unread_reason) = (0, None);
        let left = self
            .finish_unfinished(&mut pass, &mut waiting, cancel)
            .await?;
        if let Some(run) = run {
            let roots: Vec<_> = settings
                .imports
                .library_dirs
                .iter()
                .filter(|d| !run.excluded.contains(&d.path))
                .collect();
            for dir in roots {
                self.progress(|p| {
                    "walking".clone_into(&mut p.phase);
                    p.folder = Some(dir.path.clone());
                });
                let found = match walked(&self.gates, &dir.path, &pass.known).await {
                    Ok(walked) => {
                        unread += walked.unread;
                        unread_reason = unread_reason.or(walked.reason);
                        walked.found
                    }
                    Err(Gated::Stalled(reason)) => {
                        waiting.get_or_insert(reason);
                        continue;
                    }
                    Err(Gated::Failed(e)) => {
                        // The run waits, but what the other folders converted is rescanned.
                        waiting.get_or_insert_with(|| format!("library folder {}: {e}", dir.path));
                        continue;
                    }
                };
                self.progress(|p| {
                    "converting".clone_into(&mut p.phase);
                    p.total += found.len() as u64;
                });
                let converted = self
                    .convert_found(settings, &target, found, false, &mut pass, cancel)
                    .await;
                defer(converted, &mut waiting)?;
            }
            let strm_dir = &settings.imports.strm_dir;
            let found = match dir_exists(&self.gates, strm_dir).await {
                Ok(false) => Ok(Walked::default()),
                Ok(true) => {
                    self.progress(|p| p.folder = Some(strm_dir.clone()));
                    walked(&self.gates, strm_dir, &pass.known).await
                }
                Err(gated) => Err(gated),
            };
            match found {
                Ok(walked) => {
                    unread += walked.unread;
                    unread_reason = unread_reason.or(walked.reason);
                    let found = walked.found;
                    self.progress(|p| p.total += found.len() as u64);
                    let converted = self
                        .convert_found(settings, &target, found, true, &mut pass, cancel)
                        .await;
                    defer(converted, &mut waiting)?;
                }
                Err(Gated::Stalled(reason)) => {
                    waiting.get_or_insert(reason);
                }
                Err(Gated::Failed(e)) => {
                    // The run waits, but what the library folders converted is rescanned.
                    waiting.get_or_insert_with(|| format!("STRM directory {strm_dir}: {e}"));
                }
            }
        }
        let stragglers = self
            .stragglers(settings, imported, &pass.known, &mut waiting)
            .await;
        let files: usize = stragglers.iter().map(|(_, found)| found.len()).sum();
        if files > 0 {
            info!(
                files,
                "converting files an Arr imported in the earlier form"
            );
        }
        // One folder at a time, as the walk does: a folder that stalls waits, the next goes on.
        let mut stragglers = stragglers.into_iter();
        while let Some((paths, found)) = stragglers.next() {
            let converted = self
                .convert_found(settings, &target, found, false, &mut pass, cancel)
                .await;
            if converted.is_err() {
                // The folder stopped partway, so its paths stay for the next look.
                imported.extend(paths);
            }
            if let Err(stop) = defer(converted, &mut waiting) {
                // So do those of the folders the pass did not get to.
                imported.extend(stragglers.flat_map(|(paths, _)| paths));
                return Err(stop);
            }
        }
        // What did convert is rescanned while another folder waits; rows that an earlier
        // rescan did not pick up are retried only once the run can finish.
        pass.mapping.check()?;
        let retry = run.is_some() && waiting.is_none();
        self.remap(&mut pass, retry, cancel).await?;
        if let Some(reason) = waiting {
            return Err(Stop::Wait(reason));
        }
        if let Some(run) = run {
            {
                // The write permit first: `start` and `cancel` save without one, so they
                // never wait behind a write pause.
                let _writing = self.parts.db.write_permit().await;
                let _saving = self.saving.lock().await;
                // A run saved after this pass started cancelled it; that run stays for
                // the next pass, which converts again.
                if cancel.is_cancelled() {
                    return Err(Stop::Cancelled);
                }
                let _pin = pass
                    .mapping
                    .pin()
                    .ok_or_else(|| Stop::Wait(MAPPING_CHANGED.into()))?;
                self.forget(RUN_KEY).await;
            }
            if let Some(reason) = unread_reason {
                // A STRM that could not be read may still be signed with a replaced key,
                // so their retirement waits for a run that reads every file.
                if !keys.is_empty() {
                    warn!(
                        files = unread,
                        %reason,
                        "could not read some library files, so replaced keys stay accepted"
                    );
                }
            } else if let Some(reason) = pass.kept.reason {
                // So may a STRM that could not be converted: it still holds what it held.
                if !keys.is_empty() {
                    warn!(
                        files = pass.kept.files,
                        %reason,
                        "could not convert some library STRMs, so replaced keys stay accepted"
                    );
                }
            } else if !run.excluded.is_empty() {
                // So may a STRM in a folder the run left out, until a run includes it.
                if !keys.is_empty() {
                    warn!(
                        folders = run.excluded.len(),
                        reason = "library folders were left out of the conversion",
                        "replaced keys stay accepted until a conversion includes every folder"
                    );
                }
            } else if !keys.is_empty() {
                self.rewritten(&keys).await;
            }
            let p = self.lock().progress.clone();
            info!(
                converted = p.converted,
                rewritten = p.rewritten,
                copied = p.copied,
                problems = p.problems_total,
                dangling = p.dangling,
                "library conversion finished"
            );
        }
        self.progress(|p| {
            p.phase = String::new();
            p.folder = None;
        });
        Ok(left)
    }

    fn progress(&self, f: impl FnOnce(&mut Progress)) {
        f(&mut self.lock().progress);
    }

    /// Library pointers at the local paths of `imported` (Arr-side) not in the form, one
    /// list per folder, with the matching Arr-side paths. Keep unread imports
    /// queued so their signing keys stay available until we can check them.
    async fn stragglers(
        &self,
        settings: &Settings,
        imported: &mut Vec<String>,
        known: &Known,
        waiting: &mut Option<String>,
    ) -> Vec<(Vec<String>, Vec<Found>)> {
        let folders = folders(settings);
        let mut by_folder: BTreeMap<PathBuf, (Vec<String>, Vec<PathBuf>)> = BTreeMap::new();
        for arr_path in std::mem::take(imported) {
            let Some(path) = local(&settings.imports.library_dirs, &arr_path) else {
                continue;
            };
            let (arr_paths, paths) = by_folder.entry(folder_of(&folders, &path)).or_default();
            arr_paths.push(arr_path);
            paths.push(path);
        }
        let mut found = Vec::new();
        for (folder, (arr_paths, paths)) in by_folder {
            let known = known.clone();
            let classified = self
                .gates
                .run(&folder, move |progress| {
                    Ok(paths
                        .iter()
                        .map(|p| {
                            progress.fetch_add(1, Ordering::Relaxed);
                            fs::symlink_metadata(p).and_then(|meta| classify(p, &meta, &known))
                        })
                        .collect::<Vec<_>>())
                })
                .await;
            let classified = match classified {
                Ok(entries) => entries,
                Err(error) => {
                    waiting.get_or_insert_with(|| error.to_string());
                    imported.extend(arr_paths);
                    continue;
                }
            };
            let mut ready = Vec::new();
            let mut pointers = Vec::new();
            for (path, entry) in arr_paths.into_iter().zip(classified) {
                match entry {
                    Ok(Some(f)) => {
                        ready.push(path);
                        pointers.push(f);
                    }
                    Ok(None) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        waiting.get_or_insert_with(|| format!("{path}: {e}"));
                        imported.push(path);
                    }
                }
            }
            if !ready.is_empty() {
                found.push((ready, pointers));
            }
        }
        found
    }

    /// Applies the plan of each of `found`; `in_place` only rewrites (the completed STRM
    /// directory, whose STRMs Arrs import later). Records the STRMs it could not convert.
    async fn convert_found(
        &self,
        settings: &Settings,
        target: &Target,
        found: Vec<Found>,
        in_place: bool,
        pass: &mut Pass,
        cancel: &CancellationToken,
    ) -> Result<(), Stop> {
        let mut stems = Stems::new(folders(settings));
        for f in found {
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            if pass.blocked.contains(&f.path) || pass.reserved.iter().any(|r| f.path.starts_with(r))
            {
                self.keep_strm(pass, &f, "skipped during recovery").await?;
                self.progress(|p| p.done += 1);
                continue;
            }
            let item = self
                .parts
                .db
                .item(f.item)
                .await
                .map_err(|e| Stop::Wait(e.to_string()))?;
            let action = match &item {
                Some(item) if in_place => match &f.pointer {
                    Pointer::Strm(text) => {
                        let want = target.strm(item.id, &item.name);
                        if text.trim() == want.text() {
                            Action::Keep
                        } else {
                            Action::Rewrite(want)
                        }
                    }
                    Pointer::Link(_) => Action::Keep,
                },
                Some(item) => {
                    let action = planned(&self.gates, &f, item, target, &mut stems)
                        .await
                        .map_err(Stop::Stalled)?;
                    self.hold(&settings.arr_instances, target, &f, action)
                        .await?
                }
                None => Action::Dangling,
            };
            let outcome = match (action, item) {
                (Action::Dangling, _) => {
                    self.progress(|p| p.dangling += 1);
                    Ok(())
                }
                (Action::Rewrite(to), _) => self.rewrite(pass, &f, to).await,
                (Action::Copy, Some(item)) => self.copy(pass, &f, &item).await,
                (Action::Move(path, to), _) => {
                    if pass.blocked.contains(&path) {
                        self.keep_strm(pass, &f, "skipped during recovery").await?;
                        Ok(())
                    } else {
                        self.move_pointer(settings, &f, path, to, pass).await
                    }
                }
                (Action::Keep | Action::Skip(_) | Action::Copy, _) => Ok(()),
            };
            match outcome {
                Ok(()) => {}
                Err(Fault::Wait(reason)) => return Err(Stop::Wait(reason)),
                Err(Fault::Stalled(reason)) => return Err(Stop::Stalled(reason)),
                Err(Fault::File(reason) | Fault::Conflict(reason)) => {
                    warn!(path = %f.path.display(), %reason, "could not convert a library file");
                    self.keep_strm(pass, &f, &reason).await?;
                    self.progress(|p| p.problem(&f.path, reason));
                }
            }
            self.progress(|p| p.done += 1);
        }
        Ok(())
    }

    /// Late imports can arrive after the last full walk started a grace period.
    async fn keep_strm(&self, pass: &mut Pass, f: &Found, reason: &str) -> Result<(), Stop> {
        if let Pointer::Strm(text) = &f.pointer {
            pass.kept
                .record(|| format!("{}: {reason}", f.path.display()));
            if let Some((_, legacy, index)) = strm_item(text, &pass.known) {
                if index != 0 {
                    self.keep_keys(Some(&pass.known.keys[index]))
                        .await
                        .map_err(Stop::Wait)?;
                }
                if legacy {
                    self.keep_legacy().await.map_err(Stop::Wait)?;
                }
            }
        }
        Ok(())
    }

    /// Preserve symlink-only claims and holds, even for disabled instances.
    async fn hold(
        &self,
        arrs: &[config::ArrInstance],
        target: &Target,
        f: &Found,
        action: Action,
    ) -> Result<Action, Stop> {
        if !matches!(action, Action::Move(_, Pointer::Strm(_))) {
            return Ok(action);
        }
        let owners = self
            .parts
            .db
            .item_claims(f.item)
            .await
            .map_err(|e| Stop::Wait(e.to_string()))?;
        let stays = owners.iter().any(|claim| {
            arrs.iter().any(|a| {
                a.id == claim.instance
                    && matches!(
                        a.profile,
                        config::ArrProfile::Lidarr
                            | config::ArrProfile::Chaptarr
                            | config::ArrProfile::HolyArrs
                    )
            })
        });
        if stays {
            kept_link(&self.gates, f, target, "its Arr keeps symlinks")
                .await
                .map_err(Stop::Stalled)
        } else {
            Ok(action)
        }
    }

    /// Check the source and the mapping on the blocking worker. It may start
    /// after the converter timed out or after a new Arr took over the folder.
    async fn replace(
        &self,
        pass: &Pass,
        f: &Found,
        write: impl FnOnce(&Root, &Path) -> io::Result<()> + Send + 'static,
    ) -> Result<bool, Fault> {
        let mapping = pass.mapping.clone();
        let (path, from, folders) = (f.path.clone(), f.pointer.clone(), Arc::clone(&pass.folders));
        let folder = folder_of(&folders, &path);
        self.gates
            .run(&folder, move |_| {
                let root = Root::below(&folders, &path)?;
                if holds(&root, &path, &from)? != Some(true) {
                    return Ok(Some(false));
                }
                let Some(_pin) = mapping.pin() else {
                    return Ok(None);
                };
                write(&root, &path)?;
                Ok(Some(true))
            })
            .await?
            .ok_or_else(|| Fault::Wait(MAPPING_CHANGED.into()))
    }

    async fn rewrite(&self, pass: &Pass, f: &Found, to: Pointer) -> Result<(), Fault> {
        let owner = self.parts.handoff.owner();
        let rewritten = self
            .replace(pass, f, move |root, path| {
                put(root, path, &to, owner, Publish::Replace)
            })
            .await?;
        if rewritten {
            self.progress(|p| p.rewritten += 1);
        }
        Ok(())
    }

    async fn copy(&self, pass: &Pass, f: &Found, item: &Item) -> Result<(), Fault> {
        let size = item.size.unwrap_or_default();
        if size > MAX_SUBTITLE_BYTES {
            return Err(Fault::File(format!(
                "subtitle larger than {MAX_SUBTITLE_BYTES} bytes stays a symlink"
            )));
        }
        let mut reader = self
            .parts
            .vfs
            .open_analysis(item)
            .await
            .map_err(|e| Fault::File(format!("reading the subtitle: {e}")))?;
        reader.set_end(size);
        let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or_default());
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| Fault::File(format!("reading the subtitle: {e}")))?;
        let owner = self.parts.handoff.owner();
        let copied = self
            .replace(pass, f, move |root, path| root.write(path, &bytes, owner))
            .await?;
        if copied {
            self.progress(|p| p.copied += 1);
        }
        Ok(())
    }

    /// Journals a pointer's move to `path` with the Arr files it is, then runs the steps.
    async fn move_pointer(
        &self,
        settings: &Settings,
        f: &Found,
        path: PathBuf,
        to: Pointer,
        pass: &mut Pass,
    ) -> Result<(), Fault> {
        let source = f.path.to_string_lossy().into_owned();
        let target = path.to_string_lossy().into_owned();
        let db = &self.parts.db;
        let mut owned = Vec::new();
        let arrs = &pass.mapping.arrs;
        for (instance, owner) in db
            .item_owners(f.item)
            .await
            .map_err(|e| Fault::Wait(e.to_string()))?
        {
            if local(&settings.imports.library_dirs, &owner.path).as_deref()
                != Some(f.path.as_path())
            {
                continue;
            }
            let name = path
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned());
            let to_arr = match owner.path.rsplit_once('/') {
                Some((dir, _)) => format!("{dir}/{name}"),
                None => name,
            };
            let mut o = Owned {
                instance,
                from: owner.path.clone(),
                to: to_arr,
                file_id: owner.file_id,
                media: None,
                details: Value::Null,
                monitor: Vec::new(),
                settled: false,
                was_pending: owner.remap_pending,
            };
            // On a reverse move the last rescan may have dropped the old ID
            // without picking up the new path. Its journal still has the details.
            if let Some(saved) = pass.arr_files.pending.get(&(f.item, instance))
                && saved.to == owner.path
                && saved.file_id == owner.file_id
            {
                o.media = saved.media;
                o.details.clone_from(&saved.details);
                o.monitor.clone_from(&saved.monitor);
            } else if let Some(arr) = arrs
                .iter()
                .find(|a| a.id == instance && arr_library::converts(a))
            {
                let http = self.parts.discovery.http();
                if let Some(file) = pass.arr_files.file(http, arr, &owner).await?.cloned() {
                    o.media = Some(file.media);
                    o.details = file.details.clone();
                    o.monitor = pass
                        .arr_files
                        .monitored(http, arr, file.media)
                        .await?
                        .iter()
                        .filter(|(_, file_id)| *file_id == file.id)
                        .map(|(id, _)| *id)
                        .collect();
                }
            }
            owned.push(o);
        }
        let c = Conversion {
            source,
            target,
            item: f.item,
            state: INTENT,
            from_link: f.pointer.is_link(),
            to_link: to.is_link(),
            original: f.pointer.text().to_owned(),
            written: to.text().to_owned(),
            owners: serde_json::to_string(&owned)
                .map_err(|e| Fault::File(format!("could not save the Arr owners: {e}")))?,
            reason: None,
        };
        let inserted = self
            .write_mapped(&pass.mapping, db.insert_conversion(&c))
            .await
            .map_err(Fault::Wait)?;
        if !inserted {
            return Err(Fault::File(format!(
                "an earlier conversion from {} is still open",
                c.source
            )));
        }
        if self.steps(c, owned, false, pass).await? {
            self.progress(|p| p.converted += 1);
        }
        Ok(())
    }

    /// Replays open rows before the walk. Only rows that still need work ask
    /// the worker for another pass.
    async fn finish_unfinished(
        &self,
        pass: &mut Pass,
        waiting: &mut Option<String>,
        cancel: &CancellationToken,
    ) -> Result<bool, Stop> {
        let rows = self
            .parts
            .db
            .conversions()
            .await
            .map_err(|e| Stop::Wait(e.to_string()))?;
        let mut left = false;
        for c in rows {
            if cancel.is_cancelled() {
                return Err(Stop::Cancelled);
            }
            if pass.overlaps_reserved(&c) {
                pass.block(&c);
                // Never resume a move here. Completed moves can settle in remap.
                if c.state != CONVERTED || serde_json::from_str::<Vec<Owned>>(&c.owners).is_err() {
                    left = true;
                    waiting.get_or_insert_with(|| {
                        "a pending conversion overlaps a HolyArrs folder".into()
                    });
                }
                continue;
            }
            if c.state == CONVERTED {
                if let Ok(owned) = serde_json::from_str(&c.owners) {
                    pass.arr_files.remember(c.item, owned);
                }
                continue;
            }
            let source = PathBuf::from(&c.source);
            if !matches!(c.state, INTENT | WRITTEN | MOVED) {
                pass.block(&c);
                self.progress(|p| p.problem(&source, "unrecognized library conversion step"));
                left = true;
                continue;
            }
            let Ok(owned) = serde_json::from_str(&c.owners) else {
                pass.block(&c);
                self.progress(|p| p.problem(&source, "could not read the saved Arr owners"));
                left = true;
                continue;
            };
            match self.steps(c, owned, true, pass).await {
                Ok(_) => {}
                Err(Fault::Wait(reason)) => return Err(Stop::Wait(reason)),
                Err(Fault::Stalled(reason)) => {
                    left = true;
                    waiting.get_or_insert(reason);
                }
                Err(Fault::File(reason)) => {
                    left = true;
                    self.progress(|p| p.problem(&source, reason));
                }
                Err(Fault::Conflict(reason)) => {
                    warn!(path = %source.display(), %reason, "could not finish a library move");
                    self.progress(|p| p.problem(&source, reason));
                }
            }
        }
        Ok(left)
    }

    /// Finish one move. The first filesystem step publishes the target (INTENT)
    /// or checks an interrupted owner move (WRITTEN). The last step (MOVED)
    /// always checks both pointers before removing the original.
    async fn steps(
        &self,
        mut c: Conversion,
        owned: Vec<Owned>,
        resumed: bool,
        pass: &mut Pass,
    ) -> Result<bool, Fault> {
        let db = &self.parts.db;
        let may_have_removed = resumed && c.state != INTENT;
        let offline = resumed
            && c.to_link
            && !matches!(mount_up(&self.gates, &pass.known.mount_dir).await, Ok(true));
        let mut retained = Retiring::default();
        loop {
            // A late import may have changed a file ID or added an owner
            // since we took the snapshot. Check both current and saved paths.
            // ponytail: read before the folder gate, and Arr owner writes do not
            // take that gate, so an owner recorded during the wait is missed.
            // Ordering webhook and reconcile owner writes with the gate closes it.
            let source_owned = c.state == MOVED
                && db
                    .item_owners(c.item)
                    .await
                    .map_err(|e| Fault::Wait(e.to_string()))?
                    .iter()
                    .any(|(id, file)| {
                        local(&pass.library_dirs, &file.path).as_deref()
                            == Some(Path::new(&c.source))
                            || owned
                                .iter()
                                .any(|o| o.instance == *id && o.from == file.path)
                    });
            let result = self
                .file_step(&c, pass, may_have_removed, retained, source_owned, offline)
                .await;
            if !matches!(
                result,
                Ok(Step::Ready | Step::Retain(_) | Step::Stopped(None))
            ) {
                pass.block(&c);
            }
            match result {
                Ok(Step::Ready) => {}
                Ok(Step::MappingChanged) => {
                    if !resumed && c.state == INTENT {
                        self.undo(&c, &owned, pass).await?;
                    }
                    return Err(Fault::Wait(MAPPING_CHANGED.into()));
                }
                Ok(Step::Retain(need)) => {
                    if let Some(index) = need.key {
                        self.keep_keys(Some(&pass.known.keys[index]))
                            .await
                            .map_err(Fault::Wait)?;
                        pass.kept
                            .record(|| format!("{} still uses a replaced key", c.target));
                    }
                    if need.legacy {
                        self.keep_legacy().await.map_err(Fault::Wait)?;
                    }
                    retained.merge(need);
                    // Check both names again after the database write.
                    continue;
                }
                Ok(Step::Stopped(reason)) => {
                    self.undo(&c, &owned, pass).await?;
                    return match reason {
                        Some(reason) => Err(Fault::Conflict(reason)),
                        None => Ok(false),
                    };
                }
                Ok(Step::Held(reason)) => return Err(Fault::File(reason)),
                Err(error) => {
                    // A stalled worker may still publish. A failed first write
                    // that never landed has nothing to resume.
                    if !resumed && c.state == INTENT && matches!(error, Fault::File(_)) {
                        self.undo(&c, &owned, pass).await?;
                    }
                    return Err(error);
                }
            }
            if c.state == MOVED {
                break;
            }
            if c.state == INTENT {
                c.state = WRITTEN;
                self.writing(db.put_conversion(&c))
                    .await
                    .map_err(|e| Fault::Wait(e.to_string()))?;
            }
            for o in &owned {
                self.write_mapped(
                    &pass.mapping,
                    db.move_owner(
                        o.instance,
                        c.item,
                        o.file_id,
                        &o.from,
                        &o.to,
                        o.media.is_some(),
                    ),
                )
                .await
                .map_err(Fault::Wait)?;
            }
            c.state = MOVED;
            self.writing(db.put_conversion(&c))
                .await
                .map_err(|e| Fault::Wait(e.to_string()))?;
        }

        if owned.iter().any(|o| o.media.is_some()) {
            c.state = CONVERTED;
            self.writing(db.put_conversion(&c))
                .await
                .map_err(|e| Fault::Wait(e.to_string()))?;
            if resumed {
                pass.arr_files.remember(c.item, owned);
            }
        } else {
            self.writing(db.forget_conversion(&c.source))
                .await
                .map_err(|e| Fault::Wait(e.to_string()))?;
        }
        Ok(true)
    }

    /// Either end of the move can be the only surviving STRM.
    async fn keep_surviving_strm(&self, path: &str, pass: &mut Pass) -> Result<(), Fault> {
        match pass.retiring_signature(&self.gates, Path::new(path)).await {
            Ok(Some(retiring)) => {
                if let Some(index) = retiring.key {
                    self.keep_keys(Some(&pass.known.keys[index]))
                        .await
                        .map_err(Fault::Wait)?;
                    if pass.blocked.contains(Path::new(path)) {
                        pass.kept
                            .record(|| format!("{path} still uses a replaced key"));
                    }
                }
                if retiring.legacy {
                    self.keep_legacy().await.map_err(Fault::Wait)?;
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(Gated::Stalled(reason)) => Err(Fault::Stalled(reason)),
            Err(Gated::Failed(reason)) => {
                self.keep_keys(None).await.map_err(Fault::Wait)?;
                self.keep_legacy().await.map_err(Fault::Wait)?;
                pass.kept
                    .record(|| format!("could not check {path}: {reason}"));
                Ok(())
            }
        }
    }

    async fn file_step(
        &self,
        c: &Conversion,
        pass: &Pass,
        may_have_removed: bool,
        retained: Retiring,
        source_owned: bool,
        offline: bool,
    ) -> Result<Step, Fault> {
        let source = PathBuf::from(&c.source);
        let target = PathBuf::from(&c.target);
        let from = Pointer::new(c.from_link, c.original.clone());
        let to = Pointer::new(c.to_link, c.written.clone());
        let (item, state) = (c.item, c.state);
        let owner = self.parts.handoff.owner();
        let folders = Arc::clone(&pass.folders);
        let mapping = pass.mapping.clone();
        let known = Arc::clone(&pass.known);
        let dav = Arc::clone(&self.parts.dav);
        let handoff = Arc::clone(&self.parts.handoff);
        let folder = folder_of(&folders, &source);
        self.gates
            .run(&folder, move |_| {
                let root = Root::below(&folders, &source)?;
                // After a switch to STRM the mount may be offline. An intact
                // original lets us undo the link move and replan in this walk.
                if offline {
                    return Ok(if holds(&root, &source, &from)? == Some(true) {
                        Step::Stopped(None)
                    } else {
                        Step::Held(Step::conflict_reason(
                            &target,
                            "the symlink needs the mount",
                        ))
                    });
                }
                if state == INTENT {
                    let original = holds(&root, &source, &from)?;
                    return match original {
                        Some(true) => publish(&root, &target, &to, item, &known, owner, &mapping),
                        Some(false) if root.entry(&target)?.is_some() => {
                            Ok(Step::conflict(&target, "the source changed"))
                        }
                        None if !destination(&root, &target, &to, item, &known)?.matches() => {
                            Ok(Step::conflict(
                                &target,
                                "the source is gone and the target is missing or different",
                            ))
                        }
                        _ => Ok(Step::Stopped(None)),
                    };
                }

                // A durable target can still be moved or replaced by another writer.
                // Never rely on the journal alone, even when the source is gone.
                match destination(&root, &target, &to, item, &known)? {
                    // Never restore owners to a missing or replaced source.
                    Check::Missing | Check::Different
                        if holds(&root, &source, &from)? != Some(true) =>
                    {
                        return Ok(Step::Held(Step::conflict_reason(
                            &target,
                            "the original source is gone and the target is missing or different",
                        )));
                    }
                    Check::Missing => return Ok(Step::conflict(&target, "the target is missing")),
                    Check::Different => return Ok(Step::conflict(&target, "the target changed")),
                    Check::Retiring(need) if state == MOVED && !retained.covers(need) => {
                        return Ok(Step::Retain(need));
                    }
                    Check::Same | Check::Retiring(_) => {}
                }
                let original = holds(&root, &source, &from)?;
                let changed = || {
                    Step::Held(Step::conflict_reason(
                        &target,
                        "the original source disappeared or changed",
                    ))
                };
                let remove = match original {
                    Some(true) if source_owned => {
                        return Ok(Step::conflict(&target, "an Arr still owns the source"));
                    }
                    Some(true) if state != MOVED => return Ok(Step::Ready),
                    Some(true) => true,
                    None if may_have_removed => false,
                    None | Some(false) => return Ok(changed()),
                };

                // Even after unlink, another writer can replace the only pointer.
                // Syncing the shared directory also persists any earlier unlink.
                let synced = sync_target(&root, &target, &to)?;
                // Sync can stall. Check playback and both names again after it.
                // ponytail: serializing settings changes with the unlink would
                // close the remaining race, but a hung folder could block revocation.
                let check = if to.is_link() {
                    destination(&root, &target, &to, item, &known)?
                } else {
                    plays_now(
                        &root,
                        &target,
                        &to,
                        item,
                        &dav,
                        || handoff.public_url(),
                        &known,
                    )?
                };
                if let Some(file) = synced
                    && !root
                        .still_synced(&target, &file)
                        .map_err(|e| target_error(&target, &e))?
                {
                    return Ok(Step::Held(format!(
                        "{} changed during sync",
                        target.display()
                    )));
                }
                if holds(&root, &source, &from)? != original {
                    return Ok(changed());
                }
                if let Check::Retiring(need) = check
                    && state == MOVED
                    && !retained.covers(need)
                {
                    return Ok(Step::Retain(need));
                }
                if !check.matches() {
                    let unplayable = if to.is_link() {
                        "the target link does not lead into the current mount"
                    } else {
                        "the target's STRM URL or signing key is no longer accepted"
                    };
                    return Ok(if remove {
                        Step::conflict(&target, unplayable)
                    } else {
                        Step::Held(Step::conflict_reason(
                            &target,
                            &format!("the source is gone and {unplayable}"),
                        ))
                    });
                }
                if remove {
                    let Some(pin) = mapping.pin() else {
                        return Ok(Step::MappingChanged);
                    };
                    root.remove(&source, usize::MAX)?;
                    drop(pin);
                    sync_folder(&root, &source)?;
                }
                Ok(Step::Ready)
            })
            .await
            .map_err(Fault::from)
    }

    /// A published name may now be the only pointer to the old item, even if
    /// this worker created it. Roll back only the journal and its owner moves.
    async fn undo(&self, c: &Conversion, owned: &[Owned], pass: &mut Pass) -> Result<(), Fault> {
        for path in journal_strm_paths(c).into_iter().flatten() {
            self.keep_surviving_strm(path, pass).await?;
        }
        let moved = if c.state == INTENT { &[] } else { owned };
        let owners: Vec<_> = moved
            .iter()
            .map(|o| ConversionOwner {
                instance: o.instance,
                file_id: o.file_id,
                from: &o.from,
                to: &o.to,
                pending: o.was_pending,
            })
            .collect();
        let rollback = self.parts.db.rollback_conversion(c, &owners);
        let closed = if owners.is_empty() {
            // An unpublished intent can be discarded even after a mapping change.
            self.writing(rollback)
                .await
                .map_err(|e| Fault::Wait(e.to_string()))?
        } else {
            self.write_mapped(&pass.mapping, rollback)
                .await
                .map_err(Fault::Wait)?
        };
        if !closed {
            return Err(Fault::Wait(
                "the library move changed during recovery".to_owned(),
            ));
        }
        Ok(())
    }

    /// Asks each Arr to rescan what was converted, then gives its re-imported files the
    /// recorded details and monitoring back. One rescan in flight per Arr. Files an
    /// earlier rescan did not pick up are retried only after a full pass.
    async fn remap(
        &self,
        pass: &mut Pass,
        retry: bool,
        cancel: &CancellationToken,
    ) -> Result<(), Stop> {
        self.lock().remapped_ms = now_ms();
        let db = &self.parts.db;
        let all = db
            .conversions()
            .await
            .map_err(|e| Stop::Wait(e.to_string()))?;
        let unfinished: Vec<(ItemId, Option<Vec<Owned>>)> = all
            .iter()
            .filter(|c| c.state != CONVERTED)
            .map(|c| (c.item, serde_json::from_str(&c.owners).ok()))
            .collect();
        let mut rows: Vec<(Conversion, Vec<Owned>)> = all
            .into_iter()
            .filter(|c| {
                c.state == CONVERTED && (retry || c.reason.is_none() || pass.overlaps_reserved(c))
            })
            .filter_map(|c| {
                // Never close an unreadable row as if all its owners had settled.
                let owned = serde_json::from_str(&c.owners).ok()?;
                Some((c, owned))
            })
            .collect();
        let original_reasons: Vec<Option<String>> =
            rows.iter().map(|(c, _)| c.reason.clone()).collect();
        let arrs = &pass.mapping.arrs;
        let mut groups: BTreeMap<Uuid, BTreeMap<Media, Vec<usize>>> = BTreeMap::new();
        let mut wait = None;
        for (i, (c, owned)) in rows.iter_mut().enumerate() {
            // A new import can supersede the journal before or after the move.
            let current = db
                .item_owners(c.item)
                .await
                .map_err(|e| Stop::Wait(e.to_string()))?;
            for o in owned.iter_mut().filter(|o| !o.settled) {
                if owner_in_flight(&unfinished, c.item, o) {
                    continue;
                }
                let Some(owner) = o.at_target(&current) else {
                    o.settled = true;
                    continue;
                };
                if let Some(media) = o.media {
                    // Only the migrated instance can confirm its own link.
                    // A different instance may have taken over the folder.
                    let arr = arrs.iter().find(|a| a.id == o.instance);
                    if arr.is_some_and(|a| a.profile == infinidysk_arr::Profile::HolyArrs) {
                        if owner.remap_pending {
                            wait.get_or_insert_with(|| {
                                Stop::Wait(
                                    "waiting for HolyArrs to confirm a converted library link"
                                        .into(),
                                )
                            });
                        } else {
                            o.settled = true;
                        }
                        continue;
                    }
                    // Exclude unmapped files before requesting a rescan. Removed
                    // Arr instances still need their pending flags cleared below.
                    let path = Path::new(&c.target);
                    if arr.is_some() && local(&pass.library_dirs, &o.to).as_deref() != Some(path) {
                        let reason = format!("{} no longer maps to {}", o.to, c.target);
                        self.progress(|p| p.problem(path, &reason));
                        c.reason = Some(reason);
                        continue;
                    }
                    let list = groups
                        .entry(o.instance)
                        .or_default()
                        .entry(media)
                        .or_default();
                    if list.last() != Some(&i) {
                        list.push(i);
                    }
                }
            }
        }
        let total: usize = groups.values().map(BTreeMap::len).sum();
        if rows.is_empty() {
            return Ok(());
        }
        self.progress(|p| {
            "rescanning".clone_into(&mut p.phase);
            p.folder = None;
            p.rescans_total = total as u64;
            p.rescans_done = 0;
        });
        for (instance, medias) in groups {
            let Some(arr) = arrs.iter().find(|a| a.id == instance) else {
                // The Arr is gone; nothing will remap its files.
                for i in medias.into_values().flatten() {
                    let (c, owned) = &mut rows[i];
                    for o in owned.iter_mut().filter(|o| o.instance == instance) {
                        self.write_mapped(
                            &pass.mapping,
                            db.move_owner(instance, c.item, o.file_id, &o.to, &o.to, false),
                        )
                        .await
                        .map_err(Stop::Wait)?;
                        o.settled = true;
                    }
                }
                continue;
            };
            if !arr_library::converts(arr) || !self.parts.discovery.eligible(arr) {
                wait.get_or_insert_with(|| {
                    Stop::Wait(format!("{} cannot rescan this library", arr.name))
                });
                continue;
            }
            for (media, list) in medias {
                if cancel.is_cancelled() {
                    wait = Some(Stop::Cancelled);
                    break;
                }
                match self
                    .remap_media(arr, media, &list, &mut rows, pass, cancel)
                    .await
                {
                    Ok(()) => self.progress(|p| p.rescans_done += 1),
                    Err(stop @ Stop::Stalled(_)) => {
                        wait.get_or_insert(stop);
                    }
                    Err(stop) => {
                        wait = Some(stop);
                        break;
                    }
                }
            }
        }
        let mut kept_all = false;
        let mut kept_legacy = false;
        for ((mut c, owned), original_reason) in rows.into_iter().zip(original_reasons) {
            let settled = owned.iter().all(|o| o.settled || o.media.is_none());
            // A walk skips symlinked subfolders. Check the journaled STRM itself
            // before forgetting it or starting retirement, even if its Arr is gone.
            let (retained, blocks_keys) = if c.to_link {
                (None, false)
            } else {
                match pass
                    .retiring_signature(&self.gates, Path::new(&c.target))
                    .await
                {
                    Err(error) => {
                        if !kept_all {
                            self.keep_keys(None).await.map_err(Stop::Wait)?;
                            kept_all = true;
                        }
                        if !kept_legacy {
                            self.keep_legacy().await.map_err(Stop::Wait)?;
                            kept_legacy = true;
                        }
                        (Some(format!("could not check {}: {error}", c.target)), true)
                    }
                    Ok(Some(retiring)) => {
                        if let Some(index) = retiring.key {
                            self.keep_keys(Some(&pass.known.keys[index]))
                                .await
                                .map_err(Stop::Wait)?;
                        }
                        if retiring.legacy && !kept_legacy {
                            self.keep_legacy().await.map_err(Stop::Wait)?;
                            kept_legacy = true;
                        }
                        let reason = if retiring.key.is_some() {
                            format!("{} still uses a replaced key", c.target)
                        } else {
                            format!("{} still uses C#'s earlier STRM key form", c.target)
                        };
                        (Some(reason), retiring.key.is_some())
                    }
                    Ok(None) => (None, false),
                }
            };
            let result = if settled && retained.is_none() {
                self.write_mapped(&pass.mapping, db.forget_conversion(&c.source))
                    .await
            } else {
                if let Some(reason) = retained {
                    if blocks_keys {
                        pass.kept.record(|| reason.clone());
                    }
                    if settled {
                        c.reason = Some(reason);
                    }
                }
                let updated = serde_json::to_string(&owned).unwrap_or_default();
                if updated == c.owners && c.reason == original_reason {
                    Ok(())
                } else {
                    c.owners = updated;
                    self.write_mapped(&pass.mapping, db.put_conversion(&c))
                        .await
                }
            };
            result.map_err(Stop::Wait)?;
        }
        wait.map_or(Ok(()), Err)
    }

    async fn remap_media(
        &self,
        arr: &Arr,
        media: Media,
        list: &[usize],
        rows: &mut [(Conversion, Vec<Owned>)],
        pass: &Pass,
        cancel: &CancellationToken,
    ) -> Result<(), Stop> {
        let http = self.parts.discovery.http();
        let unreachable = |e: infinidysk_arr::Error| Stop::Wait(format!("{}: {e}", arr.name));
        // Sonarr can change profiles while GET /api is in flight. Each
        // write consumes its negotiated session, so every write checks again.
        let write = async || {
            pass.mapping.check()?;
            let session = arr_library::LibraryWrite::open(http, arr)
                .await
                .map_err(unreachable)?;
            pass.mapping.check()?;
            Ok::<_, Stop>(session)
        };
        let command = write().await?.rescan(media).await.map_err(unreachable)?;
        let started = tokio::time::Instant::now();
        loop {
            tokio::select! {
                () = cancel.cancelled() => return Err(Stop::Cancelled),
                () = tokio::time::sleep(RESCAN_POLL) => {}
            }
            pass.mapping.check()?;
            match arr_library::command_done(http, arr, command)
                .await
                .map_err(unreachable)?
            {
                None if started.elapsed() < RESCAN_TIMEOUT => {}
                None => return Err(Stop::Wait(format!("{}: a rescan did not finish", arr.name))),
                Some(true) => break,
                Some(false) => return Err(Stop::Wait(format!("{}: a rescan failed", arr.name))),
            }
        }
        pass.mapping.check()?;
        let files = arr_library::files_of(http, arr, media)
            .await
            .map_err(unreachable)?;
        let mut monitor = Vec::new();
        let mut settle = Vec::new();
        let mut stalled = None;
        for &i in list {
            let (c, owned) = &mut rows[i];
            let current = self
                .parts
                .db
                .item_owners(c.item)
                .await
                .map_err(|e| Stop::Wait(e.to_string()))?;
            for (j, o) in owned
                .iter_mut()
                .enumerate()
                .filter(|(_, o)| o.instance == arr.id && o.media == Some(media) && !o.settled)
            {
                if o.at_target(&current).is_none() {
                    o.settled = true;
                    continue;
                }
                let Some(file) = files.iter().find(|f| f.path == o.to) else {
                    c.reason = Some(format!(
                        "{} did not pick up {} in its rescan",
                        arr.name, o.to
                    ));
                    continue;
                };
                // The Arr can replace the file before its webhook reaches us.
                // A rescan matching the path alone cannot identify the item.
                let path = Path::new(&c.target);
                // A key revoked during the rescan must stop the owner settling.
                let (dav, handoff) = (&self.parts.dav, &self.parts.handoff);
                let check = match pass.plays_now(&self.gates, c, dav, handoff).await {
                    Ok(check) => check,
                    Err(error) => {
                        // A failed read can retry automatically, even after restart.
                        c.reason = None;
                        stalled.get_or_insert_with(|| Stop::Stalled(error.to_string()));
                        continue;
                    }
                };
                if !check.matches() {
                    let reason = format!("{} no longer plays the converted item", o.to);
                    self.progress(|p| p.problem(path, &reason));
                    c.reason = Some(reason);
                    continue;
                }
                // A failed Arr write keeps the owner pending, so Check library can
                // retry it from the saved details and monitoring.
                if o.details.as_object().is_some_and(|d| !d.is_empty())
                    && let Err(error) = write().await?.restore(media, file.id, &o.details).await
                {
                    warn!(arr = %arr.name, reason = %error, "could not restore a converted file's quality details");
                    c.reason = Some(format!(
                        "{} did not take the quality details of {} back",
                        arr.name, o.to
                    ));
                    continue;
                }
                monitor.extend_from_slice(&o.monitor);
                settle.push((i, j, file.id));
            }
        }
        monitor.sort_unstable();
        monitor.dedup();
        let monitored = if !monitor.is_empty()
            && let Err(error) = write().await?.monitor(media, &monitor).await
        {
            warn!(arr = %arr.name, reason = %error, "could not monitor converted files again");
            false
        } else {
            true
        };
        // Keep the old ID until both Arr operations finish. A restart can
        // replay them while that ID still matches the journal.
        for (i, j, id) in settle {
            let (c, owners) = &mut rows[i];
            let o = &mut owners[j];
            if !monitored && !o.monitor.is_empty() {
                c.reason = Some(format!("{} did not monitor {} again", arr.name, o.to));
                continue;
            }
            let took = self
                .write_mapped(
                    &pass.mapping,
                    self.parts
                        .db
                        .settle_owner(arr.id, c.item, o.file_id, &o.to, id),
                )
                .await
                .map_err(Stop::Wait)?;
            if took {
                o.settled = true;
                continue;
            }
            // Either the owner left the destination, or another owner holds the
            // new id and this one keeps waiting for a later rescan.
            let current = self
                .parts
                .db
                .item_owners(c.item)
                .await
                .map_err(|e| Stop::Wait(e.to_string()))?;
            if o.at_target(&current).is_some() {
                c.reason = Some(format!(
                    "{} gave {} a file ID another file already has",
                    arr.name, o.to
                ));
            } else {
                o.settled = true;
            }
        }
        stalled.map_or(Ok(()), Err)
    }

    /// Walks every library folder of the would-be settings and counts what a conversion
    /// would do; nothing is written but a probe file per folder.
    async fn preview(
        &self,
        generation: u64,
        req: &PreviewRequest,
        key: Option<&str>,
        cancel: &CancellationToken,
    ) {
        let settings = self.settings().await;
        let mut next = settings.clone();
        req.apply(&mut next, key);
        let (result, complete) = self.preview_of(&settings, &next, req, cancel).await;
        let saved = complete
            && req.strategy.is_none()
            && req.public_url.is_none()
            && req.mount_dir.is_none()
            && !req.new_key;
        if saved
            && !cancel.is_cancelled()
            && result.convert + result.rewrite + result.copy + result.strm_dir_rewrite == 0
            && result.skipped_total == 0
            && result.folders.iter().all(|f| f.ok)
        {
            // Nothing to convert: the library already is in the saved form.
            let mut confirmed: Confirmed = self.stored(FORM_KEY).await.unwrap_or_default();
            if let Some(old) = confirmed.form.take()
                && !confirmed.mount_dirs.contains(&old.mount_dir)
            {
                confirmed.mount_dirs.push(old.mount_dir);
            }
            confirmed.form = Some(Form::of(&settings));
            self.store(FORM_KEY, &confirmed).await;
        }
        let mut job = self.lock();
        if !cancel.is_cancelled() {
            job.finish_preview(generation, result);
        }
    }

    /// The preview, and whether the completed STRM directory and every file the walks
    /// met were read: an unread directory or file must not pass for an empty one.
    async fn preview_of(
        &self,
        settings: &Settings,
        next: &Settings,
        req: &PreviewRequest,
        cancel: &CancellationToken,
    ) -> (Preview, bool) {
        let target = Target::of(next);
        let mut known = self.known(settings).await;
        known.mount_dir.clone_from(&target.mount_dir);
        known.public_url.clone_from(&target.public_url);
        let mut p = Preview {
            strategy: next.imports.strategy,
            public_url: next.network.public_url.clone(),
            mount_dir: next.mount.dir.clone(),
            new_key: req.new_key,
            folders: Vec::new(),
            strm_dir_rewrite: 0,
            convert: 0,
            rewrite: 0,
            copy: 0,
            dangling: 0,
            arrs: Vec::new(),
            skipped: Vec::new(),
            skipped_total: 0,
            warnings: warnings(settings, next),
        };
        let arrs = crate::app::arr_instances(&settings.arr_instances);
        let http = self.parts.discovery.http();
        let mut roots: Vec<(String, Vec<String>)> = Vec::new();
        let Some(reserved) = cancel.run_until_cancelled(self.reserved_roots(next)).await else {
            return (p, false);
        };
        for arr in arrs
            .iter()
            .filter(|a| arr_library::converts(a) && self.parts.discovery.eligible(a))
        {
            match arr_library::root_folders(http, arr).await {
                Ok(list) => roots.push((arr.name.clone(), list)),
                Err(error) => roots.push((arr.name.clone(), vec![format!("unreachable: {error}")])),
            }
        }
        let mut per_arr: BTreeMap<Uuid, u64> = BTreeMap::new();
        let mut stems = Stems::new(folders(next));
        // Files the walks could not read; the rest of their folders is still counted.
        let (mut unread, mut unread_reason) = (0, None);
        for dir in &next.imports.library_dirs {
            if cancel.is_cancelled() {
                break;
            }
            let mut check = FolderCheck {
                path: dir.path.clone(),
                arr_path: dir.arr_path().to_owned(),
                ok: true,
                reason: None,
                convert: 0,
                rewrite: 0,
                arr_roots: roots
                    .iter()
                    .flat_map(|(name, list)| {
                        list.iter()
                            .filter(|r| {
                                Path::new(r.as_str()).starts_with(dir.arr_path())
                                    || r.starts_with("unreachable")
                            })
                            .map(move |r| format!("{name}: {r}"))
                    })
                    .collect(),
            };
            if let Err(reason) = &reserved {
                check.ok = false;
                check.reason = Some(reason.clone());
                p.folders.push(check);
                continue;
            }
            let probe = probe_folder(
                &self.gates,
                dir.path.clone(),
                next.mount.dir.clone(),
                next.imports.strm_dir.clone(),
                self.parts.handoff.owner(),
            )
            .await;
            let found = match probe {
                Ok(()) => walked(&self.gates, &dir.path, &known)
                    .await
                    .map_err(|e| e.to_string()),
                Err(reason) => Err(reason),
            };
            match found {
                Err(reason) => {
                    check.ok = false;
                    check.reason = Some(reason);
                }
                Ok(walked) => {
                    unread += walked.unread;
                    unread_reason = unread_reason.or(walked.reason);
                    for f in &walked.found {
                        if reserved
                            .as_ref()
                            .is_ok_and(|roots| roots.iter().any(|r| f.path.starts_with(r)))
                        {
                            continue;
                        }
                        let action = match self.parts.db.item(f.item).await {
                            Ok(Some(item)) => {
                                match planned(&self.gates, f, &item, &target, &mut stems).await {
                                    Ok(action) => {
                                        match self
                                            .hold(&next.arr_instances, &target, f, action)
                                            .await
                                        {
                                            Ok(action) => action,
                                            Err(Stop::Stalled(_)) => {
                                                Action::Skip("the mount did not answer")
                                            }
                                            Err(_) => Action::Skip("database unavailable"),
                                        }
                                    }
                                    // Names the folder that did not answer: the library
                                    // folder or the mount.
                                    Err(reason) => {
                                        p.skipped_total += 1;
                                        if p.skipped.len() < LISTED {
                                            p.skipped.push(Problem {
                                                path: f.path.display().to_string(),
                                                reason,
                                            });
                                        }
                                        continue;
                                    }
                                }
                            }
                            Ok(None) => Action::Dangling,
                            Err(_) => Action::Skip("database unavailable"),
                        };
                        match action {
                            Action::Keep => {}
                            Action::Rewrite(_) => check.rewrite += 1,
                            Action::Copy => p.copy += 1,
                            Action::Dangling => p.dangling += 1,
                            Action::Skip(reason) => {
                                p.skipped_total += 1;
                                if p.skipped.len() < LISTED {
                                    p.skipped.push(Problem {
                                        path: f.path.display().to_string(),
                                        reason: reason.to_owned(),
                                    });
                                }
                            }
                            Action::Move(path, to) => {
                                check.convert += 1;
                                if let Ok(owners) = self.parts.db.item_owners(f.item).await {
                                    for (instance, o) in owners {
                                        if local(&next.imports.library_dirs, &o.path).as_deref()
                                            == Some(f.path.as_path())
                                        {
                                            *per_arr.entry(instance).or_default() += 1;
                                        }
                                    }
                                }
                                let conflict = match check_destination(
                                    &self.gates,
                                    &stems.folders,
                                    &path,
                                    to,
                                    f.item,
                                    &known,
                                )
                                .await
                                {
                                    Ok(Check::Different) => {
                                        Some(format!("name conflict: {} exists", path.display()))
                                    }
                                    Ok(_) => None,
                                    Err(reason) => Some(format!(
                                        "could not check whether {} exists: {reason}",
                                        path.display()
                                    )),
                                };
                                if let Some(reason) = conflict {
                                    p.skipped_total += 1;
                                    if p.skipped.len() < LISTED {
                                        p.skipped.push(Problem {
                                            path: f.path.display().to_string(),
                                            reason,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            p.convert += check.convert;
            p.rewrite += check.rewrite;
            p.folders.push(check);
        }
        let strm_dir = &next.imports.strm_dir;
        let found = match dir_exists(&self.gates, strm_dir).await {
            Ok(false) => Ok(Walked::default()),
            Ok(true) => walked(&self.gates, strm_dir, &known).await,
            Err(gated) => Err(gated),
        };
        let complete = match found {
            Ok(walked) => {
                unread += walked.unread;
                unread_reason = unread_reason.or(walked.reason);
                for f in &walked.found {
                    if let (Pointer::Strm(text), Ok(Some(item))) =
                        (&f.pointer, self.parts.db.item(f.item).await)
                        && text.trim() != target.strm(item.id, &item.name).text()
                    {
                        p.strm_dir_rewrite += 1;
                    }
                }
                true
            }
            Err(reason) => {
                p.warnings.push(format!(
                    "The completed STRM directory {strm_dir} could not be read, so its STRM files are not counted: {reason}"
                ));
                false
            }
        };
        // An unread file may still be in an earlier form, so the saved form is not confirmed.
        let complete = match unread_reason {
            Some(reason) => {
                p.warnings.push(format!(
                    "{unread} library files could not be read, so they are not counted: {reason}"
                ));
                false
            }
            None => complete,
        };
        p.arrs = per_arr
            .into_iter()
            .map(|(id, files)| ArrCount {
                name: settings
                    .arr_instances
                    .iter()
                    .find(|a| a.id == id)
                    .map_or_else(|| id.to_string(), |a| a.name.clone()),
                files,
            })
            .collect();
        (p, complete)
    }

    /// Rewrites STRMs in C#'s earlier key form and altmount legacy pointers in place, a few
    /// at a time while nothing streams or imports, with a saved position per folder (§5).
    async fn sweep(&self, cancel: &CancellationToken) {
        self.sweep_legacy_strm(cancel).await;
        self.sweep_altmount(cancel).await;
    }

    async fn save_sweep(&self, state: &Sweep) {
        self.writing(async {
            let _legacy = self.legacy.lock().await;
            if self.legacy_accepted() {
                self.store(SWEEP_KEY, state).await;
            }
        })
        .await;
    }

    async fn sweep_legacy_strm(&self, cancel: &CancellationToken) {
        if !self.legacy_accepted() || (self.parts.busy)() {
            return;
        }
        let mut state: Sweep = self.stored(SWEEP_KEY).await.unwrap_or_default();
        let now = now_ms();
        if now < state.next_ms {
            return;
        }
        // A pass that goes on from saved positions passes over files an earlier pass saw,
        // and one may have changed since, so only a pass from the start can be clean.
        let resumed = !state.positions.is_empty();
        let settings = self.settings().await;
        let known = self.known(&settings).await;
        let target = Target::of(&settings);
        let mut roots = Vec::new();
        // A library folder that is gone, as on a volume that went offline, may still hold
        // STRMs in the earlier form; only the completed STRM directory may be absent.
        let mut absent = false;
        let library_dirs = settings
            .imports
            .library_dirs
            .iter()
            .map(|d| (d.path.clone(), true));
        for (root, required) in
            library_dirs.chain(std::iter::once((settings.imports.strm_dir.clone(), false)))
        {
            match dir_exists(&self.gates, &root).await {
                Ok(true) => roots.push(root),
                Ok(false) => absent |= required,
                Err(_) => {
                    // A folder that does not answer is not a clean one either.
                    state.clean_ms = None;
                    state.next_ms = now + HOUR_MS;
                    self.save_sweep(&state).await;
                    return;
                }
            }
        }
        let (mut unread, mut reason) = (0, None);
        for root in &roots {
            let Ok(walked) = walked(&self.gates, root, &known).await else {
                // An unreadable folder is not a clean one; the next pass tries again.
                state.clean_ms = None;
                state.next_ms = now + HOUR_MS;
                self.save_sweep(&state).await;
                return;
            };
            // A folder with a file it could not read keeps no position, so a later pass
            // walks all of it again instead of passing over that file once it reads.
            let checked = walked.unread == 0;
            if !checked {
                state.positions.remove(root);
            }
            unread += walked.unread;
            reason = reason.or(walked.reason);
            let after = state.positions.get(root).cloned().unwrap_or_default();
            for f in walked
                .found
                .into_iter()
                .filter(|f| f.legacy && f.path.to_string_lossy().as_ref() > after.as_str())
            {
                if cancel.is_cancelled() || (self.parts.busy)() {
                    // An earlier-form STRM is left, so the pass is not a clean one.
                    state.clean_ms = None;
                    self.save_sweep(&state).await;
                    return;
                }
                state.found += 1;
                let Pointer::Strm(text) = &f.pointer else {
                    continue;
                };
                let rewritten = rekey(text, &target.key);
                let owner = self.parts.handoff.owner();
                let (path, from, folders) = (f.path.clone(), f.pointer.clone(), folders(&settings));
                let folder = folder_of(&folders, &path);
                let done = self
                    .gates
                    .run(&folder, move |_| {
                        let root = Root::below(&folders, &path)?;
                        if holds(&root, &path, &from)? != Some(true) {
                            return Ok(false);
                        }
                        put(
                            &root,
                            &path,
                            &Pointer::Strm(rewritten),
                            owner,
                            Publish::Replace,
                        )?;
                        Ok(true)
                    })
                    .await;
                match done {
                    Ok(true) => state.rewritten += 1,
                    Ok(false) => {}
                    Err(Gated::Stalled(_)) => {
                        // The gate warned once; the folder waits for a later pass.
                        state.clean_ms = None;
                        state.next_ms = now + HOUR_MS;
                        self.save_sweep(&state).await;
                        return;
                    }
                    Err(Gated::Failed(reason)) => {
                        warn!(path = %f.path.display(), %reason, "could not rewrite a STRM in C#'s earlier key form");
                    }
                }
                if checked {
                    state
                        .positions
                        .insert(root.clone(), f.path.to_string_lossy().into_owned());
                }
                tokio::time::sleep(SWEEP_PACE).await;
            }
            if checked {
                state.positions.insert(root.clone(), char::MAX.to_string());
            }
        }
        if state.found > 0 {
            info!(
                files = state.found,
                "rewrote STRMs in C#'s earlier key form"
            );
        }
        if absent {
            state.clean_ms = None;
            warn!(
                reason = "a library folder is missing",
                "could not look at every library folder, so C#'s earlier STRM key form stays accepted"
            );
        } else if let Some(reason) = reason {
            // A STRM that could not be read may still use the earlier form.
            state.clean_ms = None;
            warn!(
                files = unread,
                %reason,
                "could not read some library files, so C#'s earlier STRM key form stays accepted"
            );
        } else if state.found > 0 || resumed {
            // An earlier-form STRM was found (one that could not be rewritten still needs
            // the earlier form), or not every file was looked at: the quiet period starts
            // again from a later pass that finds none.
            state.clean_ms = None;
        } else {
            state.clean_ms.get_or_insert(now);
        }
        state.found = 0;
        state.positions.clear();
        state.next_ms = now + 24 * HOUR_MS;
        self.save_sweep(&state).await;
    }
}

/// Why a file was not converted: `Wait` stops the job until later, `Stalled` its folder,
/// `File` skips the file.
#[derive(Debug)]
enum Fault {
    /// The failed move is closed. A later library check may try it anew.
    Conflict(String),
    Wait(String),
    Stalled(String),
    File(String),
}

impl From<Gated> for Fault {
    fn from(gated: Gated) -> Self {
        match gated {
            Gated::Failed(reason) => Self::File(reason),
            Gated::Stalled(reason) => Self::Stalled(reason),
        }
    }
}

/// Whether `path` is a folder; an error when it does not answer or cannot be looked at.
async fn dir_exists(gates: &Gates, path: &str) -> Result<bool, Gated> {
    let at = PathBuf::from(path);
    gates
        .run(Path::new(path), move |_| match fs::metadata(at) {
            Ok(meta) => Ok(meta.is_dir()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        })
        .await
}

/// Whether the mount at `mount_dir` is up; an error when it does not answer.
async fn mount_up(gates: &Gates, mount_dir: &str) -> Result<bool, Gated> {
    let ids = Path::new(mount_dir).join(".ids");
    gates
        .run(Path::new(mount_dir), move |_| {
            Ok(fs::metadata(ids).is_ok_and(|m| m.is_dir()))
        })
        .await
}

/// Arr libraries fetched once per run.
#[derive(Default)]
struct ArrFiles {
    files: HashMap<Uuid, Vec<arr_library::MediaFile>>,
    monitored: HashMap<(Uuid, Media), Vec<(i64, i64)>>,
    pending: HashMap<(ItemId, Uuid), Owned>,
}

impl ArrFiles {
    fn remember(&mut self, item: ItemId, owned: Vec<Owned>) {
        for o in owned
            .into_iter()
            .filter(|o| !o.settled && o.media.is_some())
        {
            self.pending.insert((item, o.instance), o);
        }
    }

    async fn file(
        &mut self,
        http: &reqwest::Client,
        arr: &Arr,
        owner: &infinidysk_db::ArrOwner,
    ) -> Result<Option<&arr_library::MediaFile>, Fault> {
        let files = match self.files.entry(arr.id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(
                arr_library::media_files(http, arr)
                    .await
                    .map_err(|e| Fault::Wait(format!("{}: {e}", arr.name)))?,
            ),
        };
        Ok(owner
            .file_id
            .and_then(|id| files.iter().find(|f| f.id == id))
            .or_else(|| files.iter().find(|f| f.path == owner.path)))
    }

    async fn monitored(
        &mut self,
        http: &reqwest::Client,
        arr: &Arr,
        media: Media,
    ) -> Result<&[(i64, i64)], Fault> {
        let key = (arr.id, media);
        Ok(match self.monitored.entry(key) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(
                arr_library::monitored(http, arr, media)
                    .await
                    .map_err(|e| Fault::Wait(format!("{}: {e}", arr.name)))?,
            ),
        })
    }
}

/// Lower-case video stems per folder, to name STRMs as handoff does.
#[derive(Default)]
struct Stems {
    /// The library folders, whose gates the reads take.
    folders: Vec<PathBuf>,
    dirs: HashMap<PathBuf, HashMap<String, usize>>,
}

impl Stems {
    fn new(folders: Vec<PathBuf>) -> Self {
        Self {
            folders,
            dirs: HashMap::new(),
        }
    }

    /// Whether another video in `dir` has `stem`; `None` until `dir` is loaded.
    fn shared(&self, dir: &Path, stem: &str) -> Option<bool> {
        let stems = self.dirs.get(dir)?;
        Some(stems.get(&stem.to_lowercase()).copied().unwrap_or_default() > 1)
    }

    /// Reads the stems of `dir`; an error when its folder does not answer.
    async fn load(&mut self, gates: &Gates, dir: PathBuf) -> Result<(), String> {
        let read = dir.clone();
        let stems = gates
            .run(&folder_of(&self.folders, &dir), move |progress| {
                let mut stems: HashMap<String, usize> = HashMap::new();
                for entry in fs::read_dir(read).into_iter().flatten().flatten() {
                    progress.fetch_add(1, Ordering::Relaxed);
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if media::is_video(&name) {
                        *stems.entry(stem_of(&name).to_lowercase()).or_default() += 1;
                    }
                }
                Ok(stems)
            })
            .await;
        let stems = match stems {
            Ok(stems) => stems,
            Err(Gated::Failed(_)) => HashMap::new(),
            Err(Gated::Stalled(reason)) => return Err(reason),
        };
        self.dirs.insert(dir, stems);
        Ok(())
    }
}

/// What [`plan`] must look at on disk before it can decide.
enum Needs {
    /// The video stems of this folder.
    Stems(PathBuf),
    /// Whether the mount is up, for a symlink that stays one.
    KeptLink(&'static str),
}

/// [`plan`], with what it needs read off the async workers; an error when a folder it
/// reads does not answer.
async fn planned(
    gates: &Gates,
    f: &Found,
    item: &Item,
    target: &Target,
    stems: &mut Stems,
) -> Result<Action, String> {
    loop {
        match plan(f, item, target, stems) {
            Ok(action) => return Ok(action),
            Err(Needs::KeptLink(reason)) => return kept_link(gates, f, target, reason).await,
            Err(Needs::Stems(dir)) => stems.load(gates, dir).await?,
        }
    }
}

fn stem_of(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(s, _)| s)
}

/// What to do with the pointer `f` to `item` for `target`.
fn plan(f: &Found, item: &Item, target: &Target, stems: &Stems) -> Result<Action, Needs> {
    let video = media::is_video(&item.name);
    let name = f
        .path
        .file_name()
        .map_or_default(|n| n.to_string_lossy().into_owned());
    let dir = f.path.parent().unwrap_or_else(|| Path::new("/"));
    let (want, path) = match (target.strategy, &f.pointer) {
        (ImportStrategy::Symlinks, Pointer::Link(_)) => (target.link(item.id), f.path.clone()),
        (ImportStrategy::Strm, Pointer::Strm(_)) => {
            (target.strm(item.id, &item.name), f.path.clone())
        }
        (ImportStrategy::Symlinks, Pointer::Strm(_)) => {
            let base = name
                .rsplit_once('.')
                .filter(|(_, e)| e.eq_ignore_ascii_case("strm"))
                .map_or(name.as_str(), |(b, _)| b);
            let ext = item.name.rsplit_once('.').map_or("", |(_, e)| e);
            let link = if media::is_video(base) || ext.is_empty() {
                base.to_owned()
            } else {
                format!("{base}.{ext}")
            };
            (target.link(item.id), dir.join(link))
        }
        (ImportStrategy::Strm, Pointer::Link(_)) => {
            if handoff::is_subtitle(&item.name) {
                return if item.size.unwrap_or_default() > MAX_SUBTITLE_BYTES {
                    Err(Needs::KeptLink(
                        "subtitle larger than 10 MB stays a symlink",
                    ))
                } else {
                    Ok(Action::Copy)
                };
            }
            if !video || !media::is_video(&name) {
                return Err(Needs::KeptLink("not a video; stays a symlink"));
            }
            let stem = stem_of(&name);
            let Some(shared) = stems.shared(dir, stem) else {
                return Err(Needs::Stems(dir.to_path_buf()));
            };
            let strm = if shared {
                format!("{name}.strm")
            } else {
                format!("{stem}.strm")
            };
            (target.strm(item.id, &item.name), dir.join(strm))
        }
    };
    Ok(if path == f.path {
        let same = match (&want, &f.pointer) {
            (Pointer::Strm(w), Pointer::Strm(t)) => t.trim() == w,
            (w, t) => w == t,
        };
        if same {
            Action::Keep
        } else {
            Action::Rewrite(want)
        }
    } else {
        Action::Move(path, want)
    })
}

/// A symlink that stays one under STRM, pointed at the current mount once it is up.
async fn kept_link(
    gates: &Gates,
    f: &Found,
    target: &Target,
    reason: &'static str,
) -> Result<Action, String> {
    let want = target.link(f.item);
    if f.pointer == want {
        return Ok(Action::Skip(reason));
    }
    match mount_up(gates, &target.mount_dir).await {
        Ok(true) => Ok(Action::Rewrite(want)),
        // The mount did not answer: the link waits for a later run instead of being skipped.
        Err(Gated::Stalled(reason)) => Err(reason),
        Ok(false) | Err(Gated::Failed(_)) => Ok(Action::Skip(
            "the mount is not up; the symlink keeps its target",
        )),
    }
}

/// Preview and Arr rescans use the same confined target check as the move.
async fn check_destination(
    gates: &Gates,
    folders: &[PathBuf],
    path: &Path,
    to: Pointer,
    item: ItemId,
    known: &Known,
) -> Result<Check, Gated> {
    let folder = folder_of(folders, path);
    let (folders, at, known) = (folders.to_vec(), path.to_owned(), known.clone());
    gates
        .run(&folder, move |_| {
            let root = Root::below(&folders, &at)?;
            destination(&root, &at, &to, item, &known)
        })
        .await
}

/// The local path of the Arr-side `path`, inside a library folder.
pub(crate) fn local(dirs: &[config::LibraryDir], path: &str) -> Option<PathBuf> {
    dirs.iter().find_map(|d| {
        let rest = Path::new(path).strip_prefix(d.arr_path()).ok()?;
        // `..` would leave the library folder.
        if !rest.components().all(|c| matches!(c, Component::Normal(_))) {
            return None;
        }
        Some(Path::new(&d.path).join(rest))
    })
}

impl Known {
    /// Any pointer to an item, whatever its key or mount directory.
    fn any() -> Self {
        Self::default()
    }

    fn at_public_url(&self, text: &str) -> bool {
        !self.public_url.is_empty()
            && text
                .trim()
                .split_once('?')
                .and_then(|(path, _)| path.rsplit_once("/view/"))
                .is_some_and(|(url, _)| url == self.public_url)
    }

    /// Check both saved and on-disk destinations against the same playback settings.
    fn target(&self, path: &Path, pointer: &Pointer, item: ItemId) -> io::Result<Check> {
        Ok(match pointer {
            Pointer::Link(text) => {
                let expected = Path::new(&self.mount_dir).join(item.ids_path());
                let resolves = if expected.as_os_str() == text.as_str() {
                    // An exact absolute link can dangle if FUSE went down during sync.
                    fs::metadata(&expected).map(|m| m.is_file())
                } else if resolve_link(path, text, std::slice::from_ref(&self.mount_dir))?
                    != expected
                {
                    return Ok(Check::Different);
                } else {
                    // Discovery can simplify `missing/..` in a link. Before reusing
                    // a different spelling, let the filesystem resolve every component.
                    fs::canonicalize(path).and_then(|actual| {
                        fs::canonicalize(expected).map(|wanted| actual == wanted)
                    })
                };
                match resolves {
                    Ok(true) => Check::Same,
                    Ok(false) => Check::Different,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        Check::Different
                    }
                    Err(e) => return Err(e),
                }
            }
            Pointer::Strm(text) if self.at_public_url(text) => match strm_item(text, self) {
                Some((id, false, 0)) if id == item => Check::Same,
                Some((id, legacy, index)) if id == item => Check::Retiring(Retiring {
                    key: (index != 0).then_some(index),
                    legacy,
                }),
                _ => Check::Different,
            },
            Pointer::Strm(_) => Check::Different,
        })
    }
}

async fn stored<T: serde::de::DeserializeOwned>(db: &Db, key: &str) -> Option<T> {
    match db.config().await {
        Ok(config) => config
            .into_iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| serde_json::from_str(&v).ok()),
        Err(error) => {
            warn!(reason = %error, key, "could not read library state");
            None
        }
    }
}

/// The saved value of `key`; `None` when it was never saved. Read and decode failures
/// are errors.
async fn try_stored<T: serde::de::DeserializeOwned>(
    db: &Db,
    key: &str,
) -> Result<Option<T>, String> {
    let config = db
        .config()
        .await
        .map_err(|e| format!("could not read the library state: {e}"))?;
    config
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| {
            serde_json::from_str(&v)
                .map_err(|e| format!("the saved library state {key} is unreadable: {e}"))
        })
        .transpose()
}

/// The mount folders our links may lead into: the current one and every former one.
pub(crate) async fn mount_dirs(db: &Db, settings: &Settings) -> Vec<String> {
    let confirmed: Confirmed = stored(db, FORM_KEY).await.unwrap_or_default();
    mount_dirs_of(confirmed, settings)
}

fn mount_dirs_of(confirmed: Confirmed, settings: &Settings) -> Vec<String> {
    let mut dirs = confirmed.mount_dirs;
    dirs.push(settings.mount.dir.trim_end_matches('/').to_owned());
    dirs.sort();
    dirs.dedup();
    dirs
}

/// The item the pointer at `path` names: a link into the `.ids` folder of one of
/// `mount_dirs`, or a STRM whatever its key.
fn pointed(path: &Path, meta: &fs::Metadata, mount_dirs: &[String]) -> io::Result<Option<ItemId>> {
    let known = if meta.file_type().is_symlink() {
        Known {
            mount_dirs: mount_dirs.to_vec(),
            ..Known::default()
        }
    } else {
        Known::any()
    };
    Ok(classify(path, meta, &known)?.map(|f| f.item))
}

/// One of our pointers at `path`, if it is one. With [`Known::any`], any link into a
/// `.ids` folder and any STRM naming an item count. A link or STRM that could not be read
/// is an error, so a caller can tell it from one that is not ours.
fn classify(path: &Path, meta: &fs::Metadata, known: &Known) -> io::Result<Option<Found>> {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else {
        return Ok(None);
    };
    if name.starts_with('.') && name.ends_with(".partial") {
        return Ok(None);
    }
    if meta.file_type().is_symlink() {
        let text = fs::read_link(path)?.to_string_lossy().into_owned();
        let resolved = resolve_link(path, &text, &known.mount_dirs)?;
        return Ok(link_item(&resolved, known).map(|item| Found {
            path: path.to_path_buf(),
            item,
            pointer: Pointer::Link(text),
            legacy: false,
        }));
    }
    let is_strm = name
        .rsplit_once('.')
        .is_some_and(|(_, e)| e.eq_ignore_ascii_case("strm"));
    if !meta.is_file() || !is_strm || meta.len() > MAX_STRM_BYTES {
        return Ok(None);
    }
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        // Not UTF-8, so not a STRM we wrote.
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(strm_item(&text, known).map(|(item, legacy, _)| Found {
        path: path.to_path_buf(),
        item,
        pointer: Pointer::Strm(text),
        legacy,
    }))
}

/// A relative link starts at its physical parent, even when the configured
/// library root is a symlink. The old mount and target need not exist.
fn resolve_link(path: &Path, text: &str, mounts: &[String]) -> io::Result<PathBuf> {
    let target = Path::new(text);
    if target.is_absolute() {
        return Ok(normalize(target));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let real = fs::canonicalize(parent)?;
    let resolved = normalize(&real.join(target));
    if mounts.iter().any(|m| resolved.starts_with(m)) {
        return Ok(resolved);
    }

    // The mount can be an alias too (a symlink, or /var on macOS). Compare the
    // target with each mount's real location and keep its configured spelling.
    for mount in mounts {
        let mount = Path::new(mount);
        if let Some(real) = real_prefix(mount)
            && let Ok(rest) = resolved.strip_prefix(&real)
        {
            return Ok(mount.join(rest));
        }
    }
    Ok(resolved)
}

/// `path` with symlinks resolved in its deepest ancestor that resolves. The old mount
/// need not exist, and a stopped FUSE mount cannot be resolved itself.
fn real_prefix(path: &Path) -> Option<PathBuf> {
    path.ancestors().find_map(|ancestor| {
        let real = fs::canonicalize(ancestor).ok()?;
        Some(real.join(path.strip_prefix(ancestor).ok()?))
    })
}

/// The item a resolved link points to, when it points into a known `.ids`.
fn link_item(resolved: &Path, known: &Known) -> Option<ItemId> {
    if known.mount_dirs.is_empty() {
        let s = resolved.to_string_lossy();
        let (_, ids) = s.rsplit_once("/.ids/")?;
        ItemId::from_ids_path(&format!(".ids/{ids}"))
    } else {
        known.mount_dirs.iter().find_map(|m| {
            let rest = resolved.strip_prefix(m).ok()?;
            ItemId::from_ids_path(rest.to_str()?)
        })
    }
}

/// The item, whether the signature uses the C# form, and its key index.
/// The current key precedes all replaced keys in `known`.
fn strm_item(text: &str, known: &Known) -> Option<(ItemId, bool, usize)> {
    let StrmUrl { item, ids, key, .. } = parse_strm(text)?;
    let got = key.as_ref();
    if known.keys.is_empty() && known.mount_dirs.is_empty() {
        return Some((item, false, 0));
    }
    // Keep index zero reserved for the current key even when it is unset.
    for (i, key) in known.keys.iter().enumerate().filter(|(_, k)| !k.is_empty()) {
        if infinidysk_webdav::strm_key(key, ids) == got {
            return Some((item, false, i));
        }
        if known.legacy && infinidysk_webdav::legacy_strm_key(key, ids) == got {
            return Some((item, true, i));
        }
    }
    None
}

/// The parts of a STRM's URL that `/view` reads.
#[derive(Debug, PartialEq, Eq)]
struct StrmUrl<'a> {
    item: ItemId,
    /// The `.ids/…` path.
    ids: &'a str,
    /// The `downloadKey` as `/view` decodes it.
    key: Cow<'a, str>,
    /// Where the `downloadKey` field is spelled in the text, for `rekey`.
    field: Range<usize>,
}

/// A query name or value decoded as `/view`'s form decoding does.
fn form_decode(text: &str) -> Cow<'_, str> {
    if text.contains(['%', '+']) {
        percent_encoding::percent_decode_str(&text.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned()
            .into()
    } else {
        text.into()
    }
}

/// The parts of a STRM's URL. A player never sends the fragment, so a key
/// there does not count. `None` when `/view` would refuse the query before it
/// checks the key.
fn parse_strm(text: &str) -> Option<StrmUrl<'_>> {
    // The fields of `/view`'s query. It decodes each name and value and
    // refuses a query that repeats a name, even when one spelling is encoded.
    const FIELDS: [&str; 3] = ["downloadKey", "token", "player"];
    let url = text.trim();
    let url = url.split_once('#').map_or(url, |(url, _)| url);
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let (_, ids) = path.rsplit_once("/view/")?;
    let item = ItemId::from_ids_path(ids)?;
    let (mut seen, mut key) = ([false; FIELDS.len()], None);
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let Some(field) = FIELDS.iter().position(|f| *f == form_decode(name)) else {
            continue;
        };
        if std::mem::replace(&mut seen[field], true) {
            return None;
        }
        if field == 0 {
            // `pair` is a slice of `text`.
            let at = pair.as_ptr().addr() - text.as_ptr().addr();
            key = Some((form_decode(value), at..at + pair.len()));
        }
    }
    let (key, field) = key?;
    Some(StrmUrl {
        item,
        ids,
        key,
        field,
    })
}

/// `text` with its `downloadKey` signed by `key` in the current form.
fn rekey(text: &str, key: &str) -> String {
    let Some(url) = parse_strm(text) else {
        return text.to_owned();
    };
    let mut out = text.to_owned();
    out.replace_range(
        url.field,
        &format!("downloadKey={}", infinidysk_webdav::strm_key(key, url.ids)),
    );
    out
}

/// `path` with `.` and `..` resolved without touching the filesystem.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Journal paths that may still hold a STRM on disk: any STRM target, plus
/// the STRM source of an unfinished move.
fn journal_strm_paths(c: &Conversion) -> [Option<&str>; 2] {
    [
        (!c.to_link).then_some(c.target.as_str()),
        (!c.from_link && c.state != CONVERTED).then_some(c.source.as_str()),
    ]
}

/// Whether an unfinished move can still roll an Arr owner back to `o`'s target.
fn owner_in_flight(unfinished: &[(ItemId, Option<Vec<Owned>>)], item: ItemId, o: &Owned) -> bool {
    unfinished.iter().any(|(u_item, owners)| {
        *u_item == item
            && owners.as_ref().is_none_or(|list| {
                list.iter()
                    .any(|u| u.instance == o.instance && u.from == o.to && u.file_id == o.file_id)
            })
    })
}

/// Retiring STRM signature features a file on disk still depends on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Retiring {
    /// Index into `Known::keys` when signed with a replaced key.
    key: Option<usize>,
    /// Signed with C#'s earlier key form.
    legacy: bool,
}

impl Retiring {
    fn covers(self, need: Self) -> bool {
        need.key.is_none_or(|k| self.key == Some(k)) && (!need.legacy || self.legacy)
    }

    fn merge(&mut self, other: Self) {
        if other.key.is_some() {
            self.key = other.key;
        }
        self.legacy |= other.legacy;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Check {
    Missing,
    Different,
    Same,
    /// Plays under a retiring replaced key, C#'s earlier key form, or both.
    Retiring(Retiring),
}

impl Check {
    fn matches(self) -> bool {
        matches!(self, Self::Same | Self::Retiring(_))
    }
}

/// Whether `/view` accepts the STRM at `path` now, without counting a use.
/// `public_url` reads the one the settings hold now, not the one the pass started with.
/// A replaced key that signs it is returned as its index in `pass`, the keys the
/// pass started with; a key `pass` does not hold counts as not accepted.
fn plays_now(
    root: &Root,
    path: &Path,
    pointer: &Pointer,
    item: ItemId,
    dav: &WebDav,
    public_url: impl FnOnce() -> String,
    pass: &Known,
) -> io::Result<Check> {
    // Read the target first. A settings save can finish while a slow folder
    // reads, so take the playback settings only once the bytes are in hand.
    let actual = match read_pointer(root, path, pointer).map_err(|e| target_error(path, &e))? {
        Ok(actual) => actual,
        Err(check) => return Ok(check),
    };
    let live = {
        let access = dav.access.read().unwrap_or_else(PoisonError::into_inner);
        // `/view` refuses every STRM without a current key.
        let Some(current) = access.strm_key.clone() else {
            return Ok(Check::Different);
        };
        Known {
            public_url: public_url(),
            keys: std::iter::once(current)
                .chain(access.previous_strm.iter().map(|(k, _)| k.clone()))
                .collect(),
            legacy: access.legacy_strm.is_some(),
            ..Known::default()
        }
    };
    Ok(
        match live
            .target(path, &actual, item)
            .map_err(|e| target_error(path, &e))?
        {
            Check::Retiring(Retiring {
                key: Some(index),
                legacy,
            }) => pass
                .keys
                .iter()
                .position(|k| *k == live.keys[index])
                .map_or(Check::Different, |key| {
                    Check::Retiring(Retiring {
                        key: Some(key),
                        legacy,
                    })
                }),
            check => check,
        },
    )
}

/// Whether `path` still holds the exact pointer. A missing path returns `None`.
fn holds(root: &Root, path: &Path, pointer: &Pointer) -> io::Result<Option<bool>> {
    let check = check_pointer(root, path, pointer, None)?;
    Ok((check != Check::Missing).then(|| check.matches()))
}

/// A destination must point to the item through the current mount or public
/// URL, even when the journal predates a change of address.
fn destination(
    root: &Root,
    path: &Path,
    pointer: &Pointer,
    item: ItemId,
    known: &Known,
) -> io::Result<Check> {
    check_pointer(root, path, pointer, Some((item, known))).map_err(|e| target_error(path, &e))
}

fn target_error(path: &Path, e: &io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("checking target {}: {e}", path.display()))
}

/// What `path` holds, read as the kind of `pointer`, or the check a missing
/// path or another kind of entry settles.
fn read_pointer(root: &Root, path: &Path, pointer: &Pointer) -> io::Result<Result<Pointer, Check>> {
    let Some(entry) = root.entry(path)? else {
        return Ok(Err(Check::Missing));
    };
    Ok(match (pointer, entry) {
        (Pointer::Link(_), Entry::Link) => match root.read_link(path)?.into_string() {
            Ok(text) => Ok(Pointer::Link(text)),
            Err(_) => Err(Check::Different),
        },
        (Pointer::Strm(_), Entry::File(len)) => match read_strm(root, path, len)? {
            Some(text) => Ok(Pointer::Strm(text)),
            None => Err(Check::Different),
        },
        _ => Err(Check::Different),
    })
}

fn check_pointer(
    root: &Root,
    path: &Path,
    pointer: &Pointer,
    equivalent: Option<(ItemId, &Known)>,
) -> io::Result<Check> {
    let actual = match read_pointer(root, path, pointer)? {
        Ok(actual) => actual,
        Err(check) => return Ok(check),
    };
    match equivalent {
        Some((item, known)) => known.target(path, &actual, item),
        None if actual == *pointer => Ok(Check::Same),
        None => Ok(Check::Different),
    }
}

fn read_strm(root: &Root, path: &Path, len: u64) -> io::Result<Option<String>> {
    if len > MAX_STRM_BYTES {
        return Ok(None);
    }
    match root.read_to_string(path, MAX_STRM_BYTES) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(None),
        Err(e) => Err(e),
    }
}

/// Removes `f` if it still holds the pointer it was found with; whether it did. `f` lies
/// in one of `folders`.
pub(crate) fn unlink(f: &Found, folders: &[PathBuf]) -> io::Result<bool> {
    let root = Root::below(folders, &f.path)?;
    if holds(&root, &f.path, &f.pointer)? != Some(true) {
        return Ok(false);
    }
    root.remove(&f.path, usize::MAX)?;
    Ok(true)
}

fn put(
    root: &Root,
    path: &Path,
    pointer: &Pointer,
    owner: (u32, u32),
    publish: Publish,
) -> io::Result<()> {
    match pointer {
        Pointer::Link(text) => root.link(path, text, owner, publish),
        Pointer::Strm(text) => root.write_with(path, text.as_bytes(), owner, None, publish),
    }
}

/// Only the final publication can decide who got a missing name. Recheck the
/// winner on a collision, just as for an entry found after a restart.
fn publish(
    root: &Root,
    path: &Path,
    to: &Pointer,
    item: ItemId,
    known: &Known,
    owner: (u32, u32),
    mapping: &Mapping,
) -> io::Result<Step> {
    let mut existing = destination(root, path, to, item, known)?;
    if existing == Check::Missing {
        // A restart can change the mount, public URL or signing key. Leave
        // the intact source for the walk instead of publishing a stale target.
        if !known.target(path, to, item)?.matches() {
            return Ok(Step::Stopped(None));
        }
        let Some(_pin) = mapping.pin() else {
            return Ok(Step::MappingChanged);
        };
        let create = || put(root, path, to, owner, Publish::Create);
        #[cfg(test)]
        let result = stall::fail_point(path, create);
        #[cfg(not(test))]
        let result = create();
        match result {
            Ok(()) => return Ok(Step::Ready),
            Err(e) if crate::confined::landed(&e) => return Ok(Step::Held(e.to_string())),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                existing = destination(root, path, to, item, known)?;
            }
            Err(e) => return Err(e),
        }
    }
    match existing {
        Check::Different => Ok(Step::Stopped(Some(format!(
            "{} already exists with different contents. Check both paths and run Check library.",
            path.display()
        )))),
        Check::Missing => Ok(Step::conflict(path, "the target disappeared")),
        Check::Same | Check::Retiring(_) => Ok(match sync_target(root, path, to) {
            Ok(_) => Step::Ready,
            Err(error) => Step::Held(error.to_string()),
        }),
    }
}

/// An earlier publication, or a competing writer, may not have synced the
/// STRM or its directory. Sync both before the source goes.
fn sync_target(
    root: &Root,
    path: &Path,
    to: &Pointer,
) -> io::Result<Option<crate::confined::SyncedFile>> {
    let synced = (!to.is_link()).then(|| root.sync_file(path)).transpose()?;
    sync_folder(root, path)?;
    Ok(synced)
}

fn sync_folder(root: &Root, path: &Path) -> io::Result<()> {
    let sync = || root.sync(path);
    #[cfg(test)]
    let sync = || stall::sync_point(path, sync);
    sync()
}

/// The folders our pointers live in: the library folders and the completed STRM directory.
/// Writes and removals stay below the one a path lies in.
pub(crate) fn folders(settings: &Settings) -> Vec<PathBuf> {
    settings
        .imports
        .library_dirs
        .iter()
        .map(|d| PathBuf::from(&d.path))
        .chain(std::iter::once(PathBuf::from(&settings.imports.strm_dir)))
        .collect()
}

/// STRMs a conversion run found but could not convert, and why the first could not be.
/// Each still holds what it held, which may be signed with a replaced key.
#[derive(Default)]
struct Kept {
    files: usize,
    reason: Option<String>,
}

impl Kept {
    fn record(&mut self, reason: impl FnOnce() -> String) {
        self.files += 1;
        self.reason.get_or_insert_with(reason);
    }
}

/// A settings edit or a change of identity at the same URL can transfer
/// a folder to `HolyArrs`. A blocking worker checks both at the actual write.
#[derive(Clone)]
struct Mapping {
    config: config::LibraryMapping,
    discovery: Arc<Discovery>,
    revision: Option<Uuid>,
    arrs: Arc<[Arr]>,
}

impl Mapping {
    fn pin(&self) -> Option<(RwLockReadGuard<'_, Uuid>, RwLockReadGuard<'_, bool>)> {
        let identity = self.discovery.identity.try_read().ok()?;
        let config = self.config.pin()?;
        if *identity != self.revision? || self.arrs.iter().any(|a| !self.discovery.eligible(a)) {
            return None;
        }
        Some((identity, config))
    }

    fn check(&self) -> Result<(), Stop> {
        self.pin()
            .map(drop)
            .ok_or_else(|| Stop::Wait(MAPPING_CHANGED.into()))
    }
}

/// State shared by journal recovery, folder walks and late imports in one pass.
struct Pass {
    folders: Arc<[PathBuf]>,
    mapping: Mapping,
    library_dirs: Vec<config::LibraryDir>,
    known: Arc<Known>,
    arr_files: ArrFiles,
    kept: Kept,
    /// Neither end of an unresolved or conflicting move may be converted
    /// again by a later walk in this pass.
    blocked: HashSet<PathBuf>,
    reserved: Vec<PathBuf>,
}

impl Pass {
    fn new(settings: &Settings, mapping: Mapping, known: Known) -> Self {
        Self {
            folders: folders(settings).into(),
            mapping,
            library_dirs: settings.imports.library_dirs.clone(),
            known: Arc::new(known),
            arr_files: ArrFiles::default(),
            kept: Kept::default(),
            blocked: HashSet::new(),
            reserved: Vec::new(),
        }
    }

    fn overlaps_reserved(&self, c: &Conversion) -> bool {
        self.reserved.iter().any(|root| {
            Path::new(&c.source).starts_with(root) || Path::new(&c.target).starts_with(root)
        })
    }

    fn block(&mut self, c: &Conversion) {
        self.blocked.insert(PathBuf::from(&c.source));
        self.blocked.insert(PathBuf::from(&c.target));
    }

    /// Whether the journaled target plays now: a STRM under the public URL and
    /// keys `/view` accepts now, not those the pass started with.
    async fn plays_now(
        &self,
        gates: &Gates,
        c: &Conversion,
        dav: &Arc<WebDav>,
        handoff: &Arc<handoff::Writer>,
    ) -> Result<Check, Gated> {
        let target = PathBuf::from(&c.target);
        let folder = folder_of(&self.folders, &target);
        let folders = Arc::clone(&self.folders);
        let known = Arc::clone(&self.known);
        let (dav, handoff) = (Arc::clone(dav), Arc::clone(handoff));
        let (to, item) = (Pointer::new(c.to_link, c.written.clone()), c.item);
        gates
            .run(&folder, move |_| {
                let root = Root::below(&folders, &target)?;
                if to.is_link() {
                    destination(&root, &target, &to, item, &known)
                } else {
                    let url = || handoff.public_url();
                    plays_now(&root, &target, &to, item, &dav, url, &known)
                }
            })
            .await
    }

    /// A replacement can still use an old key or C#'s earlier form, even for another
    /// item or URL. A symlink hides the signature, so keep the row without following it.
    async fn retiring_signature(
        &self,
        gates: &Gates,
        path: &Path,
    ) -> Result<Option<Retiring>, Gated> {
        let folder = folder_of(&self.folders, path);
        let folders = Arc::clone(&self.folders);
        let known = Arc::clone(&self.known);
        let path = path.to_owned();
        gates
            .run(&folder, move |_| {
                let root = Root::below(&folders, &path)?;
                let len = match root.entry(&path)? {
                    Some(Entry::Link) => return Err(io::Error::other("the STRM is a symlink")),
                    Some(Entry::File(len)) => len,
                    None | Some(Entry::Other) => return Ok(None),
                };
                Ok(read_strm(&root, &path, len)?
                    .and_then(|text| strm_item(&text, &known))
                    .and_then(|(_, legacy, index)| {
                        let key = (index != 0).then_some(index);
                        (key.is_some() || legacy).then_some(Retiring { key, legacy })
                    }))
            })
            .await
    }
}

enum Step {
    Ready,
    MappingChanged,
    Retain(Retiring),
    /// Close the row. A move superseded before publication needs no warning.
    Stopped(Option<String>),
    /// Keep the row for retry, including when a published name may be unsynced.
    Held(String),
}

impl Step {
    fn conflict(target: &Path, reason: &str) -> Self {
        Self::Stopped(Some(Self::conflict_reason(target, reason)))
    }

    fn conflict_reason(target: &Path, reason: &str) -> String {
        format!(
            "Could not finish the move to {} because {reason}. Check both paths and run Check library.",
            target.display()
        )
    }
}

/// What a walk found, and the links and STRMs it could not read.
#[derive(Debug, Default)]
struct Walked {
    found: Vec<Found>,
    /// Files that could not be read are skipped, so one of them does not hold up its
    /// whole folder; the legacy sweep does not count a pass with any as a clean one.
    unread: usize,
    /// Why the first of them could not be read.
    reason: Option<String>,
}

/// Our pointers below `root`, in path order, and the files it could not read. Directory
/// symlinks are not followed. A walk that did not finish is an error, never an empty
/// folder.
async fn walked(gates: &Gates, root: &str, known: &Known) -> Result<Walked, Gated> {
    let (dir, known) = (PathBuf::from(root), known.clone());
    gates
        .run(Path::new(root), move |progress| {
            let mut walked = Walked::default();
            walk(&dir, &known, &mut walked, progress).map(|()| walked)
        })
        .await
}

fn walk(dir: &Path, known: &Known, walked: &mut Walked, progress: &AtomicUsize) -> io::Result<()> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        paths.push(entry?.path());
        progress.fetch_add(1, Ordering::Relaxed);
    }
    // All share `dir`, so this is file name order.
    paths.sort();
    walk_listed(paths, known, walked, progress)
}

/// Walks the entries a folder listed. An entry removed after the listing (an Arr renamed
/// or deleted it) is passed by: nothing is left to read, so the walk is still complete.
/// Every other error still fails the walk.
fn walk_listed(
    paths: Vec<PathBuf>,
    known: &Known,
    walked: &mut Walked,
    progress: &AtomicUsize,
) -> io::Result<()> {
    for path in paths {
        // Before its metadata: a skipped folder may be another mount that does not
        // answer, and it has its own gate.
        if known.skip.contains(&path) {
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        progress.fetch_add(1, Ordering::Relaxed);
        if meta.is_dir() {
            match walk(&path, known, walked, progress) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                other => other?,
            }
        } else {
            read_entry(&path, &meta, known, walked);
        }
    }
    Ok(())
}

/// Reads the file at `path` into `walked`. A file removed after its metadata (an Arr
/// renamed or deleted it) is passed by, as one removed before it; any other error counts
/// it as unread.
fn read_entry(path: &Path, meta: &fs::Metadata, known: &Known, walked: &mut Walked) {
    match classify(path, meta, known) {
        Ok(Some(f)) => walked.found.push(f),
        Ok(None) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            walked.unread += 1;
            walked
                .reason
                .get_or_insert_with(|| format!("{}: {error}", path.display()));
        }
    }
}

/// Checks a library folder can be converted: it resolves, lies inside neither the mount
/// nor the completed STRM directory, is readable and takes a file. Each folder is read
/// under its own gate, so a hung mount does not count against the library folder.
async fn probe_folder(
    gates: &Gates,
    dir: String,
    mount_dir: String,
    strm_dir: String,
    (uid, gid): (u32, u32),
) -> Result<(), String> {
    let mut others = Vec::new();
    for (other, what) in [
        (mount_dir, "the mount"),
        (strm_dir, "the completed STRM directory"),
    ] {
        let at = PathBuf::from(&other);
        let resolved = gates
            .run(Path::new(&other), move |_| fs::canonicalize(at))
            .await
            .unwrap_or_else(|_| PathBuf::from(&other));
        others.push((resolved, what));
    }
    let folder = PathBuf::from(&dir);
    let probed = gates
        .run(&folder, move |_| {
            let resolved = match fs::canonicalize(&dir) {
                Ok(resolved) => resolved,
                Err(e) => return Ok(Err(format!("unreadable: {e}"))),
            };
            if let Some((_, what)) = others.iter().find(|(o, _)| resolved.starts_with(o)) {
                return Ok(Err(format!(
                    "resolves to {}, which is inside {what}",
                    resolved.display()
                )));
            }
            if let Err(e) = fs::read_dir(&resolved) {
                return Ok(Err(format!("unreadable: {e}")));
            }
            let probe = resolved.join(format!(".infinidysk-probe-{}", ItemId::new()));
            if let Err(e) = fs::write(&probe, b"") {
                return Ok(Err(format!("not writable: {e}")));
            }
            if fs::metadata(&probe).is_ok_and(|m| m.uid() == 0) && uid != 0 {
                let _ = std::os::unix::fs::chown(&probe, Some(uid), Some(gid));
            }
            Ok(fs::remove_file(&probe).map_err(|e| format!("not writable: {e}")))
        })
        .await;
    match probed {
        Ok(checked) => checked,
        Err(gated) => Err(gated.to_string()),
    }
}

fn warnings(before: &Settings, after: &Settings) -> Vec<String> {
    let mut w = Vec::new();
    let switch = before.imports.strategy != after.imports.strategy;
    match after.imports.strategy {
        ImportStrategy::Strm if switch => {
            w.push("Plex cannot play STRM files.".to_owned());
        }
        ImportStrategy::Symlinks if switch => w.push(
            "Symlinks need the mount on this host and on the media server's host.".to_owned(),
        ),
        _ => {}
    }
    if switch {
        w.push(
            "Media servers see converted files as new items: watch state and cached metadata \
             may reset."
                .to_owned(),
        );
    }
    if after.imports.strategy == ImportStrategy::Strm
        && after.arr_instances.iter().any(|a| {
            matches!(
                a.profile,
                config::ArrProfile::Lidarr | config::ArrProfile::Chaptarr
            )
        })
    {
        w.push("Lidarr and Chaptarr libraries keep symlinks, which need the mount.".to_owned());
    }
    if before.network.public_url != after.network.public_url
        && after.imports.strategy == ImportStrategy::Strm
    {
        w.push(format!(
            "STRM files media servers have not re-read keep using {}, which works only while it \
             stays reachable.",
            before.network.public_url
        ));
    }
    if before.imports.strm_key != after.imports.strm_key {
        w.push(
            "The previous key keeps playing until nothing used it for 7 days after the rewrite."
                .to_owned(),
        );
    }
    if before.mount.dir != after.mount.dir {
        if after
            .arr_instances
            .iter()
            .any(|a| a.enabled && a.profile == config::ArrProfile::HolyArrs)
        {
            w.push("HolyArrs links keep the previous mount path. Keep that path mounted or update those links before moving the mount.".to_owned());
        } else {
            w.push(
                "Library symlinks are rewritten after the restart that moves the mount.".to_owned(),
            );
        }
    }
    if after.imports.library_dirs.is_empty() {
        w.push("No library folders are set, so only new imports change form.".to_owned());
    }
    w
}

/// The library conversion: its state, progress and any pending preview.
#[utoipa::path(get, path = "/api/v1/library", tag = "library",
    responses((status = 200, body = LibraryView)))]
pub async fn get_library(State(admin): State<Arc<Admin>>) -> Result<Json<LibraryView>, Fail> {
    Ok(Json(admin.library.view().await?))
}

/// Previews converting the library to the saved settings changed by the request.
#[utoipa::path(post, path = "/api/v1/library/preview", tag = "library",
    request_body = PreviewRequest,
    responses((status = 200, body = LibraryView), (status = 400, body = ApiError)))]
pub async fn post_library_preview(
    State(admin): State<Arc<Admin>>,
    Json(mut req): Json<PreviewRequest>,
) -> Result<Json<LibraryView>, Fail> {
    let mut next = admin.config.read().await.settings().clone();
    req.apply(&mut next, req.new_key.then_some("x"));
    next.validate_in(admin.live.default_cache_dir())?;
    if req.public_url.is_some() {
        req.public_url = Some(next.network.public_url);
    }
    admin.library.request_preview(req);
    Ok(Json(admin.library.view().await?))
}

/// Drops the pending preview; nothing is saved or converted.
#[utoipa::path(delete, path = "/api/v1/library/preview", tag = "library",
    responses((status = 200, body = LibraryView)))]
pub async fn delete_library_preview(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    admin.library.drop_preview();
    Ok(Json(admin.library.view().await?))
}

/// Saves the previewed settings and converts the library to them, leaving out the
/// folders the preview found unusable.
#[utoipa::path(post, path = "/api/v1/library/confirm", tag = "library",
    responses(
        (status = 200, body = LibraryView),
        (status = 400, body = ApiError),
        (status = 409, body = ApiError, description = "No finished preview"),
    ))]
pub async fn post_library_confirm(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    let finished = admin.library.lock().finished_preview();
    let Some((generation, req, key, preview)) = finished else {
        return Err(Fail::Conflict("no finished preview to confirm".to_owned()));
    };
    let probed = {
        let mut next = admin.config.read().await.settings().clone();
        req.apply(&mut next, key.as_deref());
        strm_dir_of(&next).map(str::to_owned)
    };
    // The probe can hang on a dead share, so it runs before the settings lock.
    if let Some(dir) = &probed
        && let Err(reason) = admin.live.probe_strm_dir(dir).await
    {
        return Err(Fail::Setting(
            "imports.strm_dir".to_owned(),
            format!("Cannot write STRM files in {dir:?}: {reason}"),
        ));
    }
    let mut store = admin.config.write().await;
    let before = store.settings().clone();
    let next = confirmed(&before, &req, key.as_deref(), probed.as_deref())?;
    if !admin.library.lock().preview_ready(generation) {
        return Err(Fail::Conflict(
            "the preview changed; confirm again".to_owned(),
        ));
    }
    store.save(next).await?;
    admin.library.lock().confirmed_preview(generation);
    let after = store.settings().clone();
    if let Err(error) = admin.live.apply(&after).await {
        return Err(Fail::Bad(format!("saved, but could not apply: {error:#}")));
    }
    drop(store);
    let excluded = preview
        .folders
        .iter()
        .filter(|f| !f.ok)
        .map(|f| f.path.clone())
        .collect();
    admin.library.confirm(&before, &after, excluded).await;
    Ok(Json(admin.library.view().await?))
}

/// The STRM directory `s` writes into, if it writes STRMs.
fn strm_dir_of(s: &Settings) -> Option<&str> {
    (s.imports.strategy == ImportStrategy::Strm).then_some(s.imports.strm_dir.as_str())
}

/// `current` changed by `req`, unless the STRM directory to write is no longer `probed`.
fn confirmed(
    current: &Settings,
    req: &PreviewRequest,
    key: Option<&str>,
    probed: Option<&str>,
) -> Result<Settings, Fail> {
    let mut next = current.clone();
    req.apply(&mut next, key);
    if strm_dir_of(&next) != probed {
        return Err(Fail::Setting(
            "imports.strm_dir".to_owned(),
            "Settings changed while the STRM folder was checked; confirm again".to_owned(),
        ));
    }
    Ok(next)
}

/// Stops the conversion after the current file; the library stays mixed, which plays.
#[utoipa::path(post, path = "/api/v1/library/cancel", tag = "library",
    responses((status = 200, body = LibraryView), (status = 409, body = ApiError)))]
pub async fn post_library_cancel(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    if !admin.library.cancel().await {
        return Err(Fail::Conflict("no conversion runs".to_owned()));
    }
    Ok(Json(admin.library.view().await?))
}

/// Converts whatever is not in the confirmed form: resumes a cancelled conversion,
/// retries failed files and pending rescans, and checks the whole library.
#[utoipa::path(post, path = "/api/v1/library/check", tag = "library",
    responses((status = 200, body = LibraryView)))]
pub async fn post_library_check(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    admin.library.lock().remapped_ms = 0;
    admin.library.wake_altmount_sweeps().await;
    admin.library.start(Run::default()).await;
    Ok(Json(admin.library.view().await?))
}

/// Stops accepting replaced STRM keys at once, for a leaked key.
#[utoipa::path(post, path = "/api/v1/library/keys/revoke", tag = "library",
    responses((status = 200, body = LibraryView)))]
pub async fn post_library_revoke_keys(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    admin.library.revoke_keys().await;
    info!("revoked every replaced STRM key");
    Ok(Json(admin.library.view().await?))
}

/// Stops accepting C#'s earlier STRM key form at once.
#[utoipa::path(post, path = "/api/v1/library/legacy/stop", tag = "library",
    responses((status = 200, body = LibraryView)))]
pub async fn post_library_legacy_stop(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    admin.library.retire_legacy().await;
    info!("stopped accepting C#'s earlier STRM key form");
    Ok(Json(admin.library.view().await?))
}

/// Runs an altmount stop in its own task. A client that disconnects after the database
/// queued the commit then cannot drop the runtime reconciliation that follows the commit,
/// which would leave compatibility accepting requests without a saved flag.
async fn uncancelled<F>(stop: F) -> Result<(), Fail>
where
    F: Future<Output = Result<(), infinidysk_db::Error>> + Send + 'static,
{
    match tokio::spawn(stop).await {
        Ok(result) => result.map_err(Fail::from),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Err(Fail::Unavailable("infinidysk is shutting down".to_owned())),
    }
}

/// Stops accepting altmount's path-based symlinks at once.
#[utoipa::path(post, path = "/api/v1/library/altmount/paths/stop", tag = "library",
    responses((status = 200, body = LibraryView)))]
pub async fn post_library_altmount_paths_stop(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    stop_imported_paths(&admin, PathSource::Altmount).await
}

/// Stops accepting Decypharr symlinks and retires their rollback mappings.
#[utoipa::path(post, path = "/api/v1/library/decypharr/paths/stop", tag = "library",
    responses((status = 200, body = LibraryView)))]
pub async fn post_library_decypharr_paths_stop(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    stop_imported_paths(&admin, PathSource::Decypharr).await
}

async fn stop_imported_paths(admin: &Admin, source: PathSource) -> Result<Json<LibraryView>, Fail> {
    let library = Arc::clone(&admin.library);
    if library.parts.path_source != source {
        return Err(Fail::Conflict("This import source is not active".into()));
    }
    uncancelled(async move { library.retire_altmount_paths().await }).await?;
    info!(
        source = source.name(),
        "stopped accepting imported symlink paths"
    );
    Ok(Json(admin.library.view().await?))
}

/// Stops accepting altmount's `/api/files/stream` STRM URLs at once.
#[utoipa::path(post, path = "/api/v1/library/altmount/strm/stop", tag = "library",
    responses((status = 200, body = LibraryView)))]
pub async fn post_library_altmount_strm_stop(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    stop_imported_strm(&admin, PathSource::Altmount).await
}

/// Stops accepting signed Decypharr STRM links at once.
#[utoipa::path(post, path = "/api/v1/library/decypharr/strm/stop", tag = "library",
    responses((status = 200, body = LibraryView)))]
pub async fn post_library_decypharr_strm_stop(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<LibraryView>, Fail> {
    stop_imported_strm(&admin, PathSource::Decypharr).await
}

async fn stop_imported_strm(admin: &Admin, source: PathSource) -> Result<Json<LibraryView>, Fail> {
    let library = Arc::clone(&admin.library);
    if library.parts.path_source != source {
        return Err(Fail::Conflict("This import source is not active".into()));
    }
    uncancelled(async move { library.retire_altmount_strm().await }).await?;
    info!(
        source = source.name(),
        "stopped accepting imported STRM URLs"
    );
    Ok(Json(admin.library.view().await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("infinidysk-library-{}", ItemId::new()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn symlink_libraries_ignore_strm_settings() {
        let form = |strategy, url: &str| Form {
            strategy,
            public_url: url.to_owned(),
            key_id: url.to_owned(),
            mount_dir: "/mnt".to_owned(),
        };
        let links = form(ImportStrategy::Symlinks, "a");
        assert!(form(ImportStrategy::Symlinks, "b").fits(&links));
        assert!(!form(ImportStrategy::Strm, "a").fits(&links));
        assert!(!form(ImportStrategy::Strm, "b").fits(&form(ImportStrategy::Strm, "a")));
        let moved = Form {
            mount_dir: "/other".to_owned(),
            ..links.clone()
        };
        assert!(!moved.fits(&links));
    }

    #[test]
    fn relative_links_respect_shared_aliases_without_crossing_into_an_unrelated_mount() {
        let dir = temp();
        let real = dir.join("volume");
        fs::create_dir_all(real.join("nested/library")).unwrap();
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        std::os::unix::fs::symlink(real.join("nested/library"), alias.join("library")).unwrap();
        let link = alias.join("library/1");
        let mount = alias.join("old");
        let mounts = [mount.display().to_string()];
        assert_eq!(
            resolve_link(&link, "../../old/1", &mounts).unwrap(),
            mount.join("1")
        );
        assert_eq!(
            resolve_link(&link, "../old/1", &mounts).unwrap(),
            fs::canonicalize(real).unwrap().join("nested/old/1")
        );
        let item = ItemId::new();
        let ids = item.ids_path();
        let mounted = mount.join(&ids);
        fs::create_dir_all(mounted.parent().unwrap()).unwrap();
        fs::write(mounted, "").unwrap();
        std::os::unix::fs::symlink(format!("../../old/{ids}"), &link).unwrap();
        let root = Root::open(&alias.join("library")).unwrap();
        let mut known = Known {
            mount_dir: mount.display().to_string(),
            mount_dirs: mounts.into(),
            ..Known::default()
        };
        let expected = Pointer::Link(format!("{}/{ids}", mount.display()));
        assert_eq!(
            destination(&root, &link, &expected, item, &known).unwrap(),
            Check::Same
        );
        known.mount_dir = alias.join("new").display().to_string();
        let journal = Pointer::Link(format!("../../old/{ids}"));
        assert_eq!(
            destination(&root, &link, &journal, item, &known).unwrap(),
            Check::Different
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn relative_links_from_a_real_library_match_an_aliased_mount() {
        let dir = fs::canonicalize(temp()).unwrap();
        fs::create_dir_all(dir.join("lib")).unwrap();
        fs::create_dir_all(dir.join("physical")).unwrap();
        std::os::unix::fs::symlink(dir.join("physical"), dir.join("mnt")).unwrap();
        let mount = dir.join("mnt");
        let mounts = [mount.display().to_string()];
        let link = dir.join("lib/a.mkv");
        assert_eq!(
            resolve_link(&link, "../physical/.ids/1", &mounts).unwrap(),
            mount.join(".ids/1")
        );
        // A link outside every mount keeps its physical path.
        assert_eq!(
            resolve_link(&link, "../old/.ids/1", &mounts).unwrap(),
            dir.join("old/.ids/1")
        );

        let item = ItemId::new();
        let ids = item.ids_path();
        let mounted = dir.join("physical").join(&ids);
        fs::create_dir_all(mounted.parent().unwrap()).unwrap();
        fs::write(mounted, "").unwrap();
        std::os::unix::fs::symlink(format!("../physical/{ids}"), &link).unwrap();
        let root = Root::open(&dir.join("lib")).unwrap();
        let known = Known {
            mount_dir: mount.display().to_string(),
            mount_dirs: mounts.into(),
            ..Known::default()
        };
        let expected = Pointer::Link(format!("{}/{ids}", mount.display()));
        assert_eq!(
            destination(&root, &link, &expected, item, &known).unwrap(),
            Check::Same
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn relative_links_match_a_mount_that_is_a_symlink_beside_a_symlinked_library() {
        let dir = temp();
        let physical = dir.join("physical");
        fs::create_dir_all(physical.join("lib")).unwrap();
        fs::create_dir_all(physical.join("old")).unwrap();
        std::os::unix::fs::symlink(physical.join("lib"), dir.join("lib")).unwrap();
        std::os::unix::fs::symlink(physical.join("old"), dir.join("old")).unwrap();
        let mount = dir.join("old");
        let mounts = [mount.display().to_string()];
        assert_eq!(
            resolve_link(&dir.join("lib/a.mkv"), "../old/__all__/100/a.mkv", &mounts).unwrap(),
            mount.join("__all__/100/a.mkv")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recognizes_only_our_pointers() {
        let dir = temp();
        let item = ItemId::new();
        let known = Known {
            mount_dirs: vec!["/mnt/old".to_owned(), "/mnt/new".to_owned()],
            keys: vec![Uuid::new_v4().simple().to_string()],
            legacy: true,
            ..Known::default()
        };
        let ids = item.ids_path();
        let link = |name: &str, text: &str| {
            let path = dir.join(name);
            std::os::unix::fs::symlink(text, &path).unwrap();
            path
        };
        let file = |name: &str, text: &str| {
            let path = dir.join(name);
            fs::write(&path, text).unwrap();
            path
        };
        let check = |path: &Path| {
            let meta = fs::symlink_metadata(path).unwrap();
            classify(path, &meta, &known)
                .unwrap()
                .map(|f| (f.item, f.legacy))
        };
        assert_eq!(
            check(&link("a.mkv", &format!("/mnt/old/{ids}"))),
            Some((item, false))
        );
        assert_eq!(
            check(&link("b.mkv", &format!("/mnt/new/x/../{ids}"))),
            Some((item, false)),
            "link text is normalized"
        );
        assert_eq!(check(&link("c.mkv", &format!("/elsewhere/{ids}"))), None);
        let url = |key: &str| format!("http://h/view/{ids}?downloadKey={key}&extension=mkv");
        let signing_key = &known.keys[0];
        let hmac = infinidysk_webdav::strm_key(signing_key, &ids);
        let legacy = infinidysk_webdav::legacy_strm_key(signing_key, &ids);
        assert_eq!(check(&file("d.strm", &url(&hmac))), Some((item, false)));
        assert_eq!(check(&file("e.strm", &url(&legacy))), Some((item, true)));
        assert_eq!(check(&file("f.strm", &url("forged"))), None);
        assert_eq!(check(&file("g.strm", &"x".repeat(9000))), None);
        assert_eq!(
            rekey(&url(&legacy), signing_key).len(),
            url(&legacy).len(),
            "a rewritten earlier-form STRM keeps its size"
        );
        assert_eq!(rekey(&url(&legacy), signing_key), url(&hmac));
        // A field spelled with encoding is rewritten in the plain spelling.
        let encoded = format!("%{:02X}{}", legacy.as_bytes()[0], &legacy[1..]);
        let spelled = format!("http://h/view/{ids}?download%4Bey={encoded}&extension=mkv");
        assert_eq!(check(&file("h.strm", &spelled)), Some((item, true)));
        assert_eq!(rekey(&spelled, signing_key), url(&hmac));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_link_into_a_former_mount_does_not_play() {
        let dir = temp();
        let item = ItemId::new();
        let known = Known {
            mount_dir: "/mnt/new".to_owned(),
            mount_dirs: vec!["/mnt/old".to_owned(), "/mnt/new".to_owned()],
            ..Known::default()
        };
        let path = dir.join("a.mkv");
        let ids = item.ids_path();
        std::os::unix::fs::symlink(format!("/mnt/old/{ids}"), &path).unwrap();
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_eq!(classify(&path, &meta, &known).unwrap().unwrap().item, item);
        let root = Root::open(&dir).unwrap();
        let expected = Pointer::Link(format!("/mnt/new/{ids}"));
        assert_eq!(
            destination(&root, &path, &expected, item, &known).unwrap(),
            Check::Different
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_target_signed_with_a_revoked_key_does_not_match() {
        let dir = temp();
        let item = ItemId::new();
        let ids = item.ids_path();
        let previous = Uuid::new_v4().simple().to_string();
        let current = Uuid::new_v4().simple().to_string();
        let signature = infinidysk_webdav::strm_key(&previous, &ids);
        let known = |keys: &[&str]| Known {
            public_url: "http://h".to_owned(),
            mount_dirs: vec!["/mnt".to_owned()],
            keys: keys.iter().map(|&k| k.to_owned()).collect(),
            ..Known::default()
        };
        let path = dir.join("a.strm");
        let written = format!("http://h/view/{ids}?downloadKey={signature}&extension=mkv");
        fs::write(&path, &written).unwrap();
        let root = Root::below(std::slice::from_ref(&dir), &path).unwrap();
        let pointer = Pointer::Strm(written);
        let check =
            |keys: &[&str]| destination(&root, &path, &pointer, item, &known(keys)).unwrap();
        assert_eq!(check(&[&previous]), Check::Same);
        assert_eq!(
            check(&[&current, &previous]),
            Check::Retiring(Retiring {
                key: Some(1),
                legacy: false,
            })
        );
        let mut moved = known(&[&previous]);
        moved.public_url = "http://h/new".into();
        assert_eq!(
            destination(&root, &path, &pointer, item, &moved).unwrap(),
            Check::Different
        );
        assert_eq!(
            check(&[&current]),
            Check::Different,
            "the journal's bytes alone do not make a revoked target usable"
        );
        assert_eq!(
            holds(&root, &path, &pointer).unwrap(),
            Some(true),
            "a source is still matched by its exact text"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_key_in_the_url_fragment_does_not_sign_a_strm() {
        let item = ItemId::new();
        let ids = item.ids_path();
        let key = Uuid::new_v4().simple().to_string();
        let signature = infinidysk_webdav::strm_key(&key, &ids);
        let known = Known {
            public_url: "http://h".to_owned(),
            keys: vec![key],
            ..Known::default()
        };
        let query = format!("http://h/view/{ids}?downloadKey={signature}&extension=mkv");
        assert_eq!(strm_item(&query, &known), Some((item, false, 0)));
        // A player never sends the fragment, so `/view` would get no key.
        let fragment = format!("http://h/view/{ids}?extension=mkv#downloadKey={signature}");
        assert_eq!(strm_item(&fragment, &known), None);
    }

    #[test]
    fn a_strm_query_view_refuses_does_not_parse() {
        let item = ItemId::new();
        let ids = item.ids_path();
        let url = |query: &str| format!("http://h/view/{ids}?{query}");
        let parsed = |query: &str| {
            parse_strm(&url(query)).map(|u| (u.item, u.ids.to_owned(), u.key.into_owned()))
        };
        assert_eq!(
            parsed("downloadKey=a&player=p&extension=mkv"),
            Some((item, ids.clone(), "a".to_owned()))
        );
        // `/view` decodes each name and value, so these play under key `ab`.
        for query in [
            "download%4Bey=ab",
            "downloadKey=%61b",
            "x=1&download%4bey=a%62",
        ] {
            assert_eq!(
                parsed(query),
                Some((item, ids.clone(), "ab".to_owned())),
                "{query}"
            );
        }
        // `/view` refuses a repeated field before it checks the key.
        for query in [
            "downloadKey=a&downloadKey=b",
            "downloadKey=a&download%4Bey=a",
            "downloadKey=a&player=p&player=q",
            "downloadKey=a&token=t&token=t",
        ] {
            assert_eq!(parse_strm(&url(query)), None, "{query}");
        }
    }

    #[test]
    fn unlink_stays_in_the_library_folder_of_its_path() {
        let dir = temp();
        let (library, outside) = (dir.join("library"), dir.join("outside"));
        fs::create_dir_all(library.join("show")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, library.join("moved")).unwrap();
        let item = ItemId::new();
        let text = format!("/mnt/{}", item.ids_path());
        let found = |path: PathBuf| Found {
            path,
            item,
            pointer: Pointer::Link(text.clone()),
            legacy: false,
        };
        std::os::unix::fs::symlink(&text, outside.join("a.mkv")).unwrap();
        std::os::unix::fs::symlink(&text, library.join("show/a.mkv")).unwrap();
        let folders = [library.clone()];

        assert!(unlink(&found(library.join("moved/a.mkv")), &folders).is_err());
        assert!(unlink(&found(outside.join("a.mkv")), &folders).is_err());
        assert!(fs::symlink_metadata(outside.join("a.mkv")).is_ok());
        assert!(unlink(&found(library.join("show/a.mkv")), &folders).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_rejects_paths_that_climb_out() {
        let dirs = [config::LibraryDir {
            path: "/lib".to_owned(),
            arr_path: "/arr".to_owned(),
        }];
        assert_eq!(
            local(&dirs, "/arr/show/a.strm"),
            Some(PathBuf::from("/lib/show/a.strm"))
        );
        assert_eq!(local(&dirs, "/arr/../../outside.strm"), None);
        assert_eq!(local(&dirs, "/arr/show/../../x.strm"), None);
    }

    #[test]
    fn walks_skip_the_strm_directory_inside_a_library_folder() {
        let library = temp();
        let strm_dir = library.join("completed");
        fs::create_dir_all(&strm_dir).unwrap();
        let ids = ItemId::new().ids_path();
        for path in [library.join("a.mkv"), strm_dir.join("b.mkv")] {
            std::os::unix::fs::symlink(format!("/mnt/x/{ids}"), path).unwrap();
        }
        let known = Known {
            mount_dirs: vec!["/mnt/x".to_owned()],
            skip: vec![strm_dir],
            ..Known::default()
        };
        let mut walked = Walked::default();
        walk(&library, &known, &mut walked, &AtomicUsize::new(0)).unwrap();
        let paths: Vec<_> = walked.found.into_iter().map(|f| f.path).collect();
        assert_eq!(paths, [library.join("a.mkv")]);
        fs::remove_dir_all(library).unwrap();
    }

    #[test]
    fn walks_pass_by_entries_removed_after_the_listing() {
        let library = temp();
        let ids = ItemId::new().ids_path();
        std::os::unix::fs::symlink(format!("/mnt/x/{ids}"), library.join("a.mkv")).unwrap();
        let known = Known {
            mount_dirs: vec!["/mnt/x".to_owned()],
            ..Known::default()
        };
        // A file and a folder the listing saw, removed before the walk read them.
        let listed = vec![
            library.join("a.mkv"),
            library.join("gone"),
            library.join("gone.mkv"),
        ];
        let mut walked = Walked::default();
        walk_listed(listed, &known, &mut walked, &AtomicUsize::new(0)).unwrap();
        let paths: Vec<_> = walked.found.into_iter().map(|f| f.path).collect();
        assert_eq!(paths, [library.join("a.mkv")]);
        assert_eq!(walked.unread, 0);
        // A missing root is still an unfinished walk, never an empty folder.
        let mut walked = Walked::default();
        let gone = library.join("gone");
        assert!(walk(&gone, &known, &mut walked, &AtomicUsize::new(0)).is_err());
        fs::remove_dir_all(library).unwrap();
    }

    #[test]
    fn walks_pass_by_a_link_removed_after_its_metadata() {
        let library = temp();
        let link = library.join("a.mkv");
        let ids = ItemId::new().ids_path();
        std::os::unix::fs::symlink(format!("/mnt/x/{ids}"), &link).unwrap();
        let known = Known {
            mount_dirs: vec!["/mnt/x".to_owned()],
            ..Known::default()
        };
        let meta = fs::symlink_metadata(&link).unwrap();
        fs::remove_file(&link).unwrap();
        let mut walked = Walked::default();
        read_entry(&link, &meta, &known, &mut walked);
        assert!(walked.found.is_empty());
        assert_eq!(walked.unread, 0);
        assert_eq!(walked.reason, None);
        fs::remove_dir_all(library).unwrap();
    }

    #[tokio::test]
    async fn an_unreadable_strm_is_counted_instead_of_passing_as_clean() {
        use std::os::unix::fs::PermissionsExt as _;

        let library = temp();
        let item = ItemId::new();
        let (strm, ids) = (library.join("a.mkv.strm"), item.ids_path());
        let legacy = infinidysk_webdav::legacy_strm_key("key", &ids);
        fs::write(&strm, format!("http://x/view/{ids}?downloadKey={legacy}")).unwrap();
        fs::write(library.join("b.mkv.strm"), [0xff, 0xfe]).unwrap();
        let known = Known {
            mount_dirs: vec!["/mnt".to_owned()],
            keys: vec!["key".to_owned()],
            legacy: true,
            ..Known::default()
        };
        let gates = Gates::new(gate::STALL);
        let root = library.display().to_string();
        // A STRM that is not UTF-8 is not ours; the walk passes it by.
        let read = walked(&gates, &root, &known).await.unwrap();
        assert_eq!((read.found.len(), read.unread), (1, 0));
        assert!(read.found[0].legacy);
        fs::set_permissions(&strm, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads a mode 000 file; there is nothing to check then.
        if fs::read(&strm).is_err() {
            // The rest of the folder is still walked; the sweep sees the unread file.
            let read = walked(&gates, &root, &known).await.unwrap();
            assert_eq!((read.found.len(), read.unread), (0, 1));
            assert!(read.reason.is_some_and(|r| r.contains("a.mkv.strm")));
        }
        fs::set_permissions(&strm, fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_dir_all(library).unwrap();
    }

    #[test]
    fn strm_to_symlink_for_an_extensionless_item_has_no_trailing_dot() {
        let id = ItemId::new();
        let item = Item {
            id,
            parent: Some(ItemId::CONTENT),
            name: "data".into(),
            path: "/content/c/j/data".into(),
            kind: infinidysk_core::ItemKind::NzbFile,
            size: Some(1),
            meta_blob: None,
            nzb_blob: None,
            created_at: 0,
            release_date: None,
            health_state: infinidysk_db::HealthState::Healthy,
            encrypted: false,
        };
        let found = Found {
            path: PathBuf::from("/lib/Show/Episode.strm"),
            item: id,
            pointer: Pointer::Strm("http://x/strm".into()),
            legacy: false,
        };
        let target = Target {
            strategy: ImportStrategy::Symlinks,
            public_url: "http://x".into(),
            key: "k".into(),
            mount_dir: "/mnt".into(),
        };
        let action = plan(&found, &item, &target, &Stems::default());
        let Ok(Action::Move(path, _)) = action else {
            panic!("{:?}", action.ok())
        };
        assert_eq!(path, PathBuf::from("/lib/Show/Episode"));
    }

    #[tokio::test]
    async fn strm_names_follow_the_folder_once_its_stems_are_loaded() {
        let dir = temp();
        fs::write(dir.join("Episode.mkv"), "").unwrap();
        fs::write(dir.join("Episode.mp4"), "").unwrap();
        let id = ItemId::new();
        let item = Item {
            id,
            parent: Some(ItemId::CONTENT),
            name: "e.mkv".into(),
            path: "/content/c/j/e.mkv".into(),
            kind: infinidysk_core::ItemKind::NzbFile,
            size: Some(1),
            meta_blob: None,
            nzb_blob: None,
            created_at: 0,
            release_date: None,
            health_state: infinidysk_db::HealthState::Healthy,
            encrypted: false,
        };
        let found = Found {
            path: dir.join("Episode.mkv"),
            item: id,
            pointer: Pointer::Link(format!("/mnt/{}", id.ids_path())),
            legacy: false,
        };
        let target = Target {
            strategy: ImportStrategy::Strm,
            public_url: "http://x".into(),
            key: "k".into(),
            mount_dir: "/mnt".into(),
        };
        let mut stems = Stems::default();
        assert!(matches!(
            plan(&found, &item, &target, &stems),
            Err(Needs::Stems(d)) if d == dir
        ));
        let gates = Gates::new(gate::STALL);
        let Ok(Action::Move(path, _)) = planned(&gates, &found, &item, &target, &mut stems).await
        else {
            panic!("not a move")
        };
        assert_eq!(path, dir.join("Episode.mkv.strm"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_kept_symlink_follows_the_mount_only_once_it_is_up() {
        let mount = std::env::temp_dir().join(format!("infinidysk-kept-{}", ItemId::new()));
        let id = ItemId::new();
        let found = Found {
            path: PathBuf::from("/lib/Album/01.mp3"),
            item: id,
            pointer: Pointer::Link(format!("/old/{}", id.ids_path())),
            legacy: false,
        };
        let target = Target {
            strategy: ImportStrategy::Strm,
            public_url: "http://x".into(),
            key: "k".into(),
            mount_dir: mount.display().to_string(),
        };
        let gates = Gates::new(Duration::from_millis(200));
        assert!(matches!(
            kept_link(&gates, &found, &target, "kept").await,
            Ok(Action::Skip(r)) if r != "kept"
        ));
        fs::create_dir_all(mount.join(".ids")).unwrap();
        assert!(matches!(
            kept_link(&gates, &found, &target, "kept").await,
            Ok(Action::Rewrite(p)) if p == target.link(id)
        ));
        let hung = stall::Hung::new(&mount);
        let kept = kept_link(&gates, &found, &target, "kept").await;
        assert!(
            kept.is_err(),
            "a mount that does not answer is not a mount that is down: {kept:?}"
        );
        drop(hung);
        gates.settled(&mount).await;
        fs::remove_dir_all(mount).unwrap();
    }

    #[tokio::test]
    async fn a_folder_that_cannot_be_looked_at_is_not_a_missing_one() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = std::env::temp_dir().join(format!("infinidysk-dir-{}", ItemId::new()));
        let (locked, file) = (root.join("locked"), root.join("file"));
        fs::create_dir_all(locked.join("strm")).unwrap();
        fs::write(&file, "x").unwrap();
        let gates = Gates::new(gate::STALL);
        let at = |p: &Path| p.display().to_string();
        assert_eq!(dir_exists(&gates, &at(&root.join("gone"))).await, Ok(false));
        assert_eq!(dir_exists(&gates, &at(&file.join("strm"))).await, Ok(false));
        assert_eq!(
            dir_exists(&gates, &at(&locked.join("strm"))).await,
            Ok(true)
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads through a mode 000 folder; there is nothing to check then.
        if fs::metadata(locked.join("strm")).is_err() {
            let looked = dir_exists(&gates, &at(&locked.join("strm"))).await;
            assert!(matches!(looked, Err(Gated::Failed(_))), "{looked:?}");
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_confirm_takes_only_the_preview_it_checked() {
        let mut job = Job::default();
        job.request_preview(PreviewRequest::default(), None);
        let finish = |job: &mut Job, generation: u64| {
            job.finish_preview(
                generation,
                Preview {
                    strategy: ImportStrategy::Strm,
                    public_url: String::new(),
                    mount_dir: String::new(),
                    new_key: false,
                    folders: Vec::new(),
                    strm_dir_rewrite: 0,
                    convert: 0,
                    rewrite: 0,
                    copy: 0,
                    dangling: 0,
                    arrs: Vec::new(),
                    skipped: Vec::new(),
                    skipped_total: 0,
                    warnings: Vec::new(),
                },
            );
        };
        assert!(job.finished_preview().is_none(), "still running");
        let first = job.preview_gen;
        finish(&mut job, first);
        assert!(job.preview_ready(first));

        job.request_preview(PreviewRequest::default(), None);
        finish(&mut job, first);
        assert!(
            job.finished_preview().is_none(),
            "a replaced preview's result is dropped"
        );
        let current = job.preview_gen;
        finish(&mut job, current);
        assert!(!job.preview_ready(first), "replaced");
        job.confirmed_preview(first);
        let (second, ..) = job.finished_preview().unwrap();
        assert!(job.preview_ready(second), "the newer preview survives");

        job.confirmed_preview(second);
        assert!(!job.preview_ready(second), "a second confirm finds nothing");

        job.request_preview(PreviewRequest::default(), None);
        let current = job.preview_gen;
        finish(&mut job, current);
        let (third, ..) = job.finished_preview().unwrap();
        job.preview = None;
        assert!(!job.preview_ready(third), "dropped");
    }

    #[test]
    fn a_confirm_keeps_other_changes_but_not_a_new_strm_folder() {
        let req = PreviewRequest {
            strategy: Some(ImportStrategy::Strm),
            ..PreviewRequest::default()
        };
        let mut current = Settings::default();
        current.imports.strm_dir = "/strm".to_owned();
        current.network.public_url = "http://other".to_owned();
        let next = confirmed(&current, &req, None, Some("/strm")).ok().unwrap();
        assert_eq!(next.imports.strategy, ImportStrategy::Strm);
        assert_eq!(next.network.public_url, "http://other");

        current.imports.strm_dir = "/elsewhere".to_owned();
        assert!(confirmed(&current, &req, None, Some("/strm")).is_err());
    }
}
