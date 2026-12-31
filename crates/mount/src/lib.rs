//! FUSE mount of the virtual tree. Linux only.
//!
//! Apps can hide completed links after import. File managers can also delete eligible
//! downloads when enabled. Other writes fail with `EROFS`.
//!
//! Inodes map to tree paths in a short-held table, so a slow lookup never blocks reads;
//! each open file owns one engine [`File`].
//!
//! Known limits of files a debrid account serves, which open with direct I/O:
//!
//! - A shared memory map is refused, because the FUSE library does not ask the kernel for
//!   that feature yet. A private one works.
//! - A killed player in another PID namespace can hang until its read ends.
//! - `sendfile` reads ahead in the background, so such readers use the kernel's background
//!   slots. While a file host is silent they wait twice as long as a player: once for the
//!   read-ahead, and then for the page itself. Readers of one page wait one after another.
#![cfg(target_os = "linux")]

mod invalidate;
mod stale;
pub use invalidate::{Invalidation, Invalidator};

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read as _, SeekFrom};
use std::num::{NonZeroU16, NonZeroU32};
use std::os::unix::fs::MetadataExt;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use bytes::{BufMut, Bytes, BytesMut};
use futures_util::future::BoxFuture;
use futures_util::stream::{self, Stream};
use futures_util::{FutureExt as _, StreamExt as _};
use infinidysk_fuse::raw::MountHandle;
use infinidysk_fuse::raw::flags::{FOPEN_DIRECT_IO, FOPEN_KEEP_CACHE};
use infinidysk_fuse::raw::prelude::*;
use infinidysk_fuse::{Errno, Inode, MountOptions, Result};
use infinidysk_vfs::{
    Delivery, Handle as File, Kernel, Kind, Node, Origin, ReadFence, ReadLease, ReadStage, Removal,
    Vfs,
};
use nix::libc;
use nix::mount::MsFlags;
use nix::unistd::SysconfVar;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

/// Per-request log target: `RUST_LOG=infinidysk_mount::ops=debug` logs every kernel request
/// but reads, `=trace` adds reads.
const OPS: &str = "infinidysk_mount::ops";

/// New and removed names show within this.
const ENTRY_TTL: Duration = Duration::from_secs(1);
/// Files never change in place, so attributes can live longer.
const ATTR_TTL: Duration = Duration::from_secs(30);
/// Names and attributes computed from the path alone never change or go away, so a
/// library symlink walk through `/.ids` revalidates only its final, database-backed name.
const FIXED_TTL: Duration = Duration::from_hours(1);
const ROOT: Inode = 1;
/// File and symlink `st_blksize` and the block size reported by `statfs`.
const BLOCK_SIZE: u32 = 1 << 20;
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// `/proc/<pid>/status` is a few KB; never read more.
const MAX_PROC: u64 = 16 * 1024;
/// Characters of a process name kept in read history.
const MAX_NAME: usize = 64;
/// Bytes the kernel keeps of a process name (`TASK_COMM_LEN` minus its NUL).
const COMM_MAX: usize = 15;
/// Tools that read for another app; read history also names the app that started them.
const HELPERS: [&str; 3] = ["ffmpeg", "ffprobe", "mediainfo"];
/// Shells a helper may run under; the parent walk looks past them.
const SHELLS: [&str; 4] = ["sh", "ash", "bash", "dash"];
/// Parents that only start processes; reaching one means no app is known.
const LAUNCHERS: [&str; 8] = [
    "init",
    "systemd",
    "tini",
    "docker-init",
    "dumb-init",
    "s6-supervise",
    "s6-svscan",
    "supervisord",
];
/// Parents looked at to find the app behind a helper.
const MAX_PARENT_HOPS: usize = 4;
/// The kernel sends a handle's reads concurrently, so one can overtake the read before
/// it. A read close ahead of an idle handle waits this long for the gap to fill instead
/// of seeking away from the stream's prefetch.
const ORDER_WAIT: Duration = Duration::from_millis(20);
/// The longest a read of a hosted file takes from its arrival. Reads of one handle queue
/// behind each other, and each would else start its own wait with the debrid service.
const HOSTED_READ: Duration = Duration::from_mins(1);
/// With less time than this left, a read does not send the reader elsewhere. The new request
/// would be cancelled before it brings much, and its failure would count against the file.
const WORTH_A_SEEK: Duration = Duration::from_secs(5);
/// How long an interrupt waits for its request to show up, and the pace at which the
/// kernel resends one we cannot act on yet.
const INTERRUPT_RECHECK: Duration = Duration::from_millis(20);
/// A handle position nobody knows: after an error.
const UNKNOWN: u64 = u64::MAX;
/// How long shutdown retries an `EBUSY` unmount before leaving teardown to the session.
const UNMOUNT_RETRY_BUDGET: Duration = Duration::from_secs(2);
/// Wait between `EBUSY` unmount retries.
const UNMOUNT_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// The kernel's own default `max_background` when INIT leaves it unset.
const DEFAULT_MAX_BACKGROUND: NonZeroU16 = NonZeroU16::new(12).expect("12 is non-zero");

pub struct Config {
    pub mount_dir: PathBuf,
    /// Owner of every file (PUID/PGID).
    pub uid: u32,
    pub gid: u32,
    /// Largest read request, bytes.
    pub max_read: u32,
    /// Kernel readahead, bytes.
    pub max_readahead: u32,
    /// Kernel requests in flight before it throttles.
    pub max_background: u16,
    /// Media files report 1970 times, as an rclone mount with `--no-modtime` did.
    pub epoch_times: bool,
}

/// Keeps the tree mounted until `cancel` fires: clears a stale mount first, remounts with
/// backoff when the session dies and unmounts on the way out. Without `/dev/fuse` it logs
/// one warning and returns; the rest of the server keeps running.
///
/// `state` holds what the kernel applied while mounted, otherwise why not mounted.
pub fn run(
    vfs: Arc<Vfs>,
    invalidator: Arc<Invalidator>,
    config: Config,
    state: watch::Sender<std::result::Result<Kernel, String>>,
    cancel: CancellationToken,
) -> impl Future<Output = ()> {
    // Establish the initial session state before the caller spawns either
    // the mount loop or a worker with a repair to resume.
    invalidator.starting();
    run_mount(vfs, invalidator, config, state, cancel)
}

async fn run_mount(
    vfs: Arc<Vfs>,
    invalidator: Arc<Invalidator>,
    config: Config,
    state: watch::Sender<std::result::Result<Kernel, String>>,
    cancel: CancellationToken,
) {
    let dir = config.mount_dir.clone();
    if !Path::new("/dev/fuse").exists() {
        state.send_modify(|s| *s = Err("/dev/fuse is missing".to_owned()));
        warn!(
            reason = "/dev/fuse is missing",
            "FUSE mount disabled; in docker compose add `devices: [/dev/fuse]`, \
             `cap_add: [SYS_ADMIN]`, `security_opt: [apparmor:unconfined]` and mount the \
             volume with `:rshared`; or, using WebDAV only, turn the built-in mount off \
             in Settings → Mount or set `INFINIDYSK__MOUNT__FUSE=false`"
        );
        return;
    }
    warn_if_private(&dir).await;
    let mut recovery = stale::Recovery::default();
    let mut delay = Duration::from_secs(1);
    while !cancel.is_cancelled() {
        let started = Instant::now();
        match mount(
            Arc::clone(&vfs),
            Arc::clone(&invalidator),
            &config,
            &mut recovery,
            cancel.child_token(),
        )
        .await
        {
            Err(_) if cancel.is_cancelled() => return,
            Err(error) => {
                let reason = error.to_string();
                if state.borrow().as_ref().err() != Some(&reason) {
                    warn!(path = %dir.display(), %reason, "FUSE mount failed");
                    state.send_modify(|s| *s = Err(reason));
                }
            }
            Ok((mut handle, directory)) => {
                info!(path = %dir.display(), "FUSE mounted");
                let kernel = tune(&config).await;
                state.send_modify(|s| *s = Ok(kernel));
                // Stopping cancels reads in flight, so the unmount does not wait on Usenet.
                tokio::select! {
                    ended = &mut handle => {
                        let error = ended.err().map(|e| e.to_string());
                        let reason = error.as_deref().unwrap_or("unmounted externally");
                        state.send_modify(|s| *s = Err(reason.to_owned()));
                        // The handle can resolve while its owner still has an unmount to try.
                        let stop_error = wait_for_stop(directory, handle.stop(), error.as_deref()).await;
                        warn!(path = %dir.display(), reason, stop_error, "FUSE session ended");
                    }
                    () = cancel.cancelled() => {
                        let open_files = vfs.sessions().open().len();
                        info!(path = %dir.display(), open_files, "unmounting FUSE");
                        let started = Instant::now();
                        match unmount_with_retry(
                            &mut handle,
                            UNMOUNT_RETRY_BUDGET,
                            UNMOUNT_RETRY_INTERVAL,
                            |handle| Box::pin(handle.unmount()),
                            |error| {
                                debug!(
                                    path = %dir.display(),
                                    reason = %error,
                                    "FUSE unmount busy; retrying"
                                );
                            },
                        )
                        .await
                        {
                            Ok(attempts) => info!(
                                path = %dir.display(),
                                ms = started.elapsed().as_millis(),
                                attempts,
                                "FUSE unmounted"
                            ),
                            Err((error, attempts)) => {
                                // unmount can report a session error even after a successful detach.
                                let reason = error.to_string();
                                let stop_error = wait_for_stop(directory, handle.stop(), Some(&reason)).await;
                                warn!(
                                    path = %dir.display(),
                                    attempts,
                                    reason,
                                    stop_error,
                                    "FUSE unmount failed"
                                );
                            }
                        }
                        return;
                    }
                }
            }
        }
        if started.elapsed() > MAX_BACKOFF {
            delay = Duration::from_secs(1);
        }
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            () = cancel.cancelled() => return,
        }
        delay = (delay * 2).min(MAX_BACKOFF);
    }
}

/// Wait for callbacks, destroy and the final normal unmount before remounting or
/// closing the database. Keep a distinct second error in the original warning.
async fn wait_for_stop(
    directory: Option<std::fs::File>,
    stop: impl Future<Output = std::io::Result<()>>,
    first_error: Option<&str>,
) -> Option<String> {
    // During stop, statfs can return ENOTCONN before the last unmount by path.
    // Exclude startup on the same parent while allowing other sessions to stop.
    if let Some(dir) = &directory
        && let Err(error) = dir.try_lock_shared()
    {
        debug!(reason = %error, "could not lock the FUSE directory during stop");
    }
    let stopped = stop.await;
    drop(directory);
    let error = stopped.err()?;
    let Some(first) = first_error else {
        // After a clean disconnect Linux may lack a unique mount ID to confirm detach.
        debug!(reason = %error, "FUSE stop after external unmount");
        return None;
    };
    let error = error.to_string();
    (error != first).then_some(error)
}

/// Retries `attempt` while the OS refuses unmount with `EBUSY`, up to `budget`.
/// Returns `Ok(attempts)` on detach, or `Err((error, attempts))` on retry exhaustion or any
/// non-`EBUSY` error.
async fn unmount_with_retry<T>(
    target: &mut T,
    budget: Duration,
    interval: Duration,
    mut attempt: impl for<'a> FnMut(&'a mut T) -> BoxFuture<'a, std::io::Result<()>>,
    mut on_first_busy: impl FnMut(&std::io::Error),
) -> std::result::Result<usize, (std::io::Error, usize)> {
    let deadline = tokio::time::Instant::now() + budget;
    let mut attempts = 0;
    loop {
        attempts += 1;
        match attempt(target).await {
            Ok(()) => return Ok(attempts),
            Err(error) if error.raw_os_error() == Some(libc::EBUSY) => {
                if attempts == 1 {
                    on_first_busy(&error);
                }
                let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now())
                else {
                    return Err((error, attempts));
                };
                if remaining.is_zero() {
                    return Err((error, attempts));
                }
                tokio::time::sleep(interval.min(remaining)).await;
            }
            Err(error) => return Err((error, attempts)),
        }
    }
}

async fn mount(
    vfs: Arc<Vfs>,
    invalidator: Arc<Invalidator>,
    config: &Config,
    recovery: &mut stale::Recovery,
    stopping: CancellationToken,
) -> std::io::Result<(MountHandle, Option<std::fs::File>)> {
    let directory = tokio::select! {
        () = stopping.cancelled() => return Err(std::io::ErrorKind::Interrupted.into()),
        result = recovery.clear(&config.mount_dir) => result?,
    };
    // Every opt-in INIT capability stays off. Files are read-only, so atomic O_TRUNC,
    // POSIX ACLs and NFS export have nothing to serve. Symlink caching would be wrong:
    // a `/completed-symlinks` target comes from the item id, so a replaced item changes
    // it while the kernel still holds the path's inode, and link inodes are not invalidated.
    let mut options = MountOptions::default();
    options
        .fs_name("infinidysk")
        .allow_other(true)
        .default_permissions(true)
        .nonempty(true)
        .force_readdir_plus(true)
        .max_read(config.max_read);
    let mut fs = Fs::new(vfs, invalidator, config.uid, config.gid, stopping);
    // The kernel keeps up to two readahead windows of reads in flight.
    fs.order_span = 2 * u64::from(config.max_readahead) + u64::from(config.max_read);
    fs.epoch_times = config.epoch_times;
    fs.max_background = config.max_background;
    let session = Session::new(options);
    // Both Linux mount paths use Tokio's I/O driver. Prefer fusermount3 when
    // available and keep the direct path for root on systems without it.
    let handle = if nix::unistd::geteuid().is_root() && !has_fusermount3() {
        session.mount(fs, &config.mount_dir).await?
    } else {
        session
            .mount_with_unprivileged(fs, &config.mount_dir)
            .await?
    };
    // Let siblings start. Retain the descriptor so stop never needs a fresh path lookup.
    let directory = directory.filter(|dir| match dir.unlock() {
        Ok(()) => true,
        Err(error) => {
            debug!(reason = %error, "releasing the FUSE startup lock by closing the directory");
            false
        }
    });
    Ok((handle, directory))
}

