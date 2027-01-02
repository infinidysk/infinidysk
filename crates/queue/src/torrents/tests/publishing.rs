//! From a finished remote item to a folder that works.

use std::fmt::Write as _;

use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_testkit::debrid::{HostFault, Shape, Speed, Stage, Target, When};
use infinidysk_testkit::{LoopbackServer, post};

use super::*;
use crate::Submission;

/// A finished item at the service, so a job needs no permission and no wait.
fn ready(rig: &Rig, pack: &Pack, selected: &[u32]) {
    rig.hold(pack, Supply::Cached);
    if !rig.is_torbox() {
        rig.fake.users_item_with(pack, Stage::Ready, selected);
    }
}

fn strict(pack: &Pack) -> NewTorrent<'_> {
    NewTorrent {
        downloads: Some(false),
        ..grab(pack)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_are_written_with_the_bytes_of_the_torrent() {
    for rig in Rig::all().await {
        rig.hand_off_to(Some("strm"));
        let pack = season("Pack");
        ready(&rig, &pack, &[0, 1]);
        let torrents = rig.boot();
        let job = torrents.submit(strict(&pack)).await.unwrap().job;
        let job = torrents.finish_job(job.id).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        let folder = rig.dir.path().join("strm/tv/Pack");
        assert_eq!(job.storage.as_deref(), folder.to_str());
        let notes = torrents.notes(&job).await.unwrap();
        let subtitle = folder.join("Season 1/Subs/Part One.srt");
        if rig.is_torbox() {
            assert_eq!(fs::read(subtitle).unwrap(), pack.bytes(2, 0..5_000));
            assert!(notes.is_empty(), "{notes:?}");
        } else {
            assert!(!subtitle.exists());
            assert!(
                notes[0].starts_with("Without 1 subtitle file of"),
                "{notes:?}"
            );
            assert_eq!(job.last_error, None, "it is no failure");
        }
        // Each pointer names the item that serves its file.
        let pointer = fs::read_to_string(folder.join("Season 1/Part Two.strm")).unwrap();
        let path = "/content/tv/Pack/Season 1/Part Two.mkv";
        let item = rig.db().item_by_path(path).await.unwrap().unwrap();
        assert_eq!(pointer, item.id.to_string());
        let file = rig.db().torrent_file(item.id).await.unwrap().unwrap();
        assert_eq!((file.size, file.index), (900_001, Some(1)));
        assert_eq!(file.access.proof.as_deref().map(str::is_empty), Some(false));
        rig.database.close().await;
    }
}

/// With STRMs, only a file that has one shows whether an Arr can import the job.
#[tokio::test(flavor = "multi_thread")]
async fn the_read_back_goes_through_strms() {
    for rig in Rig::each(Options::torbox).await {
        rig.hand_off_to(Some("strm"));
        let mut pack = Pack::builder("Pack").file("Part One.mkv", 500_000);
        for n in 0..6 {
            pack = pack.file(&format!("Notes {n}.txt"), 100);
        }
        let pack = pack.build();
        ready(&rig, &pack, &[]);
        let torrents = rig.boot();
        let id = torrents.submit(strict(&pack)).await.unwrap().job.id;
        // The reader refuses a file without a STRM.
        assert_eq!(torrents.finish_job(id).await.state, TorrentState::Completed);
        rig.database.close().await;
    }
}

/// Without the torrent file, the service's list is all there is to go by.
#[tokio::test(flavor = "multi_thread")]
async fn a_magnet_link_publishes_what_the_service_lists() {
    for rig in Rig::all().await {
        let pack = season("Pack");
        rig.hold(&pack, Supply::Download { rate: 50_000_000 });
        let link = format!("magnet:?xt=urn:btih:{}", pack.hash());
        let torrents = rig.boot();
        let new = NewTorrent {
            input: Input::Magnet(&link),
            ..grab(&pack)
        };
        let job = torrents.submit(new).await.unwrap().job;
        let job = torrents.finish_job(job.id).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        assert_eq!(job.name, "Pack", "the service told its name");
        let tree = rig.tree().await;
        assert!(
            tree.contains(&"tv/Pack/Season 1/Part One.mkv".into()),
            "{tree:?}"
        );
        rig.database.close().await;
    }
}

/// Two torrents of one name, and an NZB of that name, all at the same moment.
#[tokio::test(flavor = "multi_thread")]
async fn jobs_of_one_name_get_folders_of_their_own() {
    let video = [&b"\x1A\x45\xDF\xA3"[..], &[7; 3996]].concat();
    let articles = post("c", "Pack.mkv", &video, 1000);
    let mut xml = String::from("<nzb><file poster=\"p\" date=\"0\" subject=\"Pack.mkv\">");
    xml.push_str("<groups><group>a.b</group></groups><segments>");
    for (i, a) in articles.iter().enumerate() {
        let (number, id) = (i + 1, &a.message_id);
        write!(
            xml,
            "<segment bytes=\"1100\" number=\"{number}\">{id}</segment>"
        )
        .unwrap();
    }
    xml.push_str("</segments></file></nzb>");
    for rig in Rig::each(Options::torbox).await {
        let server = LoopbackServer::start(articles.clone()).await.unwrap();
        let port = server.addr().port();
        let wait = Duration::from_secs(5);
        let endpoint = Endpoint::new("127.0.0.1", port, TlsMode::Plain, None, wait).unwrap();
        let config = PoolConfig {
            max_connections: 5,
            pipeline_depth: 4,
            idle_timeout: wait,
            min_connections: 0,
        };
        let torrents = rig.boot_with(Client::new([Provider {
            pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
            key: "p0".to_owned(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]));
        rig.hand_off_to(Some("strm"));
        let one = season("Pack");
        let two = Pack::builder("Pack")
            .file("Part Three.mkv", 700_000)
            .build();
        ready(&rig, &one, &[]);
        ready(&rig, &two, &[]);
        let one = torrents.store(strict(&one)).await.id;
        let two = torrents.store(strict(&two)).await.id;
        let nzb = Submission {
            file_name: "Pack.nzb",
            category: "tv",
            priority: 0,
            post_processing: 0,
        };
        torrents.queue.enqueue(&nzb, xml.as_bytes()).await.unwrap();
        let (one, two, imported) = tokio::join!(
            torrents.finish_job(one),
            torrents.finish_job(two),
            torrents.queue.process_next()
        );
        assert_eq!(
            (one.state, two.state),
            (TorrentState::Completed, TorrentState::Completed)
        );
        assert!(imported);
        let history = rig.db().history().await.unwrap();
        let (history, _) = &history[0];
        assert_eq!(history.status, infinidysk_db::JobStatus::Completed);
        let mut folders: Vec<String> = Vec::new();
        for storage in [&one.storage, &two.storage, &history.storage] {
            let name = Path::new(storage.as_deref().unwrap()).file_name().unwrap();
            folders.push(name.to_str().unwrap().to_owned());
        }
        folders.sort();
        assert_eq!(folders, ["Pack", "Pack (2)", "Pack (3)"]);
        assert_eq!(rig.on_disk().len(), 5, "{:?}", rig.on_disk());
        rig.database.close().await;
    }
}

/// The import settings change while the application is off. What was written the old way
/// goes, and the same items are published the new way.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_strategy_moves_an_interrupted_publication() {
    let mut runs = JoinSet::new();
    for point in [Point::Reserved, Point::Written] {
        for (before, after) in [
            (Some("strm"), None),
            (None, Some("strm")),
            (Some("strm"), Some("other")),
        ] {
            for rig in Rig::each(Options::torbox).await {
                runs.spawn(async move {
                    let case = format!("{point:?} {before:?} {after:?}");
                    let pack = season("Pack");
                    ready(&rig, &pack, &[]);
                    rig.hand_off_to(before);
                    let first = rig.boot();
                    let id = first.store(strict(&pack)).await.id;
                    first.crash_at(id, point).await;
                    let planned = rig.db().torrent_reservation(id).await.unwrap().unwrap();
                    let planned = infinidysk_core::torrent::Reservation::decode(&planned).unwrap();

                    rig.hand_off_to(after);
                    let job = rig.boot().finish_job(id).await;
                    assert_eq!(job.state, TorrentState::Completed, "{case}: {job:?}");
                    let disk = rig.on_disk();
                    let expected = if after.is_some() { 3 } else { 0 };
                    assert_eq!(disk.len(), expected, "{case}: {disk:?}");
                    let root = after.unwrap_or("none");
                    assert!(
                        disk.iter()
                            .all(|f| f.starts_with(&format!("{root}/tv/Pack/")))
                    );
                    assert_eq!(job.download_dir, Some(planned.folder_id), "{case}");
                    for file in planned.files {
                        let stored = rig.db().torrent_file(file.item).await.unwrap();
                        assert!(stored.is_some(), "{case}: the same item ids");
                    }
                    rig.database.close().await;
                });
            }
        }
    }
    while let Some(run) = runs.join_next().await {
        run.unwrap();
    }
}

/// Somebody else's file at a reserved path is never replaced.
#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_file_holds_the_job_until_it_is_gone() {
    for rig in Rig::each(Options::torbox).await {
        rig.hand_off_to(Some("strm"));
        let pack = season("Pack");
        ready(&rig, &pack, &[]);
        let first = rig.boot();
        let id = first.store(strict(&pack)).await.id;
        first.crash_at(id, Point::Reserved).await;
        let path = rig.dir.path().join("strm/tv/Pack/Season 1/Part Two.strm");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "mine").unwrap();

        let second = rig.boot();
        let job = second.finish_job(id).await;
        assert_eq!((job.state, job.reserved), (TorrentState::Failed, true));
        let reason = job.last_error.unwrap();
        assert!(reason.contains(path.to_str().unwrap()), "{reason}");
        assert_eq!(fs::read(&path).unwrap(), b"mine");

        fs::remove_file(&path).unwrap();
        second.retry(id).await.unwrap().unwrap();
        let job = second.finish_job(id).await;
        assert_eq!(job.state, TorrentState::Completed);
        assert_eq!(rig.on_disk().len(), 3);
        rig.database.close().await;
    }
}

