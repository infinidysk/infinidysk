//! Cleanup before a new FUSE session. Shutdown belongs to the session owner.

use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::process::Stdio;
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

/// Inspect the old mount before starting a new session. An open directory can keep
/// the old mount attached even after the server has exited.
fn stale_mount(dir: &Path) -> io::Result<Option<(OwnedFd, File)>> {
    // O_PATH works even when the mount no longer answers. Resolve aliases through
    // the descriptor so the comparison uses the same path as mountinfo.
    let fd = match open(dir, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let point = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    let Some(device) = mount_device(&point, &fd)? else {
        return Ok(None);
    };
    // The shared parent has the same inode across recursive binds. A stalled
    // statfs keeps this lock so retries cannot pile up behind it. With only
    // search permission we can coordinate only within the same sysfs instance.
    let parent = point
        .parent()
        .ok_or_else(|| io::Error::other("cannot detach the root mount"))?;
    let lock = match File::open(parent) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            File::open(format!("/sys/class/bdi/{device}")).map_err(|_| io::Error::other(
                "cannot coordinate FUSE recovery. Give the service read access to the parent directory or have the owner detach the old mount"
            ))?
        }
        other => other?,
    };
    lock.try_lock().map_err(|error| {
        io::Error::other(format!(
            "cannot lock the previous FUSE mount for recovery: {error}"
        ))
    })?;
    if mount_device(&point, &fd)?.as_ref() != Some(&device) {
        return Err(io::Error::other("the FUSE mount changed during recovery"));
    }
    match fstatfs(&fd) {
        Err(Errno::ENOTCONN) => Ok(Some((fd, lock))),
        Ok(_) => Err(io::Error::other(
            "an active infinidysk mount already uses this directory",
        )),
        Err(error) => Err(error.into()),
    }
}

fn mount_device(point: &Path, fd: &OwnedFd) -> io::Result<Option<String>> {
    let mounts = read_proc("/proc/self/mountinfo", 16 * 1024 * 1024)?;
    // Mount sources and other paths in the namespace need not be UTF-8.
    let mut matches = mounts.split(|&b| b == b'\n').filter(|line| {
        line.split(|&b| b == b' ')
            .nth(4)
            .is_some_and(|path| unescape(path) == point)
    });
    let Some(line) = matches.next() else {
        return Ok(None);
    };
    let line = str::from_utf8(line).map_err(io::Error::other)?;
    if matches.next().is_some() || !line.contains(" - fuse infinidysk ") {
        return Err(io::Error::other(
            "another mount already uses the FUSE directory",
        ));
    }
    // A path can be reused between open and the mountinfo snapshot. The open
    // descriptor keeps its mount ID from being recycled while we compare it.
    let info = read_proc(
        &format!("/proc/self/fdinfo/{}", fd.as_raw_fd()),
        super::MAX_PROC,
    )?;
    let id = str::from_utf8(&info)
        .map_err(io::Error::other)?
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:").map(str::trim));
    if id != line.split_whitespace().next() {
        return Err(io::Error::other("cannot verify the previous FUSE mount ID"));
    }
    let device = line
        .split_whitespace()
        .nth(2)
        .ok_or_else(|| io::Error::other("missing FUSE device number"))?;
    Ok(Some(device.to_owned()))
}

pub(super) async fn clear(dir: &Path) -> io::Result<Option<File>> {
    // A live but hung filesystem can block statfs. Keep it off Tokio's blocking
    // pool so shutdown can cancel the wait without waiting for that filesystem.
    let (tx, rx) = oneshot::channel();
    let path = dir.to_owned();
    std::thread::Builder::new()
        .name("mount-check".into())
        .spawn(move || {
            let _ = tx.send(stale_mount(&path));
        })?;
    let result = tokio::time::timeout(Duration::from_secs(3), rx)
        .await
        .map_err(|_| {
            io::Error::other("the previous FUSE mount did not respond within 3 seconds")
        })?;
    let Some((fd, lock)) = result.map_err(io::Error::other)?? else {
        return Ok(None);
    };
    if nix::unistd::geteuid().is_root() {
        // Target the inspected mount even if another one has since covered it.
        let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        umount2(path.as_str(), MntFlags::MNT_DETACH).map_err(|error| {
            io::Error::other(format!("cannot detach stale FUSE mount: {error}"))
        })?;
    } else {
        // The setuid helper accepts a pathname and checks the caller's ownership.
        // It cannot target our open descriptor like the root path above.
        let mut helper = tokio::process::Command::new("fusermount3")
            .arg("-uz")
            .arg(dir)
            .kill_on_drop(true)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                io::Error::other(format!(
                    "cannot run fusermount3 to detach stale FUSE mount: {error}"
                ))
            })?;
        let mut stderr = Vec::new();
        if let Some(pipe) = helper.stderr.take() {
            pipe.take(4096).read_to_end(&mut stderr).await?;
        }
        let status = helper.wait().await?;
        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr);
            let reason = stderr
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("no diagnostic");
            return Err(io::Error::other(format!(
                "cannot detach stale FUSE mount with fusermount3 ({status}): {reason}. Check the mount owner and permissions"
            )));
        }
    }
    info!(path = %dir.display(), "cleared a stale FUSE mount; the previous session did not unmount");
    Ok(Some(lock))
}
