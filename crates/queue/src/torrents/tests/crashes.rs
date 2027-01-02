//! The worker stops at every boundary, and the next one finishes the job.

use infinidysk_testkit::debrid::{ApiFault, Call, Stage, When};

use super::*;

const POINTS: [Point; 8] = [
    Point::AddRecorded,
    Point::AddAnswered,
    Point::SelectRecorded,
    Point::SelectAnswered,
    Point::Reserved,
    Point::Written,
    Point::Committed,
    Point::ReadBack,
];

/// Whether how a job is handed off changes what a stop at `point` leaves behind.
fn publishes(point: Point) -> bool {
    use Point::{Committed, ReadBack, Reserved, Written};
    matches!(point, Reserved | Written | Committed | ReadBack)
}

/// Whether a job of this service gets to `point`. Only an allowed download at Real-Debrid
/// selects files.
fn happens(rig: &Rig, point: Point, downloads: bool) -> bool {
    !matches!(point, Point::SelectRecorded | Point::SelectAnswered)
        || (downloads && !rig.is_torbox())
}

/// Lets the service have `pack` as a job with this permission needs it. Without permission
/// that is `TorBox`'s cache, or a finished item the user added to Real-Debrid.
fn supply(rig: &Rig, pack: &Pack, downloads: bool) {
    if downloads {
        rig.hold(pack, Supply::Download { rate: 50_000_000 });
    } else {
        rig.hold(pack, Supply::Cached);
        if !rig.is_torbox() {
            rig.fake.users_item_with(pack, Stage::Ready, &[0, 1]);
        }
    }
}

/// What a finished `season` looks like, whatever happened on the way.
async fn assert_published_once(rig: &Rig, job: &TorrentJob, strm: bool, case: &str) {
    assert_eq!(job.state, TorrentState::Completed, "{case}: {job:?}");
    // Real-Debrid cannot deliver a subtitle of a torrent.
    let mut tree = vec![
        "tv/",
        "tv/Pack/",
        "tv/Pack/Season 1/",
        "tv/Pack/Season 1/Part One.mkv",
        "tv/Pack/Season 1/Part Two.mkv",
    ];
    let mut disk = vec![
        "strm/tv/Pack/Season 1/Part One.strm",
        "strm/tv/Pack/Season 1/Part Two.strm",
    ];
    if rig.is_torbox() {
        tree.extend([
            "tv/Pack/Season 1/Subs/",
            "tv/Pack/Season 1/Subs/Part One.srt",
        ]);
        disk.push("strm/tv/Pack/Season 1/Subs/Part One.srt");
    }
    assert_eq!(rig.tree().await, tree, "{case}");
    assert_eq!(rig.on_disk(), if strm { disk } else { vec![] }, "{case}");
    let items = rig.fake.items();
    assert_eq!(items.len(), 1, "{case}: one remote item");
    let added = usize::from(!items[0].users);
    assert_eq!(rig.fake.created().len(), added, "{case}");
    assert!(
        rig.fake.deleted().is_empty() && rig.fake.touched().is_empty(),
        "{case}"
    );
    assert_eq!((job.reserved, job.intent), (false, None), "{case}");
    assert_eq!(job.done_bytes, job.total_bytes, "{case}");
    assert!(
        rig.db()
            .unsettled_torrents(i64::MAX)
            .await
            .unwrap()
            .is_empty(),
        "{case}"
    );
}

/// Stops the worker at `point`, starts another one and checks the outcome.
async fn stop_and_go_on(rig: Rig, point: Point, strm: bool, downloads: bool) {
    let case = format!(
        "{} {point:?}, files: {strm}, downloads: {downloads}",
        rig.service()
    );
    rig.hand_off_to(strm.then_some("strm"));
    let pack = season("Pack");
    supply(&rig, &pack, downloads);
    let first = rig.boot();
    let new = NewTorrent {
        downloads: Some(downloads),
        ..grab(&pack)
    };
    let id = first.store(new).await.id;
    first.crash_at(id, point).await;
    let planned = rig.db().torrent_reservation(id).await.unwrap();
    let planned = planned.map(|data| infinidysk_core::torrent::Reservation::decode(&data).unwrap());

    let second = rig.boot();
    let mut job = second.finish_job(id).await;
    if point == Point::AddRecorded && downloads && !rig.is_torbox() {
        // Nothing shows whether the add was sent. Adding again would make a second item at
        // Real-Debrid, so a person decides.
        assert_eq!(job.state, TorrentState::Failed, "{case}: {job:?}");
        let reason = job.last_error.as_deref().unwrap();
        assert!(
            reason.contains("did not answer clearly"),
            "{case}: {reason}"
        );
        assert!(rig.fake.items().is_empty() && job.client_visible, "{case}");
        // The worker looks once more right after the failure. Then a retry may add again.
        second.settle_all().await;
        second.retry(id).await.unwrap().unwrap();
        job = second.finish_job(id).await;
    }
    assert_published_once(&rig, &job, strm, &case).await;
    if !downloads {
        assert_eq!(rig.fake.downloads_started(), [] as [&str; 0], "{case}");
    }
    if let Some(planned) = planned {
        let files = rig.db().torrent_job_files(id).await.unwrap();
        let ids = |of: &mut Vec<ItemId>| of.sort_unstable();
        let mut before: Vec<ItemId> = planned.files.iter().map(|f| f.item).collect();
        let mut after: Vec<ItemId> = files.iter().map(|f| f.item).collect();
        ids(&mut before);
        ids(&mut after);
        assert_eq!(before, after, "{case}: the same item ids");
        assert_eq!(job.download_dir, Some(planned.folder_id), "{case}");
    }
    // Only a finished job tells the Arrs, and once.
    let refreshes = rig.db().pending_refreshes().await.unwrap();
    assert_eq!(refreshes.len(), 1, "{case}: {refreshes:?}");
    rig.database.close().await;
}

