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
    /// The lock file cannot be opened or created, or the filesystem does not support
    /// file locks.
    pub fn try_acquire(dir: &Path) -> io::Result<Attempt> {
        let path = dir.join(FILE_NAME);
        let file = open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Attempt::Acquired(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(Attempt::Busy(Busy { file, path })),
            Err(TryLockError::Error(error)) => Err(error),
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

/// Opens the lock file read-only when it exists, so a file another user created (a root
/// FUSE container before a non-root one) still locks; creates it otherwise.
fn open(path: &Path) -> io::Result<File> {
    match File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .or_else(|error| match error.kind() {
                // Another process created it between the two calls.
                io::ErrorKind::AlreadyExists => File::open(path),
                _ => Err(error),
            }),
        result => result,
    }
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
}
