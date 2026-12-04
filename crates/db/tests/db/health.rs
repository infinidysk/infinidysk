use crate::replacements::requested_file;
use crate::{remove_set, temp_sqlite};
use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::{
    Db, Defect, Finish, FirstCheck, HealthCheck, HealthResult, HealthState, HealthStatus,
    HistoryEntry, Item, JobStatus, QueueEntry, Recheck, Repair,
};

pub(super) async fn first_checks(db: &Db) {
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let job = QueueEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "first.nzb".into(),
        job_name: "first".into(),
        category: "tv".into(),
        priority: 0,
        post_processing: 3,
        nzb_blob: BlobId::new(),
        nzb_size: 3,
        total_bytes: 1,
        paused: false,
        retry_at: None,
        attempts: 0,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    };
    db.enqueue(&job, b"nzb").await.expect("enqueue");
    let dir = Item::child(&content, "first", ItemKind::Directory).expect("valid");
    let good = Item::child(&dir, "a.mkv", ItemKind::NzbFile).expect("valid");
    let broken = Item::child(&dir, "b.mp4", ItemKind::NzbFile).expect("valid");
    let healthy = FirstCheck {
        status: HealthStatus {
            state: HealthState::Healthy,
            last_check: Some(5),
            next_check: Some(6),
            ..HealthStatus::default()
        },
        result: HealthResult::Healthy,
        message: None,
        defect: None,
        analyze: true,
    };
    let defect = Defect {
        offset: 32,
        size: 1 << 40,
        seen_at: 5,
        source: 3,
    };
    let suspect = FirstCheck {
        status: HealthStatus {
            state: HealthState::Suspect,
            next_check: Some(7),
            ..healthy.status
        },
        result: HealthResult::Damaged,
        message: Some("broken".into()),
        defect: Some(defect),
        analyze: false,
    };
    let history = HistoryEntry {
        id: job.id,
        created_at: 2,
        file_name: job.file_name.clone(),
        job_name: job.job_name.clone(),
        category: job.category.clone(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir.id),
        nzb_blob: Some(job.nzb_blob),
        storage: None,
    };
    let checks = [(good.id, healthy.clone()), (broken.id, suspect.clone())];
    let items = [dir, good.clone(), broken.clone()];
    assert!(
        db.finish_job(&history, &items, &[], &checks, &[])
            .await
            .expect("finish")
    );
    for (item, check) in [(&good, &healthy), (&broken, &suspect)] {
        let (_, status) = db.health(item.id).await.expect("query").expect("stored");
        assert_eq!(status, check.status);
        let recorded = HealthCheck {
            created_at: 5,
            item_id: item.id,
            path: item.path.clone(),
            result: check.result,
            repair: Repair::None,
            message: check.message.clone(),
        };
        assert_eq!(db.item_checks(item.id, 5).await.expect("query"), [recorded]);
    }
    // A passing import check is kept for the import webhook; first evidence is not.
    assert_eq!(
        db.replacement_result(good.id).await.expect("query"),
        Some(HealthResult::Healthy)
    );
    assert_eq!(db.replacement_result(broken.id).await.expect("query"), None);
    let probe = db.media_probe(good.id).await.expect("query");
    assert_eq!(
        (probe.requested_at, probe.structural_hold),
        (Some(5), false)
    );
    let probe = db.media_probe(broken.id).await.expect("query");
    assert_eq!(
        (probe.requested_at, probe.defect, probe.structural_hold),
        (None, Some(defect), true)
    );
}