/// Every point once for each thing that changes what it leaves behind: the permission before
/// the publication, the handoff from there on.
async fn at_every_point(options: fn() -> Options) {
    let mut runs = JoinSet::new();
    for point in POINTS {
        for varied in [false, true] {
            let (strm, downloads) = if publishes(point) {
                (varied, true)
            } else {
                (false, varied)
            };
            for rig in Rig::each(options).await {
                if happens(&rig, point, downloads) {
                    runs.spawn(stop_and_go_on(rig, point, strm, downloads));
                } else {
                    rig.database.close().await;
                }
            }
        }
    }
    while let Some(run) = runs.join_next().await {
        run.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torbox_job_survives_a_stop_at_every_point() {
    at_every_point(Options::torbox).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_debrid_job_survives_a_stop_at_every_point() {
    at_every_point(Options::real_debrid).await;
}

/// The service did the work, and its answer never came. A second item would show here:
/// Real-Debrid makes one for every add. A request that got lost on its way is repeated
/// where that is harmless.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_never_adds_a_second_item() {
    for call in [Call::Add, Call::Select] {
        for fault in [
            ApiFault::LostReply,
            ApiFault::Malformed,
            ApiFault::Empty,
            ApiFault::NoWork,
        ] {
            for rig in Rig::all().await {
                let repeats = rig.is_torbox() != (call == Call::Select);
                if (fault == ApiFault::NoWork && !repeats)
                    || (rig.is_torbox() && call == Call::Select)
                {
                    rig.database.close().await;
                    continue;
                }
                let case = format!("{} {call:?} {fault:?}", rig.service());
                let pack = season("Pack");
                rig.hold(&pack, Supply::Download { rate: 50_000_000 });
                rig.fake.fault(call, When::Once, fault.clone());
                let torrents = rig.boot();
                let job = torrents.submit(grab(&pack)).await.unwrap().job;
                let job = torrents.finish_job(job.id).await;
                assert_published_once(&rig, &job, false, &case).await;
                rig.database.close().await;
            }
        }
    }
}

/// The commit worked, but nobody said so.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_commit_answer_publishes_once() {
    for rig in Rig::all().await {
        rig.hand_off_to(Some("strm"));
        let pack = season("Pack");
        rig.hold(&pack, Supply::Cached);
        let torrents = rig.boot();
        torrents.crash.lost_commit.store(true, Ordering::Relaxed);
        let job = torrents.submit(grab(&pack)).await.unwrap().job;
        let job = torrents.finish_job(job.id).await;
        assert!(!torrents.crash.lost_commit.load(Ordering::Relaxed));
        assert_published_once(&rig, &job, true, "lost commit").await;
        rig.database.close().await;
    }
}

/// A job that is cancelled where the worker stopped leaves nothing behind but what the
/// service was asked for. One that was committed keeps its files.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_at_every_point_leaves_nothing_or_everything() {
    let mut runs = JoinSet::new();
    for point in POINTS {
        for rig in Rig::all().await {
            if happens(&rig, point, true) {
                runs.spawn(cancel_at(rig, point));
            } else {
                rig.database.close().await;
            }
        }
    }
    while let Some(run) = runs.join_next().await {
        run.unwrap();
    }
}

async fn cancel_at(rig: Rig, point: Point) {
    let case = format!("{} {point:?}", rig.service());
    rig.hand_off_to(Some("strm"));
    let pack = season("Pack");
    rig.hold(&pack, Supply::Download { rate: 50_000_000 });
    let first = rig.boot();
    let id = first.store(grab(&pack)).await.id;
    first.crash_at(id, point).await;
    let started = rig.fake.downloads_started().len();

    let second = rig.boot();
    let changed = second.detach(SONARR, &[id]).await.unwrap();
    assert_eq!(changed.len(), 1, "{case}");
    assert!(
        second.detach(SONARR, &[id]).await.unwrap().is_empty(),
        "{case}: twice is once"
    );
    let job = second.finish_job(id).await;
    second.settle_all().await;
    assert!(!job.client_visible, "{case}");
    assert_eq!(
        rig.fake.downloads_started().len(),
        started,
        "{case}: only reads"
    );
    assert!(
        rig.fake.deleted().is_empty(),
        "{case}: nothing is deleted there"
    );
    assert!(
        rig.db().pending_refreshes().await.unwrap().is_empty(),
        "{case}: no Arr waits"
    );
    if matches!(point, Point::Committed | Point::ReadBack) {
        assert_eq!(job.state, TorrentState::Completed, "{case}");
        assert!(rig.tree().await.contains(&"tv/Pack/".to_owned()), "{case}");
        assert!(
            !rig.on_disk().is_empty(),
            "{case}: an import can still come"
        );
    } else {
        assert_eq!(job.state, TorrentState::Cancelled, "{case}");
        let tree = rig.tree().await;
        assert!(tree.iter().all(|path| path == "tv/"), "{case}: {tree:?}");
        assert_eq!(rig.on_disk(), [] as [&str; 0], "{case}");
        assert!(!rig.job(id).await.reserved, "{case}");
        // The same torrent again uses what the cancelled job left at the service.
        let again = second.submit(grab(&pack)).await.unwrap().job;
        assert!(again.generation > job.generation, "{case}");
        let again = second.finish_job(again.id).await;
        assert_eq!(again.state, TorrentState::Completed, "{case}: {again:?}");
        assert_eq!(rig.fake.created().len(), 1, "{case}: one remote item");
    }
    rig.database.close().await;
}