fn has_fusermount3() -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join("fusermount3").is_file())
    })
}

/// Asks the filesystem at `dir` for its usage and lists its root, the way a reader would.
/// Fails when `dir` is not a FUSE mount; blocks for as long as the FUSE server does not
/// answer, so run it on a thread that may hang.
pub fn answers(dir: &Path) -> std::io::Result<()> {
    use nix::sys::statfs::{FUSE_SUPER_MAGIC, statfs};
    if statfs(dir)?.filesystem_type() != FUSE_SUPER_MAGIC {
        return Err(std::io::Error::other("not a FUSE mount"));
    }
    for entry in std::fs::read_dir(dir)? {
        entry?;
    }
    Ok(())
}

/// Warns when we run in a container and the mount holding `dir` is private, so the FUSE
/// mount would stay invisible outside it. Diagnostic only: unreadable proc files keep quiet.
async fn warn_if_private(dir: &Path) {
    let Some(container) = detect_container().await else {
        return;
    };
    let Ok(mountinfo) = tokio::fs::read_to_string("/proc/self/mountinfo").await else {
        return;
    };
    if let Some(remedy) = private_remedy(container, &mountinfo, dir) {
        warn!(
            path = %dir.display(),
            reason = "its parent mount is private",
            "FUSE mount is visible only inside this container; {remedy}"
        );
    }
}

/// How to fix a FUSE mount at `dir` that `mountinfo` shows is private; `None` when its
/// mount is shared or unknown.
fn private_remedy(container: Container, mountinfo: &str, dir: &Path) -> Option<&'static str> {
    (shared(mountinfo, dir) == Some(false)).then(|| container.remedy())
}

/// `/proc/1/environ` holds only init's starting environment; never read more.
const MAX_ENVIRON: u64 = 128 * 1024;

/// Init's environment, NUL separated; `None` when unreadable (another user's init).
async fn read_init_environ() -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    tokio::fs::File::open("/proc/1/environ")
        .await
        .ok()?
        .take(MAX_ENVIRON)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    Some(bytes)
}

/// Whether this process runs in any kind of container.
pub async fn in_container() -> bool {
    detect_container().await.is_some()
}

/// The image sets this, for runtimes that leave no other sign (plain containerd).
const IMAGE_ENV: &str = "INFINIDYSK_CONTAINER";

/// The container this process runs in, read from its environment and `/proc`.
pub async fn detect_container() -> Option<Container> {
    let environ = read_init_environ().await;
    container(
        std::env::var_os("KUBERNETES_SERVICE_HOST").as_deref(),
        Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists(),
        environ.as_deref(),
        std::env::var_os(IMAGE_ENV).as_deref(),
    )
}

fn is_set(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// The kind of container this process runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Kubernetes,
    /// Docker or Podman.
    Docker,
    /// PID 1 identifies LXC or systemd-nspawn, with no image marker.
    System,
    /// The image flag alone or an unrecognized container name.
    Other,
}

impl Container {
    fn remedy(self) -> &'static str {
        match self {
            Self::Kubernetes => {
                "set `mountPropagation: Bidirectional` on the volume mount that holds it and run \
                 the container privileged (`securityContext.privileged: true`) so the node and \
                 other pods see it"
            }
            Self::Docker => {
                "bind its parent directory with `:rshared` (e.g. `/mnt:/mnt:rshared`) so the \
                 host and other containers see it"
            }
            Self::System | Self::Other => {
                "make its parent mount shared (`:rshared` on a Docker or Podman bind, \
                 `mountPropagation: Bidirectional` on a Kubernetes volume mount) so the host \
                 and other containers see it"
            }
        }
    }
}

/// Prefer runtime and image markers over PID 1's NUL-separated environment.
/// Cgroup paths are no signal with a private cgroup namespace.
fn container(
    kubernetes_host: Option<&OsStr>,
    marker: bool,
    init_environ: Option<&[u8]>,
    image: Option<&OsStr>,
) -> Option<Container> {
    if is_set(kubernetes_host) {
        return Some(Container::Kubernetes);
    }
    if marker {
        return Some(Container::Docker);
    }
    if is_set(image) {
        return Some(Container::Other);
    }
    let name = init_environ?
        .split(|&b| b == 0)
        .find_map(|entry| entry.strip_prefix(b"container=").filter(|v| !v.is_empty()))?;
    Some(match name {
        b"lxc" | b"lxc-libvirt" | b"systemd-nspawn" => Container::System,
        _ => Container::Other,
    })
}

/// Whether the mount holding `dir` propagates new mounts to its peers; `None` when no
/// mount holds it.
fn shared(mountinfo: &str, dir: &Path) -> Option<bool> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let point = unescape(fields.nth(4)?.as_bytes());
            let shared = fields
                .skip(1)
                .take_while(|f| *f != "-")
                .any(|f| f.starts_with("shared:"));
            dir.starts_with(&point)
                .then(|| (point.as_os_str().len(), shared))
        })
        // Last of equals wins: a later line at the same point is mounted on top.
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, shared)| shared)
}

/// Check the export mount and compare both canonical trees, including bind
/// mounts below either root. Call on a blocking worker.
pub fn export_overlaps_library(
    export: &Path,
    library: &Path,
    container: bool,
) -> std::io::Result<bool> {
    const LIMIT: u64 = 8_000_000;
    let mut table = String::new();
    std::fs::File::open("/proc/self/mountinfo")?
        .take(LIMIT + 1)
        .read_to_string(&mut table)?;
    if table.len() as u64 > LIMIT {
        return Err(std::io::Error::other("mount table is too large to check"));
    }
    trees_overlap(&table, export, library, container)
}

fn trees_overlap(
    table: &str,
    export: &Path,
    library: &Path,
    container: bool,
) -> std::io::Result<bool> {
    let left = backing_paths(table, export, container)?;
    let right = backing_paths(table, library, false)?;
    Ok(left.iter().any(|(dev, path)| {
        right
            .iter()
            .any(|(other, dir)| dev == other && (path.starts_with(dir) || dir.starts_with(path)))
    }))
}

// The root field is relative to the filesystem, unlike the container's mount
// point. Keep the deepest covering mount plus mounts inside the walked tree.
fn backing_paths<'a>(
    table: &'a str,
    dir: &Path,
    require_read_only_mount: bool,
) -> std::io::Result<Vec<(&'a str, PathBuf)>> {
    let invalid = || std::io::Error::other("could not determine the backing mount");
    let missing_export = || {
        std::io::Error::other(
            "Mount the original Decypharr export read-only at its exact strm.path inside the container",
        )
    };
    let mut verified = false;
    let mut covering = None;
    let mut paths = Vec::new();
    for line in table.lines() {
        let mut fields = line.split(' ');
        let device = fields.nth(2).ok_or_else(invalid)?;
        let root = fields.next().ok_or_else(invalid)?.as_bytes();
        let point = unescape(fields.next().ok_or_else(invalid)?.as_bytes());
        // An image directory (even on a read-only root) cannot identify the
        // original export. Check the exact mount's flags, not the superblock.
        if require_read_only_mount && point == dir {
            let options = fields.next().ok_or_else(invalid)?;
            if verified || !options.split(',').any(|flag| flag == "ro") {
                return Err(missing_export());
            }
            verified = true;
        }
        if let Ok(suffix) = dir.strip_prefix(&point) {
            let depth = point.as_os_str().len();
            if covering
                .as_ref()
                .is_none_or(|(previous, _)| depth >= *previous)
            {
                covering = Some((depth, (device, unescape(root).join(suffix))));
            }
        } else if point.starts_with(dir) {
            paths.push((device, unescape(root)));
        }
    }
    if require_read_only_mount && !verified {
        return Err(missing_export());
    }
    paths.push(covering.ok_or_else(invalid)?.1);
    Ok(paths)
}

/// Undoes mountinfo's octal escapes (`\040` for a space).
fn unescape(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt as _;
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(byte) = bytes
            .get(i + 1..i + 4)
            .filter(|_| bytes[i] == b'\\')
            .and_then(|o| u8::from_str_radix(str::from_utf8(o).ok()?, 8).ok())
        {
            out.push(byte);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

/// Applies readahead through sysfs. Best effort: a container's read-only `/sys` keeps
/// the kernel's readahead. The background limits came with INIT; fusectl only reads them
/// back. Returns what the kernel ended up with and warns when the background limits are
/// not the ones INIT asked for.
async fn tune(config: &Config) -> Kernel {
    let dev = match tokio::fs::metadata(&config.mount_dir).await {
        Ok(meta) => meta.dev(),
        Err(error) => {
            debug!(reason = %error, "FUSE tuning skipped");
            return Kernel::default();
        }
    };
    // glibc `dev_t` layout; the kernel names the connection by its own (major << 20 | minor).
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    let readahead = format!("/sys/class/bdi/{major}:{minor}/read_ahead_kb");
    let written = match page_size() {
        Some(page) => {
            let kb = read_ahead_kb(config.max_readahead, page);
            tokio::fs::write(&readahead, kb.to_string()).await
        }
        None => Err(std::io::Error::other("the kernel page size is unknown")),
    };
    if let Err(error) = written {
        warn!(
            reason = %error,
            "FUSE readahead could not be set from this process; in rootful Docker add the volume \
             `/sys/devices/virtual/bdi:/sys/devices/virtual/bdi:rw`; rootless Docker may need \
             host-side tuning by an administrator"
        );
    }
    let connection = connection_dir((major << 20) | minor);
    let (background, congestion) = (
        connection.join("max_background"),
        connection.join("congestion_threshold"),
    );
    let requested_bg = NonZeroU16::new(config.max_background).unwrap_or(DEFAULT_MAX_BACKGROUND);
    let requested = (requested_bg.get(), congestion_threshold(requested_bg).get());
    let kernel = Kernel {
        read_ahead_kb: read_number(Path::new(&readahead)).await,
        max_background: read_number(&background).await,
        congestion_threshold: read_number(&congestion).await,
        connection: Some(connection),
    };
    info!(
        read_ahead_kb = %known(kernel.read_ahead_kb),
        max_background = %known(kernel.max_background),
        congestion_threshold = %known(kernel.congestion_threshold),
        requested_max_background = requested.0,
        requested_congestion_threshold = requested.1,
        "FUSE kernel limits"
    );
    if let (Some(background), Some(congestion)) =
        (kernel.max_background, kernel.congestion_threshold)
        && (background != u32::from(requested.0) || congestion != u32::from(requested.1))
    {
        let caps = (
            read_number::<u32>(Path::new("/sys/module/fuse/parameters/max_user_bgreq")).await,
            read_number::<u32>(Path::new("/sys/module/fuse/parameters/max_user_congthresh")).await,
        );
        let capped = caps.0.is_some_and(|cap| cap < u32::from(requested.0))
            || caps.1.is_some_and(|cap| cap < u32::from(requested.1));
        let reason = if capped {
            "without CAP_SYS_ADMIN the kernel caps them at the `fuse.max_user_bgreq` and \
             `fuse.max_user_congthresh` module parameters; raise those on the host \
             (/sys/module/fuse/parameters), or in rootful Docker use `cap_add: [SYS_ADMIN]`"
        } else {
            "the kernel kept other limits"
        };
        warn!(
            requested_max_background = requested.0,
            requested_congestion_threshold = requested.1,
            max_background = background,
            congestion_threshold = congestion,
            reason,
            "FUSE background limits are not the configured ones, which can slow playback"
        );
    }
    kernel
}

/// The kernel starts throttling background requests at three quarters of the limit, and
/// at least at 1: Linux ignores a threshold of 0 in INIT and keeps its default of 9, above
/// a limit of 1.
fn congestion_threshold(max_background: NonZeroU16) -> NonZeroU16 {
    let value = u16::try_from(u32::from(max_background.get()) * 3 / 4)
        .expect("three quarters of a u16 is at most u16::MAX")
        .max(1);
    NonZeroU16::new(value).expect("clamped to at least 1")
}

fn known<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |v| v.to_string())
}

