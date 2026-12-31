//! Files a debrid account serves, read through the tree against both simulated services.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Readers stay open on purpose.

#[path = "common/hosted.rs"]
mod common;

use std::io::{self, SeekFrom};
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use common::{ACCOUNT, Library, MB, config};
use infinidysk_core::{ItemId, ItemKind};
use infinidysk_db::torrents::{FaultKind, Presence, TorrentFile};
use infinidysk_db::{Item, now_ms};
use infinidysk_debrid::{Error as Debrid, ReadLimits, Suspension};
use infinidysk_testkit::debrid::{ApiFault, Call, HostFault, Options, Pack, Target, When};
use infinidysk_vfs::{Delivery, Error, Handle, Hosted, Node, Origin, Reader, Vfs};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt};

fn origin(delivery: Delivery) -> Origin {
    Origin {
        delivery,
        client: "test".into(),
        player: None,
    }
}

async fn node(vfs: &Vfs, path: &str) -> Node {
    vfs.lookup(path).await.unwrap().unwrap()
}

/// Opens file `index` of the pack by its id.
async fn open(library: &Library, vfs: &Vfs, index: usize) -> Result<Handle, Error> {
    let node = node(vfs, &library.files[index].id.ids_path()).await;
    let opened = vfs.open(&node, origin(Delivery::WebDav)).await?;
    Ok(opened.expect("a file"))
}

/// Reads `range` of file `index`, checks it and returns how much came.
async fn read(
    reader: &mut (impl AsyncRead + AsyncSeek + Unpin),
    library: &Library,
    index: usize,
    range: Range<u64>,
) -> io::Result<u64> {
    reader.seek(SeekFrom::Start(range.start)).await?;
    let mut bytes = Vec::new();
    let len = range.end - range.start;
    (&mut *reader).take(len).read_to_end(&mut bytes).await?;
    assert!(library.is_right(index, range.start, &bytes), "{range:?}");
    Ok(bytes.len() as u64)
}

fn hosted(error: &io::Error) -> &Debrid {
    Debrid::of(error).expect("a hosted failure")
}

#[tokio::test]
async fn every_path_to_a_hosted_file_serves_its_bytes() {
    let size = 5 * MB + 77;
    for library in Library::both(&[size]).await {
        let item = &library.files[0];
        let legacy = [("imported/a.mkv".to_owned(), item.id)];
        library.db.import_legacy_paths(&legacy).await.unwrap();
        // Repairs of Usenet files must not reach a hosted one.
        let vfs = library.vfs("/mnt").with_repair_publisher();
        vfs.set_legacy_paths(Some(Arc::new(AtomicU64::new(0))));
        assert!(vfs.coordinated_fence(item).is_none());

        let link = node(&vfs, "/completed-symlinks/tv/pack/0.mkv").await;
        let Node::Link { target, .. } = link else {
            panic!("{link:?}")
        };
        assert_eq!(target, vfs.id_link(item.id));
        let paths = ["/content/tv/pack/0.mkv", &target[4..], "imported/a.mkv"];
        for (n, path) in paths.into_iter().enumerate() {
            let node = node(&vfs, path).await;
            assert_eq!(node.size(), size);
            let mut file = vfs
                .open(&node, origin(Delivery::Fuse))
                .await
                .unwrap()
                .unwrap();
            // All of it once. The other names lead to the same reader.
            let len = if n == 0 { size } else { 100_000 };
            assert_eq!(read(&mut file, &library, 0, 0..len).await.unwrap(), len);
            // Odd offsets, the last byte and the end.
            for (range, len) in [
                (1_234_567..1_234_570, 3),
                (size - 1..size + 9, 1),
                (size..size + 1, 0),
            ] {
                let got = read(&mut file, &library, 0, range.clone()).await.unwrap();
                assert_eq!(got, len, "{path} {range:?}");
            }

            let sessions = vfs.sessions().open();
            let [session] = sessions.as_slice() else {
                panic!("{} sessions", sessions.len())
            };
            let service = library.account().service();
            assert_eq!(
                session.hosted,
                Some(Hosted {
                    account: ACCOUNT,
                    service
                })
            );
            assert_eq!((session.size, session.served()), (size, len + 4));
            assert!(session.first_byte().is_some());
            assert!(session.watch().supplied().is_empty(), "no Usenet provider");
            assert!(vfs.sessions().has_open());
            assert!(!vfs.sessions().has_open_usenet(), "it uses no connection");
        }
        assert_eq!(vfs.budget().waiters(), 0);
        // The file of the same name in another folder has its own bytes.
        let other = node(&vfs, "/content/tv/pack/other/0.mkv").await;
        let mut other = vfs
            .open(&other, origin(Delivery::WebDav))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read(&mut other, &library, 1, 0..100).await.unwrap(), 100);
    }
}