/// Nothing is published while a read of the files fails.
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_files_are_not_published() {
    for rig in Rig::all().await {
        let pack = season("Pack");
        ready(&rig, &pack, &[0, 1]);
        // Only the middle of one file is broken.
        let middle = Target::file(&pack, 1).starting(200_000..700_000);
        let broken = HostFault::WrongTotal(5);
        rig.fake.host().fault(middle, When::Always, broken);
        let torrents = rig.boot();
        let id = torrents.store(strict(&pack)).await.id;
        let watch = async {
            loop {
                let job = rig.job(id).await;
                if job.state == TorrentState::Verifying && job.last_error.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            job = torrents.finish_job(id) => panic!("it ended: {job:?}"),
            () = watch => {}
        }
        let job = rig.job(id).await;
        assert_eq!(
            (job.state, job.reserved),
            (TorrentState::Verifying, false),
            "{job:?}"
        );
        assert_eq!(rig.tree().await, [] as [&str; 0]);
        rig.fake.host().clear_faults();
        let torrents = rig.boot();
        let job = torrents.finish_job(id).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        rig.database.close().await;
    }
}

/// A host that sends a byte now and then never lets a read time out, so each read has an end
/// of its own: a sample, a file that is copied, and a published one.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_sends_almost_nothing_is_given_up() {
    let (short, long) = (Duration::from_millis(300), Duration::from_mins(1));
    for (strm, sample, copy) in [(None, short, long), (Some("strm"), long, short)] {
        for rig in Rig::each(Options::torbox).await {
            rig.hand_off_to(strm);
            let pack = season("Pack");
            ready(&rig, &pack, &[]);
            let host = rig.fake.host();
            let slow = Speed {
                per_connection: Some(1_000),
                ..Speed::default()
            };
            host.set_speed(slow);
            let mut torrents = rig.boot();
            let timing = &mut Arc::get_mut(&mut torrents).unwrap().timing;
            (timing.sample, timing.copy) = (sample, copy);
            let id = torrents.store(strict(&pack)).await.id;
            let given_up = async |state| {
                let job = rig.job(id).await;
                assert_eq!((job.state, job.attempts), (state, 1), "{job:?}");
                let why = job.last_error.unwrap();
                assert!(why.contains("did not answer in time"), "{why}");
            };
            torrents.bring_to(id, TorrentState::Verifying).await;
            given_up(TorrentState::Verifying).await;
            if strm.is_none() {
                host.set_speed(Speed::default());
                Arc::clone(&torrents).crash_at(id, Point::Committed).await;
                host.set_speed(slow);
                let read = torrents.drive(rig.job(id).await, None, None);
                let read = tokio::time::timeout(Duration::from_secs(10), read);
                read.await.expect("it ends");
                given_up(TorrentState::Publishing).await;
            }
            host.set_speed(Speed::default());
            let job = torrents.finish_job(id).await;
            assert_eq!(job.state, TorrentState::Completed, "{job:?}");
            rig.database.close().await;
        }
    }
}