async fn read_number<T: std::str::FromStr>(path: &Path) -> Option<T> {
    tokio::fs::read_to_string(path)
        .await
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The kernel keeps readahead in whole pages and rounds down, so round up: the setting is
/// a floor, not a ceiling.
fn read_ahead_kb(bytes: u32, page: u64) -> u64 {
    u64::from(bytes).div_ceil(page) * (page / 1024)
}

fn page_size() -> Option<u64> {
    let page = nix::unistd::sysconf(SysconfVar::PAGE_SIZE).ok()??;
    u64::try_from(page)
        .ok()
        .filter(|page| *page >= 1024 && page % 1024 == 0)
}

/// A container's `/sys` lacks the FUSE control filesystem, but with `SYS_ADMIN` it can
/// mount its own, which shows the background limits.
fn connection_dir(id: u64) -> PathBuf {
    let host = PathBuf::from(format!("/sys/fs/fuse/connections/{id}"));
    if host.exists() || !nix::unistd::geteuid().is_root() {
        return host;
    }
    let own = std::env::temp_dir().join("infinidysk-fusectl");
    if !own.join(id.to_string()).exists() {
        let flags = MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC;
        // A failure here surfaces as the mount's ENOENT.
        let _ = std::fs::create_dir_all(&own);
        let mounted =
            nix::mount::mount(Some("fusectl"), &own, Some("fusectl"), flags, None::<&str>);
        if let Err(error) = mounted {
            debug!(path = %own.display(), reason = %error, "fusectl mount failed");
        }
    }
    own.join(id.to_string())
}

struct Fs {
    vfs: Arc<Vfs>,
    invalidator: Arc<Invalidator>,
    uid: u32,
    gid: u32,
    inodes: Arc<Mutex<Inodes>>,
    handles: Arc<Mutex<HashMap<u64, Handle>>>,
    next_fh: AtomicU64,
    /// Whether the hint about readers in other PID namespaces was logged.
    hinted: AtomicBool,
    /// Requests the kernel may interrupt, by request id: their cancel token and caller.
    live: Mutex<HashMap<u64, (CancellationToken, u32)>>,
    /// Cancels every live request when the mount stops.
    stopping: CancellationToken,
    /// How far ahead of its handle a read waits for the reads before it.
    order_span: u64,
    epoch_times: bool,
    /// Background requests the INIT reply asks the kernel to keep in flight.
    max_background: u16,
}

impl Drop for Fs {
    fn drop(&mut self) {
        self.invalidator.stopped(&self.inodes);
        // A session can also end by itself. Whatever follows it ends too.
        self.stopping.cancel();
    }
}

#[derive(Clone)]
enum Handle {
    /// An open file and its attributes at open, which stay right while it is open:
    /// content at a path never changes.
    File(Arc<OpenFile>, FileAttr),
    /// Listing snapshot, so paging through a directory is one query.
    Dir(Arc<[Node]>),
}

struct OpenFile {
    path: Arc<str>,
    fence: Option<ReadFence>,
    /// `None` once a read was cut short mid-way (interrupt or panic): the reader's state is
    /// unknown, so later reads fail rather than return wrong bytes.
    reader: tokio::sync::Mutex<Option<File>>,
    /// Where the reader stands or the read holding it will end, or [`UNKNOWN`].
    pos: AtomicU64,
    /// Offsets of reads not yet holding the reader.
    waiting: Mutex<Vec<u64>>,
    order_span: u64,
    /// The debrid account that serves the file; `None` for a Usenet file.
    account: Option<Uuid>,
    /// Two reads of a hosted file were here at the same time.
    overlapped: AtomicBool,
    /// Fires when a read ends.
    moved: Notify,
    /// Lists reads in progress for live status.
    session: Option<Arc<infinidysk_vfs::Session>>,
    /// Failed reads on this handle. Players retry a failed read many times, so only the
    /// first logs a warning and the rest log at debug.
    read_failures: AtomicU64,
}

struct ReplyBytes {
    data: Bytes,
    _lease: ReadLease,
}

impl AsRef<[u8]> for ReplyBytes {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

fn data_reply(buf: BytesMut, lease: Option<ReadLease>) -> ReplyData {
    let data = buf.freeze();
    // Every clone keeps the lease until the kernel reply releases its bytes.
    let data = match lease {
        Some(lease) => Bytes::from_owner(ReplyBytes {
            data,
            _lease: lease,
        }),
        None => data,
    };
    ReplyData::new(data)
}

/// A read's place among those waiting on its handle; leaves on drop.
struct Turn<'a> {
    waiting: &'a Mutex<Vec<u64>>,
    offset: u64,
}

impl Turn<'_> {
    fn lowest(&self) -> bool {
        lock(self.waiting).iter().all(|o| *o >= self.offset)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut waiting = lock(self.waiting);
        if let Some(i) = waiting.iter().position(|o| *o == self.offset) {
            waiting.swap_remove(i);
        }
    }
}

/// The failure of a read that had too little time left once the reader was free.
fn too_late() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the reads before it took all of its time",
    )
}

impl OpenFile {
    /// Lines a read up at `offset`, and says whether it can have overtaken another one.
    /// Direct reads of a hosted file come one at a time, until something reads it with
    /// `sendfile`, a memory map or several threads. Of two reads that arrive together, the
    /// second one sees the first, as looking and lining up is one step.
    fn line_up(&self, offset: u64) -> (Turn<'_>, bool) {
        let mut waiting = lock(&self.waiting);
        let may_overtake = self.account.is_none()
            || self.overlapped.load(Ordering::Relaxed)
            || !waiting.is_empty()
            || self.reader.try_lock().is_err();
        waiting.push(offset);
        drop(waiting);
        if may_overtake && self.account.is_some() {
            self.overlapped.store(true, Ordering::Relaxed);
        }
        let turn = Turn {
            waiting: &self.waiting,
            offset,
        };
        (turn, may_overtake)
    }

    /// Reads `size` bytes at `offset` for FUSE request `id`, which reached the daemon at
    /// `arrived`; a traced session records each stage and the reply.
    async fn read(
        &self,
        id: u64,
        offset: u64,
        size: u32,
        arrived: Instant,
    ) -> std::io::Result<ReplyData> {
        let lease = match &self.fence {
            // Safe to wait: while a repair holds the file closed, it never waits for a kernel
            // notification, which could wait for this read.
            Some(fence) => Some(fence.read().await?),
            None => None,
        };
        let listed = self
            .session
            .as_ref()
            .map(|s| s.request(id, offset, size, arrived));
        let limit = self
            .account
            .map(|_| tokio::time::Instant::from_std(arrived) + HOSTED_READ);
        let result = self.read_listed(listed.as_ref(), offset, size, limit).await;
        if let Some(listed) = listed {
            listed.end(result.as_ref().ok().map(BytesMut::len));
        }
        result.map(|buf| data_reply(buf, lease))
    }

    async fn read_listed(
        &self,
        listed: Option<&infinidysk_vfs::Request>,
        offset: u64,
        size: u32,
        limit: Option<tokio::time::Instant>,
    ) -> std::io::Result<BytesMut> {
        let stage = |stage| {
            if let Some(listed) = listed {
                listed.stage(stage);
            }
        };
        let (turn, may_overtake) = self.line_up(offset);
        let its_turn = async {
            if may_overtake {
                self.wait_for_order(offset, &turn).await;
            }
            stage(ReadStage::Lock);
            self.reader.lock().await
        };
        let mut slot = match limit {
            Some(limit) => {
                let slot = tokio::time::timeout_at(limit, its_turn)
                    .await
                    .map_err(|_| too_late())?;
                let left = limit.saturating_duration_since(tokio::time::Instant::now());
                let goes_on = self.pos.load(Ordering::Acquire) == offset;
                if left.is_zero() || (left < WORTH_A_SEEK && !goes_on) {
                    return Err(too_late());
                }
                slot
            }
            None => its_turn.await,
        };
        stage(ReadStage::Read);
        let mut reader = slot
            .take()
            .ok_or_else(|| std::io::Error::other("an earlier read on this handle was cut short"))?;
        if let Some(limit) = limit {
            reader.set_deadline(limit);
        }
        let at = self
            .pos
            .swap(offset.saturating_add(u64::from(size)), Ordering::AcqRel);
        drop(turn);
        let size = size as usize;
        let mut buf = BytesMut::with_capacity(size);
        let result = async {
            if at != offset {
                reader.seek(SeekFrom::Start(offset)).await?;
            }
            while buf.len() < size {
                let want = size - buf.len();
                if reader.read_buf(&mut (&mut buf).limit(want)).await? == 0 {
                    break;
                }
            }
            std::io::Result::Ok(())
        }
        .await;
        // Before the unlock, so the next read sees where this one ended.
        let end = if result.is_ok() {
            offset + buf.len() as u64
        } else {
            UNKNOWN
        };
        self.pos.store(end, Ordering::Release);
        *slot = Some(reader);
        drop(slot);
        result?;
        Ok(buf)
    }

    /// Waits for the reads that are likely still on their way before the one at `offset`.
    async fn wait_for_order(&self, offset: u64, turn: &Turn<'_>) {
        let mut deadline = tokio::time::Instant::now() + ORDER_WAIT;
        loop {
            let mut moved = pin!(self.moved.notified());
            moved.as_mut().enable();
            if !should_wait(self.pos.load(Ordering::Acquire), offset, self.order_span) {
                break;
            }
            // Behind a busy reader the wait is free, and joining its queue early would
            // overtake the reads before this one, turning a slow fetch into seeks. The probe
            // also fails while another waiter probes, which no read ending will follow, so
            // the wait stays bounded and probes again.
            let busy = self.reader.try_lock().is_err();
            if tokio::time::timeout_at(deadline, moved).await.is_err() && !busy && turn.lowest() {
                // The gap did not fill: the lowest waiting read goes, the rest follow it.
                break;
            }
            deadline = tokio::time::Instant::now() + ORDER_WAIT;
        }
    }
}

/// Whether a read at `offset` is less than `span` ahead of the handle at `pos`, so the
/// reads before it are likely still on their way.
fn should_wait(pos: u64, offset: u64, span: u64) -> bool {
    pos != UNKNOWN && offset > pos && offset - pos < span
}

/// Whether `/proc/<tid>/status` shows a pending `SIGKILL`, which the kernel also sets for
/// any fatal signal: the caller is dying, not merely signalled. Other signals leave its
/// read running, as programs rarely expect `EINTR` from a regular file.
fn dying(status: &str) -> bool {
    const KILL: u64 = 1 << (libc::SIGKILL - 1);
    status
        .lines()
        .filter_map(|line| {
            line.strip_prefix("SigPnd:")
                .or_else(|| line.strip_prefix("ShdPnd:"))
        })
        .filter_map(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .any(|mask| mask & KILL != 0)
}

/// Runs one request, turning a panic into `EIO`: the session reads requests on and a
/// panicking request would otherwise never get a reply, hanging its caller.
async fn guarded<T>(op: &'static str, request: impl Future<Output = Result<T>>) -> Result<T> {
    AssertUnwindSafe(request)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| {
            error!(op, "FUSE request panicked; replying EIO");
            Err(libc::EIO.into())
        })
}

/// Removes a live request when it ends.
struct Live<'a> {
    live: &'a Mutex<HashMap<u64, (CancellationToken, u32)>>,
    unique: u64,
}

impl Drop for Live<'_> {
    fn drop(&mut self) {
        lock(self.live).remove(&self.unique);
    }
}

struct Inodes {
    next: Inode,
    by_ino: HashMap<Inode, (Arc<str>, u64)>,
    by_path: HashMap<Arc<str>, Inode>,
    owners: HashMap<Inode, ReadFence>,
}

impl Inodes {
    fn path(&self, ino: Inode) -> Option<Arc<str>> {
        self.by_ino.get(&ino).map(|(path, _)| Arc::clone(path))
    }

    /// The inode for `path`, counting one kernel lookup.
    fn remember(&mut self, path: &str) -> Inode {
        if let Some(&ino) = self.by_path.get(path) {
            if let Some((_, lookups)) = self.by_ino.get_mut(&ino) {
                *lookups += 1;
            }
            return ino;
        }
        let ino = self.next;
        self.next += 1;
        let path: Arc<str> = path.into();
        self.by_path.insert(Arc::clone(&path), ino);
        self.by_ino.insert(ino, (path, 1));
        ino
    }

    fn forget(&mut self, ino: Inode, n: u64) {
        if ino == ROOT {
            return;
        }
        if let Some((path, lookups)) = self.by_ino.get_mut(&ino) {
            *lookups = lookups.saturating_sub(n);
            if *lookups == 0 {
                self.by_path.remove(path);
                self.owners.remove(&ino);
                self.by_ino.remove(&ino);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A FUSE caller as `/proc` shows it.
struct Process {
    name: String,
    pid: u32,
    /// The app that started a helper such as ffmpeg; best effort, for display only.
    parent: Option<String>,
}

/// The process thread `tid` belongs to; `None` when `/proc` hides it.
fn process(tid: u32) -> Option<Process> {
    let status = read_proc(&format!("/proc/{tid}/status"))?;
    let (name, pid) = parse_status(&status)?;
    let name = if pid == tid {
        name
    } else {
        // A thread may rename itself; the process goes by its main thread's name.
        // Keep trailing spaces: `untruncated` needs the kernel's length.
        read_proc(&format!("/proc/{pid}/comm"))
            .map(|comm| comm.strip_suffix('\n').unwrap_or(&comm).to_owned())
            .filter(|comm| !comm.trim_end().is_empty())
            .unwrap_or(name)
    };
    let name = untruncated(pid, &name);
    // Threads share their process's parent.
    let parent = HELPERS
        .contains(&name.as_str())
        .then(|| {
            parent_app(pid, parse_ppid(&status), |p| {
                let status = read_proc(&format!("/proc/{p}/status"))?;
                Some((
                    untruncated(p, &parse_status(&status)?.0),
                    parse_ppid(&status),
                ))
            })
        })
        .flatten();
    Some(Process { name, pid, parent })
}

/// The first app above `reader`, walking past shells and helpers; `None` at a launcher,
/// pid 1, a loop, a hidden parent, or after [`MAX_PARENT_HOPS`].
fn parent_app(
    reader: u32,
    ppid: Option<u32>,
    mut lookup: impl FnMut(u32) -> Option<(String, Option<u32>)>,
) -> Option<String> {
    let mut seen = vec![reader];
    let mut next = ppid;
    for _ in 0..MAX_PARENT_HOPS {
        let pid = next.filter(|&p| p > 1 && !seen.contains(&p))?;
        seen.push(pid);
        let (name, ppid) = lookup(pid)?;
        let name = name.as_str();
        if name.is_empty() || LAUNCHERS.contains(&name) || name.starts_with("containerd-shim") {
            return None;
        }
        if !SHELLS.contains(&name) && !HELPERS.contains(&name) {
            return Some(name.to_owned());
        }
        next = ppid;
    }
    None
}

/// `comm` for `pid`, or the full name when the kernel may have cut it short. `comm` is
/// as the kernel wrote it, trailing spaces included; the result is trimmed.
fn untruncated(pid: u32, comm: &str) -> String {
    if !maybe_cut(comm) {
        return comm.trim_end().to_owned();
    }
    let cmdline = read_proc(&format!("/proc/{pid}/cmdline"));
    full_name(comm, cmdline.as_deref())
}

/// The file name of `argv[0]` when `comm` fills the kernel's limit and that file name
/// starts with it; `comm` otherwise, so a process that rewrote its arguments keeps it.
/// `comm` keeps its trailing spaces; the result is trimmed.
fn full_name(comm: &str, cmdline: Option<&str>) -> String {
    if !maybe_cut(comm) {
        return comm.trim_end().to_owned();
    }
    // The cut can split a UTF-8 character (decoded lossily as U+FFFD) or end in a space.
    let prefix =
        comm.trim_end_matches(|c: char| c == char::REPLACEMENT_CHARACTER || c.is_whitespace());
    cmdline
        .and_then(|cmdline| cmdline.split('\0').next())
        .and_then(|argv0| argv0.rsplit('/').next())
        .filter(|name| !prefix.is_empty() && name.len() > prefix.len() && name.starts_with(prefix))
        .map_or_else(|| comm.trim_end().to_owned(), str::to_owned)
}

/// Whether the kernel may have cut `comm`, read untrimmed so a cut that ended in a space
/// still fills the limit. Lossy decoding and `status` escapes only add bytes, so a full
/// name never reads shorter than the limit.
const fn maybe_cut(comm: &str) -> bool {
    comm.len() >= COMM_MAX
}

fn read_proc(path: &str) -> Option<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_PROC)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// `Name` and `Tgid` (the process id) from `/proc/<tid>/status`. The name keeps its
/// trailing spaces so [`untruncated`] sees the kernel's length.
fn parse_status(status: &str) -> Option<(String, u32)> {
    let field = |key: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
    };
    let name = field("Name")?;
    let name = name.strip_prefix('\t').unwrap_or_else(|| name.trim_start());
    Some((name.to_owned(), field("Tgid")?.trim().parse().ok()?))
}

/// `PPid` from `/proc/<tid>/status`.
fn parse_ppid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))?
        .trim()
        .parse()
        .ok()
}