#[tokio::test]
async fn a_torrent_of_one_file_without_a_folder_opens() {
    for options in [Options::torbox(), Options::real_debrid()] {
        let pack = Pack::single("placeholder-video.mkv", MB);
        let library = Library::new(options, ReadLimits::BALANCED, pack).await;
        let vfs = library.vfs("/mnt");
        let mut file = open(&library, &vfs, 0).await.unwrap();
        assert_eq!(read(&mut file, &library, 0, 0..MB).await.unwrap(), MB);
    }
}

#[tokio::test]
async fn a_bounded_read_and_a_media_analysis_ask_for_nothing_more() {
    let library = Library::torbox(&[40 * MB]).await;
    let vfs = library.vfs("/mnt");
    let requested = |from: usize| {
        let ranges = library.fake.host().ranges(&library.pack, 0);
        ranges[from..].iter().map(|r| r.end).max().unwrap()
    };

    let mut file = open(&library, &vfs, 0).await.unwrap();
    file.set_end(10 * MB);
    read(&mut file, &library, 0, 9 * MB..10 * MB).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(requested(0), 10 * MB);
    drop(file);

    let before = library.fake.host().ranges(&library.pack, 0).len();
    let mut probe = vfs.open_analysis(&library.files[0]).await.unwrap();
    assert!(matches!(probe, Reader::Hosted(_)));
    read(&mut probe, &library, 0, 20 * MB..20 * MB + 100_000)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(requested(before) <= 21 * MB, "a probe never reads ahead");
    assert!(vfs.sessions().open().is_empty(), "analysis has no session");
}

#[tokio::test]
async fn a_read_that_is_given_up_asks_for_nothing_more() {
    let library = Library::torbox(&[12 * MB]).await;
    let vfs = library.vfs("/mnt");
    let host = library.fake.host();
    host.fault(Target::default(), When::Always, HostFault::Drop);
    let mut file = open(&library, &vfs, 0).await.unwrap();
    let session = Arc::clone(file.session().unwrap());
    let mut bytes = [0; 10];
    let waits = tokio::time::timeout(Duration::from_millis(400), file.read(&mut bytes));
    assert!(waits.await.is_err());
    assert!(session.waiting().is_some());

    // As the mount does when nobody waits for the bytes any more.
    Pin::new(&mut file).start_seek(SeekFrom::End(0)).unwrap();
    assert!(session.waiting().is_none());
    let asked = host.requests().len();
    assert!(asked > 1, "it tried again");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(host.requests().len(), asked);
    host.clear_faults();
    assert_eq!(read(&mut file, &library, 0, 0..10).await.unwrap(), 10);
}

#[tokio::test]
async fn a_file_waits_for_its_account_and_works_again_after_it_returns() {
    let library = Library::torbox(&[30 * MB]).await;
    let vfs = library.vfs("/mnt");
    let mut revoked = vfs.revocations().unwrap();
    let mut playing = open(&library, &vfs, 0).await.unwrap();
    read(&mut playing, &library, 0, 0..MB).await.unwrap();

    library.account().suspend(Suspension::Plan);
    assert_eq!(
        revoked.next().await,
        Some(infinidysk_vfs::Revoked::Account(ACCOUNT))
    );
    let suspended = Debrid::Suspended(Suspension::Plan);
    // Buffered bytes are not served either.
    let error = playing.read(&mut [0; 10]).await.unwrap_err();
    assert_eq!(*hosted(&error), suspended);
    let refused = open(&library, &vfs, 0).await.err().unwrap();
    assert!(
        matches!(&refused, Error::Hosted(e) if *e == suspended),
        "{refused:?}"
    );
    assert!(vfs.open_analysis(&library.files[0]).await.is_err());

    assert!(library.account().resume());
    let mut again = open(&library, &vfs, 0).await.unwrap();
    read(&mut again, &library, 0, 0..MB).await.unwrap();
    let error = playing.read(&mut [0; 10]).await.unwrap_err();
    assert_eq!(*hosted(&error), suspended, "an ended reader stays ended");

    // Gone from the settings, and back under the same id.
    library.accounts.apply(vec![]);
    let gone = open(&library, &vfs, 0).await.err().unwrap();
    assert!(matches!(gone, Error::Hosted(_)), "{gone:?}");
    library.accounts.apply(vec![config(&library.fake)]);
    assert!(library.account().resume());
    let mut again = open(&library, &vfs, 0).await.unwrap();
    read(&mut again, &library, 0, 0..MB).await.unwrap();
}