/// Real-Debrid calls an item complete before it has a link for every file. The job looks
/// again soon at first, and only later as after a failure.
#[tokio::test(flavor = "multi_thread")]
async fn missing_links_are_waited_for() {
    for rig in Rig::each(Options::real_debrid).await {
        let mut pack = Pack::builder("Pack");
        for name in ["One", "Two", "Three"] {
            pack = pack.file(&format!("Part {name}.mkv"), 400_000);
        }
        let pack = pack.build();
        ready(&rig, &pack, &[0, 1, 2]);
        rig.fake.shape(&pack, Shape::LinkMissing);
        let mut torrents = rig.boot();
        let slow = Duration::from_mins(1);
        let timing = &mut Arc::get_mut(&mut torrents).unwrap().timing;
        (timing.backoff, timing.backoff_most) = (slow, slow);
        let id = torrents.store(strict(&pack)).await.id;
        torrents.bring_to(id, TorrentState::Verifying).await;
        let job = rig.job(id).await;
        assert_eq!((job.state, job.attempts), (TorrentState::Verifying, 0));
        assert!(job.retry_at.unwrap() - job.updated_at < ms(slow), "{job:?}");
        tokio::time::sleep(QUICK.settle).await;
        torrents.drive(rig.job(id).await, None, None).await;
        let job = rig.job(id).await;
        assert_eq!((job.state, job.attempts), (TorrentState::Verifying, 1));
        assert_eq!(job.retry_at.unwrap() - job.updated_at, ms(slow));
        rig.database.close().await;
    }
}

