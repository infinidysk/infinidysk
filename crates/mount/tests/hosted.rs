//! Files a debrid account serves, read through the kernel. Needs Linux and `/dev/fuse`:
//! `cargo test -p infinidysk-mount --test hosted -- --ignored`.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Files stay open on purpose.

#[path = "../../vfs/tests/common/hosted.rs"]
mod common;

use std::fs::File;
use std::io::{self, Read as _};
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use common::{Library, MB};
use infinidysk_debrid::Suspension;
use infinidysk_mount::{Config, Invalidator, run};
use infinidysk_testkit::debrid::{HostFault, Target, When};
use infinidysk_vfs::Vfs;
use nix::sys::sendfile::sendfile;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The most the kernel keeps in flight of what it reads ahead.
const BACKGROUND: u16 = 4;

struct Mount {
    vfs: Arc<Vfs>,
    dir: PathBuf,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl Mount {
    async fn new(library: &Library) -> Self {
        let dir = library.dir.path().join("mnt");
        let vfs = Arc::new(library.vfs(dir.to_str().unwrap()));
        let cancel = CancellationToken::new();
        let (state, mut mounted) = tokio::sync::watch::channel(Err(String::new()));
        let config = Config {
            mount_dir: dir.clone(),
            uid: 0,
            gid: 0,
            max_read: 1 << 20,
            max_readahead: 8_000_000,
            max_background: BACKGROUND,
            epoch_times: false,
        };
        let invalidator = Arc::new(Invalidator::default());
        let run = run(Arc::clone(&vfs), invalidator, config, state, cancel.clone());
        let task = tokio::spawn(run);
        let limit = Duration::from_secs(10);
        let ready = tokio::time::timeout(limit, mounted.wait_for(Result::is_ok)).await;
        assert!(ready.is_ok_and(|r| r.is_ok()), "not mounted");
        Self {
            vfs,
            dir,
            cancel,
            task,
        }
    }

    /// Both names of file `index`: in its folder, and by its id.
    fn names(&self, library: &Library, index: usize) -> [PathBuf; 2] {
        let item = &library.files[index];
        [
            self.dir.join(&item.path[1..]),
            self.dir.join(item.id.ids_path()),
        ]
    }

    async fn stop(self) {
        self.cancel.cancel();
        let limit = Duration::from_secs(5);
        let ended = tokio::time::timeout(limit, self.task).await;
        ended.expect("the mount stops in time").unwrap();
    }
}

/// Sends the start of `file` with `sendfile`, which reads through the kernel's page cache.
fn sent(file: &File, len: u64) -> io::Result<Vec<u8>> {
    let (from, mut to) = UnixStream::pair()?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        to.read_to_end(&mut bytes).map(|_| bytes)
    });
    let mut at = 0_i64;
    let copied = loop {
        let left = usize::try_from(len - at.cast_unsigned()).unwrap();
        match sendfile(&from, file, Some(&mut at), left) {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            Err(error) => break Err(error.into()),
        }
    };
    drop(from);
    let bytes = reader.join().unwrap()?;
    copied.map(|()| bytes)
}

fn errno<T>(result: io::Result<T>) -> Option<i32> {
    result.err().map(|e| e.raw_os_error().unwrap())
}