/// `[app › ]name (pid P, tid T) · uid U gid G`, or the ids alone when the process is hidden.
fn caller_label(process: Option<Process>, tid: u32, uid: u32, gid: u32) -> String {
    let ids = format!("uid {uid} gid {gid}");
    let clean = |name: &str| -> String {
        name.chars()
            .filter(|&c| !c.is_control() && c != '›')
            .take(MAX_NAME)
            .collect()
    };
    match process {
        None if tid == 0 => format!("pid unavailable · {ids}"),
        None => format!("pid {tid} · {ids}"),
        Some(Process { name, pid, parent }) => {
            let name = match parent.map(|app| clean(&app)) {
                Some(app) if !app.is_empty() => format!("{app} › {}", clean(&name)),
                _ => clean(&name),
            };
            let thread = if pid == tid {
                String::new()
            } else {
                format!(", tid {tid}")
            };
            format!("{name} (pid {pid}{thread}) · {ids}")
        }
    }
}

fn child_path(parent: &str, name: &OsStr) -> Result<String> {
    let name = name.to_str().ok_or_else(Errno::new_not_exist)?;
    Ok(if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    })
}

impl Fs {
    fn new(
        vfs: Arc<Vfs>,
        invalidator: Arc<Invalidator>,
        uid: u32,
        gid: u32,
        stopping: CancellationToken,
    ) -> Self {
        let root: Arc<str> = "/".into();
        Self {
            vfs,
            invalidator,
            uid,
            gid,
            inodes: Arc::new(Mutex::new(Inodes {
                next: ROOT + 1,
                by_ino: HashMap::from([(ROOT, (Arc::clone(&root), 1))]),
                by_path: HashMap::from([(root, ROOT)]),
                owners: HashMap::new(),
            })),
            handles: Arc::new(Mutex::new(HashMap::new())),
            next_fh: AtomicU64::new(1),
            hinted: AtomicBool::new(false),
            live: Mutex::new(HashMap::new()),
            stopping,
            order_span: 0,
            epoch_times: false,
            // The kernel's own default until the mount sets the configured limit.
            max_background: DEFAULT_MAX_BACKGROUND.get(),
        }
    }

    /// Runs `request` so [`Filesystem::interrupt`] or a stopping mount can end it with
    /// `EINTR`.
    async fn interruptible<T>(
        &self,
        req: &Request,
        request: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let token = self.stopping.child_token();
        lock(&self.live).insert(req.unique, (token.clone(), req.pid));
        let _live = Live {
            live: &self.live,
            unique: req.unique,
        };
        tokio::select! {
            biased;
            () = token.cancelled() => Err(libc::EINTR.into()),
            result = request => result,
        }
    }

    fn path(&self, ino: Inode) -> Result<Arc<str>> {
        lock(&self.inodes)
            .path(ino)
            .ok_or_else(Errno::new_not_exist)
    }

    async fn node(&self, path: &str) -> Result<Node> {
        match self.vfs.lookup(path).await {
            Ok(Some(node)) => Ok(node),
            Ok(None) => Err(Errno::new_not_exist()),
            Err(error) => {
                warn!(path, reason = %error, "FUSE lookup failed");
                Err(libc::EIO.into())
            }
        }
    }

    fn handle(&self, fh: u64) -> Result<Handle> {
        lock(&self.handles)
            .get(&fh)
            .cloned()
            .ok_or_else(|| libc::EBADF.into())
    }

    /// Logs one kernel request on [`OPS`]; fields are only built when that is enabled.
    /// `child` is the inode a lookup found.
    #[allow(clippy::too_many_arguments)] // One call per callback; a struct would only rename them.
    fn traced<T>(
        &self,
        req: &Request,
        op: &'static str,
        ino: Inode,
        child: Option<Inode>,
        name: Option<&OsStr>,
        started: Instant,
        result: Result<T>,
    ) -> Result<T> {
        let errno = result.as_ref().err().map_or(0, |e| -libc::c_int::from(*e));
        // Only while a trace window is open, without paths: correlates slow lookups
        // before an open with the read traces.
        self.vfs
            .sessions()
            .fuse_op(op, req.unique, ino, child, started, errno);
        debug!(
            target: OPS,
            op,
            path = %self.describe(ino, name),
            // procfs reads never wait on a disk.
            caller = %caller_label(process(req.pid), req.pid, req.uid, req.gid),
            errno,
            us = started.elapsed().as_micros(),
        );
        result
    }

    /// The path of `ino` (joined with `name`), or the inode when this session never saw it.
    fn describe(&self, ino: Inode, name: Option<&OsStr>) -> String {
        let base = lock(&self.inodes)
            .path(ino)
            .map_or_else(|| format!("<unknown inode {ino}>"), |p| p.to_string());
        match name {
            Some(name) => format!("{}/{}", base.trim_end_matches('/'), name.to_string_lossy()),
            None => base,
        }
    }

    fn insert(&self, handle: Handle) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        lock(&self.handles).insert(fh, handle);
        fh
    }

    /// Who opened a file, for read history. The kernel reports the caller's thread as seen
    /// from the PID namespace that mounted, or 0 when the caller is outside it.
    async fn caller(&self, req: &Request) -> String {
        let tid = req.pid;
        let process = if tid == 0 {
            if !self.hinted.swap(true, Ordering::Relaxed) {
                info!(
                    "FUSE reader runs outside this container's PID namespace (another \
                     container or the host); read history shows its uid/gid only. \
                     Run this container with `pid: host` to see process names"
                );
            }
            None
        } else {
            tokio::task::spawn_blocking(move || process(tid))
                .await
                .ok()
                .flatten()
        };
        caller_label(process, tid, req.uid, req.gid)
    }

    async fn delete(&self, req: &Request, parent: Inode, name: &OsStr, is_dir: bool) -> Result<()> {
        let path = child_path(&self.path(parent)?, name)?;
        let node = self.node(&path).await?;
        if !matches!(node, Node::Item(_)) {
            return if self.vfs.delete_link(&node).await {
                Ok(())
            } else {
                Err(libc::EROFS.into())
            };
        }
        if !self.vfs.can_remove() {
            return Err(libc::EROFS.into());
        }
        match (is_dir, node.kind() == Kind::Dir) {
            (false, true) => return Err(libc::EISDIR.into()),
            (true, false) => return Err(libc::ENOTDIR.into()),
            _ => {}
        }
        let client = self.caller(req).await;
        match self.vfs.remove(&node, false, Delivery::Fuse, &client).await {
            Ok(Removal::Removed) => Ok(()),
            Ok(Removal::NotFound) => Err(libc::ENOENT.into()),
            Ok(Removal::ReadOnly) => Err(libc::EROFS.into()),
            Ok(Removal::Refused(reason)) => {
                debug!(%path, %client, reason, "refused a FUSE delete");
                Err(libc::EACCES.into())
            }
            Ok(Removal::NotEmpty) => {
                debug!(
                    %path,
                    %client,
                    reason = "folder is not empty",
                    "refused a FUSE delete"
                );
                Err(libc::ENOTEMPTY.into())
            }
            Ok(Removal::NotReady) => {
                debug!(
                    %path,
                    %client,
                    reason = "which categories the Arrs use is not known yet",
                    "refused a FUSE delete"
                );
                Err(libc::EAGAIN.into())
            }
            Ok(Removal::Busy) => {
                debug!(
                    %path,
                    %client,
                    reason = "the file is being read",
                    "refused a FUSE delete"
                );
                Err(libc::EBUSY.into())
            }
            Err(error) => {
                warn!(%path, %client, reason = %error, "FUSE delete failed");
                Err(libc::EIO.into())
            }
        }
    }

    fn directory_reply(
        &self,
        entries: impl Stream<Item = Result<DirectoryEntryPlus>>,
    ) -> ReplyDirectoryPlus<impl Stream<Item = Result<DirectoryEntryPlus>>> {
        // The session pulls entries outside `guarded`. A panic ends the listing with EIO.
        let entries = AssertUnwindSafe(entries).catch_unwind().map(|entry| {
            entry.unwrap_or_else(|_| {
                error!(op = "readdirplus", "FUSE request panicked; replying EIO");
                Err(libc::EIO.into())
            })
        });
        ReplyDirectoryPlus::new(entries).on_unsent(|inodes| {
            let mut table = lock(&self.inodes);
            // Each omitted entry had its own lookup, even for repeated inodes.
            for ino in inodes {
                table.forget(ino, 1);
            }
        })
    }

    fn attr(&self, ino: Inode, node: &Node) -> FileAttr {
        if let Node::Item(item) | Node::IdFile(item) | Node::LegacyFile(item) = node
            && node.kind() == Kind::File
            && let Some(fence) = self.vfs.coordinated_fence(item)
        {
            let mut inodes = lock(&self.inodes);
            if inodes.by_ino.contains_key(&ino) {
                inodes.owners.insert(ino, fence);
            }
        }
        let (kind, perm, nlink) = match node.kind() {
            // Owner- and group-writable so the kernel lets apps delete links in it.
            Kind::Dir if matches!(node, Node::Links(Some(_))) => (FileType::Directory, 0o775, 2),
            // With file manager deletes on, categories and download folders under `/content` are
            // writable so the kernel forwards `unlink` and `rmdir`; `/content` stays `0o555`
            // so categories cannot be removed.
            Kind::Dir
                if self.vfs.can_remove()
                    && matches!(node, Node::Item(item) if item.path.starts_with("/content/")) =>
            {
                (FileType::Directory, 0o775, 2)
            }
            Kind::Dir => (FileType::Directory, 0o555, 2),
            // Writable mode so .NET apps (Arr) never see ReadOnly and chmod before a move.
            Kind::File => (FileType::RegularFile, 0o644, 1),
            Kind::Symlink => (FileType::Symlink, 0o777, 1),
        };
        let size = node.size();
        let time = (UNIX_EPOCH
            + Duration::from_millis(u64::try_from(modified(node, self.epoch_times)).unwrap_or(0)))
        .into();
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            // glibc sizes getdents64 from this hint. A smaller buffer saves work on
            // small directories and still fits 512 short names in one READDIRPLUS reply.
            blksize: if kind == FileType::Directory {
                128 * 1024
            } else {
                BLOCK_SIZE
            },
        }
    }
}

#[allow(clippy::unused_async_trait_impl)] // The trait is async; sync bodies read clearer than `ready()`.
impl Filesystem for Fs {
    async fn ready(&self, notify: infinidysk_fuse::notify::Notify) {
        let mounted = self.invalidator.ready(
            notify,
            Arc::clone(&self.inodes),
            Arc::clone(&self.handles),
            self.stopping.clone(),
        );
        // Subscribed before the first request, so no open file can miss its revocation.
        if let Some(revocations) = self.vfs.revocations() {
            tokio::spawn(mounted.follow(revocations));
        }
    }
    async fn init(&self, _req: Request) -> Result<ReplyInit> {
        // Writes always fail, so the write size is moot; any valid value will do.
        let mut reply = ReplyInit::new(NonZeroU32::MIN.saturating_add(128 * 1024 - 1));
        // The kernel takes the limits from INIT, so they hold from the first read and
        // need no writable fusectl. Without CAP_SYS_ADMIN it caps them at the
        // `fuse.max_user_bgreq` and `fuse.max_user_congthresh` module parameters, the same
        // caps a fusectl write gets.
        if let Some(max_background) = NonZeroU16::new(self.max_background) {
            reply.max_background = Some(max_background);
            reply.congestion_threshold = Some(congestion_threshold(max_background));
        }
        Ok(reply)
    }

    async fn destroy(&self, _req: Request) {
        self.invalidator.stopped(&self.inodes);
        let open_handles = lock(&self.handles).len();
        info!(open_handles, "FUSE session closed");
    }

    async fn lookup(&self, req: Request, parent: Inode, name: &OsStr) -> Result<ReplyEntry> {
        let started = Instant::now();
        let _pending = self
            .vfs
            .sessions()
            .begin_op("lookup", req.unique, parent, started);
        let result = guarded("lookup", async {
            let path = child_path(&self.path(parent)?, name)?;
            let node = self.node(&path).await?;
            let ino = lock(&self.inodes).remember(&path);
            let (entry_ttl, attr_ttl) = ttls(&node);
            Ok(ReplyEntry::new(entry_ttl, attr_ttl, self.attr(ino, &node)))
        })
        .await;
        let child = result.as_ref().ok().map(|e| e.attr.ino);
        self.traced(&req, "lookup", parent, child, Some(name), started, result)
    }

    async fn forget(&self, _req: Request, inode: Inode, nlookup: u64) {
        lock(&self.inodes).forget(inode, nlookup);
    }