/// Real-Debrid failed to store a file after the download. Its link never comes, and only the
/// list says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_the_service_failed_to_store_ends_the_job() {
    for rig in Rig::each(Options::real_debrid).await {
        let pack = season("Pack");
        rig.hold(&pack, Supply::Cached);
        rig.fake.shape(&pack, Shape::NotStored);
        let id = rig.boot().store(grab(&pack)).await.id;
        for tries in 1..=2 {
            // Two adds of one process are 20 seconds apart.
            let torrents = rig.boot();
            let job = torrents.finish_job(id).await;
            assert_eq!(job.state, TorrentState::Failed);
            let reason = job.last_error.unwrap();
            assert!(reason.contains("failed to fetch"), "{reason}");
            // Trying again adds it again, as the broken item is of no use.
            assert_eq!(rig.fake.created().len(), tries);
            torrents.retry(id).await.unwrap().expect("it failed");
        }
        rig.database.close().await;
    }
}

/// A large pack must not use up what the file host and its links allow a player.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_pack_is_verified_with_few_requests() {
    for rig in Rig::all().await {
        let mut pack = Pack::builder("Pack");
        for n in 0..60 {
            pack = pack.file(&format!("Part Number {n:02}.mkv"), 400_000 + n);
        }
        let pack = pack.build();
        ready(&rig, &pack, &(0..60).collect::<Vec<_>>());
        let torrents = rig.boot();
        let job = torrents.submit(strict(&pack)).await.unwrap().job;
        let job = torrents.finish_job(job.id).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        let files = rig.db().torrent_job_files(job.id).await.unwrap();
        assert_eq!(files.len(), 60);
        let requests = rig.fake.host().requests().len();
        // Three places of each probed file, and three files read back.
        assert_eq!(requests, 3 * verify::PROBED + 3);
        assert!(rig.fake.host().peak_transfers() <= verify::AT_ONCE);
        rig.database.close().await;
    }
}

/// A consumer's path that leads nowhere.
struct Broken;

impl CommittedReader for Broken {
    fn read_back<'a>(&'a self, _: Committed<'a>) -> Answer<'a, (), ReadBackError> {
        let error = ReadBackError::Path("the mount is gone".to_owned());
        Box::pin(std::future::ready(Err(error)))
    }
}

/// After its client removed it, a job is read below `/content`, and no Arr is told.
#[tokio::test(flavor = "multi_thread")]
async fn a_detached_job_is_read_back_where_it_still_is() {
    for rig in Rig::each(Options::torbox).await {
        let pack = season("Pack");
        ready(&rig, &pack, &[]);
        let first = rig.boot();
        let id = first.store(strict(&pack)).await.id;
        first.crash_at(id, Point::Committed).await;
        // The path is broken: the commit alone does not complete the job.
        let accounts = Arc::clone(&rig.boot().accounts);
        let queue = Arc::clone(&rig.boot().queue);
        let mut second = Torrents::new(Arc::clone(&queue), Arc::clone(&accounts), Arc::new(Broken));
        second.timing = QUICK;
        second.drive(rig.job(id).await, None, None).await;
        let job = rig.job(id).await;
        assert_eq!(job.state, TorrentState::Publishing, "{job:?}");
        assert!(job.is_published());
        let reason = job.last_error.unwrap();
        assert!(reason.contains("the mount is gone"), "{reason}");

        let reads = Arc::new(Reads {
            db: rig.db().clone(),
            files: Arc::clone(&rig.files),
            accounts: Arc::clone(&accounts),
            packs: Arc::clone(&rig.packs),
            seen: Mutex::default(),
        });
        let mut third = Torrents::new(queue, accounts, Arc::clone(&reads) as _);
        third.timing = QUICK;
        let third = Arc::new(third);
        third.detach(SONARR, &[id]).await.unwrap();
        assert_eq!(third.finish_job(id).await.state, TorrentState::Completed);
        let seen = reads.seen.lock().unwrap().clone();
        assert!(!seen.is_empty(), "read back");
        assert!(
            seen.iter()
                .all(|(path, offered)| path.starts_with("/content/tv/") && !offered)
        );
        assert_eq!(rig.db().pending_refreshes().await.unwrap(), []);
        rig.database.close().await;
    }
}

