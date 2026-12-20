//! Replaces the running binary with a staged release, and puts the old one back when the
//! new one does not start.
//!
//! `<config>/update.json`, the marker, carries the plan across the restart. It is the only
//! contract between two versions of infinidysk.
//!
//! - The old version writes `staged` and stops serving. [`swap`] then keeps its files in
//!   `backup_dir`, writes `pending`, renames the new files into place (the binary last)
//!   and the process starts the new binary.
//! - The new version counts its starts ([`on_start`]). When it is ready to serve it writes
//!   `updated`. When it cannot start it writes `rolling_back` and starts the old binary
//!   from `backup_dir`. It never moves a file itself.
//! - The old version, started from `backup_dir` or found at the install path after a
//!   power loss, puts its files back, writes `rolled_back` and starts itself from the
//!   install path.
//!
//! No step reads, copies or moves a database. An update that changes the database schema
//! has `rollback: none`: the old version could not open the database again, so nothing
//! goes back by itself.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use infinidysk_db::now_ms;
use serde::{Deserialize, Serialize};

use super::Failure;
use super::stage::{BINARY, STAGING, Staged};

pub const MARKER: &str = "update.json";
/// The folder in the install folder that keeps the files an update replaced.
pub const PREVIOUS: &str = ".previous";
const FORMAT: u32 = 1;
/// The files of a release in the order they change. The binary is last: its rename is the
/// point of no return, and the path holds a whole binary before and after it.
const ORDER: [&str; 4] = ["LICENSE", "commit.txt", "version.txt", BINARY];
/// A new version that a supervisor started this often without it getting ready is failing.
const MAX_STARTS: u32 = 2;
/// How long a new version may take to get ready when the old one can come back.
const START_LIMIT: Duration = Duration::from_mins(10);
/// The longest detail kept in the marker.
const MAX_DETAIL: usize = 500;
/// How often a new version that is ready tries again to write `updated`.
#[cfg(not(test))]
const RETRY_UPDATED: Duration = Duration::from_secs(30);
#[cfg(test)]
const RETRY_UPDATED: Duration = Duration::from_millis(10);

/// The marker writes of this process, one at a time. A late retry of `updated` must not
/// overwrite the plan of a later update.
static WRITES: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Planned; the old version still serves or is stopping.
    Staged,
    /// The files are changing or changed; the new version has not been ready yet.
    Pending,
    Updated,
    /// The new version asked for the old one, or the old one is putting its files back.
    RollingBack,
    RolledBack,
    /// Nothing changed.
    Failed,
}

/// What can come back when the new version does not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rollback {
    Files,
    /// The new version changes the database schema.
    None,
}

/// The plan and the progress of one update.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    format: u32,
    pub from: String,
    pub to: String,
    /// The binary at the install path.
    pub exe: PathBuf,
    /// The new files, until they are in place.
    pub stage_dir: PathBuf,
    /// The old files, from the swap on.
    pub backup_dir: PathBuf,
    pub rollback: Rollback,
    pub state: State,
    /// Starts of the new version that did not get ready.
    #[serde(default)]
    pub starts: u32,
    /// Whether the new version started at least once. An excused start no longer counts in
    /// `starts`, but it may have changed the database all the same.
    #[serde(default)]
    pub started: bool,
    /// The word of a [`Failure`]. Text, because another version may write a word this one
    /// does not know.
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    pub at_ms: i64,
}

impl Marker {
    /// The marker in `config`. A file that is missing, damaged, of another format or that
    /// names folders outside the install folder is no marker. One warning says why a file
    /// is ignored.
    pub fn load(config: &Path) -> Option<Self> {
        Self::read(config).unwrap_or_else(|reason| {
            tracing::warn!(%reason, "ignoring update.json");
            None
        })
    }

    /// [`Self::load`] without the warning, for a reader that asks often, such as the API.
    pub fn peek(config: &Path) -> Option<Self> {
        Self::read(config).ok().flatten()
    }