const EIO: Option<i32> = Some(nix::libc::EIO);

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs /dev/fuse"]
async fn hosted_files_read_through_the_kernel_byte_for_byte() {
    let size = 12 * MB + 4097;
    for library in Library::both(&[size]).await {
        let library = Arc::new(library);
        let mount = Mount::new(&library).await;
        let names = mount.names(&library, 0);
        let checked = Arc::clone(&library);
        tokio::task::spawn_blocking(move || {
            for name in &names {
                assert_eq!(std::fs::metadata(name).unwrap().len(), size);
                let all = std::fs::read(name).unwrap();
                assert_eq!(all.len() as u64, size);
                assert!(checked.is_right(0, 0, &all), "whole file");
            }
            let file = Arc::new(File::open(&names[0]).unwrap());
            let read = |at: u64, len: usize| {
                let mut bytes = vec![0; len];
                let got = file.read_at(&mut bytes, at).unwrap();
                assert!(checked.is_right(0, at, &bytes[..got]), "{len} at {at}");
                got
            };
            assert_eq!(read(4095, 3), 3);
            assert_eq!(read(size - 1, 100), 1, "the last byte");
            assert_eq!(read(size, 100), 0, "the end");
            assert_eq!(read(7_654_321, 3_000_001), 3_000_001);
            assert_eq!(read(1, 1), 1, "far back");
            thread::scope(|scope| {
                for n in 0..8 {
                    let read = &read;
                    scope.spawn(move || assert_eq!(read(n * 1_300_007, 200_003), 200_003));
                }
            });
            let bytes = sent(&File::open(&names[1]).unwrap(), size).unwrap();
            assert_eq!(bytes.len() as u64, size);
            assert!(checked.is_right(0, 0, &bytes), "sendfile");
        })
        .await
        .unwrap();
        mount.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs /dev/fuse"]
async fn no_byte_of_a_revoked_account_stays_in_the_kernel() {
    const SIZE: u64 = 5 * MB;
    let library = Arc::new(Library::torbox(&[SIZE]).await);
    let mount = Mount::new(&library).await;
    let names = mount.names(&library, 0);
    let (checked, vfs) = (Arc::clone(&library), Arc::clone(&mount.vfs));
    let blocking = tokio::task::spawn_blocking(move || {
        let library = checked;
        let account = library.account();
        let served = || {
            let open = vfs.sessions().open();
            open.iter().map(|s| s.served()).sum::<u64>()
        };
        // Both names can have pages in the kernel now, each in an inode of its own.
        let open = names.clone().map(|name| File::open(name).unwrap());
        for file in &open {
            sent(file, SIZE).unwrap();
            let before = served();
            assert!(library.is_right(0, 0, &sent(file, SIZE).unwrap()));
            // Linux 6 answers from the pages that the first one left, 7.3 leaves none.
            println!("sendfile leaves pages behind: {}", served() == before);
        }

        account.suspend(Suspension::Unauthorized);
        for file in &open {
            assert_eq!(errno(file.read_at(&mut [0; 10], 0)), EIO, "at once");
        }
        let begun = Instant::now();
        for file in &open {
            while sent(file, SIZE).is_ok() {
                assert!(begun.elapsed() < Duration::from_secs(2), "old pages stay");
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(errno(sent(file, SIZE)), EIO);
        }
        println!("no page left after {:?}", begun.elapsed());
        for name in &names {
            assert_eq!(errno(File::open(name)), EIO, "a new open");
            assert_eq!(std::fs::metadata(name).unwrap().len(), SIZE);
        }

        // Handles from before stay ended. A new one reads anew.
        assert!(account.resume());
        assert_eq!(errno(open[0].read_at(&mut [0; 10], 0)), EIO);
        let again = File::open(&names[0]).unwrap();
        assert!(library.is_right(0, 0, &sent(&again, SIZE).unwrap()));
        account.suspend(Suspension::Plan);
    });
    blocking.await.unwrap();
    mount.stop().await;

    // A mount that starts while the account is suspended serves nothing either.
    let mount = Mount::new(&library).await;
    let names = mount.names(&library, 0);
    let account = library.account();
    let blocking = tokio::task::spawn_blocking(move || {
        for name in &names {
            assert_eq!(errno(File::open(name)), EIO);
        }
        account.resume();
        File::open(&names[0]).unwrap().read_at(&mut [0; 10], 0)
    });
    assert_eq!(blocking.await.unwrap().unwrap(), 10);
    mount.stop().await;
}

/// Runs `work` on a thread and returns how long it took, or panics after 3 seconds.
fn timed(what: &str, work: impl FnOnce() + Send + 'static) -> Duration {
    let (done, ended) = channel();
    let begun = Instant::now();
    thread::spawn(move || {
        work();
        let _ = done.send(());
    });
    let limit = Duration::from_secs(3);
    assert!(ended.recv_timeout(limit).is_ok(), "{what} hangs");
    begun.elapsed()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs /dev/fuse"]
async fn stalled_hosted_reads_leave_the_rest_of_the_mount_alone() {
    let library = Arc::new(Library::torbox(&[20 * MB, 5 * MB]).await);
    let stalled = Target::file(&library.pack, 0);
    let host = library.fake.host();
    host.fault(stalled, When::Always, HostFault::Hang);
    let mount = Mount::new(&library).await;
    let ([slow, _], [other, _]) = (mount.names(&library, 0), mount.names(&library, 1));
    let dir = mount.dir.clone();

    // More than the kernel keeps in flight when it reads ahead. The last one is a process.
    let mut reads = Vec::new();
    for _ in 0..=BACKGROUND {
        let slow = slow.clone();
        reads.push(thread::spawn(move || {
            errno(File::open(slow).unwrap().read_at(&mut [0; 4096], 0))
        }));
    }
    // `cat` goes through the page cache on some systems. The kernel then holds up every open of
    // the file, and its reads outlive the process.
    let mut killed = Command::new("dd")
        .arg(format!("if={}", slow.display()))
        .args(["of=/dev/null", "bs=4096", "count=1"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let account = library.account();
    let waiting = usize::from(BACKGROUND) + 2;
    let all_wait = {
        let vfs = Arc::clone(&mount.vfs);
        move |n: usize| {
            let open = vfs.sessions().open();
            open.iter().filter(|s| s.waiting().is_some()).count() == n
        }
    };
    until("every read waits", || all_wait(waiting)).await;

    let checked = Arc::clone(&library);
    let work = tokio::task::spawn_blocking(move || {
        let list = dir.join("content/tv/pack");
        timed("stat", {
            let slow = slow.clone();
            move || assert_eq!(std::fs::metadata(slow).unwrap().len(), 20 * MB)
        });
        timed("readdir", move || {
            assert_eq!(std::fs::read_dir(list).unwrap().count(), 3);
        });
        let read = timed("another hosted file", move || {
            let bytes = std::fs::read(other).unwrap();
            assert!(checked.is_right(1, 0, &bytes) && bytes.len() as u64 == 5 * MB);
        });
        println!("another hosted file took {read:?}");
    });
    work.await.unwrap();

    // The reader of a killed process goes, and its request with it.
    killed.kill().unwrap();
    killed.wait().unwrap();
    until("the killed read ends", || {
        account.usage().open_reads == waiting - 1 && all_wait(waiting - 1)
    })
    .await;
    // Reads that wait for the account do not hold up the shutdown.
    mount.stop().await;
    for read in reads {
        assert!(read.join().unwrap().is_some(), "no bytes came");
    }
    assert_eq!(account.usage().open_reads, 0);
}

async fn until(what: &str, check: impl Fn() -> bool) {
    let begun = Instant::now();
    while !check() {
        assert!(begun.elapsed() < Duration::from_secs(5), "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