/// Somebody deletes the folder before the read-back. The job says so, and can start over.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_deleted_before_the_read_back_can_be_published_again() {
    for rig in Rig::each(Options::torbox).await {
        rig.hand_off_to(Some("strm"));
        let pack = season("Pack");
        ready(&rig, &pack, &[]);
        let first = rig.boot();
        let id = first.store(strict(&pack)).await.id;
        first.crash_at(id, Point::Committed).await;
        rig.database
            .exec("DELETE FROM items WHERE name = 'Pack'")
            .await;
        let second = rig.boot();
        let job = second.finish_job(id).await;
        assert_eq!(job.state, TorrentState::Failed, "{job:?}");
        // The files of the first publication go before their record does.
        rig.hand_off_to(Some("other"));
        second.retry(id).await.unwrap().unwrap();
        let job = second.finish_job(id).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        let disk = rig.on_disk();
        assert_eq!(disk.len(), 3, "{disk:?}");
        assert!(
            disk.iter().all(|f| f.starts_with("other/tv/Pack/")),
            "{disk:?}"
        );
        rig.database.close().await;
    }
}

/// Handoff files go once no Arr can import them, and only while they are still ours.
#[tokio::test(flavor = "multi_thread")]
async fn a_sweep_removes_only_what_nobody_can_import_any_more() {
    for rig in Rig::each(Options::torbox).await {
        rig.hand_off_to(Some("strm"));
        let pack = season("Pack");
        ready(&rig, &pack, &[]);
        let torrents = rig.boot();
        let id = torrents.submit(strict(&pack)).await.unwrap().job.id;
        torrents.finish_job(id).await;
        let sweep = || async { torrents.queue.sweep_torrent_handoffs().await.unwrap() };
        sweep().await;
        torrents.detach(SONARR, &[id]).await.unwrap();
        sweep().await;
        assert_eq!(rig.on_disk().len(), 3, "an import can still be on its way");

        let edited = rig
            .dir
            .path()
            .join("strm/tv/Pack/Season 1/Subs/Part One.srt");
        fs::write(&edited, "edited").unwrap();
        // What the reconciliation with an Arr decides once it is sure.
        rig.database
            .exec("UPDATE torrent_files SET handoff_state = 3")
            .await;
        sweep().await;
        assert_eq!(rig.on_disk(), ["strm/tv/Pack/Season 1/Subs/Part One.srt"]);
        assert_eq!(rig.db().stale_torrent_handoffs(None).await.unwrap(), []);
        assert!(
            rig.tree().await.contains(&"tv/Pack/".into()),
            "the files stay"
        );
        rig.database.close().await;
    }
}

/// A category changed at the last moment still decides where the job goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_follows_its_category_until_its_folder_is_reserved() {
    for rig in Rig::each(Options::torbox).await {
        let pack = season("Pack");
        ready(&rig, &pack, &[]);
        let torrents = rig.boot();
        let id = torrents.store(strict(&pack)).await.id;
        rig.db()
            .set_torrent_category(&[id], "movies", now_ms())
            .await
            .unwrap();
        torrents.set_owners(HashMap::from([(
            "movies".to_owned(),
            vec![media::Kind::Audio],
        )]));
        let job = torrents.finish_job(id).await;
        assert_eq!(job.last_error.as_deref(), Some("No audio files found."));
        torrents.set_owners(HashMap::new());
        torrents.retry(id).await.unwrap().unwrap();
        let job = torrents.finish_job(id).await;
        assert_eq!(job.state, TorrentState::Completed);
        assert!(rig.tree().await.contains(&"movies/Pack/".into()));
        rig.database.close().await;
    }
}