#[tokio::test]
async fn an_item_without_a_record_or_an_account_is_an_error() {
    let library = Library::torbox(&[MB]).await;
    let vfs = library.vfs("/mnt");
    let folder = node(&vfs, "/content/tv/pack").await;
    let Node::Item(folder) = folder else {
        panic!("{folder:?}")
    };
    let mut lost = Item::child(&folder, "lost.mkv", ItemKind::TorrentFile).unwrap();
    lost.size = Some(10);
    library
        .db
        .insert(std::slice::from_ref(&lost), &[])
        .await
        .unwrap();
    let mut resized = library.files[0].clone();
    resized.size = Some(0);
    for item in [lost, resized] {
        let opened = vfs
            .open(&Node::IdFile(item.clone()), origin(Delivery::WebDav))
            .await;
        assert!(matches!(opened, Err(Error::Corrupt(_))), "{}", item.name);
        assert!(vfs.open_analysis(&item).await.is_err());
    }
    // An install that never had an account.
    let client = Arc::new(infinidysk_nntp::Client::new([]));
    let budget = infinidysk_stream::Budget::new(1);
    let bare = Vfs::new(library.db.clone(), client, budget, 0, "/mnt");
    assert!(bare.revocations().is_none());
    let opened = open(&library, &bare, 0).await;
    assert!(matches!(opened, Err(Error::Hosted(_))));
}

/// The stored record of file `index`, after everything gathered was written.
async fn saved(library: &Library, vfs: &Vfs, index: usize) -> TorrentFile {
    vfs.save_hosted_reads().await;
    record(library, library.files[index].id).await
}

async fn record(library: &Library, id: ItemId) -> TorrentFile {
    library.db.torrent_file(id).await.unwrap().unwrap()
}

