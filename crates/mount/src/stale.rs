//! Cleanup before a new FUSE session. Shutdown belongs to the session owner.

use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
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

pub(super) const PROBE_TIMEOUT: &str = "the previous FUSE mount did not respond within 3 seconds";

struct Stale {
    fd: OwnedFd,
    point: PathBuf,
    lock: File,
}

/// Inspect the old mount before starting a new session. An open directory can keep
/// the old mount attached even after the server has exited.
fn stale_mount(dir: &Path) -> io::Result<Option<Stale>> {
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
        let error = io::Error::from(error);
        io::Error::new(
            error.kind(),
            format!("cannot lock the previous FUSE mount for recovery: {error}"),
        )
    })?;
    match fstatfs(&fd) {
        Err(Errno::ENOTCONN) => Ok(Some(Stale { fd, point, lock })),
        Ok(_) => Err(io::Error::other(
            "an active infinidysk mount already uses this directory",
        )),
        Err(error) => Err(error.into()),
    }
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
    // Lazy unmount also detaches child mounts. Children can precede their
    // parent in mountinfo and may be visible through a different path.
    if let Some((id, _)) = entry
        && (descendant || lines().any(|line| line.split(|&b| b == b' ').nth(1) == Some(id)))
    {
        return Err(io::Error::other(
            "cannot detach a FUSE mount with child mounts",
        ));
    }
    Ok(entry)
}

fn mount_device(point: &Path, fd: &OwnedFd) -> io::Result<Option<String>> {
    let mounts = read_proc("/proc/self/mountinfo", 16 * 1024 * 1024)?;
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
        .map_err(|_| io::Error::other(PROBE_TIMEOUT))?;
    let Some(stale) = result.map_err(io::Error::other)?? else {
        return Ok(None);
    };
    let root = nix::unistd::geteuid().is_root();
    // Recheck under the lock after statfs. Keep both descriptors alive even
    // if shutdown cancels the caller while the kernel holds the namespace lock.
    let stale = tokio::task::spawn_blocking(move || {
        if mount_device(&stale.point, &stale.fd)?.is_none() {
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
    if !root {
        // The setuid helper accepts a pathname and checks the caller's ownership.
        // It cannot target our open descriptor like the root path above.
        let mut helper = tokio::process::Command::new("fusermount3")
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
        let mut stderr = Vec::new();
        if let Some(pipe) = helper.stderr.take() {
            pipe.take(4096).read_to_end(&mut stderr).await?;
        }
        check_helper(helper.wait().await?, &stderr)?;
    }
    info!(path = %dir.display(), "cleared a stale FUSE mount; the previous session did not unmount");
    Ok(Some(stale.lock))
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
        for child in [
            "33 32 0:44 / /another/path rw - tmpfs tmpfs rw",
            "33 21 0:44 / /mnt/disk/subdir rw - tmpfs tmpfs rw",
        ] {
            for rows in [format!("{root}\n{child}"), format!("{child}\n{root}")] {
                let error = super::mount_entry(rows.as_bytes(), point).unwrap_err();
                assert!(error.to_string().contains("child mounts"));
            }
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
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), super::clear(&point)).await;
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