    /// The marker, `None` when there is no file, or why the file is no marker.
    fn read(config: &Path) -> Result<Option<Self>, String> {
        let bytes = match fs::read(config.join(MARKER)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("cannot read it: {error}")),
        };
        serde_json::from_slice::<Self>(&bytes)
            .ok()
            .filter(Self::is_sound)
            .map(Some)
            .ok_or_else(|| "not a marker this version understands".to_owned())
    }

    /// The folders are removed later, so they must be the two this module creates, each
    /// named by a plain last part: `.previous/..` is the install folder itself.
    fn is_sound(&self) -> bool {
        let Some(install) = self.exe.parent() else {
            return false;
        };
        let inside = |dir: &Path, parent: &str| {
            dir.parent() == Some(install.join(parent).as_path())
                && matches!(dir.components().next_back(), Some(Component::Normal(_)))
        };
        self.format == FORMAT
            && matches!(
                self.exe.components().next_back(),
                Some(Component::Normal(_))
            )
            && inside(&self.stage_dir, STAGING)
            && inside(&self.backup_dir, PREVIOUS)
    }

    /// Whether `exe`, the binary of this process, is one of the two binaries of this
    /// update. The marker names binaries to start and folders to remove, so it counts
    /// only for the install it was written for.
    fn is_for(&self, exe: &Path) -> bool {
        same_file(exe, &self.exe) || self.is_kept(exe)
    }

    /// Whether `exe` is the kept old binary in `backup_dir`. Only the new version starts
    /// it, on its way back.
    fn is_kept(&self, exe: &Path) -> bool {
        same_file(exe, &self.backup_dir.join(BINARY))
    }

    fn install(&self) -> &Path {
        self.exe.parent().unwrap_or(&self.exe)
    }

    fn save(&mut self, config: &Path, steps: &mut Steps) -> io::Result<()> {
        let _one = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        self.write(config, steps)
    }

    /// [`Self::save`] for a caller that holds [`WRITES`].
    fn write(&mut self, config: &Path, steps: &mut Steps) -> io::Result<()> {
        self.at_ms = now_ms();
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let (path, tmp) = (config.join(MARKER), config.join(format!("{MARKER}.tmp")));
        steps.run(|| {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&tmp, &path)?;
            sync_dir(config)
        })
    }

    fn set_failure(&mut self, failure: Failure, detail: &str) {
        self.reason = Some(failure.as_str().to_owned());
        self.detail = Some(detail.chars().take(MAX_DETAIL).collect());
    }

    /// Ends an update that changed nothing: both folders go, and the marker says why. The
    /// caller logs it, with [`log_settled`].
    fn fail(&mut self, config: &Path, failure: Failure, detail: &str, steps: &mut Steps) {
        self.discard(steps);
        self.state = State::Failed;
        self.set_failure(failure, detail);
        if let Err(error) = self.save(config, steps) {
            tracing::warn!(reason = %error, "cannot write update.json");
        }
    }

    /// Removes the new files and the kept old files.
    fn discard(&self, steps: &mut Steps) {
        for dir in [&self.stage_dir, &self.backup_dir] {
            let _ = steps.run(|| remove_folder(dir));
        }
    }

    /// What an admin does when nothing goes back by itself.
    fn by_hand(&self) -> String {
        format!(
            "to go back to {}: stop infinidysk, move the files in {} into {}, restore a \
             database backup made before the update, and start infinidysk",
            self.from,
            self.backup_dir.display(),
            self.install().display()
        )
    }
}