    async fn batch_forget(&self, _req: Request, inodes: &[(Inode, u64)]) {
        let mut table = lock(&self.inodes);
        for &(inode, nlookup) in inodes {
            table.forget(inode, nlookup);
        }
    }

    async fn getattr(
        &self,
        req: Request,
        inode: Inode,
        fh: Option<u64>,
        _flags: u32,
    ) -> Result<ReplyAttr> {
        let started = Instant::now();
        let _pending = self
            .vfs
            .sessions()
            .begin_op("getattr", req.unique, inode, started);
        let result = guarded("getattr", async {
            // A buffered read refreshes expired attributes through here, naming its handle.
            // Answer from the handle so reads never wait on, or fail with, the database.
            if let Some(fh) = fh
                && let Handle::File(_, attr) = self.handle(fh)?
            {
                return Ok(ReplyAttr::new(ATTR_TTL, attr));
            }
            let node = self.node(&self.path(inode)?).await?;
            Ok(ReplyAttr::new(ttls(&node).1, self.attr(inode, &node)))
        })
        .await;
        self.traced(&req, "getattr", inode, None, None, started, result)
    }

    async fn readlink(&self, req: Request, inode: Inode) -> Result<ReplyData> {
        let started = Instant::now();
        let _pending = self
            .vfs
            .sessions()
            .begin_op("readlink", req.unique, inode, started);
        let result = guarded("readlink", async {
            match self.node(&self.path(inode)?).await? {
                Node::Link { target, .. } => Ok(ReplyData::new(target.into())),
                _ => Err(libc::EINVAL.into()),
            }
        })
        .await;
        self.traced(&req, "readlink", inode, None, None, started, result)
    }

    async fn unlink(&self, req: Request, parent: Inode, name: &OsStr) -> Result<()> {
        let started = Instant::now();
        let result = guarded("unlink", self.delete(&req, parent, name, false)).await;
        self.traced(&req, "unlink", parent, None, Some(name), started, result)
    }

    async fn rmdir(&self, req: Request, parent: Inode, name: &OsStr) -> Result<()> {
        let started = Instant::now();
        let result = guarded("rmdir", self.delete(&req, parent, name, true)).await;
        self.traced(&req, "rmdir", parent, None, Some(name), started, result)
    }

    /// Mode, owner and time changes are accepted and ignored, as apps treat them as
    /// best effort after an import; resizing would change content.
    async fn setattr(
        &self,
        _req: Request,
        inode: Inode,
        _fh: Option<u64>,
        set_attr: SetAttr,
    ) -> Result<ReplyAttr> {
        if set_attr.size.is_some() {
            return Err(libc::EROFS.into());
        }
        guarded("setattr", async {
            let node = self.node(&self.path(inode)?).await?;
            Ok(ReplyAttr::new(ttls(&node).1, self.attr(inode, &node)))
        })
        .await
    }

    async fn symlink(
        &self,
        _req: Request,
        _parent: Inode,
        _name: &OsStr,
        _link: &OsStr,
    ) -> Result<ReplyEntry> {
        Err(libc::EROFS.into())
    }

    async fn mknod(
        &self,
        _req: Request,
        _parent: Inode,
        _name: &OsStr,
        _mode: u32,
        _rdev: u32,
        _umask: u32,
    ) -> Result<ReplyEntry> {
        Err(libc::EROFS.into())
    }

    async fn mkdir(
        &self,
        _req: Request,
        _parent: Inode,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
    ) -> Result<ReplyEntry> {
        Err(libc::EROFS.into())
    }

    async fn rename(
        &self,
        _req: Request,
        _parent: Inode,
        _name: &OsStr,
        _new_parent: Inode,
        _new_name: &OsStr,
    ) -> Result<()> {
        Err(libc::EROFS.into())
    }

    async fn link(
        &self,
        _req: Request,
        _inode: Inode,
        _new_parent: Inode,
        _new_name: &OsStr,
    ) -> Result<ReplyEntry> {
        Err(libc::EROFS.into())
    }

    async fn open(&self, req: Request, inode: Inode, flags: u32) -> Result<ReplyOpen> {
        let started = Instant::now();
        let _pending = self
            .vfs
            .sessions()
            .begin_op("open", req.unique, inode, started);
        let open = async {
            if flags & libc::O_ACCMODE.cast_unsigned() != libc::O_RDONLY.cast_unsigned() {
                return Err(libc::EROFS.into());
            }
            let path = self.path(inode)?;
            let node = self.node(&path).await?;
            if node.kind() == Kind::Dir {
                return Err(Errno::new_is_dir());
            }
            let attr = self.attr(inode, &node);
            let fence = match &node {
                Node::Item(item) | Node::IdFile(item) | Node::LegacyFile(item) => {
                    self.vfs.coordinated_fence(item)
                }
                _ => None,
            };
            let origin = Origin {
                delivery: Delivery::Fuse,
                client: self.caller(&req).await,
                player: None,
            };
            let file = match self.vfs.open(&node, origin).await {
                Ok(Some(reader)) => OpenFile {
                    path,
                    fence,
                    account: reader.session().and_then(|s| Some(s.hosted?.account)),
                    overlapped: AtomicBool::new(false),
                    session: reader.session().cloned(),
                    reader: tokio::sync::Mutex::new(Some(reader)),
                    pos: AtomicU64::new(0),
                    waiting: Mutex::new(Vec::new()),
                    order_span: self.order_span,
                    moved: Notify::new(),
                    read_failures: AtomicU64::new(0),
                },
                Ok(None) => return Err(Errno::new_not_exist()),
                Err(error) => {
                    if error.is_account_suspended() {
                        // The account's status says so once, for all of its files.
                        debug!(path = &*path, reason = %error, "FUSE open refused");
                    } else {
                        warn!(path = &*path, reason = %error, "FUSE open failed");
                    }
                    return Err(libc::EIO.into());
                }
            };
            // The kernel must hold no bytes of a hosted file that outlive access to its
            // account. Direct reads leave none behind, and one that waits takes none of the
            // background requests that read-ahead of other files needs.
            let flags = match file.account {
                Some(_) => FOPEN_DIRECT_IO,
                None => FOPEN_KEEP_CACHE,
            };
            let session = file.session.clone();
            let fh = self.insert(Handle::File(Arc::new(file), attr));
            if let Some(session) = session {
                session.opened(req.unique, fh, inode, started);
            }
            Ok(ReplyOpen::new(fh, flags))
        };
        let result = guarded("open", self.interruptible(&req, open)).await;
        self.traced(&req, "open", inode, None, None, started, result)
    }

