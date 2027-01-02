//! Files a debrid account serves, read through the tree against both simulated services.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.
#![allow(clippy::significant_drop_tightening)] // Readers stay open on purpose.

#[path = "common/hosted.rs"]
mod common;

use std::io::{self, SeekFrom};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use common::{ACCOUNT, Library, MB, config};
use infinidysk_core::{ItemId, ItemKind};
use infinidysk_db::torrents::{
    AccessCheck, CheckResult, FaultKind, HOSTED_MISS_GAP_MS, HOSTED_RETRY_MS, Presence, TorrentFile,
};
use infinidysk_db::{Item, now_ms};
use infinidysk_debrid::{Error as Debrid, ReadLimits, Suspension};
use infinidysk_testkit::debrid::{ApiFault, Call, HostFault, Options, Pack, Speed, Target, When};
use infinidysk_vfs::{Delivery, Error, Handle, Hosted, Node, Origin, Reader, Tracing, Vfs};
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
async fn a_traced_read_tells_what_the_service_did() {
    let library = Library::torbox(&[MB]).await;
    let vfs = library.vfs("/mnt");
    vfs.sessions().set_tracing(Some(Tracing {
        until: Instant::now() + Duration::from_mins(1),
        capacity: 1000,
    }));
    let mut file = open(&library, &vfs, 0).await.unwrap();
    read(&mut file, &library, 0, 0..MB).await.unwrap();
    drop(file);
    let traced = vfs.sessions().traced();
    let summary = traced[0].trace.as_ref().unwrap().summary();
    assert!(summary.stalls > 0 && summary.causes.link > 0, "{summary:?}");
    assert!(summary.first_byte_ns.is_some());
}