/// Whether `a` and `b` name the same file.
fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (fs::canonicalize(a), fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Every change to the disk goes through here, one step at a time, so a test can cut the
/// power after any step and see what the next start makes of it.
#[derive(Default)]
pub struct Steps {
    /// Steps that still run; then every step fails and changes nothing.
    #[cfg(test)]
    left: Option<usize>,
    /// The filesystem refuses hard links.
    #[cfg(test)]
    no_links: bool,
}

impl Steps {
    #[cfg_attr(
        not(test),
        allow(clippy::unused_self, clippy::needless_pass_by_ref_mut)
    )] // Reason: the counter exists only in tests.
    fn run<T>(&mut self, step: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        #[cfg(test)]
        if let Some(left) = &mut self.left {
            if *left == 0 {
                return Err(io::Error::other("the power is cut"));
            }
            *left -= 1;
        }
        step()
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))] // Reason: the switch exists only in tests.
    const fn links(&self) -> bool {
        #[cfg(test)]
        return !self.no_links;
        #[cfg(not(test))]
        true
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Removes `dir` and all in it, then its parent when that is empty. A missing folder is
/// fine.
fn remove_folder(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    if let Some(parent) = dir.parent() {
        // Fails when another update's folder is still there, which is fine.
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

/// Puts `from/name` at `to/name` and leaves `from/name` where it is: a hard link when the
/// filesystem allows one, else a copy. It arrives under another name and is renamed, so
/// `to/name` is a whole file at every moment.
fn place(from: &Path, to: &Path, name: &str, steps: &mut Steps) -> io::Result<()> {
    let tmp = to.join(format!(".{name}.update"));
    let links = steps.links();
    steps.run(|| {
        match fs::remove_file(&tmp) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        if !links || fs::hard_link(from.join(name), &tmp).is_err() {
            copy(&from.join(name), &tmp)?;
        }
        Ok(())
    })?;
    steps.run(|| {
        fs::rename(&tmp, to.join(name))?;
        // When both names already are the same file, a rename leaves the first one.
        match fs::remove_file(&tmp) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    })
}

/// Copies `from` to the new file `to` with its mode and, where this user may give files
/// away, its owner, as a hard link would have them.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let meta = fs::metadata(from)?;
    let mut source = File::open(from)?;
    // Written through a handle that can write: some filesystems refuse to sync a file
    // opened only for reading.
    let mut target = File::create(to)?;
    io::copy(&mut source, &mut target)?;
    target.set_permissions(meta.permissions())?;
    give_to(to, &meta)?;
    target.sync_all()
}

/// Gives `path` the owner of `meta`. Only root gives files away; without that right the
/// file stays this user's.
fn give_to(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    match std::os::unix::fs::chown(path, Some(meta.uid()), Some(meta.gid())) {
        Err(error) if error.kind() != io::ErrorKind::PermissionDenied => Err(error),
        _ => Ok(()),
    }
}

/// Writes the plan for installing `staged` over the binary `exe` of version `from`. The
/// process then stops serving and calls [`swap`].
///
/// # Errors
///
/// The marker could not be written; nothing is planned then.
pub fn plan(
    config: &Path,
    exe: &Path,
    from: &str,
    staged: &Staged,
    rollback: Rollback,
) -> io::Result<Marker> {
    let install = exe.parent().unwrap_or(exe);
    let mut marker = Marker {
        format: FORMAT,
        from: from.to_owned(),
        to: staged.about.version.clone(),
        exe: exe.to_owned(),
        stage_dir: staged.dir.clone(),
        backup_dir: install.join(PREVIOUS).join(from),
        rollback,
        state: State::Staged,
        starts: 0,
        started: false,
        reason: None,
        detail: None,
        at_ms: 0,
    };
    marker.save(config, &mut Steps::default())?;
    Ok(marker)
}

/// How [`swap`] ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Swapped {
    /// Start this binary in this process: the new version, or the old one when nothing
    /// changed.
    Start(PathBuf),
    /// A stop signal won. Nothing changed; the process ends.
    Stop,
    /// The files could not be put back after a failed swap. One warning says what to do;
    /// the process ends with an error.
    Broken,
}

/// Runs the update the marker in `config` plans. Call it when nothing serves anymore: the
/// HTTP server has stopped, the mount is gone and the database is closed. `exe` and `me`
/// are the binary and the version of this process; `stopping` tells whether a stop signal
/// arrived.
pub fn swap(config: &Path, exe: &Path, me: &str, stopping: &dyn Fn() -> bool) -> Swapped {
    swap_with(config, exe, me, stopping, &mut Steps::default())
}

fn swap_with(
    config: &Path,
    exe: &Path,
    me: &str,
    stopping: &dyn Fn() -> bool,
    steps: &mut Steps,
) -> Swapped {
    let planned =
        Marker::load(config).filter(|m| m.state == State::Staged && m.from == me && m.is_for(exe));
    let Some(mut marker) = planned else {
        // Nothing is planned after all: this is a plain restart.
        return Swapped::Start(exe.to_owned());
    };
    let interrupted = "a stop signal arrived before the files changed";
    if stopping() {
        marker.fail(config, Failure::Interrupted, interrupted, steps);
        log_settled(&marker);
        return Swapped::Stop;
    }
    if let Err(error) = back_up(&marker, steps) {
        let detail = format!("cannot keep the files of {}: {error}", marker.from);
        marker.fail(config, Failure::SwapFailed, &detail, steps);
        log_settled(&marker);
        return Swapped::Start(marker.exe);
    }
    // A signal that arrives after this check is lost when the new binary starts.
    if stopping() {
        marker.fail(config, Failure::Interrupted, interrupted, steps);
        log_settled(&marker);
        return Swapped::Stop;
    }
    // Until here nothing in the install folder changed. From here the old files can
    // always come back from `backup_dir`.
    marker.state = State::Pending;
    marker.starts = 0;
    marker.started = false;
    if let Err(error) = marker.save(config, steps) {
        let detail = format!("cannot write update.json: {error}");
        marker.fail(config, Failure::SwapFailed, &detail, steps);
        log_settled(&marker);
        return Swapped::Start(marker.exe);
    }
    if let Err(error) = move_in(&marker, steps) {
        let detail = format!("cannot put the files of {} in place: {error}", marker.to);
        // The old version logs the outcome when it starts again.
        return match recover(&mut marker, config, Failure::SwapFailed, &detail, steps) {
            Ok(()) => Swapped::Start(marker.exe),
            Err(_) => Swapped::Broken,
        };
    }
    tracing::info!(from = %marker.from, to = %marker.to, "the new version is in place; starting it");
    Swapped::Start(marker.exe)
}

/// Keeps the old files in a fresh `backup_dir`. A folder an earlier update left goes
/// first, so what comes back later is what was here now.
fn back_up(marker: &Marker, steps: &mut Steps) -> io::Result<()> {
    let install = marker.install();
    let previous = install.join(PREVIOUS);
    steps.run(|| match fs::remove_dir_all(&previous) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => fs::create_dir_all(&marker.backup_dir),
    })?;
    for name in ORDER {
        if install.join(name).exists() {
            place(install, &marker.backup_dir, name, steps)?;
        }
    }
    steps.run(|| sync_dir(&marker.backup_dir).and_then(|()| sync_dir(&previous)))
}

