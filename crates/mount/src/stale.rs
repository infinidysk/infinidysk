//! Cleanup before a new FUSE session. Shutdown belongs to the session owner.

use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::{OFlag, open};
use nix::mount::{MntFlags, umount2};
use nix::sys::stat::Mode;
use nix::sys::statfs::fstatfs;
use tokio::io::AsyncReadExt as _;
use tokio::sync::oneshot;
use tracing::info;

use super::unescape;

// A truncated mount table could hide a conflicting mount. Refuse it instead.
fn read_proc(path: &str, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other(format!("{path} exceeds {limit} bytes")));
    }
    Ok(bytes)
}

const PROBE_TIMEOUT: &str = "the previous FUSE mount did not respond within 3 seconds";
const HELPER_TIMEOUT: &str =
    "fusermount3 did not finish within 3 seconds while detaching the previous FUSE mount";
const TIMEOUT: Duration = Duration::from_secs(3);
const MOUNTINFO_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Recovery {
    // Only the worker owns a strong reference. It publishes the mount ID
    // before statfs so a manual detach can unblock startup on the next retry.
    probe: Weak<OnceLock<Vec<u8>>>,
    helper: Option<tokio::task::JoinHandle<()>>,
}

struct Stale {
    fd: OwnedFd,
    point: PathBuf,
    lock: File,
}

enum Target {
    Ready(Option<File>),
    Stale(Stale),
}

/// Inspect the old mount before starting a new session. An open directory can keep
/// the old mount attached even after the server has exited.
fn inspect(dir: &Path, probing: &OnceLock<Vec<u8>>) -> io::Result<Target> {
    // O_PATH works even when the mount no longer answers. Resolve aliases through
    // the descriptor so the comparison uses the same path as mountinfo.
    let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let pin = || open(dir, flags, Mode::empty());
    let fd = match pin() {
        Err(Errno::ENOENT) => {
            std::fs::create_dir_all(dir)?;
            pin()?
        }
        result => result?,
    };
    let point = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    let parent = point
        .parent()
        .ok_or_else(|| io::Error::other("cannot detach the root mount"))?;
    let Some((id, device)) = mount_identity(&point, &fd)? else {
        // A peer may have detached the old mount but not yet mounted its
        // replacement. Take the same lock and check again before starting.
        let lock = match File::open(parent).and_then(lock_for_mount) {
            Ok(lock) => lock,
            // A fresh mount needs no detach. Keep supporting search-only
            // parents and filesystems without advisory locks.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                ) =>
            {
                return Ok(Target::Ready(None));
            }
            Err(error) => return Err(error),
        };
        if mount_identity(&point, &fd)?.is_some() {
            return Err(io::Error::other("the FUSE mount changed during startup"));
        }
        return Ok(Target::Ready(Some(lock)));
    };
    let _ = probing.set(id);
    match fstatfs(&fd) {
        // Linux 7.2 to 7.3.7 give the second one when the server ended during its handshake.
        Err(Errno::ENOTCONN | Errno::ECONNREFUSED) => {}
        Ok(_) => {
            return Err(io::Error::other(
                "an active infinidysk mount already uses this directory",
            ));
        }
        Err(error) => return Err(error.into()),
    }
    // Never hold a shared lock across statfs. A stopped server can keep it
    // blocked even after a manual detach. The parent coordinates recovery
    // across recursive binds, the backing device only within one sysfs.
    let lock = match File::open(parent) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            File::open(format!("/sys/class/bdi/{device}")).map_err(|_| io::Error::other(
                "cannot coordinate FUSE recovery. Give the service read access to the parent directory or have the owner detach the old mount"
            ))?
        }
        other => other?,
    };
    Ok(Target::Stale(Stale {
        fd,
        point,
        lock: lock_for_mount(lock)?,
    }))
}

fn lock_for_mount(lock: File) -> io::Result<File> {
    lock.try_lock().map_err(|error| {
        let error = io::Error::from(error);
        io::Error::new(
            error.kind(),
            format!("cannot lock the FUSE directory for startup: {error}"),
        )
    })?;
    Ok(lock)
}