#[tokio::test]
async fn a_player_that_reads_the_index_at_the_end_first_goes_on_with_its_first_request() {
    let size = 90 * MB;
    for library in Library::both(&[size]).await {
        let vfs = library.vfs("/mnt");
        let node = node(&vfs, &library.files[0].id.ids_path()).await;
        let opened = vfs.open(&node, origin(Delivery::Fuse)).await.unwrap();
        let mut file = opened.expect("a file");
        for range in [0..MB, size - MB..size, 0..20 * MB] {
            let len = range.end - range.start;
            assert_eq!(read(&mut file, &library, 0, range).await.unwrap(), len);
        }
        let ranges = library.fake.host().ranges(&library.pack, 0);
        assert_eq!(ranges, [0..64 * MB, size - MB..size]);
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
async fn a_read_ends_at_its_deadline_and_asks_for_nothing_more() {
    let library = Library::torbox(&[12 * MB]).await;
    let vfs = library.vfs("/mnt");
    let host = library.fake.host();
    host.fault(Target::default(), When::Always, HostFault::Drop);
    let mut file = open(&library, &vfs, 0).await.unwrap();
    let begun = Instant::now();
    file.set_deadline(tokio::time::Instant::now() + Duration::from_millis(400));
    assert!(file.read(&mut [0; 10]).await.is_err());
    assert!(begun.elapsed() < Duration::from_secs(1));
    assert!(file.session().unwrap().waiting().is_none());
    let asked = host.requests().len();
    assert!(asked > 1, "it tried again");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(host.requests().len(), asked);
    host.clear_faults();
    file.set_deadline(tokio::time::Instant::now() + Duration::from_secs(5));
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

/// An old link can outlive its file, so playing one that counts as lost proves nothing. It is
/// a reason to ask, once in a while.
#[tokio::test]
async fn a_lost_file_that_plays_again_asks_for_a_lookup() {
    let library = Library::torbox(&[2 * MB]).await;
    let vfs = library.vfs("/mnt");
    let id = library.files[0].id;
    let absent = async |at| {
        let check = AccessCheck {
            generation: record(&library, id).await.generation,
            started_at: at,
            ended_at: at,
            result: CheckResult::Absent,
        };
        library.db.record_torrent_check(id, &check).await.unwrap();
    };
    let first = record(&library, id).await.access.presence_at.unwrap() + 1;
    let second = first + HOSTED_MISS_GAP_MS;
    absent(first).await;
    absent(second).await;
    let lost = record(&library, id).await.access;
    assert_eq!(
        (lost.presence, lost.next_check_at),
        (Presence::Missing, None)
    );

    let mut file = open(&library, &vfs, 0).await.unwrap();
    read(&mut file, &library, 0, 0..MB).await.unwrap();
    let asked = saved(&library, &vfs, 0).await.access;
    assert_eq!(
        asked.presence,
        Presence::Missing,
        "the read alone ends nothing"
    );
    // The last answer is news for a while, however long it plays.
    assert_eq!(asked.next_check_at, Some(second + HOSTED_RETRY_MS));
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

/// Lets the file host deliver the first megabyte of file 0 and nothing after it. Then it
/// sends the client to an address that this refuses before it connects. That says nothing
/// about the link, which stays in use, so reads work as soon as the faults are gone.
fn cut(library: &Library) {
    let requests = |starts| Target::file(&library.pack, 0).starting(starts);
    let host = library.fake.host();
    let elsewhere = HostFault::Redirect("https://169.254.1.1/a".into());
    host.fault(requests(0..1), When::Always, HostFault::Truncate(MB));
    host.fault(requests(1..u64::MAX), When::Always, elsewhere);
}

/// What `file` still misses.
fn left(file: &TorrentFile) -> Vec<(u64, u64)> {
    let fault = file.fault.iter();
    fault
        .flat_map(|f| f.left.iter().map(|r| (r.start, r.end)))
        .collect()
}

async fn until(what: &str, check: impl Fn() -> bool) {
    let begun = Instant::now();
    while !check() {
        assert!(begun.elapsed() < Duration::from_secs(5), "never: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn only_what_a_player_missed_is_a_fault_until_it_is_read() {
    let library = Library::torbox(&[12 * MB]).await;
    let vfs = library.vfs("/mnt");
    cut(&library);
    let mut player = open(&library, &vfs, 0).await.unwrap();
    read(&mut player, &library, 0, 0..500_000).await.unwrap();
    until("the request ended", || {
        library.fake.host().open_transfers() == 0
    })
    .await;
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
    // Not the rest of the file, which nobody asked for.
    assert_eq!(left(&faulty), [(MB, 2 * MB)]);
    assert_eq!(faulty.access.presence, Presence::Present);

    // The player tries the same place again, first a part of it and then all. A read is
    // told once the reader goes on elsewhere.
    library.fake.host().clear_faults();
    read(&mut player, &library, 0, MB..MB + 1000).await.unwrap();
    read(&mut player, &library, 0, 0..10).await.unwrap();
    let part = left(&saved(&library, &vfs, 0).await);
    assert_eq!(part, [(MB + 1000, 2 * MB)]);
    read(&mut player, &library, 0, MB + 1000..12 * MB)
        .await
        .unwrap();
    assert_eq!(saved(&library, &vfs, 0).await.fault, None);
}

#[tokio::test]
async fn only_bytes_requested_after_a_fault_end_it() {
    let library = Library::torbox(&[40 * MB]).await;
    let vfs = library.vfs("/mnt");
    // It has the second megabyte before anything is wrong with it.
    let mut early = open(&library, &vfs, 0).await.unwrap();
    read(&mut early, &library, 0, 0..MB).await.unwrap();
    until("the next one is read ahead", || {
        library.account().usage().fetched_bytes >= 3 * MB
    })
    .await;
    cut(&library);
    let mut player = open(&library, &vfs, 0).await.unwrap();
    assert!(read(&mut player, &library, 0, 0..3 * MB).await.is_err());
    let faulty = saved(&library, &vfs, 0).await;
    assert_eq!(left(&faulty), [(MB, 2 * MB)]);

    read(&mut early, &library, 0, MB..2 * MB).await.unwrap();
    let after = saved(&library, &vfs, 0).await;
    assert_eq!(after.fault, faulty.fault, "a late success ends nothing");

    // The same reader asks anew once it was at two other places.
    library.fake.host().clear_faults();
    for range in [39 * MB..40 * MB, 20 * MB..21 * MB, MB..3 * MB] {
        read(&mut early, &library, 0, range).await.unwrap();
    }
    assert_eq!(saved(&library, &vfs, 0).await.fault, None);
}

#[tokio::test]
async fn an_outage_marks_a_file_only_while_others_are_served() {
    let library = Library::torbox(&[12 * MB, 100 * MB]).await;
    let vfs = library.vfs("/mnt");
    let host = library.fake.host();
    host.fault(
        Target::file(&library.pack, 0),
        When::Always,
        HostFault::Hang,
    );
    let mut file = open(&library, &vfs, 0).await.unwrap();
    let mut try_it = async || {
        file.set_deadline(tokio::time::Instant::now() + Duration::from_millis(300));
        let error = file.read(&mut [0; 10]).await.unwrap_err();
        assert_eq!(*hosted(&error), Debrid::Timeout);
        saved(&library, &vfs, 0).await
    };
    let alone = try_it().await;
    assert_eq!(alone.fault, None, "nobody was served");
    let due = alone.access.next_check_at.expect("a lookup can tell more");
    assert!(due <= now_ms());

    host.set_speed(Speed {
        per_connection: Some(20 * MB),
        ..Speed::default()
    });
    let mut other = open(&library, &vfs, 1).await.unwrap();
    let served = read(&mut other, &library, 1, 0..12 * MB);
    let (faulty, served) = tokio::join!(try_it(), served);
    assert_eq!(served.unwrap(), 12 * MB);
    assert_eq!(faulty.fault.unwrap().kind, FaultKind::Unavailable);
}

#[tokio::test]
async fn after_an_error_only_what_was_not_written_is_written_again() {
    let library = Library::torbox(&[40 * MB]).await;
    let vfs = library.vfs("/mnt");
    let mut file = open(&library, &vfs, 0).await.unwrap();
    let sql = async |sql: &'static str| {
        let pool = sqlx::SqlitePool::connect(&library.url).await.unwrap();
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        pool.close().await;
    };
    // Two places fail one after the other, and each is read right after.
    for at in [10 * MB, 30 * MB] {
        let elsewhere = HostFault::Redirect("https://169.254.1.1/a".into());
        let host = library.fake.host();
        host.fault(Target::default(), When::Always, elsewhere);
        let missed = read(&mut file, &library, 0, at..at + MB).await;
        assert!(missed.is_err());
        host.clear_faults();
        read(&mut file, &library, 0, at..at + MB).await.unwrap();
    }
    // The last read cannot be stored.
    sql(
        "CREATE TRIGGER stop BEFORE UPDATE OF read_ok_at ON torrent_files \
         WHEN OLD.fault_found LIKE '30%' BEGIN SELECT RAISE(ABORT, 'stop'); END",
    )
    .await;
    assert_eq!(
        left(&saved(&library, &vfs, 0).await),
        [(30 * MB, 31 * MB)],
        "the first fault has ended"
    );
    sql("DROP TRIGGER stop").await;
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

/// An outage of the service says nothing about the file, also while others are served over the
/// links they have.
#[tokio::test]
async fn a_service_that_gives_no_link_is_not_a_fault_of_the_file() {
    for fault in [ApiFault::Malformed, ApiFault::Status(502), ApiFault::Hang] {
        let library = Library::torbox(&[12 * MB, 40 * MB]).await;
        let vfs = library.vfs("/mnt");
        // Another file plays on over the link it has.
        let mut other = open(&library, &vfs, 1).await.unwrap();
        read(&mut other, &library, 1, 0..MB).await.unwrap();
        library.fake.fault(Call::Link, When::Always, fault);
        let mut file = open(&library, &vfs, 0).await.unwrap();
        file.set_deadline(tokio::time::Instant::now() + Duration::from_millis(300));
        let (error, played) = tokio::join!(
            read(&mut file, &library, 0, 0..MB),
            read(&mut other, &library, 1, MB..40 * MB)
        );
        played.unwrap();
        let error = error.unwrap_err();
        let error = hosted(&error);
        assert!(error.is_transient(), "{error:?}");
        assert_eq!(saved(&library, &vfs, 0).await.fault, None, "{error:?}");
        library.fake.clear_faults();
        let mut file = open(&library, &vfs, 0).await.unwrap();
        read(&mut file, &library, 0, 0..MB).await.unwrap();
    }
}

#[tokio::test]
async fn a_file_that_the_service_dropped_is_looked_up_soon() {
    // One service no longer has the item, the other one not this file of it.
    let [item_gone, file_gone] = Library::both(&[12 * MB]).await;
    let id = record(&item_gone, item_gone.files[0].id).await.remote_id;
    item_gone.fake.remove_item(&id);
    let unavailable_file = ApiFault::error("24");
    file_gone
        .fake
        .fault(Call::Link, When::Always, unavailable_file);
    for library in [item_gone, file_gone] {
        let vfs = library.vfs("/mnt");
        let mut file = open(&library, &vfs, 0).await.unwrap();
        let error = read(&mut file, &library, 0, 0..MB).await.unwrap_err();
        let error = hosted(&error);
        assert!(
            matches!(error, Debrid::Gone | Debrid::Refused(_)),
            "{error:?}"
        );
        let after = saved(&library, &vfs, 0).await;
        assert_eq!(
            after.access.presence,
            Presence::Present,
            "a read proves no loss"
        );
        assert!(after.access.next_check_at.unwrap() <= now_ms());
        assert_eq!(after.fault.unwrap().kind, FaultKind::Unavailable);
    }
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