/// Renames the new files over the old ones, the binary last. Each new file first takes
/// the owner and the mode of the file it replaces.
fn move_in(marker: &Marker, steps: &mut Steps) -> io::Result<()> {
    let install = marker.install();
    for name in ORDER {
        let (new, old) = (marker.stage_dir.join(name), install.join(name));
        if let Ok(meta) = fs::metadata(&old) {
            steps.run(|| {
                fs::set_permissions(&new, meta.permissions())?;
                give_to(&new, &meta)
            })?;
        }
        steps.run(|| fs::rename(&new, &old))?;
    }
    steps.run(|| sync_dir(install))
}

/// Puts the old files back from `backup_dir`, the binary last. Only the old version runs
/// this. Every step can run again, so the next start finishes a recovery that lost power.
/// `backup_dir` stays whole.
///
/// # Errors
///
/// A file could not be put back. One warning says so, and the marker stays
/// `rolling_back` for the next start.
fn recover(
    marker: &mut Marker,
    config: &Path,
    failure: Failure,
    detail: &str,
    steps: &mut Steps,
) -> io::Result<()> {
    // The new version already said why, when it asked for this.
    if marker.state != State::RollingBack {
        marker.state = State::RollingBack;
        marker.set_failure(failure, detail);
        // Not being able to write the marker is no reason to leave a broken install.
        let _ = marker.save(config, steps);
    }
    let install = marker.install().to_owned();
    let restored = ORDER
        .into_iter()
        .filter(|name| marker.backup_dir.join(name).exists())
        .try_for_each(|name| place(&marker.backup_dir, &install, name, steps))
        .and_then(|()| steps.run(|| sync_dir(&install)));
    if let Err(error) = restored {
        tracing::warn!(
            reason = Failure::SwapFailed.as_str(),
            detail = %error,
            "cannot put the files of {} back; fix the cause and start infinidysk again, or \
             move the files in {} into {} by hand",
            marker.from,
            marker.backup_dir.display(),
            install.display()
        );
        return Err(error);
    }
    marker.state = State::RolledBack;
    if let Err(error) = marker.save(config, steps) {
        tracing::warn!(reason = %error, "cannot write update.json");
        return Err(error);
    }
    Ok(())
}