/// Return the mount ID and device only for an unambiguous infinidysk root.
/// Linux escapes whitespace in paths but does not require UTF-8.
fn mount_entry<'a>(mounts: &'a [u8], point: &Path) -> io::Result<Option<(&'a [u8], &'a str)>> {
    let lines = || mounts.split(|&b| b == b'\n');
    let mut entry = None;
    let mut descendant = false;
    for line in lines() {
        let mut fields = line.split(|&b| b == b' ');
        let (Some(id), Some(device), Some(root), Some(path)) =
            (fields.next(), fields.nth(1), fields.next(), fields.next())
        else {
            continue;
        };
        let path = unescape(path);
        if path != point {
            descendant |= path.starts_with(point);
            continue;
        }
        // Skip mount options and optional fields up to the separator.
        let mut tail = fields.skip(1);
        if entry.is_some()
            || root != b"/"
            || !tail.any(|field| field == b"-")
            || tail.next() != Some(b"fuse")
            || tail.next() != Some(b"infinidysk")
        {
            return Err(io::Error::other(
                "another mount already uses the FUSE directory",
            ));
        }
        entry = Some((id, str::from_utf8(device).map_err(io::Error::other)?));
    }
    // A fresh mount would hide descendants. Lazy unmount would detach them.
    // Check parent IDs too, since a child can appear under a different path.
    if descendant
        || entry.is_some_and(|(id, _)| {
            lines().any(|line| line.split(|&b| b == b' ').nth(1) == Some(id))
        })
    {
        return Err(io::Error::other(
            "cannot use a FUSE directory with child mounts",
        ));
    }
    Ok(entry)
}

fn mount_identity(point: &Path, fd: &OwnedFd) -> io::Result<Option<(Vec<u8>, String)>> {
    let mounts = read_proc("/proc/self/mountinfo", MOUNTINFO_LIMIT)?;
    let Some((id, device)) = mount_entry(&mounts, point)? else {
        return Ok(None);
    };
    let info = read_proc(
        &format!("/proc/self/fdinfo/{}", fd.as_raw_fd()),
        super::MAX_PROC,
    )?;
    let fd_id = info
        .split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(b"mnt_id:").map(<[u8]>::trim_ascii))
        .ok_or_else(|| {
            io::Error::other("automatic FUSE cleanup needs a mount ID from Linux 3.15 or later")
        })?;
    if fd_id != id {
        return Err(io::Error::other("cannot verify the previous FUSE mount ID"));
    }
    Ok(Some((id.to_owned(), device.to_owned())))
}

impl Recovery {
    pub(super) async fn clear(&mut self, dir: &Path) -> io::Result<Option<File>> {
        if self.helper.as_ref().is_some_and(|task| !task.is_finished()) {
            return Err(io::Error::other(HELPER_TIMEOUT));
        }
        if let Some(probe) = self.probe.upgrade() {
            // Path lookup itself can hang before we know the ID. Only retry
            // while the worker is alive if its mount has left our namespace.
            let Some(id) = probe.get().cloned() else {
                return Err(io::Error::other(PROBE_TIMEOUT));
            };
            let attached = tokio::task::spawn_blocking(move || {
                let mounts = read_proc("/proc/self/mountinfo", MOUNTINFO_LIMIT)?;
                Ok::<_, io::Error>(
                    mounts
                        .split(|&b| b == b'\n')
                        .any(|line| line.split(|&b| b == b' ').next() == Some(&id)),
                )
            })
            .await
            .map_err(io::Error::other)??;
            if attached {
                return Err(io::Error::other(PROBE_TIMEOUT));
            }
        }
        // A live but hung filesystem can block statfs. Keep it off Tokio's blocking
        // pool so shutdown can cancel the wait without waiting for that filesystem.
        let (tx, rx) = oneshot::channel();
        let path = dir.to_owned();
        let probe = Arc::new(OnceLock::new());
        self.probe = Arc::downgrade(&probe);
        std::thread::Builder::new()
            .name("mount-check".into())
            .spawn(move || {
                let result = inspect(&path, &probe);
                drop(probe);
                let _ = tx.send(result);
            })?;
        let result = tokio::time::timeout(TIMEOUT, rx)
            .await
            .map_err(|_| io::Error::other(PROBE_TIMEOUT))?;
        match result.map_err(io::Error::other)?? {
            Target::Ready(lock) => Ok(lock),
            Target::Stale(stale) => self.detach(stale).await.map(Some),
        }
    }