#[tokio::test]
async fn due_repairs_run_before_new_checks_and_later_work_waits_in_the_schedule() {
    let db = Db::connect("sqlite::memory:").await.expect("db");
    let root = db
        .item(ItemId::CONTENT)
        .await
        .expect("root")
        .expect("content");
    let names = [
        "unchecked.mkv",
        "repair.mkv",
        "hidden.mkv",
        "requested.mkv",
        "playback.mkv",
        "later.mkv",
        "postponed.mkv",
        "confirm.mkv",
        "later-confirm.mkv",
    ];
    let mut files = Vec::new();
    let mut blobs = Vec::new();
    for name in names {
        let mut file = Item::child(&root, name, ItemKind::NzbFile).expect("file");
        let blob = BlobId::new();
        file.meta_blob = Some(blob);
        files.push(file);
        blobs.push((blob, b"metadata".as_slice()));
    }
    db.insert(&files, &blobs).await.expect("insert");
    for (index, state, next_check, reason) in [
        (1, HealthState::Repairing, 1, Recheck::None),
        (2, HealthState::Hidden, 2, Recheck::None),
        (3, HealthState::Healthy, 1, Recheck::User),
        (4, HealthState::Suspect, 1, Recheck::Playback),
        (5, HealthState::Hidden, 1_000, Recheck::None),
        (6, HealthState::Unchecked, 2_000, Recheck::None),
        (7, HealthState::Suspect, 10, Recheck::None),
        (8, HealthState::Suspect, 11, Recheck::None),
    ] {
        let status = HealthStatus {
            state,
            next_check: Some(next_check),
            ..HealthStatus::default()
        };
        db.set_health(files[index].id, &status, Recheck::None)
            .await
            .expect("state");
        db.request_recheck(files[index].id, reason)
            .await
            .expect("recheck");
    }
    let ids = |work: Vec<(Item, HealthStatus)>| {
        work.into_iter()
            .map(|(item, _)| item.id)
            .collect::<Vec<_>>()
    };

    let due = ids(db.due_health_work(10, true, 10).await.expect("due"));
    let schedule = ids(db.health_schedule(10, true, 10).await.expect("schedule"));

    assert_eq!(due, [4, 1, 2, 7, 0, 3].map(|index| files[index].id));
    assert_eq!(
        schedule,
        [4, 1, 2, 7, 0, 3, 8, 5, 6].map(|index| files[index].id)
    );
}

/// The end of a repair commits with its history row: when the row cannot be written, the
/// file stays repairing and its attempt open, so the retry continues it without a new
/// charge.
#[tokio::test]
async fn a_failed_repair_end_leaves_the_repair_as_it_was() {
    use infinidysk_db::replacements::Admission;
    let path = temp_sqlite();
    let url = format!("sqlite:{}", path.display());
    let db = Db::connect(&url).await.expect("connect");
    let arr = uuid::Uuid::now_v7();
    let file = requested_file(&db, "failing.mkv", arr, 1_000).await;
    let (_, read) = db.health(file.id).await.expect("query").expect("file");
    let repairing = HealthStatus {
        state: HealthState::Repairing,
        ..read
    };
    db.set_health(file.id, &repairing, Recheck::None)
        .await
        .expect("repairing");
    let raw = sqlx::SqlitePool::connect(&url).await.expect("open");
    sqlx::query(
        "CREATE TRIGGER failing BEFORE INSERT ON health_checks \
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&raw)
    .await
    .expect("trigger");
    raw.close().await;
    let given_up = HealthStatus {
        state: HealthState::ActionNeeded,
        ..repairing
    };
    let check = HealthCheck {
        created_at: 1_001,
        item_id: file.id,
        path: file.path.clone(),
        result: HealthResult::Missing,
        repair: Repair::ActionNeeded,
        message: None,
    };
    db.finish_health(
        file.id,
        &given_up,
        Recheck::None,
        Recheck::None,
        Finish {
            check: Some(&check),
            ends_repair: true,
            ..Finish::default()
        },
    )
    .await
    .expect_err("the history row fails");
    let (_, after) = db.health(file.id).await.expect("query").expect("file");
    assert_eq!(after.state, HealthState::Repairing);
    assert!(
        matches!(
            db.begin_replacement(file.id, "/q", arr, "episode", &[31], false, 1_002)
                .await
                .expect("begin"),
            Admission::Allowed { new: false, .. }
        ),
        "the attempt is still open"
    );
    db.close().await;
    remove_set(&path);
}