/// What a start of infinidysk is, given the marker.
pub enum Start {
    /// No update is in progress. The marker is given when an update ended without
    /// success since the last start, for [`log_settled`].
    Serve(Option<Marker>),
    /// This binary is the new version and has not been ready yet.
    Candidate(Guard),
    /// Start this binary in this process instead: the old version to put its files back,
    /// or the install path after it did.
    Exec(PathBuf),
    /// The old files could not be put back. One warning says what to do; the process
    /// ends with an error.
    Broken,
}

/// Reads the marker in `config` and does what this process must do with it: `exe` is its
/// binary and `me` its version. Call it once per start, when this process owns the config
/// folder and before anything else starts.
pub fn on_start(config: &Path, exe: &Path, me: &str) -> Start {
    on_start_with(config, exe, me, &mut Steps::default())
}

fn on_start_with(config: &Path, exe: &Path, me: &str, steps: &mut Steps) -> Start {
    // A marker of another install is left alone, as one of another version is.
    let Some(mut marker) = Marker::load(config).filter(|marker| marker.is_for(exe)) else {
        return Start::Serve(None);
    };
    let (old, new) = (marker.from == me, marker.to == me);
    match marker.state {
        // The process ended between the plan and the swap.
        State::Staged if old => {
            let detail = "infinidysk stopped before the files changed";
            marker.fail(config, Failure::Interrupted, detail, steps);
            Start::Serve(Some(marker))
        }
        // The new version gave up and started the kept binary, but could not write
        // `rolling_back` first.
        State::Pending if old && marker.is_kept(exe) => {
            let detail = "it did not get ready";
            put_back(&mut marker, config, Failure::StartFailed, detail, steps)
        }
        // The swap ended before the new binary was in place, or the process ended
        // before it started the new binary.
        State::Pending if old && !marker.started => {
            let detail = "the new version was never started";
            put_back(&mut marker, config, Failure::Interrupted, detail, steps)
        }
        // The new version did start, so the old binary is at the install path because
        // someone put it there: the way back by hand, after a start that nothing undid.
        State::Pending if old => {
            let detail = "it did not get ready, and the previous version was put back by hand";
            put_back(&mut marker, config, Failure::StartFailed, detail, steps)
        }
        State::Pending if new => {
            marker.starts += 1;
            marker.started = true;
            if marker.rollback == Rollback::Files && marker.starts > MAX_STARTS {
                marker.state = State::RollingBack;
                let detail = format!("it stopped {MAX_STARTS} times before it was ready");
                marker.set_failure(Failure::StartFailed, &detail);
                let _ = marker.save(config, steps);
                return Start::Exec(marker.backup_dir.join(BINARY));
            }
            if let Err(error) = marker.save(config, steps) {
                tracing::warn!(reason = %error, "cannot write update.json");
            }
            Start::Candidate(Guard(Candidate::new(config, marker)))
        }
        State::RollingBack if old => put_back(&mut marker, config, Failure::StartFailed, "", steps),
        State::RollingBack if new => Start::Exec(marker.backup_dir.join(BINARY)),
        // The first start after an update that did not hold: the folders go, once.
        State::RolledBack | State::Failed
            if old && (marker.stage_dir.exists() || marker.backup_dir.exists()) =>
        {
            marker.discard(steps);
            Start::Serve(Some(marker))
        }
        // An ended update, or a binary of a third version, which someone installed by
        // hand: the marker is not this binary's business.
        _ => Start::Serve(None),
    }
}