    async fn read(
        &self,
        req: Request,
        _inode: Inode,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> Result<ReplyData> {
        let started = Instant::now();
        let Handle::File(file, _) = self.handle(fh)? else {
            return Err(Errno::new_is_dir());
        };
        let read = async {
            file.read(req.unique, offset, size, started)
                .await
                .map_err(|error| {
                    if infinidysk_vfs::Error::is_suspended_read(&error) {
                        // The account's status says so once, for all of its files.
                        debug!(path = &*file.path, offset, reason = %error, "FUSE read refused");
                        return Errno::from(libc::EIO);
                    }
                    let earlier = file.read_failures.fetch_add(1, Ordering::Relaxed);
                    if earlier == 0 {
                        warn!(path = &*file.path, offset, reason = %error, "FUSE read failed; repeats on this open file log at debug");
                    } else {
                        debug!(path = &*file.path, offset, earlier, reason = %error, "FUSE read failed again");
                    }
                    Errno::from(libc::EIO)
                })
        };
        let result = guarded("read", self.interruptible(&req, read)).await;
        // Reads waiting their turn recheck however this one ended.
        file.moved.notify_waiters();
        let reply = result?;
        trace!(target: OPS, op = "read", path = &*file.path, offset, bytes = reply.data.len(), us = started.elapsed().as_micros());
        Ok(reply)
    }

    /// Ends a read or open of a dying caller with `EINTR`. Anything else, including a
    /// request not seen yet, goes back to the kernel with `EAGAIN`, which resends it: a
    /// later fatal signal still gets through.
    async fn interrupt(&self, _req: Request, unique: u64) -> Result<()> {
        for recheck in [false, true] {
            if recheck {
                tokio::time::sleep(INTERRUPT_RECHECK).await;
            }
            let Some((token, tid)) = lock(&self.live).get(&unique).cloned() else {
                continue;
            };
            // tid 0: a caller in another PID namespace, which `/proc` cannot show.
            if tid != 0 && read_proc(&format!("/proc/{tid}/status")).is_some_and(|s| dying(&s)) {
                debug!(target: OPS, op = "interrupt", unique, tid, "cancelled the request of a dying caller");
                token.cancel();
                return Ok(());
            }
        }
        Err(libc::EAGAIN.into())
    }

    async fn release(
        &self,
        req: Request,
        inode: Inode,
        fh: u64,
        _flags: u32,
        _lock_owner: u64,
        _flush: bool,
    ) -> Result<()> {
        let started = Instant::now();
        lock(&self.handles).remove(&fh);
        self.traced(&req, "release", inode, None, None, started, Ok(()))
    }

    async fn statfs(&self, _req: Request, _inode: Inode) -> Result<ReplyStatFs> {
        let mut reply = ReplyStatFs::new();
        reply.bsize = BLOCK_SIZE;
        reply.frsize = BLOCK_SIZE;
        Ok(reply)
    }

    async fn opendir(&self, req: Request, inode: Inode, _flags: u32) -> Result<ReplyOpen> {
        let started = Instant::now();
        let _pending = self
            .vfs
            .sessions()
            .begin_op("opendir", req.unique, inode, started);
        let result = guarded("opendir", async {
            let path = self.path(inode)?;
            let node = self.node(&path).await?;
            if node.kind() != Kind::Dir {
                return Err(Errno::new_is_not_dir());
            }
            let entries = self.vfs.list(&node).await.map_err(|error| {
                warn!(path = &*path, reason = %error, "FUSE listing failed");
                Errno::from(libc::EIO)
            })?;
            Ok(ReplyOpen::new(self.insert(Handle::Dir(entries.into())), 0))
        })
        .await;
        self.traced(&req, "opendir", inode, None, None, started, result)
    }

    async fn releasedir(&self, _req: Request, _inode: Inode, fh: u64, _flags: u32) -> Result<()> {
        lock(&self.handles).remove(&fh);
        Ok(())
    }

    async fn readdirplus(
        &self,
        _req: Request,
        parent: Inode,
        fh: u64,
        offset: u64,
        _lock_owner: u64,
    ) -> Result<ReplyDirectoryPlus<impl Stream<Item = Result<DirectoryEntryPlus>> + Send + '_>>
    {
        let Handle::Dir(entries) = self.handle(fh)? else {
            return Err(Errno::new_is_not_dir());
        };
        let parent = self.path(parent)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        debug!(target: OPS, op = "readdirplus", path = &*parent, offset, entries = entries.len().saturating_sub(start));
        // The stream is pulled lazily, so only entries the reply reaches count a lookup.
        let entries = (start..entries.len()).map(move |i| {
            let node = &entries[i];
            let name = OsString::from(node.name());
            let path = child_path(&parent, &name)?;
            // ponytail: a panic between remember and yield retains that inode until unmount.
            // A per-entry guard could roll it back before on_unsent handles the yielded entries.
            let ino = lock(&self.inodes).remember(&path);
            let attr = self.attr(ino, node);
            let (entry_ttl, attr_ttl) = ttls(node);
            Ok(DirectoryEntryPlus {
                inode: ino,
                generation: 0,
                kind: attr.kind,
                attr,
                name,
                offset: u64::try_from(i + 1).unwrap_or(u64::MAX),
                entry_ttl,
                attr_ttl,
            })
        });
        Ok(self.directory_reply(stream::iter(entries)))
    }
}

/// Entry and attribute TTLs; a fixed directory's children still use the short ones.
const fn ttls(node: &Node) -> (Duration, Duration) {
    match node {
        Node::Root | Node::Readme | Node::Shard(_) | Node::Nzbs | Node::Links(None) => {
            (FIXED_TTL, FIXED_TTL)
        }
        _ => (ENTRY_TTL, ATTR_TTL),
    }
}

// ponytail: mutable entries rely on the 1 s TTL, not kernel cache invalidation.
// If stale listings become a problem, retain the notifier from `Filesystem::ready`
// and invalidate entries after imports/deletions in session-scoped background work,
// outside request handlers and locks.

/// Unix milliseconds for `node`'s times; `epoch` zeroes media files and leaves the rest.
fn modified(node: &Node, epoch: bool) -> i64 {
    let media = matches!(node, Node::Item(_) | Node::IdFile(_) | Node::LegacyFile(_))
        && node.kind() == Kind::File;
    if epoch && media { 0 } else { node.modified() }
}

#[cfg(test)]
#[path = "../../vfs/tests/common/hosted.rs"]
mod library;

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_cloned_read_reply_keeps_publication_waiting_until_its_bytes_are_released() {
        use infinidysk_core::ItemId;
        use infinidysk_db::Db;
        use infinidysk_nntp::Client;
        use infinidysk_stream::Budget;
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let vfs = Vfs::new(
            db.clone(),
            Arc::new(Client::new([])),
            Budget::new(16_384),
            0,
            "/mnt",
        );
        let item = ItemId::new();
        let fence = vfs.read_fence(item);
        let open = async |fence| OpenFile {
            path: "source.bin".into(),
            fence: Some(fence),
            reader: tokio::sync::Mutex::new(Some(in_memory("read bytes".to_owned()).await)),
            pos: AtomicU64::new(0),
            waiting: Mutex::new(Vec::new()),
            order_span: 1 << 20,
            account: None,
            overlapped: AtomicBool::new(false),
            moved: Notify::new(),
            session: None,
            read_failures: AtomicU64::new(0),
        };
        let file = open(fence.clone()).await;
        let writing = fence.write().await;
        let mut waiting = Box::pin(file.read(1, 0, 10, Instant::now()));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err(),
            "a read waits for the publication, it does not fail"
        );
        drop(writing);
        drop(waiting.await.unwrap());
        let reply = file.read(2, 0, 10, Instant::now()).await.unwrap();
        let clone = reply.data.clone();
        let slice = clone.slice(1..5);
        drop(reply);
        drop(clone);
        drop(file);
        drop(fence);
        let publisher = vfs.read_fence(item);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), publisher.write())
                .await
                .is_err()
        );
        assert_eq!(slice.as_ref(), b"ead ");
        drop(slice);
        let write = tokio::time::timeout(Duration::from_secs(1), publisher.write())
            .await
            .unwrap();
        drop(write);
        let file = open(publisher.clone()).await;
        *file.reader.lock().await = None;
        assert!(file.read(3, 0, 10, Instant::now()).await.is_err());
        let write = tokio::time::timeout(Duration::from_secs(1), publisher.write())
            .await
            .unwrap();
        drop(write);
        db.close().await;
    }
    use super::*;

    pub(crate) async fn test_fs() -> Fs {
        Fs::new(
            Arc::new(Vfs::new(
                infinidysk_db::Db::connect("sqlite::memory:").await.unwrap(),
                Arc::new(infinidysk_nntp::Client::new([])),
                infinidysk_stream::Budget::new(1 << 20),
                1 << 20,
                "/mnt",
            )),
            Arc::new(Invalidator::default()),
            0,
            0,
            CancellationToken::new(),
        )
    }

    #[tokio::test]
    async fn readdirplus_gives_back_the_lookup_of_an_entry_it_did_not_send() {
        let fs = test_fs().await;
        let shards = ["a", "b", "c"].map(|name| Node::Shard(name.to_owned()));
        let fh = fs.insert(Handle::Dir(shards.into()));
        let count = |name: &str| {
            let table = lock(&fs.inodes);
            let lookups = table
                .by_path
                .get(name)
                .and_then(|ino| table.by_ino.get(ino))
                .map(|(_, n)| *n);
            drop(table);
            lookups
        };

        // A full reply: infinidysk-fuse packs two entries, pulls the third, then drops the stream.
        let reply = fs
            .readdirplus(Request::default(), ROOT, fh, 0, 0)
            .await
            .unwrap();
        let mut entries = Box::pin(reply.entries);
        entries.next().await.unwrap().unwrap();
        let cookie = entries.next().await.unwrap().unwrap().offset;
        entries.next().await.unwrap().unwrap();
        drop(entries);
        assert_eq!(count("/a"), Some(1));
        assert_eq!(count("/b"), Some(1));
        assert_eq!(count("/c"), None);

        // Resume from the last packed entry. The remaining entry fits this time.
        let reply = fs
            .readdirplus(Request::default(), ROOT, fh, cookie, 0)
            .await
            .unwrap();
        let mut entries = Box::pin(reply.entries);
        let last = entries.next().await.unwrap().unwrap();
        assert_eq!(last.name, "c");
        assert!(entries.next().await.is_none());
        drop(entries);
        assert_eq!(count("/c"), Some(1));

        // A later listing fails after taking two more lookups of this same inode.
        let repeated = (0..2).map(|_| {
            assert_eq!(lock(&fs.inodes).remember("/c"), last.attr.ino);
            Ok(last.clone())
        });
        let reply = fs.directory_reply(stream::iter(repeated.chain([Err(libc::EIO.into())])));
        let mut entries = Box::pin(reply.entries);
        entries.next().await.unwrap().unwrap();
        entries.next().await.unwrap().unwrap();
        assert_eq!(entries.next().await.unwrap().unwrap_err(), libc::EIO.into());
        drop(entries);
        assert_eq!(count("/c"), Some(1));
    }

    #[tokio::test]
    async fn init_and_batch_forget_preserve_limits_and_live_lookups() {
        let mut fs = test_fs().await;
        fs.max_background = 64;
        let reply = fs.init(Request::default()).await.unwrap();
        assert_eq!(reply.max_write.get(), 128 * 1024);
        assert_eq!(reply.max_background, NonZeroU16::new(64));
        assert_eq!(reply.congestion_threshold, NonZeroU16::new(48));
        fs.max_background = 1;
        let reply = fs.init(Request::default()).await.unwrap();
        assert_eq!(reply.max_background, NonZeroU16::new(1));
        assert_eq!(
            reply.congestion_threshold,
            NonZeroU16::new(1),
            "Linux ignores 0 and keeps 9"
        );
        fs.max_background = 0;
        let reply = fs.init(Request::default()).await.unwrap();
        assert_eq!(reply.max_background, None);
        assert_eq!(reply.congestion_threshold, None);

        let (retained, forgotten) = {
            let mut table = lock(&fs.inodes);
            let retained = table.remember("/retained");
            assert_eq!(table.remember("/retained"), retained);
            (retained, table.remember("/forgotten"))
        };
        fs.batch_forget(
            Request::default(),
            &[(retained, 1), (forgotten, 1), (ROOT, u64::MAX)],
        )
        .await;
        {
            let table = lock(&fs.inodes);
            assert_eq!(table.path(retained).as_deref(), Some("/retained"));
            assert_eq!(table.path(forgotten), None);
            assert_eq!(table.path(ROOT).as_deref(), Some("/"));
        }
        fs.batch_forget(Request::default(), &[(retained, 1)]).await;
        let table = lock(&fs.inodes);
        assert_eq!(table.path(retained), None);
        assert!(!table.by_path.contains_key("/retained"));
        assert!(!table.by_path.contains_key("/forgotten"));
        drop(table);
    }

    #[tokio::test]
    async fn unmount_retries_busy_until_detached_or_budget_expires() {
        let busy = || std::io::Error::from_raw_os_error(libc::EBUSY);

        // Transient EBUSY retries on the same handle and reports busy only once.
        let mut remaining_busy: usize = 2;
        let mut first_busy: usize = 0;
        let attempts = tokio::time::timeout(
            Duration::from_secs(1),
            unmount_with_retry(
                &mut remaining_busy,
                Duration::from_secs(1),
                Duration::from_millis(1),
                |left| {
                    Box::pin(async move {
                        if *left > 0 {
                            *left -= 1;
                            Err(busy())
                        } else {
                            Ok(())
                        }
                    })
                },
                |error| {
                    assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
                    first_busy += 1;
                },
            ),
        )
        .await
        .expect("transient EBUSY finishes quickly")
        .expect("retry succeeds once busy clears");
        assert_eq!(attempts, 3);
        assert_eq!(first_busy, 1);

        // Persistent EBUSY stops once the budget expires.
        let mut calls: usize = 0;
        let mut first_busy: usize = 0;
        let (error, attempts) = tokio::time::timeout(
            Duration::from_secs(1),
            unmount_with_retry(
                &mut calls,
                Duration::from_millis(25),
                Duration::from_millis(5),
                |count| {
                    Box::pin(async move {
                        *count += 1;
                        Err(busy())
                    })
                },
                |_| first_busy += 1,
            ),
        )
        .await
        .expect("persistent EBUSY respects budget")
        .expect_err("persistent EBUSY returns an error");
        assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
        assert_eq!(attempts, calls);
        assert!(attempts >= 2, "must retry before giving up");
        assert_eq!(first_busy, 1);

        // Non-EBUSY errors stop immediately without retrying.
        let mut calls: usize = 0;
        let mut first_busy: usize = 0;
        let (error, attempts) = tokio::time::timeout(
            Duration::from_millis(200),
            unmount_with_retry(
                &mut calls,
                Duration::from_secs(5),
                Duration::from_secs(1),
                |count| {
                    Box::pin(async move {
                        *count += 1;
                        Err(std::io::Error::from_raw_os_error(libc::EPERM))
                    })
                },
                |_| first_busy += 1,
            ),
        )
        .await
        .expect("non-EBUSY fails without waiting for retry interval")
        .expect_err("non-EBUSY returns an error");
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        assert_eq!(attempts, 1);
        assert_eq!(calls, 1);
        assert_eq!(first_busy, 0);
    }

    #[tokio::test]
    async fn only_directories_advertise_smaller_reads() {
        use infinidysk_core::ItemKind;
        use infinidysk_db::Item;

        let fs = test_fs().await;
        let Node::Item(parent) = fs.vfs.lookup("/content").await.unwrap().unwrap() else {
            panic!("expected the content directory");
        };
        let item = Item::child(&parent, "file", ItemKind::NzbFile).unwrap();
        let link = Node::Link {
            item: item.clone(),
            target: item.path.clone(),
        };

        assert_eq!(fs.attr(ROOT, &Node::Root).blksize, 128 * 1024);
        assert_eq!(fs.attr(2, &Node::Item(parent)).blksize, 128 * 1024);
        assert_eq!(fs.attr(3, &Node::Item(item)).blksize, 1 << 20);
        assert_eq!(fs.attr(4, &link).blksize, 1 << 20);
    }

    #[tokio::test]
    async fn lookup_sets_separate_name_and_attribute_timeouts() {
        let fs = test_fs().await;
        for (name, ttls) in [
            ("content", (ENTRY_TTL, ATTR_TTL)),
            ("README", (FIXED_TTL, FIXED_TTL)),
        ] {
            let entry = fs
                .lookup(Request::default(), ROOT, OsStr::new(name))
                .await
                .unwrap();
            assert_eq!((entry.entry_ttl, entry.attr_ttl), ttls, "{name}");
        }
    }

    #[test]
    fn epoch_times_zero_media_files_only() {
        use infinidysk_core::ItemKind;
        use infinidysk_db::{HealthState, Item};
        let item = |kind| Item {
            id: infinidysk_core::ItemId::new(),
            parent: None,
            name: "x".into(),
            path: "/content/x".into(),
            kind,
            size: Some(1),
            meta_blob: None,
            nzb_blob: None,
            created_at: 1_785_506_487_481,
            release_date: None,
            health_state: HealthState::Unchecked,
            encrypted: false,
        };
        let real = 1_785_506_487_000;
        for kind in [ItemKind::NzbFile, ItemKind::Multipart] {
            for node in [Node::Item(item(kind)), Node::IdFile(item(kind))] {
                assert_eq!(modified(&node, false), real);
                assert_eq!(modified(&node, true), 0);
            }
        }
        let dir = Node::Item(item(ItemKind::Directory));
        let link = Node::Link {
            item: item(ItemKind::NzbFile),
            target: "/x".into(),
        };
        for node in [dir, link, Node::Readme] {
            assert_eq!(modified(&node, true), node.modified());
        }
    }

    #[test]
    fn mount_visibility_follows_the_deepest_holding_mount() {
        let info = "22 1 0:21 / / rw shared:1 - overlay overlay rw\n\
                    30 22 8:1 /mnt /mnt rw - ext4 /dev/sda1 rw\n\
                    31 22 8:1 /data /my\\040media rw shared:7 - ext4 /dev/sda1 rw\n";
        assert_eq!(shared(info, Path::new("/mnt/remote/x")), Some(false));
        assert_eq!(shared(info, Path::new("/my media/x")), Some(true));
        assert_eq!(shared(info, Path::new("/mntx")), Some(true));
    }

    #[test]
    fn containers_are_told_apart_by_their_signals() {
        let k8s = Some(OsStr::new("10.43.0.1"));
        let image = Some(OsStr::new("1"));
        let empty = Some(OsStr::new(""));
        let lxc: Option<&[u8]> = Some(b"PATH=/usr/bin\0container=lxc\0HOME=/\0");

        assert_eq!(container(None, false, None, None), None);
        assert_eq!(container(empty, false, None, empty), None);
        assert_eq!(
            container(None, false, Some(b"PATH=/usr/bin\0HOME=/\0"), None),
            None
        );
        assert_eq!(container(None, false, lxc, None), Some(Container::System));
        assert_eq!(
            container(None, false, Some(b"container=lxc-libvirt"), None),
            Some(Container::System)
        );
        assert_eq!(
            container(None, false, Some(b"container=systemd-nspawn"), empty),
            Some(Container::System)
        );
        assert_eq!(
            container(None, false, Some(b"container=unknown"), None),
            Some(Container::Other)
        );
        assert_eq!(container(None, false, None, image), Some(Container::Other));
        assert_eq!(container(None, false, lxc, image), Some(Container::Other));
        assert_eq!(container(None, true, None, None), Some(Container::Docker));
        assert_eq!(container(None, true, lxc, image), Some(Container::Docker));
        // Kubernetes on a Docker runtime still needs the Kubernetes remedy.
        assert_eq!(
            container(k8s, false, None, None),
            Some(Container::Kubernetes)
        );
        assert_eq!(
            container(k8s, true, lxc, image),
            Some(Container::Kubernetes)
        );
    }

    #[test]
    fn a_malformed_init_environ_is_no_container() {
        for environ in [
            &b""[..],
            b"\0\0\0",
            b"\xff\xfe\x00container",
            b"container=\0",
            b"xcontainer=lxc\0",
            b"PATH=/bin container=lxc",
        ] {
            assert_eq!(
                container(None, false, Some(environ), None),
                None,
                "{environ:?}"
            );
        }
    }

    #[test]
    fn bind_of_a_category_aliases_the_export_even_without_a_shared_parent() {
        let table = "1 0 0:1 / / rw - overlay overlay rw\n\
                     2 1 8:1 /data /source ro - ext4 /dev/sda1 ro\n\
                     3 1 8:1 /data/export\\040dir/category /copy/category rw - ext4 /dev/sda1 rw\n\
                     4 1 8:1 /data/export\\040dir2 /sibling rw - ext4 /dev/sda1 rw\n\
                     5 1 8:2 /data/export\\040dir /other rw - ext4 /dev/sdb1 rw\n";
        let export = Path::new("/source/export dir");
        for alias in ["/copy/category", "/copy/category/sub", "/copy"] {
            assert!(trees_overlap(table, export, Path::new(alias), false).unwrap());
        }
        for copy in ["/sibling", "/other"] {
            assert!(!trees_overlap(table, export, Path::new(copy), false).unwrap());
        }
        assert!(trees_overlap("", export, Path::new("/copy"), false).is_err());
    }

    #[test]
    fn container_export_requires_its_own_read_only_mount() {
        let table = "1 0 0:1 / / ro - overlay overlay ro\n\
                     2 1 8:1 /data /export ro,nosuid - ext4 /dev/sda1 rw\n\
                     3 1 8:1 /data/category /copy/category rw - ext4 /dev/sda1 rw\n\
                     4 1 8:1 /data /writable rw - ext4 /dev/sda1 rw\n";
        let copy = Path::new("/copy");
        for path in ["/mnt", "/writable", "/export/category"] {
            assert!(trees_overlap(table, Path::new(path), copy, true).is_err());
        }
        let export = Path::new("/export");
        assert!(trees_overlap(table, export, copy, true).unwrap());
        assert!(!trees_overlap(table, export, Path::new("/independent"), true).unwrap());
        assert!(!trees_overlap(table, Path::new("/mnt"), copy, false).unwrap());
    }

    #[test]
    fn only_a_private_mount_in_a_container_needs_a_remedy() {
        let private = "22 1 0:21 / / rw - overlay overlay rw\n\
                       30 22 8:1 /mnt /mnt rw - ext4 /dev/sda1 rw\n";
        let bidirectional = "22 1 0:21 / / rw - overlay overlay rw\n\
                             30 22 8:1 /mnt /mnt rw shared:3 - ext4 /dev/sda1 rw\n";
        let dir = Path::new("/mnt/infinidysk");
        let k8s = container(Some(OsStr::new("10.43.0.1")), false, None, None).unwrap();
        let remedy = private_remedy(k8s, private, dir).unwrap();
        assert!(
            remedy.contains("`mountPropagation: Bidirectional`"),
            "{remedy}"
        );
        assert!(
            remedy.contains("`securityContext.privileged: true`"),
            "{remedy}"
        );
        assert!(!remedy.contains(":rshared"), "{remedy}");
        assert_eq!(private_remedy(k8s, bidirectional, dir), None);
        // Unknown propagation: no mount holds the path, or mountinfo was empty.
        assert_eq!(private_remedy(k8s, "", dir), None);
        assert_eq!(private_remedy(k8s, "garbage\n", dir), None);

        let docker = container(None, true, None, None).unwrap();
        assert_eq!(
            private_remedy(docker, private, dir),
            Some(
                "bind its parent directory with `:rshared` (e.g. `/mnt:/mnt:rshared`) so the \
                 host and other containers see it"
            )
        );
        assert_eq!(private_remedy(docker, bidirectional, dir), None);

        let lxc = container(None, false, Some(b"container=lxc\0"), None).unwrap();
        let remedy = private_remedy(lxc, private, dir).unwrap();
        assert!(remedy.contains(":rshared") && remedy.contains("mountPropagation: Bidirectional"));
    }

    #[test]
    fn callers_are_named_by_process_or_by_ids() {
        let status =
            "Name:\tPlex Transcoder\nUmask:\t0022\nState:\tS (sleeping)\nTgid:\t412\nPid:\t419\n";
        assert_eq!(parse_status(status), Some(("Plex Transcoder".into(), 412)));
        assert_eq!(parse_status("Name:\tx\n"), None);
        assert_eq!(
            parse_status("Name:\tMedia Server   \nTgid:\t7\n"),
            Some(("Media Server   ".into(), 7)),
            "trailing spaces stay for the length check"
        );
        assert_eq!(
            caller_label(Some(named("player\u{1b}[31m", 412, None)), 419, 1000, 100),
            "player[31m (pid 412, tid 419) \u{b7} uid 1000 gid 100"
        );
        assert_eq!(
            caller_label(Some(named("player", 412, None)), 412, 0, 0),
            "player (pid 412) \u{b7} uid 0 gid 0"
        );
        assert_eq!(caller_label(None, 77, 1, 2), "pid 77 \u{b7} uid 1 gid 2");
        assert_eq!(
            caller_label(None, 0, 1, 2),
            "pid unavailable \u{b7} uid 1 gid 2"
        );
        let me = std::process::id();
        let found = process(me).expect("this test's own process is visible");
        assert_eq!((found.pid, found.parent), (me, None));
    }

    fn named(name: &str, pid: u32, parent: Option<&str>) -> Process {
        Process {
            name: name.to_owned(),
            pid,
            parent: parent.map(str::to_owned),
        }
    }

    #[test]
    fn a_helper_is_labelled_with_the_app_that_started_it() {
        assert_eq!(
            caller_label(Some(named("ffmpeg", 50, Some("silo"))), 50, 1000, 1000),
            "silo \u{203a} ffmpeg (pid 50) \u{b7} uid 1000 gid 1000"
        );
        assert_eq!(
            caller_label(Some(named("ffmpeg", 50, Some("silo"))), 51, 0, 0),
            "silo \u{203a} ffmpeg (pid 50, tid 51) \u{b7} uid 0 gid 0"
        );
        assert_eq!(
            caller_label(
                Some(named("ff\u{203a}\u{7}mpeg", 50, Some("a\u{203a}b"))),
                50,
                0,
                0
            ),
            "ab \u{203a} ffmpeg (pid 50) \u{b7} uid 0 gid 0",
            "each part loses control characters and the separator"
        );
        let long = "x".repeat(200);
        assert_eq!(
            caller_label(Some(named("ffmpeg", 50, Some(&long))), 50, 0, 0),
            format!(
                "{} \u{203a} ffmpeg (pid 50) \u{b7} uid 0 gid 0",
                "x".repeat(MAX_NAME)
            ),
            "a long app name cannot push out the helper"
        );
        assert_eq!(
            caller_label(Some(named("ffmpeg", 50, Some("\u{203a}\u{7}"))), 50, 0, 0),
            "ffmpeg (pid 50) \u{b7} uid 0 gid 0",
            "an app name that cleans to nothing is left out"
        );
    }

    #[test]
    fn the_parent_app_is_the_first_one_past_shells_and_helpers() {
        let table: HashMap<u32, (&str, Option<u32>)> = HashMap::from([
            (10, ("silo", Some(1))),
            (11, ("sh", Some(10))),
            (12, ("bash", Some(11))),
            (13, ("dash", Some(12))),
            (14, ("sh", Some(13))),
            (15, ("ffprobe", Some(10))),
            (16, ("ash", Some(10))),
            (20, ("tini", Some(1))),
            (21, ("containerd-shim", Some(1))),
            (22, ("supervisord", Some(1))),
            (30, ("sh", Some(31))),
            (31, ("sh", Some(30))),
            (40, ("sh", Some(41))),
            (50, ("sh", Some(99))),
            (60, ("", Some(10))),
        ]);
        let walk = |ppid| {
            parent_app(100, ppid, |p| {
                table.get(&p).map(|&(n, pp)| (n.to_owned(), pp))
            })
        };
        assert_eq!(walk(Some(10)).as_deref(), Some("silo"));
        assert_eq!(walk(Some(11)).as_deref(), Some("silo"), "through a shell");
        assert_eq!(walk(Some(15)).as_deref(), Some("silo"), "through a helper");
        assert_eq!(walk(Some(16)).as_deref(), Some("silo"), "through ash");
        assert_eq!(
            walk(Some(13)).as_deref(),
            Some("silo"),
            "three shells, then the app"
        );
        assert_eq!(walk(Some(14)), None, "four shells use up the hops");
        assert_eq!(walk(Some(20)), None, "a launcher");
        assert_eq!(walk(Some(21)), None, "a launcher with a cut name");
        assert_eq!(walk(Some(22)), None, "a process supervisor");
        assert_eq!(walk(Some(1)), None, "pid 1");
        assert_eq!(walk(None), None, "no PPid");
        assert_eq!(walk(Some(30)), None, "a loop between parents");
        assert_eq!(walk(Some(100)), None, "a loop back to the reader");
        assert_eq!(walk(Some(40)), None, "a parent that went away");
        assert_eq!(walk(Some(50)), None, "a hidden grandparent");
        assert_eq!(walk(Some(60)), None, "an empty name");
    }

    #[test]
    fn a_live_helper_is_named_with_the_process_that_started_it() {
        let me = std::process::id();
        let dir = std::env::temp_dir().join(format!("infinidysk-fuse-helper-{me}"));
        std::fs::create_dir_all(&dir).unwrap();
        // The kernel names a process after the path it was started from.
        let helper = dir.join("ffmpeg");
        let _ = std::fs::remove_file(&helper);
        std::os::unix::fs::symlink("/bin/sleep", &helper).unwrap();
        let mut child = std::process::Command::new(&helper)
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        let found = loop {
            match process(pid) {
                Some(p) if p.name == "ffmpeg" => break p,
                _ if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => panic!("the helper never showed up under its own name"),
            }
        };
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let mine = parse_status(&read_proc(&format!("/proc/{me}/status")).unwrap()).unwrap();
        // The test binary's name passes the kernel's 15-byte limit, so the lookup reads it
        // back from argv[0]; expect the same name.
        assert_eq!(found.parent, Some(untruncated(me, &mine.0)));
    }

    #[test]
    fn cut_names_take_the_file_name_of_argv0() {
        let cmdline = Some("/usr/lib/mediaserver/Media Server Main\0--flag\0");
        assert_eq!(full_name("Media Server Ma", cmdline), "Media Server Main");
        assert_eq!(
            full_name("Media Server Ma", Some("Media Server Main")),
            "Media Server Main",
            "argv[0] without a directory"
        );
        assert_eq!(
            full_name("short", Some("/bin/shortened\0")),
            "short",
            "a name under the limit is whole"
        );
        assert_eq!(
            full_name("worker-process-", Some("/usr/bin/supervisor\0")),
            "worker-process-",
            "argv[0] of another program keeps comm"
        );
        assert_eq!(full_name("worker-process-", None), "worker-process-");
        assert_eq!(
            full_name("Media Server \u{FFFD}", Some("/opt/Media Server Ünïcode\0")),
            "Media Server Ünïcode",
            "a cut inside a multibyte character still finds argv[0]"
        );
        assert_eq!(
            full_name("Media Server", Some("/opt/Media Server Main\0")),
            "Media Server",
            "a 12-byte name is whole"
        );
        assert_eq!(
            full_name("Media Servers1 ", Some("/opt/Media Servers1 Main\0")),
            "Media Servers1 Main",
            "a cut that ended in a space keeps its length"
        );
        assert_eq!(
            full_name("Media Server   ", Some("/opt/Media Server   Main\0")),
            "Media Server   Main",
            "a cut that ended in several spaces keeps its length"
        );
        assert_eq!(
            full_name("worker-process", Some("/opt/worker-process-full\0")),
            "worker-process",
            "a 14-byte name is whole"
        );
        assert_eq!(full_name("worker-process-", Some("")), "worker-process-");
        assert_eq!(
            full_name("worker-process-", Some("/bin/worker-process-\0")),
            "worker-process-"
        );

        let status = format!("Name:\t{}\nTgid:\t7\n", " ".repeat(COMM_MAX));
        let (comm, _) = parse_status(&status).unwrap();
        assert_eq!(comm.len(), COMM_MAX);
        assert_eq!(
            full_name(&comm, Some("/usr/bin/unrelated\0")),
            "",
            "an empty prefix cannot identify the app"
        );
    }

    #[test]
    fn ppid_is_read_apart_from_the_name() {
        let status = "Name:\tffmpeg\nTgid:\t50\nPid:\t50\nPPid:\t10\n";
        assert_eq!(parse_ppid(status), Some(10));
        assert_eq!(parse_ppid("Name:\tx\nTgid:\t5\n"), None);
        assert_eq!(parse_ppid("Name:\tx\nTgid:\t5\nPPid:\tno\n"), None);
        assert_eq!(
            parse_status("Name:\tx\nTgid:\t5\nPPid:\tno\n"),
            Some(("x".into(), 5)),
            "a bad PPid keeps the name"
        );
    }

    #[test]
    fn readahead_rounds_up_to_whole_pages() {
        // 5000 KB on 4 KiB pages: the kernel would round 4882.8 KiB down to 4880.
        assert_eq!(read_ahead_kb(5_000_000, 4096), 4884);
        assert_eq!(read_ahead_kb(8192, 4096), 8);
        assert_eq!(read_ahead_kb(5_000_000, 65_536), 4928);
        for bytes in [128_000, 1_250_000, 65_536_000] {
            for page in [4096, 16_384, 65_536] {
                let effective = read_ahead_kb(bytes, page) * 1024;
                assert!(effective >= u64::from(bytes) && effective < u64::from(bytes) + page);
            }
        }
        assert!(page_size().is_some());
    }

    #[test]
    fn only_reads_just_ahead_wait_their_turn() {
        let span = 11 << 20;
        assert!(should_wait(0, 1 << 20, span));
        assert!(should_wait(0, span - 1, span));
        assert!(!should_wait(0, span, span));
        assert!(!should_wait(0, 0, span), "sequential");
        assert!(!should_wait(1 << 20, 0, span), "backward");
        assert!(!should_wait(UNKNOWN, 1 << 20, span));
    }

    #[tokio::test]
    async fn a_read_waiting_its_turn_goes_once_the_reader_frees_without_a_read_ending() {
        let file = open_file(in_memory("a".repeat(8192)).await, false);
        // Another waiter's busy probe, which no `moved` notify follows.
        let probe = file.reader.lock().await;
        let read = tokio::spawn({
            let file = Arc::clone(&file);
            async move { file.read(1, 4096, 4096, Instant::now()).await }
        });
        tokio::time::sleep(ORDER_WAIT * 3).await;
        drop(probe);
        let read = tokio::time::timeout(Duration::from_secs(1), read).await;
        let bytes = read
            .expect("the read went")
            .expect("no panic")
            .expect("read");
        assert_eq!(bytes.data.len(), 4096);
    }

    /// A reader over `text` in memory.
    async fn in_memory(text: String) -> File {
        let vfs = Arc::clone(&test_fs().await.vfs);
        let item = vfs.db().item(infinidysk_core::ItemId::CONTENT).await;
        let node = Node::Link {
            item: item.unwrap().unwrap(),
            target: text,
        };
        vfs.open(&node, origin()).await.unwrap().unwrap()
    }

    fn origin() -> Origin {
        Origin {
            delivery: Delivery::Fuse,
            client: "test".into(),
            player: None,
        }
    }

    /// An open file over `reader`, hosted or not.
    fn open_file(reader: File, hosted: bool) -> Arc<OpenFile> {
        Arc::new(OpenFile {
            path: "f".into(),
            fence: None,
            reader: tokio::sync::Mutex::new(Some(reader)),
            pos: AtomicU64::new(0),
            waiting: Mutex::new(Vec::new()),
            order_span: 1 << 20,
            account: hosted.then(Uuid::nil),
            overlapped: AtomicBool::new(false),
            moved: Notify::new(),
            session: None,
            read_failures: AtomicU64::new(0),
        })
    }

    /// The time on the clock that tests move, as a request arrives with it.
    fn now() -> Instant {
        tokio::time::Instant::now().into_std()
    }

    #[tokio::test]
    async fn a_hosted_read_ends_a_minute_after_it_arrived_also_in_a_queue() {
        use crate::library::{Library, MB, pack};
        use infinidysk_debrid::ReadLimits;
        use infinidysk_testkit::debrid::{HostFault, Options, Target, When};

        /// Lets `seconds` pass at once, after what was started before got going. The sockets
        /// work in real time.
        async fn pass(seconds: u64) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::time::resume();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // The client waits for a silent host of this service. One of `TorBox` it leaves alone
        // for a while, and says so early.
        let (options, limits) = (Options::real_debrid(), ReadLimits::BALANCED);
        let library = Library::new(options, limits, pack(&[12 * MB])).await;
        let host = library.fake.host();
        host.fault(Target::default(), When::Always, HostFault::Hang);
        let vfs = library.vfs("/mnt");
        let node = Node::IdFile(library.files[0].clone());
        let file = open_file(vfs.open(&node, origin()).await.unwrap().unwrap(), true);
        let read = |offset| {
            let file = Arc::clone(&file);
            tokio::spawn(async move { file.read(1, offset, 4096, now()).await.map(drop) })
        };
        let first = read(0);
        pass(1).await;
        let waits_for_order = read(8192);
        pass(1).await;
        let too_late = [read(0), read(0)];
        pass(28).await;
        let last = read(0);
        pass(27).await;
        assert!(!first.is_finished(), "after 57 seconds");
        pass(3).await;
        assert!(first.await.unwrap().is_err());
        // They got the reader with 2 seconds left.
        for read in too_late {
            assert!(read.is_finished());
            assert!(read.await.unwrap().is_err());
        }
        pass(1).await;
        // It waits for the last one, which has the reader for another 29 seconds.
        assert!(waits_for_order.is_finished() && !last.is_finished());
        pass(29).await;
        assert!(last.is_finished());
        assert!(waits_for_order.await.unwrap().is_err() && last.await.unwrap().is_err());
        assert_eq!(
            library.account().usage().waits,
            2,
            "only two asked for bytes"
        );
    }

    #[tokio::test]
    async fn a_hosted_read_with_little_time_left_only_goes_on_in_place() {
        let file = open_file(in_memory("a".repeat(1000)).await, true);
        let usenet = open_file(in_memory("a".repeat(1000)).await, false);
        // A machine that just started has no time this far back.
        let opened = now();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(600)).await;
        let arrived = |ago: u64| opened + Duration::from_secs(600 - ago);
        file.read(1, 0, 10, arrived(0)).await.unwrap();
        file.read(2, 10, 10, arrived(58)).await.unwrap();
        let elsewhere = file.read(3, 100, 10, arrived(58)).await;
        assert_eq!(
            elsewhere.err().unwrap().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(file.read(4, 20, 10, arrived(60)).await.is_err());
        file.read(5, 100, 10, arrived(50)).await.unwrap();
        usenet.read(1, 100, 10, arrived(600)).await.unwrap();
    }

    #[tokio::test]
    async fn a_hosted_handle_waits_for_order_only_once_its_reads_overlap() {
        let bytes = || in_memory("a".repeat(1 << 20));
        let file = open_file(bytes().await, true);
        let usenet = open_file(bytes().await, false);
        // Time passes only while everything waits.
        tokio::time::pause();
        let skip = async |file: &OpenFile, to: u64| {
            let begun = tokio::time::Instant::now();
            file.read(to, to, 10, now()).await.unwrap();
            begun.elapsed()
        };
        assert_eq!(skip(&file, 5000).await, Duration::ZERO);
        assert_eq!(skip(&file, 10_000).await, Duration::ZERO);

        // Two reads arrive before either of them has the reader.
        let (first, overtook) = file.line_up(20_000);
        assert!(!overtook);
        let (second, overtook) = file.line_up(10_010);
        assert!(overtook);
        drop((first, second));
        assert!(skip(&file, 30_000).await >= ORDER_WAIT);

        assert!(skip(&usenet, 5000).await >= ORDER_WAIT);
    }

    #[test]
    fn only_a_pending_kill_means_dying() {
        let status = |sig: &str, shd: &str| format!("Name:\tx\nSigPnd:\t{sig}\nShdPnd:\t{shd}\n");
        assert!(!dying(&status("0000000000000000", "0000000000000000")));
        // SIGURG (23) alone, as runtimes send for preemption.
        assert!(!dying(&status("0000000000400000", "0000000000000000")));
        assert!(dying(&status("0000000000000100", "0000000000000000")));
        assert!(dying(&status("0000000000000000", "0000000000000100")));
    }

    #[tokio::test]
    async fn a_panicking_request_replies_eio() {
        let result: Result<()> = guarded("test", async {
            assert!(!std::hint::black_box(true), "handler bug");
            Ok(())
        })
        .await;
        assert_eq!(result.err().map(libc::c_int::from), Some(-libc::EIO));
    }

    #[tokio::test]
    async fn fuse_client_delete_maps_modes_and_outcomes() {
        use infinidysk_core::ItemKind;
        use infinidysk_db::{Item, UnownedDelete};

        let fs = test_fs().await;
        let db = fs.vfs.db().clone();
        let content = db.item_by_path("/content").await.unwrap().unwrap();
        let cat = Item::child(&content, "backlog", ItemKind::Directory).unwrap();
        let job = Item::child(&cat, "my-job", ItemKind::Directory).unwrap();
        let file = Item::child(&job, "a.mkv", ItemKind::NzbFile).unwrap();
        let refused = Item::child(&cat, "refused", ItemKind::Directory).unwrap();
        let not_ready = Item::child(&cat, "not-ready", ItemKind::Directory).unwrap();
        let busy = Item::child(&cat, "busy", ItemKind::Directory).unwrap();
        let gone = Item::child(&cat, "gone", ItemKind::Directory).unwrap();
        let job_id = job.id;
        let file_id = file.id;
        db.insert(
            &[
                cat.clone(),
                job.clone(),
                file,
                refused,
                not_ready,
                busy,
                gone,
            ],
            &[],
        )
        .await
        .unwrap();

        let (content_ino, cat_ino, job_ino) = {
            let mut table = lock(&fs.inodes);
            (
                table.remember("/content"),
                table.remember("/content/backlog"),
                table.remember("/content/backlog/my-job"),
            )
        };
        let errno = |r: Result<()>| r.err().map(libc::c_int::from);

        // With deletes off, every directory under `/content` stays `0o555` and deletes answer `EROFS`.
        assert_eq!(
            fs.attr(content_ino, &Node::Item(content.clone())).perm,
            0o555
        );
        assert_eq!(fs.attr(cat_ino, &Node::Item(cat.clone())).perm, 0o555);
        assert_eq!(fs.attr(job_ino, &Node::Item(job.clone())).perm, 0o555);
        assert_eq!(
            errno(
                fs.unlink(Request::default(), job_ino, OsStr::new("a.mkv"))
                    .await
            ),
            Some(-libc::EROFS)
        );
        assert_eq!(
            errno(
                fs.rmdir(Request::default(), cat_ino, OsStr::new("my-job"))
                    .await
            ),
            Some(-libc::EROFS)
        );

        // Install a remover backed by `delete_unowned_exact` (plus sentinel folders for each error mapping).
        let remover_db = db.clone();
        fs.vfs
            .set_remover(Box::new(move |item, recursive, delivery, _| {
                assert!(!recursive, "FUSE deletes are never recursive");
                assert_eq!(delivery, Delivery::Fuse);
                let db = remover_db.clone();
                Box::pin(async move {
                    match item.name.as_str() {
                        "refused" => Ok(Removal::Refused("an Arr uses this category")),
                        "not-ready" => Ok(Removal::NotReady),
                        "busy" => Ok(Removal::Busy),
                        "gone" => Ok(Removal::NotFound),
                        _ => Ok(
                            match db.delete_unowned_exact(item.id, recursive, None).await? {
                                UnownedDelete::Removed => Removal::Removed,
                                UnownedDelete::NotFound => Removal::NotFound,
                                UnownedDelete::NotEmpty => Removal::NotEmpty,
                                UnownedDelete::Owned | UnownedDelete::Protected => {
                                    Removal::Refused("an Arr imported this download")
                                }
                            },
                        ),
                    }
                })
            }));

        // With deletes on, `/content` stays `0o555` and categories and folders below become `0o775`.
        assert_eq!(fs.attr(content_ino, &Node::Item(content)).perm, 0o555);
        assert_eq!(fs.attr(cat_ino, &Node::Item(cat)).perm, 0o775);
        assert_eq!(fs.attr(job_ino, &Node::Item(job)).perm, 0o775);

        // POSIX file/dir checks and depth guard.
        assert_eq!(
            errno(
                fs.unlink(Request::default(), cat_ino, OsStr::new("my-job"))
                    .await
            ),
            Some(-libc::EISDIR)
        );
        assert_eq!(
            errno(
                fs.rmdir(Request::default(), job_ino, OsStr::new("a.mkv"))
                    .await
            ),
            Some(-libc::ENOTDIR)
        );
        assert_eq!(
            errno(
                fs.rmdir(Request::default(), content_ino, OsStr::new("backlog"))
                    .await
            ),
            Some(-libc::EACCES)
        );

        // Outcome errno mappings.
        assert_eq!(
            errno(
                fs.rmdir(Request::default(), cat_ino, OsStr::new("refused"))
                    .await
            ),
            Some(-libc::EACCES)
        );
        assert_eq!(
            errno(
                fs.rmdir(Request::default(), cat_ino, OsStr::new("not-ready"))
                    .await
            ),
            Some(-libc::EAGAIN)
        );
        assert_eq!(
            errno(
                fs.rmdir(Request::default(), cat_ino, OsStr::new("busy"))
                    .await
            ),
            Some(-libc::EBUSY)
        );
        assert_eq!(
            errno(
                fs.rmdir(Request::default(), cat_ino, OsStr::new("gone"))
                    .await
            ),
            Some(-libc::ENOENT)
        );

        // `rmdir` on a non-empty folder answers `ENOTEMPTY`; unlinking its file leaves the folder so `rmdir` succeeds.
        assert_eq!(
            errno(
                fs.rmdir(Request::default(), cat_ino, OsStr::new("my-job"))
                    .await
            ),
            Some(-libc::ENOTEMPTY)
        );
        assert!(db.item(file_id).await.unwrap().is_some());
        fs.unlink(Request::default(), job_ino, OsStr::new("a.mkv"))
            .await
            .unwrap();
        assert_eq!(db.item(file_id).await.unwrap(), None);
        assert!(db.item(job_id).await.unwrap().is_some());
        fs.rmdir(Request::default(), cat_ino, OsStr::new("my-job"))
            .await
            .unwrap();
        assert_eq!(db.item(job_id).await.unwrap(), None);
        db.close().await;
    }

    #[tokio::test]
    async fn fuse_lookup_resolves_legacy_dirs_and_files_as_readonly() {
        use infinidysk_core::{ItemId, ItemKind};
        use infinidysk_db::{HealthStatus, Item};

        let fs = test_fs().await;
        let db = fs.vfs.db().clone();
        let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
        let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
        let mut media = Item::child(&tv, "1.mkv", ItemKind::NzbFile).unwrap();
        media.size = Some(4096);
        media.created_at = 1_700_000_000_000;
        db.import_items_with_legacy_paths(
            &[
                (tv, HealthStatus::default()),
                (media.clone(), HealthStatus::default()),
            ],
            &[],
            &[("shows/season/1.mkv".to_owned(), media.id)],
        )
        .await
        .unwrap();

        let uses = Arc::new(AtomicU64::new(0));
        fs.vfs.set_legacy_paths(Some(Arc::clone(&uses)));

        // Step-by-step FUSE lookup walks synthetic intermediate directories to the legacy file.
        let shows = fs
            .lookup(Request::default(), ROOT, OsStr::new("shows"))
            .await
            .unwrap();
        assert_eq!(shows.attr.kind, FileType::Directory);
        assert_eq!(shows.attr.perm, 0o555);
        let season = fs
            .lookup(Request::default(), shows.attr.ino, OsStr::new("season"))
            .await
            .unwrap();
        assert_eq!(season.attr.kind, FileType::Directory);
        assert_eq!(uses.load(Ordering::Relaxed), 0);

        let file = fs
            .lookup(Request::default(), season.attr.ino, OsStr::new("1.mkv"))
            .await
            .unwrap();
        assert_eq!(file.attr.kind, FileType::RegularFile);
        assert_eq!(file.attr.size, 4096);
        assert_eq!(uses.load(Ordering::Relaxed), 1);

        // Legacy files respect `epoch_times` and stay read-only to FUSE unlink.
        assert_eq!(modified(&Node::LegacyFile(media.clone()), true), 0);
        assert_eq!(modified(&Node::LegacyFile(media), false), 1_700_000_000_000);
        assert_eq!(
            fs.unlink(Request::default(), season.attr.ino, OsStr::new("1.mkv"))
                .await
                .err()
                .map(libc::c_int::from),
            Some(-libc::EROFS)
        );
        db.close().await;
    }
}