    async fn detach(&mut self, stale: Stale) -> io::Result<File> {
        let root = nix::unistd::geteuid().is_root();
        // Recheck under the lock after statfs. Keep both descriptors alive even
        // if shutdown cancels the caller while the kernel holds the namespace lock.
        let stale = tokio::task::spawn_blocking(move || {
            if mount_identity(&stale.point, &stale.fd)?.is_none() {
                return Err(io::Error::other("the FUSE mount changed during recovery"));
            }
            if root {
                // A detached and replaced mount invalidates this target. Linux can
                // still follow an overmount stacked after the final check.
                let path = format!("/proc/self/fd/{}", stale.fd.as_raw_fd());
                umount2(path.as_str(), MntFlags::MNT_DETACH).map_err(|error| {
                    io::Error::other(format!("cannot detach stale FUSE mount: {error}"))
                })?;
            }
            Ok(stale)
        })
        .await
        .map_err(io::Error::other)??;
        let stale = if root {
            stale
        } else {
            // The setuid helper accepts a pathname and checks the caller's ownership.
            // It cannot target our open descriptor like the root path above.
            let helper = tokio::process::Command::new("fusermount3")
                .env("LC_ALL", "C")
                .args(["-uz", "--"])
                .arg(&stale.point)
                .kill_on_drop(true)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|error| {
                    io::Error::other(format!(
                        "cannot run fusermount3 to detach stale FUSE mount: {error}"
                    ))
                })?;
            self.wait_for_helper(stale, helper).await?
        };
        info!(path = %stale.point.display(), "cleared a stale FUSE mount; the previous session did not unmount");
        Ok(stale.lock)
    }

    async fn wait_for_helper(
        &mut self,
        stale: Stale,
        mut helper: tokio::process::Child,
    ) -> io::Result<Stale> {
        // Closing the receiver on timeout or shutdown requests cancellation.
        // Keep the lock until wait returns even if the helper refuses a signal.
        let (mut tx, rx) = oneshot::channel();
        self.helper = Some(tokio::spawn(async move {
            let mut stderr = Vec::new();
            let completed = tokio::select! {
                () = tx.closed() => None,
                result = async {
                    if let Some(pipe) = helper.stderr.take() {
                        pipe.take(4096).read_to_end(&mut stderr).await?;
                    }
                    helper.wait().await
                } => Some(result),
            };
            if !matches!(completed, Some(Ok(_))) {
                let _ = helper.start_kill();
                let _ = helper.wait().await;
            }
            if let Some(result) = completed {
                let _ = tx.send(
                    result
                        .and_then(|status| check_helper(status, &stderr))
                        .map(|()| stale),
                );
            }
        }));
        tokio::time::timeout(TIMEOUT, rx)
            .await
            .map_err(|_| io::Error::other(HELPER_TIMEOUT))?
            .map_err(io::Error::other)?
    }
}