/// The new binary is in place, but this process, the old version, could not start it:
/// puts the old files back as [`on_start`] would, with `error` as the reason. Any other
/// state of the marker is left alone, and the answer is [`Start::Serve`].
pub fn not_started(config: &Path, exe: &Path, me: &str, error: &io::Error) -> Start {
    not_started_with(config, exe, me, error, &mut Steps::default())
}

fn not_started_with(
    config: &Path,
    exe: &Path,
    me: &str,
    error: &io::Error,
    steps: &mut Steps,
) -> Start {
    let planned =
        Marker::load(config).filter(|m| m.state == State::Pending && m.from == me && m.is_for(exe));
    let Some(mut marker) = planned else {
        return Start::Serve(None);
    };
    let detail = format!("cannot start the new binary: {error}");
    put_back(&mut marker, config, Failure::DoesNotRun, &detail, steps)
}

/// The old version puts its files back and then starts itself from the install path.
fn put_back(
    marker: &mut Marker,
    config: &Path,
    failure: Failure,
    detail: &str,
    steps: &mut Steps,
) -> Start {
    match recover(marker, config, failure, detail, steps) {
        Ok(()) => Start::Exec(marker.exe.clone()),
        Err(_) => Start::Broken,
    }
}

/// The one warning for an update that ended without success. [`on_start`] runs before
/// logs are kept, so the caller logs what it returns once they are.
pub fn log_settled(marker: &Marker) {
    tracing::warn!(
        reason = marker.reason.as_deref().unwrap_or("unknown"),
        detail = marker.detail.as_deref().unwrap_or(""),
        "the update to {} was not installed; {} is running",
        marker.to,
        marker.from
    );
}

/// Replaces this process with `binary`, with the arguments this process got. Returns only
/// when that fails.
pub fn start(binary: &Path) -> io::Error {
    // `exec` runs no destructors, so the log queue is closed first: its lines are written on
    // a best effort, for about 1.1 s at most. A rollback can start the old binary while the
    // queue is live.
    crate::logs::close();
    Command::new(binary)
        .args(std::env::args_os().skip(1))
        .exec()
}

/// The new version between its start and the moment it is ready to serve.
pub struct Candidate {
    config: PathBuf,
    marker: Mutex<Marker>,
    /// Whether this start is still open: not ready, not failed, not excused.
    open: AtomicBool,
    /// Dropped when the start closes, which ends the wait of the start timer.
    timer: Mutex<Option<mpsc::Sender<()>>>,
}

impl Candidate {
    fn new(config: &Path, marker: Marker) -> Arc<Self> {
        let timed = marker.rollback == Rollback::Files;
        let (timer, closed) = mpsc::channel::<()>();
        let candidate = Arc::new(Self {
            config: config.to_owned(),
            marker: Mutex::new(marker),
            open: AtomicBool::new(true),
            timer: Mutex::new(Some(timer)),
        });
        // A start that hangs never fails, so nothing else would end it. With no way back
        // there is no limit: a schema change on a large database may take long.
        if timed {
            let watched = Arc::clone(&candidate);
            let limit = start_limit();
            std::thread::spawn(move || {
                // Nothing is ever sent: the wait ends early only when the start closes.
                if !matches!(closed.recv_timeout(limit), Err(RecvTimeoutError::Timeout)) {
                    return;
                }
                let detail = format!("it was not ready after {} seconds", limit.as_secs());
                // The start still hangs, and the old binary could not be started either.
                // Ending the process lets a supervisor start it again.
                if watched.failed(Failure::StartTimeout, &detail) {
                    // `exit` runs no destructors. `failed` closed the log queue before it
                    // tried the old binary, unless the log file was opened after that.
                    crate::logs::close();
                    std::process::exit(1);
                }
            });
        }
        candidate
    }

