//! Cleanup before a new FUSE session. Shutdown belongs to the session owner.

use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::process::{ExitStatus, Stdio};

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
fn stale_mount(dir: &Path) -> io::Result<Option<OwnedFd>> {
    // O_PATH works even when the mount no longer answers. Resolve aliases through
    // the descriptor so the comparison uses the same path as mountinfo.
    let fd = match open(dir, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let point = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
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
    match fstatfs(&fd) {
        Err(Errno::ENOTCONN) => Ok(Some(fd)),
        Ok(_) => Err(io::Error::other(
            "an active infinidysk mount already uses this directory",
        )),
        Err(error) => Err(error.into()),
    }
}

pub(super) async fn clear(dir: &Path) -> io::Result<()> {
    // A live but hung filesystem can block statfs. Keep it off Tokio's blocking
    // pool so shutdown can cancel the wait without waiting for that filesystem.
    let (tx, rx) = oneshot::channel();
    let path = dir.to_owned();
    std::thread::Builder::new()
        .name("mount-check".into())
        .spawn(move || {
            let _ = tx.send(stale_mount(&path));
        })?;
    let Some(fd) = rx.await.map_err(io::Error::other)?? else {
        return Ok(());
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
        check_helper(helper.wait().await?, &stderr)?;
    }
    info!(path = %dir.display(), "cleared a stale FUSE mount; the previous session did not unmount");
    Ok(())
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
}
