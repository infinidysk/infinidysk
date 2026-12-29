//! Mounts the tree and reads it through the kernel. Needs Linux, `/dev/fuse` and root (the
//! test switches filesystem UID for cross-UID checks): `cargo test -p infinidysk-mount -- --ignored`.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use infinidysk_core::{
    BlobId, FileMeta, ItemId, ItemKind, JobId, NzbFile, Segment, Segments, blob,
};
use infinidysk_db::{Db, HistoryEntry, Item, JobStatus};
use infinidysk_mount::{Config, run};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_stream::Budget;
use infinidysk_testkit::{LoopbackServer, post};
use infinidysk_vfs::{Tracing, Vfs};
use nix::sys::statvfs::{FsFlags, statvfs};
use tokio_util::sync::CancellationToken;

const ARTICLE: usize = 4096;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs /dev/fuse and root for cross-UID checks"]
#[allow(clippy::significant_drop_tightening)] // Capture the session before changing bytes; apply consumes it afterward.
async fn reads_the_tree_through_the_kernel() {
    assert!(
        nix::unistd::geteuid().is_root(),
        "cross-UID checks require root"
    );
    let data: Vec<u8> = (0..5 * ARTICLE + 77)
        .map(|i| u8::try_from(i * 13 % 251).unwrap())
        .collect();
    let articles = post("a", "a.mkv", &data, ARTICLE);
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let pool = Pool::new(endpoint, config, Downloads::new(32)).unwrap();
    let client = Arc::new(Client::new([Provider {
        pool,
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));
    let repaired = Arc::new(AtomicBool::new(false));
    client.set_repairs(Box::new({
        let repaired = Arc::clone(&repaired);
        let file_size = data.len() as u64;
        let bodies: std::collections::HashMap<_, _> = articles
            .iter()
            .enumerate()
            .map(|(index, article)| {
                let start = index * ARTICLE;
                let data: Vec<u8> = data[start..(start + ARTICLE).min(data.len())]
                    .iter()
                    .map(|byte| byte ^ 0x80)
                    .collect();
                (
                    article.message_id.clone(),
                    infinidysk_nntp::Body {
                        announced: data.len() as u64,
                        data: data.into(),
                        offset: start as u64,
                        file_size,
                        part: None,
                        total: None,
                    },
                )
            })
            .collect();
        move |key| {
            if !repaired.load(Ordering::SeqCst) {
                return None;
            }
            let infinidysk_nntp::RepairKey::Article(id) = key else {
                return None;
            };
            let body = bodies.get(id)?.clone();
            Some(Box::pin(async move { Ok(Some(body)) }))
        }
    }));

    let tmp = std::env::temp_dir().join(format!("infinidysk-fuse-{}", ItemId::new()));
    std::fs::create_dir_all(&tmp).unwrap();
    let db = Db::connect(&format!("sqlite:{}", tmp.join("db.sqlite").display()))
        .await
        .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let job = Item::child(&tv, "my job", ItemKind::Directory).unwrap();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: articles
                .iter()
                .enumerate()
                .map(|(i, a)| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(ARTICLE.min(data.len() - i * ARTICLE)).unwrap(),
                    number: None,
                    fallbacks: Vec::new(),
                })
                .collect(),
            ..Segments::default()
        },
        proof: None,
    });
    let mut file = Item::child(&job, "a.mkv", ItemKind::NzbFile).unwrap();
    let blob_id = BlobId::new();
    file.size = Some(meta.size());
    file.meta_blob = Some(blob_id);
    let encoded = blob::encode_meta(&meta).unwrap();
    // Larger than a single kernel READDIRPLUS reply, even with 64 KiB pages.
    let mut directories: Vec<_> = (0..512)
        .map(|i| Item::child(&content, &format!("dir-{i:04}"), ItemKind::Directory).unwrap())
        .collect();
    directories.push(tv);
    db.insert(&directories, &[]).await.unwrap();
    let history = HistoryEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "job.nzb".into(),
        job_name: "my job".into(),
        category: "tv".into(),
        status: JobStatus::Completed,
        total_bytes: 0,
        download_seconds: 0,
        fail_message: None,
        download_dir: Some(job.id),
        nzb_blob: None,
        storage: None,
    };
    db.add_history(&history, &[job, file.clone()], &[(blob_id, &encoded)])
        .await
        .unwrap();

    let mount = tmp.join("mnt");
    let mount_str = mount.to_str().unwrap().to_owned();
    let cancel = CancellationToken::new();
    let (state, mut kernel) = tokio::sync::watch::channel(Err(String::new()));
    let vfs = Arc::new(
        Vfs::new(
            db.clone(),
            client,
            Budget::new(1 << 20),
            1 << 20,
            &mount_str,
        )
        .with_repair_publisher(),
    );
    vfs.sessions().set_tracing(Some(Tracing {
        until: Instant::now() + Duration::from_secs(600),
        capacity: 10_000,
    }));
    let invalidator = Arc::new(infinidysk_mount::Invalidator::default());
    let task = tokio::spawn(run(
        Arc::clone(&vfs),
        Arc::clone(&invalidator),
        Config {
            mount_dir: mount.clone(),
            uid: 1234,
            gid: 5678,
            max_read: 1 << 20,
            max_readahead: 5_000_000,
            max_background: 64,
            epoch_times: false,
        },
        state,
        cancel.clone(),
    ));

    let rt = tokio::runtime::Handle::current();
    let read_vfs = Arc::clone(&vfs);
    let checks = tokio::task::spawn_blocking(move || {
        let readme = mount.join("README");
        for _ in 0..100 {
            if readme.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let mut root: Vec<_> = std::fs::read_dir(&mount)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        root.sort();
        assert_eq!(
            root,
            [".ids", "README", "completed-symlinks", "content", "nzbs"]
        );
        infinidysk_mount::answers(&mount).unwrap();
        let stats = statvfs(&mount).unwrap();
        assert!(
            stats
                .flags()
                .contains(FsFlags::ST_NOSUID | FsFlags::ST_NODEV)
        );
        assert_eq!(stats.block_size(), 1 << 20);
        assert_eq!(stats.fragment_size(), 1 << 20);

        let mut listed: Vec<_> = std::fs::read_dir(mount.join("content"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        listed.sort();
        assert!(listed.iter().eq(directories.iter().map(|dir| &dir.name)));

        let plain = mount.parent().unwrap().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(
            infinidysk_mount::answers(&plain).is_err(),
            "not a FUSE mount"
        );

        let path = mount.join("content/tv/my job/a.mkv");
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.len(), data.len() as u64);
        assert_eq!(std::os::unix::fs::MetadataExt::uid(&meta), 1234);
        // No bytes of this inode have been read. A READ that arrives while a repair holds
        // the file closed waits, then gets the bytes; an I/O error would end a playback.
        let uncached = std::fs::File::open(&path).unwrap();
        let fence = read_vfs.read_fence(file.id);
        rt.block_on(fence.write()).block(); // Selects this file for the publication.
        let publication = read_vfs.begin_publication(BlobId::new(), &[]).unwrap();
        rt.block_on(invalidator.flush(publication.items())).unwrap();
        let mut writers = rt.block_on(publication.writers());
        let (sent, received) = std::sync::mpsc::channel();
        let reading = std::thread::spawn(move || {
            let result = std::os::unix::fs::FileExt::read_at(&uncached, &mut [0; 1], 0);
            sent.send(result).unwrap();
        });
        assert!(received.recv_timeout(Duration::from_millis(200)).is_err());
        let shutdown = CancellationToken::new();
        let refresh = invalidator
            .prepare(&mut writers)
            .unwrap()
            .finish(&publication, &shutdown)
            .unwrap();
        drop(writers);
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), refresh).await })
            .expect("the refresh and the READ cannot wait for each other")
            .unwrap();
        drop(publication);
        let reply = received.recv_timeout(Duration::from_secs(2));
        assert_eq!(reply.expect("the READ goes on").unwrap(), 1);
        reading.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), data, "whole file");
        let mut f = std::fs::File::open(&path).unwrap();
        f.seek(SeekFrom::Start(4090)).unwrap();
        let mut buf = [0; 20];
        f.read_exact(&mut buf).unwrap();
        assert_eq!(buf, data[4090..4110]);

        // Concurrent reads on one handle reach the mount out of order.
        let f = Arc::new(f);
        let readers: Vec<_> = (0..8)
            .map(|i| {
                let f = Arc::clone(&f);
                std::thread::spawn(move || {
                    let offset = (i * 2731) % (5 * ARTICLE);
                    let mut buf = [0; 1000];
                    std::os::unix::fs::FileExt::read_exact_at(&*f, &mut buf, offset as u64)
                        .unwrap();
                    (offset, buf)
                })
            })
            .collect();
        for reader in readers {
            let (offset, buf) = reader.join().unwrap();
            assert_eq!(buf, data[offset..offset + 1000], "read at {offset}");
        }

        // Needs `/sys/devices/virtual/bdi` writable; the kernel keeps whole pages, so
        // 5,000,000 bytes rounds up.
        let dev = std::os::linux::fs::MetadataExt::st_dev(&std::fs::metadata(&mount).unwrap());
        let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
        let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
        let kb: u64 =
            std::fs::read_to_string(format!("/sys/class/bdi/{major}:{minor}/read_ahead_kb"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
        assert!(
            (5_000_000..5_000_000 + 65_536).contains(&(kb * 1024)),
            "read_ahead_kb {kb}"
        );

        let link = mount.join("completed-symlinks/tv/my job/a.mkv");
        let target = std::fs::read_link(&link).unwrap();
        assert!(target.starts_with(&mount_str), "{}", target.display());
        assert_eq!(
            std::fs::read(&link).unwrap(),
            data,
            "link resolves through /.ids"
        );
        assert!(
            std::fs::write(mount.join("README"), b"x").is_err(),
            "read-only"
        );
        assert!(std::fs::remove_dir(mount.join("completed-symlinks/tv")).is_err());
        assert!(std::fs::remove_file(&path).is_err());
        assert!(std::fs::rename(&path, mount.join("content/tv/b.mkv")).is_err());
        // .NET clears ReadOnly with chmod before a move; accepted, nothing changes.
        std::fs::set_permissions(&link, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();

        // Arr apps move a link by linking the new path, then unlinking the old one; then
        // they delete the emptied job folder. A PGID group member may.
        let library = mount.parent().unwrap().join("library.mkv");
        std::os::unix::fs::symlink(&target, &library).unwrap();
        let job_dir = mount.join("completed-symlinks/tv/my job");
        let category = mount.join("completed-symlinks/tv");
        // Filesystem credentials stay confined to this disposable thread.
        std::thread::spawn(move || {
            let group = nix::unistd::Gid::from_raw(5678);
            let user = nix::unistd::Uid::from_raw(4321);
            nix::unistd::setfsgid(group);
            nix::unistd::setfsuid(user);
            assert_eq!(nix::unistd::setfsgid(group), group, "fsgid must change");
            assert_eq!(nix::unistd::setfsuid(user), user, "fsuid must change");
            std::fs::remove_file(&link)?;
            assert!(std::fs::symlink_metadata(&link).is_err(), "link is gone");
            assert!(std::fs::remove_file(&link).is_err(), "already gone");
            assert_eq!(std::fs::read_dir(&job_dir)?.count(), 0);
            std::fs::remove_dir(&job_dir)?;
            assert!(!job_dir.exists(), "job folder is gone");
            assert_eq!(std::fs::read_dir(&category)?.count(), 0);
            Ok::<(), std::io::Error>(())
        })
        .join()
        .unwrap()
        .expect("a PGID group member can delete links and job folders");
        assert_eq!(
            std::fs::read(&library).unwrap(),
            data,
            "the moved link still plays"
        );
        assert!(std::fs::remove_dir(mount.join("completed-symlinks/tv")).is_err());

        // Both aliases have cached pages. Repair must update even already-open files.
        let alias = std::fs::File::open(&target).unwrap();
        let mut bytes = vec![0; data.len()];
        std::os::unix::fs::FileExt::read_exact_at(&alias, &mut bytes, 0).unwrap();
        assert_eq!(bytes, data);
        let fence = read_vfs.read_fence(file.id);
        for enabled in [true, false] {
            let mut writers = [rt.block_on(fence.write())];
            let publication = invalidator.prepare(&mut writers).unwrap();
            repaired.store(enabled, Ordering::SeqCst);
            rt.block_on(publication.apply()).unwrap();
            drop(writers);
            let expected: Vec<_> = data
                .iter()
                .map(|byte| if enabled { byte ^ 0x80 } else { *byte })
                .collect();
            for opened in [&*f, &alias] {
                std::os::unix::fs::FileExt::read_exact_at(opened, &mut bytes, 0).unwrap();
                assert_eq!(bytes, expected);
            }
        }

        // Reads on an open file must not need the database: once its attributes expire,
        // the next buffered read refreshes them with a GETATTR on its handle before serving
        // even cached bytes. Nothing touches the file while they expire.
        rt.block_on(db.close());
        std::thread::sleep(Duration::from_secs(32)); // past the mount's 30 s ATTR_TTL
        let mut buf = [0; 20];
        std::os::unix::fs::FileExt::read_exact_at(&*f, &mut buf, 4090).unwrap();
        assert_eq!(buf, data[4090..4110], "read after the database closed");
    });
    let result = checks.await;
    // What the mount reports is what the kernel took, and the queue drains once the last
    // close is answered.
    let reported = tokio::time::timeout(Duration::from_secs(5), kernel.wait_for(Result::is_ok))
        .await
        .ok()
        .and_then(|k| (*k.ok()?).clone().ok());
    let mut waiting = None;
    for _ in 0..100 {
        waiting = reported.as_ref().and_then(infinidysk_vfs::Kernel::waiting);
        if waiting == Some(0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the mount stops after cancellation")
        .unwrap();
    result.unwrap();
    let reported = reported.expect("the mount reports its kernel limits");
    assert_eq!(reported.max_background, Some(64));
    assert_eq!(reported.congestion_threshold, Some(48));
    assert_eq!(waiting, Some(0));

    // Every traced FUSE read is timed from its arrival to its reply, and the open's own
    // work before the stream started is kept.
    let traced = vfs.sessions().traced();
    assert!(!traced.is_empty(), "reads were traced");
    let mut requests = 0;
    for session in &traced {
        let summary = session.trace.as_ref().unwrap().summary();
        assert_eq!(summary.requests_pending, 0, "no request left behind");
        assert_eq!(summary.requests_unmatched, 0);
        assert_eq!(summary.requests_failed, 0);
        assert!(summary.open_before_ns.is_some(), "the open replied");
        assert_eq!(session.handle().is_some(), summary.open_reply_ns.is_some());
        if summary.requests > 0 {
            assert!(summary.first_request_ns.is_some());
            assert!(summary.first_reply_ns.is_some());
            assert!(summary.in_request_ns > 0);
        }
        requests += summary.requests;
    }
    assert!(requests > 0, "reads reached the daemon");
    let ops = vfs.sessions().fuse_ops();
    assert!(ops.seen > 0, "metadata calls were counted while tracing");
    assert_eq!(ops.seen, ops.fast + ops.listed.len() as u64 + ops.dropped);
    assert!(
        vfs.sessions().pending_ops().is_empty(),
        "every metadata call replied"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs /dev/fuse and the FUSE control filesystem"]
async fn the_smallest_background_limit_reaches_the_kernel() {
    let tmp = std::env::temp_dir().join(format!("infinidysk-fuse-{}", ItemId::new()));
    std::fs::create_dir_all(&tmp).unwrap();
    let db = Db::connect(&format!("sqlite:{}", tmp.join("db.sqlite").display()))
        .await
        .unwrap();
    let mount = tmp.join("mnt");
    let mount_str = mount.to_str().unwrap().to_owned();
    let vfs = Arc::new(Vfs::new(
        db.clone(),
        Arc::new(Client::new([])),
        Budget::new(1 << 20),
        1 << 20,
        &mount_str,
    ));
    let cancel = CancellationToken::new();
    let (state, mut kernel) = tokio::sync::watch::channel(Err(String::new()));
    let task = tokio::spawn(run(
        vfs,
        Arc::new(infinidysk_mount::Invalidator::default()),
        Config {
            mount_dir: mount.clone(),
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            max_read: 1 << 20,
            max_readahead: 5_000_000,
            max_background: 1,
            epoch_times: false,
        },
        state,
        cancel.clone(),
    ));
    let reported = tokio::time::timeout(Duration::from_secs(10), kernel.wait_for(Result::is_ok))
        .await
        .ok()
        .and_then(|k| (*k.ok()?).clone().ok());
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the mount stops after cancellation")
        .unwrap();
    db.close().await;
    std::fs::remove_dir_all(&tmp).ok();
    let reported = reported.expect("the mount reports its kernel limits");
    assert_eq!(reported.max_background, Some(1));
    // Linux ignores a threshold of 0 in INIT and keeps its default of 9.
    assert_eq!(reported.congestion_threshold, Some(1));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs /dev/fuse"]
async fn busy_unmount_retries_until_open_file_closes() {
    struct MessageMatcher(bool);

    impl tracing::field::Visit for MessageMatcher {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message"
                && format!("{value:?}").contains("FUSE unmount busy; retrying")
            {
                self.0 = true;
            }
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" && value.contains("FUSE unmount busy; retrying") {
                self.0 = true;
            }
        }
    }

    struct BusySubscriber(&'static tokio::sync::Notify);

    impl tracing::Subscriber for BusySubscriber {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.target() == "infinidysk_mount"
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut matcher = MessageMatcher(false);
            event.record(&mut matcher);
            if matcher.0 {
                self.0.notify_one();
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    static BUSY: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let _ = tracing::subscriber::set_global_default(BusySubscriber(&BUSY));
    });

    let tmp = std::env::temp_dir().join(format!("infinidysk-fuse-{}", ItemId::new()));
    std::fs::create_dir_all(&tmp).unwrap();
    let db = Db::connect(&format!("sqlite:{}", tmp.join("db.sqlite").display()))
        .await
        .unwrap();
    let mount = tmp.join("mnt");
    let mount_str = mount.to_str().unwrap().to_owned();
    let vfs = Arc::new(Vfs::new(
        db.clone(),
        Arc::new(Client::new([])),
        Budget::new(1 << 20),
        1 << 20,
        &mount_str,
    ));
    let cancel = CancellationToken::new();
    let (state, mut kernel) = tokio::sync::watch::channel(Err(String::new()));
    let task = tokio::spawn(run(
        vfs,
        Arc::new(infinidysk_mount::Invalidator::default()),
        Config {
            mount_dir: mount.clone(),
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            max_read: 1 << 20,
            max_readahead: 1_000_000,
            max_background: 16,
            epoch_times: false,
        },
        state,
        cancel.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(10), kernel.wait_for(Result::is_ok))
        .await
        .expect("mount starts")
        .unwrap();

    let open_file = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking({
            let readme = mount.join("README");
            move || std::fs::File::open(readme)
        }),
    )
    .await
    .expect("opening README does not hang")
    .unwrap()
    .unwrap();

    let mut busy_seen = std::pin::pin!(BUSY.notified());
    busy_seen.as_mut().enable();
    cancel.cancel();

    tokio::time::timeout(Duration::from_secs(2), busy_seen)
        .await
        .expect("first unmount attempt hits EBUSY and starts retrying");
    assert!(
        !task.is_finished(),
        "mount must keep retrying EBUSY instead of detaching immediately"
    );
    tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking({
            let mount = mount.clone();
            move || infinidysk_mount::answers(&mount)
        }),
    )
    .await
    .expect("checking mount stays responsive")
    .unwrap()
    .expect("mount stays attached and serving metadata after EBUSY");

    tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || drop(open_file)),
    )
    .await
    .expect("closing the open file finishes")
    .unwrap();

    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("mount unmounts cleanly once the open file closes")
        .unwrap();

    let (answers_err, entry_count) = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking({
            let mount = mount.clone();
            move || {
                (
                    infinidysk_mount::answers(&mount).is_err(),
                    std::fs::read_dir(&mount).unwrap().count(),
                )
            }
        }),
    )
    .await
    .expect("checking detached mount finishes")
    .unwrap();
    assert!(answers_err, "mount detached cleanly");
    assert_eq!(
        entry_count, 0,
        "mount point is a plain empty directory, not a dead ENOTCONN mount"
    );

    db.close().await;
    std::fs::remove_dir_all(&tmp).ok();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs /dev/fuse"]
async fn restart_waits_for_a_live_mount_then_clears_it_with_a_directory_still_open() {
    let mount = std::env::temp_dir().join(format!("infinidysk busy {}", ItemId::new()));
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let start = || {
        let cancel = CancellationToken::new();
        let (state, kernel) = tokio::sync::watch::channel(Err(String::new()));
        let task = tokio::spawn(run(
            Arc::new(Vfs::new(
                db.clone(),
                Arc::new(Client::new([])),
                Budget::new(1 << 20),
                1 << 20,
                mount.to_str().unwrap(),
            )),
            Arc::new(infinidysk_mount::Invalidator::default()),
            Config {
                mount_dir: mount.clone(),
                uid: nix::unistd::geteuid().as_raw(),
                gid: nix::unistd::getegid().as_raw(),
                max_read: 1 << 20,
                max_readahead: 1_000_000,
                max_background: 16,
                epoch_times: false,
            },
            state,
            cancel.clone(),
        ));
        (cancel, kernel, task)
    };
    let limit = Duration::from_secs(10);
    let (stop, mut first, old) = start();
    tokio::time::timeout(limit, first.wait_for(Result::is_ok))
        .await
        .unwrap()
        .unwrap();
    let held = tokio::time::timeout(limit, tokio::fs::File::open(&mount))
        .await
        .unwrap()
        .unwrap();

    let (cancel, mut second, new) = start();
    tokio::time::timeout(limit, second.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(
        second
            .borrow()
            .as_ref()
            .unwrap_err()
            .contains("active infinidysk mount")
    );
    tokio::time::timeout(limit, tokio::fs::metadata(mount.join("README")))
        .await
        .unwrap()
        .unwrap();

    // Keep the descriptor past the entire retry budget and through the next mount.
    stop.cancel();
    tokio::time::timeout(limit, old).await.unwrap().unwrap();
    tokio::time::timeout(limit, second.wait_for(Result::is_ok))
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(limit, tokio::fs::metadata(mount.join("README")))
        .await
        .unwrap()
        .unwrap();
    drop(held);
    cancel.cancel();
    tokio::time::timeout(limit, new).await.unwrap().unwrap();
    db.close().await;
    std::fs::remove_dir(mount).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs /dev/fuse"]
async fn buffered_fuse_reads_never_cache_a_failed_copy_before_crc() {
    use infinidysk_stream::Cache;
    use infinidysk_testkit::{Corpus, Impairment};

    // One 512 KiB segment split across four 128 KiB FUSE READs: without whole-article
    // mode, the first three READs complete with streamed bytes of the failed copy and
    // stay in the kernel page cache. A single segment also prevents slow-outlier hedging
    // from racing the primary copy before its CRC fails at `=yend`.
    const SEG: usize = 512 * 1024;
    fn header_line(body: &[u8]) -> &[u8] {
        body.split(|&b| b == b'\n').next().unwrap()
    }
    let corpus = Corpus::generate(1025, 1, SEG);
    let key = b"pcrc32=";
    let wire = &corpus.articles[0].wire;
    let at = wire.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
    let good = &wire[at..at + 8];
    let other = Corpus::generate(7, 1, SEG).articles.remove(0).wire;
    let other_at = other.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
    let mut first = corpus.articles.clone();
    first[0].wire = [&other[..other_at], good, &other[other_at + 8..]].concat();
    assert_eq!(
        header_line(&first[0].wire),
        header_line(&corpus.articles[0].wire),
        "bad copy must pass yEnc placement checks and fail only at CRC"
    );

    // Slow primary (256 KiB/s = 2 s) fails CRC at `=yend`; backup has the checked copy.
    let slow = Impairment {
        bandwidth: Some((SEG / 2) as u64),
        ..Impairment::default()
    };
    let primary = LoopbackServer::start_impaired(first, slow).await.unwrap();
    let backup = LoopbackServer::start(corpus.articles.clone())
        .await
        .unwrap();
    let downloads = Downloads::new(16);
    let pool_config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let pool_for = |server: &LoopbackServer| {
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        Pool::new(endpoint, pool_config, Arc::clone(&downloads)).unwrap()
    };
    let client = Arc::new(Client::new([
        Provider {
            pool: pool_for(&primary),
            key: "primary".into(),
            name: String::new(),
            priority: 0,
            backbone: None,
        },
        Provider {
            pool: pool_for(&backup),
            key: "backup".into(),
            name: String::new(),
            priority: 1,
            backbone: None,
        },
    ]));

    let tmp = std::env::temp_dir().join(format!("infinidysk-fuse-{}", ItemId::new()));
    std::fs::create_dir_all(&tmp).unwrap();
    let db = Db::connect(&format!("sqlite:{}", tmp.join("db.sqlite").display()))
        .await
        .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: corpus
                .articles
                .iter()
                .map(|a| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(SEG).unwrap(),
                    number: None,
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: true,
            ..Segments::default()
        },
        proof: None,
    });
    let mut file = Item::child(&content, "sample.mkv", ItemKind::NzbFile).unwrap();
    let blob_id = BlobId::new();
    file.size = Some(meta.size());
    file.meta_blob = Some(blob_id);
    let encoded = blob::encode_meta(&meta).unwrap();
    db.insert(std::slice::from_ref(&file), &[(blob_id, &encoded)])
        .await
        .unwrap();

    let mount = tmp.join("mnt");
    let mount_str = mount.to_str().unwrap().to_owned();
    let cancel = CancellationToken::new();
    let (state, mut kernel) = tokio::sync::watch::channel(Err(String::new()));
    let vfs = Arc::new(
        Vfs::new(
            db.clone(),
            client,
            Budget::new(4 * SEG),
            (2 * SEG) as u64,
            &mount_str,
        )
        .with_cache(Arc::new(Cache::new(true, 4 * SEG as u64))),
    );
    let task = tokio::spawn(run(
        vfs,
        Arc::new(infinidysk_mount::Invalidator::default()),
        Config {
            mount_dir: mount.clone(),
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            // 128 KiB requests end inside the 512 KiB segment.
            max_read: 128 * 1024,
            max_readahead: 128 * 1024,
            max_background: 16,
            epoch_times: false,
        },
        state,
        cancel.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(10), kernel.wait_for(Result::is_ok))
        .await
        .expect("mount starts")
        .unwrap();

    let expected = corpus.data;
    let path = mount.join("content/sample.mkv");
    let checks = tokio::task::spawn_blocking(move || {
        let read_buffered = || {
            let mut f = std::fs::File::open(&path).unwrap();
            let mut out = Vec::with_capacity(expected.len());
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                let n = f.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            out
        };
        assert_eq!(read_buffered(), expected, "first buffered open");
        assert_eq!(read_buffered(), expected, "second buffered open from cache");
    });
    let result = tokio::time::timeout(Duration::from_secs(15), checks)
        .await
        .expect("buffered FUSE reads finish");
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("mount stops after cancellation")
        .unwrap();
    db.close().await;
    std::fs::remove_dir_all(&tmp).ok();
    result.unwrap();
    let id = &corpus.articles[0].message_id;
    assert_eq!(primary.body_counts().get(id), Some(&1));
    assert_eq!(backup.body_counts().get(id), Some(&1));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs /dev/fuse"]
async fn killing_a_blocked_reader_cancels_only_its_own_request() {
    use std::os::unix::process::ExitStatusExt as _;

    use nix::fcntl::{OFlag, open};

    const LIMIT: Duration = Duration::from_secs(10);
    let data: Vec<u8> = (0..2 * ARTICLE + 77)
        .map(|i| u8::try_from(i * 13 % 251).unwrap())
        .collect();
    let articles = post("kill", "sample.mkv", &data, ARTICLE);
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Downloads::new(16)).unwrap(),
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));

    let tmp = std::env::temp_dir().join(format!("infinidysk-fuse-{}", ItemId::new()));
    std::fs::create_dir_all(&tmp).unwrap();
    let db = Db::connect(&format!("sqlite:{}", tmp.join("db.sqlite").display()))
        .await
        .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: articles
                .iter()
                .enumerate()
                .map(|(i, a)| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(ARTICLE.min(data.len() - i * ARTICLE)).unwrap(),
                    number: None,
                    fallbacks: Vec::new(),
                })
                .collect(),
            ..Segments::default()
        },
        proof: None,
    });
    let mut file = Item::child(&content, "sample.mkv", ItemKind::NzbFile).unwrap();
    let blob_id = BlobId::new();
    file.size = Some(meta.size());
    file.meta_blob = Some(blob_id);
    let encoded = blob::encode_meta(&meta).unwrap();
    db.insert(std::slice::from_ref(&file), &[(blob_id, &encoded)])
        .await
        .unwrap();

    let mount = tmp.join("mnt");
    let vfs = Arc::new(
        Vfs::new(
            db.clone(),
            client,
            Budget::new(1 << 20),
            1 << 20,
            mount.to_str().unwrap(),
        )
        .with_repair_publisher(),
    );
    vfs.sessions().set_tracing(Some(Tracing {
        until: Instant::now() + Duration::from_secs(600),
        capacity: 10_000,
    }));
    let cancel = CancellationToken::new();
    let (state, mut kernel) = tokio::sync::watch::channel(Err(String::new()));
    let task = tokio::spawn(run(
        Arc::clone(&vfs),
        Arc::new(infinidysk_mount::Invalidator::default()),
        Config {
            mount_dir: mount.clone(),
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            max_read: 1 << 20,
            max_readahead: 1_000_000,
            max_background: 16,
            epoch_times: false,
        },
        state,
        cancel.clone(),
    ));
    tokio::time::timeout(LIMIT, kernel.wait_for(Result::is_ok))
        .await
        .expect("mount starts")
        .unwrap();

    let path = mount.join("content/sample.mkv");
    // In its own task, so a failed check still unmounts below. Its panic drops `held`,
    // which lets every blocked open finish.
    let checks = tokio::spawn(async move {
        let opens = || -> Vec<u64> {
            let pending = vfs.sessions().pending_ops().into_iter();
            pending
                .filter(|p| p.op == "open")
                .map(|p| p.request)
                .collect()
        };
        let blocked = async |count| {
            tokio::time::timeout(LIMIT, async {
                while opens().len() != count {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
        };
        // An open waits here, as it does while a repair is saved. The kernel keeps even a
        // killed caller waiting for the reply, so only an answered INTERRUPT frees it.
        let fence = vfs.read_fence(file.id);
        let held = fence.write().await;
        let mut victim = tokio::process::Command::new("cat")
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        blocked(1).await.expect("the victim's open waits");
        let killed = opens()[0];
        // Not `File::open`, which would retry an `EINTR` meant for the victim.
        let survivor = tokio::task::spawn_blocking({
            let path = path.clone();
            move || {
                open(
                    &path,
                    OFlag::O_RDONLY | OFlag::O_CLOEXEC,
                    nix::sys::stat::Mode::empty(),
                )
            }
        });
        blocked(2).await.expect("the survivor's open waits too");
        let mut left = opens();
        left.retain(|request| *request != killed);

        victim.start_kill().unwrap();
        let status = tokio::time::timeout(LIMIT, victim.wait())
            .await
            .expect("a killed reader exits while its open is still blocked")
            .unwrap();
        assert_eq!(status.signal(), Some(9), "{status}");
        assert_eq!(opens(), left, "only the victim's request ended");

        drop(held);
        let survivor = tokio::time::timeout(LIMIT, survivor)
            .await
            .expect("the survivor's open finishes")
            .unwrap()
            .expect("the kill leaves the other open alone");
        let read = tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            std::fs::File::from(survivor).read_to_end(&mut bytes)?;
            std::io::Result::Ok((bytes, std::fs::read(path)?))
        });
        let (survivor, reopened) = tokio::time::timeout(LIMIT, read)
            .await
            .expect("reads finish after the kill")
            .unwrap()
            .unwrap();
        assert_eq!(survivor, data, "the surviving handle");
        assert_eq!(reopened, data, "a handle opened after the kill");
    });
    let result = checks.await;
    cancel.cancel();
    tokio::time::timeout(LIMIT, task)
        .await
        .expect("mount stops after cancellation")
        .unwrap();
    db.close().await;
    std::fs::remove_dir_all(&tmp).ok();
    result.unwrap();
}
