//! One running infinidysk per config folder.
//!
//! A replacement container can start while the previous one is still stopping: a
//! Kubernetes Deployment replaces a deleted or evicted pod at once, and a second Compose
//! project can point at the same folder. Two servers on one folder would share the
//! database and the workers, and the new one would detach the old one's FUSE mount at
//! startup. [`InstanceLock`] makes the second one wait until the first has exited.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// The lock file in the config folder. Its content is never read.
const FILE_NAME: &str = "infinidysk.lock";

/// Held while this process owns its config folder. The operating system releases it when
/// the process exits, so a killed server never leaves it behind.
#[must_use = "the config folder is owned only while the lock is held"]
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

/// What [`InstanceLock::try_acquire`] found.
#[derive(Debug)]
pub enum Attempt {
    Acquired(InstanceLock),
    /// Another process holds the lock; [`Busy::wait`] blocks until it is free.
    Busy(Busy),
}

/// Why [`InstanceLock::try_acquire`] could not lock the folder.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The lock file cannot be opened or created. The owner may still be running, so
    /// startup must stop.
    #[error("cannot open {}: {source}", path.display())]
    Open { path: PathBuf, source: io::Error },
    /// The file opened but the filesystem refused the lock, e.g. it has no file locks.
    #[error("cannot lock {}: {source}", path.display())]
    Lock { path: PathBuf, source: io::Error },
}

/// The lock file while another process holds it.
#[derive(Debug)]
pub struct Busy {
    file: File,
    path: PathBuf,
}

impl InstanceLock {
    /// Locks `dir` for this process without waiting.
    ///
    /// # Errors
    ///
    /// [`Error::Open`] when the lock file cannot be opened or created, [`Error::Lock`]
    /// when the filesystem does not support file locks.
    pub fn try_acquire(dir: &Path) -> Result<Attempt, Error> {
        let path = dir.join(FILE_NAME);
        let file = match open(&path) {
            Ok(file) => file,
            Err(source) => return Err(Error::Open { path, source }),
        };
        match file.try_lock() {
            Ok(()) => Ok(Attempt::Acquired(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(Attempt::Busy(Busy { file, path })),
            Err(TryLockError::Error(source)) => Err(Error::Lock { path, source }),
        }
    }
}

impl Busy {
    /// The lock file, for the log line.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Blocks until the other process releases the lock, then holds it.
    ///
    /// # Errors
    ///
    /// Locking fails for a reason other than the other holder.
    pub fn wait(self) -> io::Result<InstanceLock> {
        self.file.lock()?;
        Ok(InstanceLock { _file: self.file })
    }
}

/// Opens the lock file for writing and creates it when missing, because NFS version 4 locks only a
/// writable file. Falls back to read-only when this user cannot write it (a root FUSE
/// container created it before a non-root one) or the folder is read-only; filesystems
/// that lock without write access still lock it then.
fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .or_else(|error| match error.kind() {
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => File::open(path),
            _ => Err(error),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "infinidysk-instance-{}",
            infinidysk_core::ItemId::new()
        ));
        std::fs::create_dir_all(&dir).expect("created the test folder");
        dir
    }

    #[test]
    fn a_second_server_on_the_same_folder_waits_for_the_first() {
        let dir = folder();
        let Attempt::Acquired(first) = InstanceLock::try_acquire(&dir).expect("first attempt")
        else {
            panic!("a new folder is free");
        };
        let Attempt::Busy(busy) = InstanceLock::try_acquire(&dir).expect("second attempt") else {
            panic!("the second server must not own the folder while the first runs");
        };
        assert_eq!(busy.path(), dir.join(FILE_NAME));
        let (sent, received) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let lock = busy.wait().expect("waited");
            sent.send(()).expect("reported");
            lock
        });
        assert!(
            received.recv_timeout(Duration::from_millis(200)).is_err(),
            "the waiter must not proceed while the first server holds the lock"
        );
        drop(first);
        received
            .recv_timeout(Duration::from_secs(10))
            .expect("the waiter proceeds once the first server exits");
        let second = waiter.join().expect("the waiter finished");
        assert!(matches!(
            InstanceLock::try_acquire(&dir).expect("third attempt"),
            Attempt::Busy(_)
        ));
        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_existing_lock_file_is_reused_read_only() {
        let dir = folder();
        std::fs::write(dir.join(FILE_NAME), b"").expect("created the lock file");
        let mut permissions = std::fs::metadata(dir.join(FILE_NAME))
            .expect("read the lock file")
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(dir.join(FILE_NAME), permissions).expect("made it read-only");
        assert!(matches!(
            InstanceLock::try_acquire(&dir).expect("attempt"),
            Attempt::Acquired(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lock_file_that_cannot_be_opened_is_an_open_error() {
        let dir = folder();
        std::fs::create_dir(dir.join(FILE_NAME)).expect("created a folder in its place");
        assert!(matches!(
            InstanceLock::try_acquire(&dir),
            Err(Error::Open { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