fn check_helper(status: ExitStatus, stderr: &[u8]) -> io::Result<()> {
    if status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(stderr);
    let reason = stderr
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("no diagnostic");
    Err(io::Error::other(format!(
        "cannot detach stale FUSE mount with fusermount3 ({status}): {reason}. Check the mount owner and permissions"
    )))
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    #[test]
    fn helper_refusal_preserves_the_first_diagnostic() {
        let refused = ExitStatus::from_raw(1 << 8);
        let stderr = b"fusermount3: entry not found in /etc/mtab\nsecond line\n";
        let reason = super::check_helper(refused, stderr)
            .unwrap_err()
            .to_string();
        assert!(reason.contains("cannot detach stale FUSE mount"));
        assert!(reason.contains("entry not found in /etc/mtab"));
        assert!(!reason.contains('\n'));
    }

    #[tokio::test(start_paused = true)]
    async fn a_helper_with_open_stderr_times_out_and_is_reaped() {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt as _;

        // Hold stdin open so the child cannot finish on its own.
        let mut child = tokio::process::Command::new("cat")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let point = std::env::temp_dir().join(infinidysk_core::ItemId::new().to_string());
        std::fs::create_dir(&point).unwrap();
        let lock = super::lock_for_mount(std::fs::File::open(&point).unwrap()).unwrap();
        let stale = super::Stale {
            fd: lock.try_clone().unwrap().into(),
            point: point.clone(),
            lock,
        };
        let mut recovery = super::Recovery::default();
        let limit = std::time::Duration::from_secs(5);
        let result = tokio::time::timeout(limit, recovery.wait_for_helper(stale, child))
            .await
            .unwrap();
        assert_eq!(result.err().unwrap().to_string(), super::HELPER_TIMEOUT);
        tokio::time::resume();
        tokio::time::timeout(limit, recovery.helper.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            input.write_all(b"x").await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        std::fs::File::open(&point).unwrap().try_lock().unwrap();
        std::fs::remove_dir(point).unwrap();
    }

    #[test]
    fn only_a_single_infinidysk_root_can_be_detached() {
        use std::path::Path;

        let point = Path::new("/mnt/disk");
        let valid = "32 21 0:43 / /mnt/disk rw shared:2 - fuse infinidysk rw";
        let stacked = format!("{valid}\n33 21 0:44 / /mnt/disk rw - fuse infinidysk rw");
        for other in [
            stacked.as_str(),
            "33 21 0:44 / /mnt/disk rw - tmpfs tmpfs rw",
            "33 21 0:44 / /mnt/disk rw - fuse infinidysk-other rw",
            "33 21 0:44 / /mnt/disk rw - fuse.other infinidysk rw",
            "33 21 0:44 /subdir /mnt/disk rw - fuse infinidysk rw",
            "33 21 0:44 / /mnt/disk rw - ext4 /dev/disk rw - fuse infinidysk rw",
        ] {
            assert!(
                super::mount_entry(other.as_bytes(), point)
                    .unwrap_err()
                    .to_string()
                    .contains("another mount"),
                "{other}"
            );
        }
    }

    #[test]
    fn child_mounts_are_detected_by_parent_id_or_path_in_either_order() {
        let point = std::path::Path::new("/mnt/disk");
        let root = "32 21 0:43 / /mnt/disk rw - fuse infinidysk rw";
        let child = "33 21 0:44 / /mnt/disk/subdir rw - tmpfs tmpfs rw";
        let alias = "33 32 0:44 / /another/path rw - tmpfs tmpfs rw";
        for rows in [
            child.to_owned(),
            format!("{root}\n{child}"),
            format!("{child}\n{root}"),
            format!("{root}\n{alias}"),
            format!("{alias}\n{root}"),
        ] {
            let error = super::mount_entry(rows.as_bytes(), point).unwrap_err();
            assert!(error.to_string().contains("child mounts"));
        }
    }

    #[test]
    fn mount_paths_keep_non_utf8_bytes_and_escaped_spaces() {
        use std::os::unix::ffi::OsStrExt as _;
        let point = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/mnt/\xff disk"));
        let rows = b"32 21 0:43 / /mnt/\xff\\040disk rw shared:2 - fuse infinidysk rw\n\
                     33 21 0:44 / /mnt/\xff\\040disk2 rw - tmpfs tmpfs rw";
        assert_eq!(
            super::mount_entry(rows, point).unwrap(),
            Some((b"32".as_slice(), "0:43"))
        );
    }

    #[tokio::test]
    async fn startup_waits_for_a_blocked_lookup_and_excludes_peers_during_mount_and_stop() {
        let mut recovery = super::Recovery::default();
        let lookup = std::sync::Arc::new(std::sync::OnceLock::new());
        recovery.probe = std::sync::Arc::downgrade(&lookup);
        let parent = std::env::temp_dir().join(infinidysk_core::ItemId::new().to_string());
        let point = parent.join("disk");
        assert_eq!(
            recovery.clear(&point).await.unwrap_err().to_string(),
            super::PROBE_TIMEOUT
        );
        drop(lookup);
        let lock = recovery.clear(&point).await.unwrap().unwrap();
        assert!(point.is_dir());
        let mut peer = super::Recovery::default();
        assert_eq!(
            peer.clear(&point).await.unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        lock.unlock().unwrap();
        assert!(peer.clear(&point).await.unwrap().is_some());

        // A disconnected mount can disappear before the old owner's last unmount by
        // path. A peer must not install a replacement there until that attempt ends.
        let stop = async {
            assert_eq!(
                peer.clear(&point).await.unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            Ok(())
        };
        assert!(
            super::super::wait_for_stop(Some(lock), stop, None)
                .await
                .is_none()
        );
        assert!(peer.clear(&point).await.unwrap().is_some());
        std::fs::remove_dir(&point).unwrap();
        std::fs::remove_dir(&parent).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires /dev/fuse and Linux mount privileges"]
    async fn a_stalled_probe_cannot_lock_out_recovery_after_manual_detach() {
        use nix::mount::{MntFlags, MsFlags, mount, umount2};
        use std::os::fd::AsRawFd as _;

        let parent =
            std::env::temp_dir().join(format!("mount-test-{}", infinidysk_core::ItemId::new()));
        let point = parent.join("disk");
        std::fs::create_dir_all(&point).unwrap();
        // Leave the first connection open without answering kernel requests.
        let connect = || {
            let fuse = std::fs::File::options()
                .read(true)
                .write(true)
                .open("/dev/fuse")
                .unwrap();
            let options = format!(
                "fd={},rootmode=40000,user_id=0,group_id=0",
                fuse.as_raw_fd()
            );
            mount(
                Some("infinidysk"),
                &point,
                Some("fuse"),
                MsFlags::empty(),
                Some(options.as_str()),
            )
            .unwrap();
            fuse
        };
        let stopped = connect();
        let mut recovery = super::Recovery::default();
        let timeout = recovery.clear(&point).await.unwrap_err();
        assert_eq!(timeout.to_string(), super::PROBE_TIMEOUT);
        let worker = recovery.probe.clone();
        assert_eq!(
            recovery.clear(&point).await.unwrap_err().to_string(),
            super::PROBE_TIMEOUT
        );
        assert!(
            worker.ptr_eq(&recovery.probe),
            "retry started another probe"
        );
        std::fs::File::open(&parent).unwrap().try_lock().unwrap();
        umount2(&point, MntFlags::MNT_DETACH).unwrap();
        // A different, disconnected mount at the same path must be recoverable
        // even while the old server and its statfs request are still alive.
        drop(connect());
        let lock = recovery.clear(&point).await.unwrap().unwrap();
        assert!(worker.upgrade().is_some());
        let mut peer = super::Recovery::default();
        assert_eq!(
            peer.clear(&point).await.unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "a peer arriving after detach must wait for the replacement"
        );
        drop(lock);
        drop(stopped);
        std::fs::remove_dir(&point).unwrap();
        std::fs::remove_dir(&parent).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Linux mount privileges"]
    async fn cleanup_leaves_an_unrelated_mount_attached() {
        use nix::mount::{MsFlags, mount, umount};
        let point =
            std::env::temp_dir().join(format!("mount-test-{}", infinidysk_core::ItemId::new()));
        std::fs::create_dir(&point).unwrap();
        mount(
            Some("tmpfs"),
            &point,
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            super::Recovery::default().clear(&point),
        )
        .await;
        let detached = umount(&point);
        std::fs::remove_dir(point).unwrap();
        assert!(
            result
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("another mount")
        );
        detached.expect("the original tmpfs must still be attached");
    }
}