#[tokio::test]
async fn reads_are_written_in_batches_and_not_one_by_one() {
    let library = Library::torbox(&[30 * MB]).await;
    let vfs = library.vfs("/mnt");
    let published = record(&library, library.files[0].id).await;
    let mut changes = library.db.subscribe();
    let mut file = open(&library, &vfs, 0).await.unwrap();
    // Without any help, a few seconds after the first read.
    let begun = Instant::now();
    read(&mut file, &library, 0, 0..2 * MB).await.unwrap();
    let read_ok = loop {
        let now = record(&library, library.files[0].id).await;
        if now != published {
            break now.access.read_ok_at.unwrap();
        }
        assert!(begun.elapsed() < Duration::from_secs(10), "never written");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(begun.elapsed() > Duration::from_secs(3), "written at once");
    assert!(now_ms() - read_ok < 10_000);
    assert!(
        changes.try_recv().is_err(),
        "nothing a person sees has changed"
    );

    // Reading on tells nothing new for an hour.
    let before = record(&library, library.files[0].id).await;
    read(&mut file, &library, 0, 0..2 * MB).await.unwrap();
    assert_eq!(saved(&library, &vfs, 0).await, before);
}

/// Lets the file host deliver the first megabyte of file 0 and nothing after it.
fn cut(library: &Library) {
    let requests = |starts| Target::file(&library.pack, 0).starting(starts);
    let host = library.fake.host();
    host.fault(requests(0..1), When::Always, HostFault::Truncate(MB));
    host.fault(requests(1..u64::MAX), When::Always, HostFault::Page);
}

/// Waits until the requests of `readers` have failed ahead of them.
async fn until_read_ahead_failed(library: &Library, readers: usize) {
    let host = library.fake.host();
    let begun = Instant::now();
    while host.requests().len() < readers || host.open_transfers() > 0 {
        assert!(begun.elapsed() < Duration::from_secs(5), "still running");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
}

/// What `file` still misses.
fn left(file: &TorrentFile) -> Vec<Range<u64>> {
    let fault = file.fault.iter();
    fault
        .flat_map(|f| f.left.iter().map(|r| r.start..r.end))
        .collect()
}

#[tokio::test]
async fn only_what_a_player_missed_is_a_fault_until_a_newer_read_covers_it() {
    let library = Library::torbox(&[12 * MB]).await;
    let vfs = library.vfs("/mnt");
    cut(&library);
    // Opened first, and still reading when the fault is long known.
    let mut slow = open(&library, &vfs, 0).await.unwrap();
    let mut player = open(&library, &vfs, 0).await.unwrap();
    read(&mut slow, &library, 0, 0..10).await.unwrap();
    read(&mut player, &library, 0, 0..500_000).await.unwrap();
    until_read_ahead_failed(&library, 2).await;
    let ahead = saved(&library, &vfs, 0).await;
    assert_eq!(ahead.fault, None, "a range that failed ahead of the player");

    let error = read(&mut player, &library, 0, 500_000..3 * MB)
        .await
        .unwrap_err();
    assert!(matches!(hosted(&error), Debrid::Malformed(_)), "{error:?}");
    let faulty = saved(&library, &vfs, 0).await;
    let fault = faulty.fault.clone().unwrap();
    assert_eq!(fault.kind, FaultKind::Invalid);
    assert_eq!(fault.reason, hosted(&error).to_string());
    let missed = left(&faulty);
    let [range] = missed.as_slice() else {
        panic!("{missed:?}")
    };
    // Not the rest of the file, which nobody asked for.
    assert_eq!(*range, MB..2 * MB);
    assert_eq!(faulty.access.presence, Presence::Present);

    // The older reader may hold bytes from before the fault.
    library.fake.host().clear_faults();
    tokio::time::sleep(Duration::from_millis(2)).await;
    read(&mut slow, &library, 0, 0..12 * MB).await.unwrap();
    let after = saved(&library, &vfs, 0).await;
    assert_eq!(after.fault, faulty.fault, "a late success ends nothing");

    // The player tries the same place again, first a part of it and then all. A read is
    // told once the reader goes on elsewhere.
    read(&mut player, &library, 0, MB..MB + 1000).await.unwrap();
    read(&mut player, &library, 0, 0..10).await.unwrap();
    let part = left(&saved(&library, &vfs, 0).await);
    assert_eq!(part, std::slice::from_ref(&(MB + 1000..range.end)));
    read(&mut player, &library, 0, MB + 1000..12 * MB)
        .await
        .unwrap();
    assert_eq!(saved(&library, &vfs, 0).await.fault, None);
}

#[tokio::test]
async fn trouble_with_the_account_is_not_a_fault_of_the_file() {
    let library = Library::torbox(&[12 * MB]).await;
    let vfs = library.vfs("/mnt");
    let fault = ApiFault::error("MONTHLY_LIMIT");
    library.fake.fault(Call::Link, When::Always, fault);
    let mut file = open(&library, &vfs, 0).await.unwrap();
    let error = read(&mut file, &library, 0, 0..MB).await.unwrap_err();
    assert!(
        matches!(hosted(&error), Debrid::Quota { .. } | Debrid::Plan(_)),
        "{error:?}"
    );
    assert_eq!(saved(&library, &vfs, 0).await.fault, None);
}

#[tokio::test]
async fn a_file_that_the_service_dropped_is_looked_up_soon() {
    let library = Library::torbox(&[12 * MB]).await;
    let vfs = library.vfs("/mnt");
    let mut file = open(&library, &vfs, 0).await.unwrap();
    let id = record(&library, library.files[0].id).await.remote_id;
    library.fake.remove_item(&id);
    let error = read(&mut file, &library, 0, 0..MB).await.unwrap_err();
    assert_eq!(*hosted(&error), Debrid::Gone);
    let after = saved(&library, &vfs, 0).await;
    assert_eq!(
        after.access.presence,
        Presence::Present,
        "a read proves no loss"
    );
    assert!(after.access.next_check_at.unwrap() <= now_ms());
    assert_eq!(after.fault.unwrap().kind, FaultKind::Unavailable);
}

#[tokio::test]
async fn a_report_about_another_remote_file_does_not_count() {
    for change in ["remote_id = '99'", "generation = generation + 1"] {
        let library = Library::torbox(&[12 * MB]).await;
        let vfs = library.vfs("/mnt");
        cut(&library);
        let mut file = open(&library, &vfs, 0).await.unwrap();
        assert!(read(&mut file, &library, 0, 0..12 * MB).await.is_err());
        // The item is bound anew before the reports are written.
        let pool = sqlx::SqlitePool::connect(&library.url).await.unwrap();
        let sql = format!("UPDATE torrent_files SET {change}, read_ok_at = 5");
        let sql = sqlx::raw_sql(sqlx::AssertSqlSafe(sql));
        sql.execute(&pool).await.unwrap();
        pool.close().await;
        let after = saved(&library, &vfs, 0).await;
        assert_eq!(after.fault, None, "{change}");
        assert_eq!(after.access.read_ok_at, Some(5), "{change}");
    }
}