    fn close(&self) -> Option<std::sync::MutexGuard<'_, Marker>> {
        if !self.open.swap(false, Ordering::SeqCst) {
            return None;
        }
        self.timer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        Some(self.marker.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The new version is ready to serve: the update holds, and nothing goes back
    /// anymore. The old files stay in `backup_dir` until the next update.
    pub fn ready(&self) {
        let Some(mut marker) = self.close() else {
            return;
        };
        marker.state = State::Updated;
        let mut steps = Steps::default();
        if let Err(error) = marker.save(&self.config, &mut steps) {
            // Until it is written, the next start counts this one as a start that failed.
            tracing::warn!(
                reason = %error,
                "cannot write update.json; trying again every {} seconds",
                RETRY_UPDATED.as_secs()
            );
            let (config, marker) = (self.config.clone(), marker.clone());
            std::thread::spawn(move || save_updated_later(&config, marker));
        }
        let _ = remove_folder(&marker.stage_dir);
        tracing::info!(from = %marker.from, to = %marker.to, "updated");
    }

    /// This start ended for a reason that is no fault of the new version: a stop signal
    /// before it was ready, or a database server that is down. It does not count.
    pub fn excuse(&self) {
        let Some(mut marker) = self.close() else {
            return;
        };
        marker.starts = marker.starts.saturating_sub(1);
        let _ = marker.save(&self.config, &mut Steps::default());
    }

    /// This start failed. Starts the old version in this process and does not return
    /// then. Returns after one warning when nothing can go back: the update changed the
    /// database schema, or the old binary cannot be started. Returns `false` at once when
    /// the start was already closed, and `true` after that warning.
    pub fn failed(&self, failure: Failure, detail: &str) -> bool {
        let Some(mut marker) = self.close() else {
            return false;
        };
        if marker.rollback == Rollback::None {
            tracing::warn!(
                reason = Failure::NoWayBack.as_str(),
                detail,
                "{} did not start, and it changed the database, so infinidysk does not go \
                 back by itself; {}",
                marker.to,
                marker.by_hand()
            );
            return true;
        }
        marker.state = State::RollingBack;
        marker.set_failure(failure, detail);
        // Without the marker the old version still finds `pending` and puts its files back.
        let _ = marker.save(&self.config, &mut Steps::default());
        tracing::warn!(
            reason = failure.as_str(),
            detail,
            "{} did not start; going back to {}",
            marker.to,
            marker.from
        );
        let error = start(&marker.backup_dir.join(BINARY));
        tracing::warn!(
            reason = Failure::NoWayBack.as_str(),
            detail = %error,
            "cannot start the kept {}; {}",
            marker.from,
            marker.by_hand()
        );
        true
    }
}

/// Writes `updated`, the marker of a new version that got ready, until it is written. It
/// stops when the marker in `config` is no longer this update's `pending` one: an admin
/// removed it, or the next update planned in the meantime.
fn save_updated_later(config: &Path, mut updated: Marker) {
    loop {
        std::thread::sleep(RETRY_UPDATED);
        let _one = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let still_pending = Marker::peek(config).is_some_and(|marker| {
            marker.state == State::Pending && marker.from == updated.from && marker.to == updated.to
        });
        if !still_pending {
            return;
        }
        if updated.write(config, &mut Steps::default()).is_ok() {
            tracing::info!(to = %updated.to, "wrote update.json");
            return;
        }
    }
}

/// How long the new version may take to get ready.
fn start_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(limit) = super::hooks::start_limit() {
        return limit;
    }
    START_LIMIT
}

/// Holds a [`Candidate`] during startup. Dropping it while the start is still open means
/// startup ended early, by an error or a panic: the old version comes back.
pub struct Guard(Arc<Candidate>);

impl Guard {
    pub const fn candidate(&self) -> &Arc<Candidate> {
        &self.0
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self
            .0
            .failed(Failure::StartFailed, "startup ended before it was ready");
    }
}

#[cfg(test)]
mod tests;
