use crate::replacements::requested_file;
use crate::{remove_set, temp_sqlite};
use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::{
    Db, Defect, Finish, FirstCheck, HealthCheck, HealthMetadata, HealthResult, HealthState,
    HealthStatus, HistoryEntry, Item, JobStatus, QueueEntry, Recheck, Repair, UserAction, now_ms,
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
    let mut broken = Item::child(&dir, "b.mp4", ItemKind::NzbFile).expect("valid");
    let meta = BlobId::new();
    broken.meta_blob = Some(meta);
    broken.nzb_blob = Some(job.nzb_blob);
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
        db.finish_job(&history, &items, &[(meta, b"original")], &checks, &[])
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

    // A playback miss starts the article confirmation interval even while
    // a container hold is pending. A late structural check must not undo it.
    let id = broken.id;
    let (_, generation) = db
        .item_meta_generation(id)
        .await
        .expect("query")
        .expect("stored");
    let observed = HealthMetadata {
        id: meta,
        generation,
        changed: Some(b"hole"),
    };
    assert!(
        db.report_playback(id, Some(observed))
            .await
            .expect("report")
    );
    let (_, reported) = db.health(id).await.expect("query").expect("stored");
    assert!(reported.suspect_since.is_some());
    assert_eq!(reported.recheck, Recheck::Playback);
    // Even with a matching request revision a stale blob cannot reinstate the hold.
    let finish = Finish {
        metadata: Some(HealthMetadata {
            changed: None,
            ..observed
        }),
        structural: Some(infinidysk_db::Structural {
            defect: Some(defect),
            hold: true,
        }),
        ..Finish::default()
    };
    let saved = db
        .finish_health(id, &reported, Recheck::Playback, Recheck::None, finish)
        .await
        .expect("finish");
    assert!(!saved);
    assert!(!db.media_probe(id).await.expect("probe").structural_hold);
    assert_eq!(
        db.blob(meta).await.expect("query").expect("stored"),
        b"hole"
    );

    // A failed step may defer its own check, never a newer playback request.
    db.postpone_health(id, 10, suspect.status.repair_request)
        .await
        .expect("postpone stale step");
    let (_, due) = db.health(id).await.expect("query").expect("stored");
    assert_eq!(due, reported);
    db.postpone_health(id, 10, reported.repair_request)
        .await
        .expect("postpone current step");
    let (_, deferred) = db.health(id).await.expect("query").expect("stored");
    assert_eq!(deferred.recheck, Recheck::Deferred);
    assert_eq!(deferred.next_check, Some(10));
    // A manual request the failed step leaves unanswered stays as a retry.
    db.request_recheck(id, Recheck::User)
        .await
        .expect("request");
    db.postpone_health(id, 20, reported.repair_request)
        .await
        .expect("postpone manual request");
    let (_, manual) = db.health(id).await.expect("query").expect("stored");
    assert_eq!(
        (manual.recheck, manual.next_check),
        (Recheck::Deferred, Some(20))
    );
    let degraded = HealthStatus {
        state: HealthState::Degraded,
        suspect_since: None,
        ..manual
    };
    assert!(
        db.set_health_recheck(id, &degraded, Recheck::Deferred, Recheck::Deferred)
            .await
            .expect("commit degraded verdict")
    );
    // A slow enqueue may finish past its deadline. The retry still belongs
    // to this step until a newer write supersedes it.
    let retry = now_ms() + 60_000;
    assert!(
        db.reschedule_health(id, &degraded, Some(retry), Recheck::Deferred)
            .await
            .expect("back off after a slow enqueue")
    );
    let (_, manual) = db.health(id).await.expect("query").expect("stored");

    // A restored schedule replaces only the retry date its step left. A newer write that
    // moved the date (an eviction, a wake-up) or the request revision keeps its schedule.
    for stale in [
        HealthStatus {
            next_check: Some(retry - 1),
            ..manual
        },
        HealthStatus {
            repair_request: manual.repair_request - 1,
            ..manual
        },
        HealthStatus {
            state: HealthState::Healthy,
            ..manual
        },
    ] {
        assert!(
            !db.reschedule_health(id, &stale, Some(99), Recheck::None)
                .await
                .expect("reschedule stale step")
        );
        assert_eq!(
            db.health(id).await.expect("query").expect("stored").1,
            manual
        );
    }
    // Simulate a wake at the exact retry timestamp, even if the scheduler's
    // clock still reads an earlier time. The state and deadline stay identical.
    db.wake_par2(job.nzb_blob, retry).await.expect("wake");
    assert!(
        !db.reschedule_health(id, &manual, Some(99), Recheck::None)
            .await
            .expect("restore after wake")
    );
    let (_, woken) = db.health(id).await.expect("query").expect("stored");
    assert_eq!(
        (woken.next_check, woken.recheck),
        (Some(retry), Recheck::Deferred)
    );
    assert!(
        db.reschedule_health(id, &woken, Some(99), Recheck::None)
            .await
            .expect("reschedule current step")
    );
    let (_, restored) = db.health(id).await.expect("query").expect("stored");
    assert_eq!(
        restored,
        HealthStatus {
            next_check: Some(99),
            recheck: Recheck::None,
            ..woken
        }
    );
    // Playback can start while waiting for the row lock or while the
    // deletion is in progress. Neither case may leave a deletion record.
    let repairing = HealthStatus {
        state: HealthState::Repairing,
        ..restored
    };
    db.set_health(id, &repairing, Recheck::None)
        .await
        .expect("repair");
    let check = HealthCheck {
        created_at: now_ms(),
        item_id: id,
        path: broken.path,
        result: HealthResult::Missing,
        repair: Repair::Deleted,
        message: None,
    };
    let history = db.item_checks(id, 5).await.expect("history");
    for pause_at in [1, 2] {
        let calls = std::cell::Cell::new(0);
        assert!(
            !db.delete_after_check(&check, repairing.repair_request, &[], || {
                calls.set(calls.get() + 1);
                (calls.get() == pause_at).then_some(100 + pause_at)
            })
            .await
            .expect("hold deletion")
        );
        assert_eq!(calls.get(), pause_at);
        assert_eq!(
            db.health(id)
                .await
                .expect("read")
                .expect("file")
                .1
                .next_check,
            Some(100 + pause_at)
        );
        assert_eq!(db.item_checks(id, 5).await.expect("history"), history);
    }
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
    files[1].release_date = Some(i64::MAX);
    db.insert(&files, &blobs).await.expect("insert");

    // All files are unchecked with no due date. The newest posting wins.
    let first = db.due_health_work(10, true, 1).await.expect("unchecked");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].0.id, files[1].id);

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
    let next = ids(db.due_health_work(10, true, 1).await.expect("next"));

    assert_eq!(due, [4, 1, 2, 7, 0, 3].map(|index| files[index].id));
    assert_eq!(next, &due[..1]);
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

/// The Health page's list of files that need action: newest first, paged, with why repair
/// gave up and the newest check, and counted as the summary counts them.
pub(super) async fn files_that_need_action(db: &Db) {
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let dir = Item::child(&content, "needs-action", ItemKind::Directory).expect("valid");
    let mut items = vec![dir.clone()];
    let mut blobs = Vec::new();
    for (n, name) in ["old.mkv", "mid.mkv", "new.mkv", "healthy.mkv"]
        .into_iter()
        .enumerate()
    {
        let mut file = Item::child(&dir, name, ItemKind::NzbFile).expect("valid");
        file.created_at = 1_000 + i64::try_from(n).expect("small");
        let blob = BlobId::new();
        file.meta_blob = Some(blob);
        items.push(file);
        blobs.push((blob, b"meta".as_slice()));
    }
    // Without metadata a file is never checked, so it is not counted either.
    let bare = Item::child(&dir, "bare.mkv", ItemKind::NzbFile).expect("valid");
    items.push(bare.clone());
    db.insert(&items, &blobs).await.expect("insert");
    let [old, mid, new, healthy] = [&items[1], &items[2], &items[3], &items[4]];
    let needs_action = HealthStatus {
        state: HealthState::ActionNeeded,
        ..HealthStatus::default()
    };
    for item in [old, mid, new, &bare, &dir] {
        db.set_health(item.id, &needs_action, Recheck::None)
            .await
            .expect("state");
    }
    let check = |item: &Item, at, repair, message: &str| HealthCheck {
        created_at: at,
        item_id: item.id,
        path: item.path.clone(),
        result: HealthResult::Missing,
        repair,
        message: Some(message.to_owned()),
    };
    for row in [
        check(old, 10, Repair::ActionNeeded, "first give-up"),
        check(old, 20, Repair::ActionNeeded, "automatic repair is off"),
        check(old, 30, Repair::None, "12 of 40 articles are missing"),
        check(mid, 10, Repair::None, "3 of 40 articles are missing"),
        check(healthy, 10, Repair::ActionNeeded, "not listed"),
    ] {
        db.record_health_check(&row).await.expect("check");
    }

    let list = db.action_needed(2, 0).await.expect("list");
    let (page, total) = (list.files, list.total);
    assert_eq!(total, 3);
    let ids: Vec<_> = page.iter().map(|f| f.item.id).collect();
    assert_eq!(ids, [new.id, mid.id], "newest first");
    assert_eq!((page[0].reason.as_deref(), &page[0].latest), (None, &None));
    assert_eq!(page[1].reason, None, "a routine check is not a reason");
    let list = db.action_needed(2, 2).await.expect("list");
    let (page, total) = (list.files, list.total);
    assert_eq!(total, 3);
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].item.id, old.id);
    assert_eq!(
        page[0].reason.as_deref(),
        Some("automatic repair is off"),
        "the newest give-up is the reason"
    );
    let latest = page[0].latest.as_ref().expect("checked");
    assert_eq!(
        (latest.created_at, latest.repair, latest.message.as_deref()),
        (30, Repair::None, Some("12 of 40 articles are missing"))
    );
    let summary = db.health_summary().await.expect("summary");
    assert!(summary.contains(&(HealthState::ActionNeeded, total)));
    let all = db.action_needed_ids().await.expect("ids");
    assert_eq!(all, [new.id, mid.id, old.id], "every file, in page order");
}

/// Writes for files that need action check the state in their own transaction: a file
/// that left the state, or is gone, is left alone and says why.
pub(super) async fn guarded_writes_for_files_that_need_action(db: &Db) {
    use infinidysk_db::Guarded;
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let mut files = Vec::new();
    let mut blobs = Vec::new();
    let mut items = Vec::new();
    let mut folders = Vec::new();
    for name in ["check", "repair", "remove", "healthy"] {
        // A job folder, so a removal takes the folder it leaves empty with it.
        let mut dir =
            Item::child(&content, &format!("guarded-{name}"), ItemKind::Directory).expect("valid");
        dir.nzb_blob = Some(BlobId::new());
        let mut file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).expect("valid");
        let blob = BlobId::new();
        file.meta_blob = Some(blob);
        blobs.push((blob, b"meta".as_slice()));
        folders.push(dir.clone());
        items.push(dir);
        items.push(file.clone());
        files.push(file);
    }
    let nzbs: Vec<_> = folders
        .iter()
        .filter_map(|dir| dir.nzb_blob)
        .map(|blob| (blob, b"nzb".as_slice()))
        .collect();
    db.insert(&items, &[blobs.as_slice(), nzbs.as_slice()].concat())
        .await
        .expect("insert");
    let [check, repair, remove, healthy] = [&files[0], &files[1], &files[2], &files[3]];
    for (file, state) in [
        (check, HealthState::ActionNeeded),
        (repair, HealthState::ActionNeeded),
        (remove, HealthState::ActionNeeded),
        (healthy, HealthState::Healthy),
    ] {
        let status = HealthStatus {
            state,
            repair_attempts: 3,
            last_check: Some(5),
            next_check: Some(9_999),
            ..HealthStatus::default()
        };
        db.set_health(file.id, &status, Recheck::None)
            .await
            .expect("state");
    }
    let gone = ItemId::new();
    let unchanged = |status: HealthStatus| (status.state, status.repair_attempts);

    // Re-check: starts over with the budget reset and a check due.
    let (_, running) = db.health(check.id).await.expect("query").expect("file");
    assert_eq!(
        db.restart_action_needed(check.id, Some(UserAction::Recheck))
            .await
            .expect("write"),
        Guarded::Applied
    );
    let (_, status) = db.health(check.id).await.expect("query").expect("file");
    assert_eq!(
        (status.state, status.repair_attempts, status.recheck),
        (HealthState::Unchecked, 0, Recheck::User)
    );
    assert_eq!(status.last_check, Some(5), "its history is kept");
    assert!(
        !db.set_health(check.id, &running, Recheck::None)
            .await
            .expect("write"),
        "a check that read the file before the request does not undo it"
    );
    let (_, status) = db.health(check.id).await.expect("query").expect("file");
    assert_eq!(unchanged(status), (HealthState::Unchecked, 0));
    assert_eq!(
        db.restart_action_needed(check.id, Some(UserAction::Recheck))
            .await
            .expect("write"),
        Guarded::LeftState,
        "a second request finds it unchecked"
    );

    // Repair: moves to repairing.
    assert_eq!(
        db.request_repair_in_state(repair.id, 10, HealthState::ActionNeeded)
            .await
            .expect("write"),
        Guarded::Applied
    );
    let (_, status) = db.health(repair.id).await.expect("query").expect("file");
    assert_eq!(status.state, HealthState::Repairing);

    // Remove: the file goes, and its download folder with it.
    assert_eq!(
        db.delete_item_in_state(remove.id, HealthState::ActionNeeded)
            .await
            .expect("write"),
        Guarded::Applied
    );
    assert_eq!(db.item(remove.id).await.expect("query"), None);
    assert_eq!(db.item(folders[2].id).await.expect("query"), None);
    assert_eq!(db.blob(blobs[2].0).await.expect("query"), None);

    // A folder is never removed here, whatever its state.
    assert_eq!(
        db.delete_item_in_state(folders[3].id, HealthState::Unchecked)
            .await
            .expect("write"),
        Guarded::NotFound
    );
    assert!(db.item(folders[3].id).await.expect("query").is_some());

    // A file that recovered is left alone by every write.
    assert_eq!(
        db.restart_action_needed(healthy.id, Some(UserAction::Recheck))
            .await
            .expect("write"),
        Guarded::LeftState
    );
    assert_eq!(
        db.request_repair_in_state(healthy.id, 10, HealthState::ActionNeeded)
            .await
            .expect("write"),
        Guarded::LeftState
    );
    assert_eq!(
        db.delete_item_in_state(healthy.id, HealthState::ActionNeeded)
            .await
            .expect("write"),
        Guarded::LeftState
    );
    let (_, status) = db.health(healthy.id).await.expect("query").expect("file");
    assert_eq!(unchanged(status), (HealthState::Healthy, 3));

    // So is an id with no file.
    assert_eq!(
        db.restart_action_needed(gone, Some(UserAction::Recheck))
            .await
            .expect("write"),
        Guarded::NotFound
    );
    assert_eq!(
        db.request_repair_in_state(gone, 10, HealthState::ActionNeeded)
            .await
            .expect("write"),
        Guarded::NotFound
    );
    assert_eq!(
        db.delete_item_in_state(gone, HealthState::ActionNeeded)
            .await
            .expect("write"),
        Guarded::NotFound
    );
    // The unguarded request keeps its answer.
    assert!(!db.request_repair(gone, 10).await.expect("write"));
}

/// The Health page actions record what the user asked for; a file that needs action again
/// shows it, and a file that works again forgets it.
pub(super) async fn user_requests_for_files_that_need_action(db: &Db) {
    use infinidysk_db::UserRequest;
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let mut items = Vec::new();
    let mut blobs = Vec::new();
    let mut files = Vec::new();
    for name in ["recheck", "replace"] {
        let dir = Item::child(&content, &format!("requested-{name}"), ItemKind::Directory)
            .expect("valid");
        let mut file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).expect("valid");
        let blob = BlobId::new();
        file.meta_blob = Some(blob);
        blobs.push((blob, b"meta".as_slice()));
        items.push(dir);
        items.push(file.clone());
        files.push(file);
    }
    db.insert(&items, &blobs).await.expect("insert");
    let [recheck, replace] = [&files[0], &files[1]];
    // A health step writes with the request counter it read.
    let set = |id: ItemId, state: HealthState| async move {
        let (_, current) = db.health(id).await.expect("query").expect("file");
        let status = HealthStatus { state, ..current };
        assert!(
            db.set_health(id, &status, Recheck::None)
                .await
                .expect("state")
        );
    };
    let requested = |id: ItemId| async move {
        db.action_needed(1_000, 0)
            .await
            .expect("list")
            .files
            .into_iter()
            .find(|file| file.item.id == id)
            .expect("listed")
            .requested
    };
    set(recheck.id, HealthState::ActionNeeded).await;
    set(replace.id, HealthState::ActionNeeded).await;
    let before = db.awaiting_user_action().await.expect("count");
    assert_eq!(requested(recheck.id).await, None, "nothing was asked yet");

    db.restart_action_needed(recheck.id, Some(UserAction::Recheck))
        .await
        .expect("write");
    db.request_repair_in_state(replace.id, 10, HealthState::ActionNeeded)
        .await
        .expect("write");
    assert_eq!(db.awaiting_user_action().await.expect("count"), before + 2);

    // Repair gives up again: the request stays on record.
    set(recheck.id, HealthState::ActionNeeded).await;
    set(replace.id, HealthState::ActionNeeded).await;
    assert_eq!(db.awaiting_user_action().await.expect("count"), before);
    let asked = requested(recheck.id).await.expect("kept");
    assert_eq!(asked.action, UserAction::Recheck);
    assert_eq!(
        requested(replace.id).await,
        Some(UserRequest {
            action: UserAction::Replacement,
            at: 10
        })
    );

    // A file that works again forgets it.
    set(replace.id, HealthState::Healthy).await;
    set(replace.id, HealthState::ActionNeeded).await;
    assert_eq!(requested(replace.id).await, None);

    // Explorer's requests record nothing, and clear what the Health page asked before.
    db.request_repair(recheck.id, 20).await.expect("write");
    assert_eq!(db.awaiting_user_action().await.expect("count"), before);
    set(recheck.id, HealthState::ActionNeeded).await;
    assert_eq!(requested(recheck.id).await, None);
    db.restart_action_needed(recheck.id, Some(UserAction::Recheck))
        .await
        .expect("write");
    set(recheck.id, HealthState::ActionNeeded).await;
    db.restart_action_needed(recheck.id, None)
        .await
        .expect("write");
    assert_eq!(db.awaiting_user_action().await.expect("count"), before);
    set(recheck.id, HealthState::ActionNeeded).await;
    assert_eq!(requested(recheck.id).await, None);
}

/// A health step's write names the state it replaced, read in its own transaction, so a
/// caller can tell a transition from a repeat; a superseded step and a missing file name
/// none.
pub(super) async fn health_steps_name_the_state_they_replace(db: &Db) {
    use infinidysk_db::{Guarded, StepWrite};
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let dir = Item::child(&content, "step-write", ItemKind::Directory).expect("valid");
    let file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).expect("valid");
    db.insert(&[dir, file.clone()], &[]).await.expect("insert");
    let step = |status: HealthStatus| async move {
        db.finish_health_unless_playing(
            file.id,
            &status,
            Recheck::None,
            Recheck::None,
            Finish::default(),
            || None,
        )
        .await
    };
    let (_, read) = db.health(file.id).await.expect("query").expect("exists");
    let needs = HealthStatus {
        state: HealthState::ActionNeeded,
        ..read
    };
    assert_eq!(
        step(needs).await.expect("write"),
        StepWrite::Stored {
            before: HealthState::Unchecked,
            after: HealthState::ActionNeeded
        }
    );
    assert_eq!(
        step(needs).await.expect("write"),
        StepWrite::Stored {
            before: HealthState::ActionNeeded,
            after: HealthState::ActionNeeded
        },
        "a repeat names the state it kept"
    );

    // The user's recheck supersedes a step that read the file before it.
    assert_eq!(
        db.restart_action_needed(file.id, None)
            .await
            .expect("restart"),
        Guarded::Applied
    );
    let stale = HealthStatus {
        state: HealthState::Healthy,
        ..needs
    };
    assert_eq!(step(stale).await.expect("write"), StepWrite::Superseded);
    let (_, kept) = db.health(file.id).await.expect("query").expect("exists");
    assert_eq!(kept.state, HealthState::Unchecked);

    let missing = db
        .finish_health_unless_playing(
            ItemId::new(),
            &kept,
            Recheck::None,
            Recheck::None,
            Finish::default(),
            || None,
        )
        .await
        .expect("write");
    assert_eq!(missing, StepWrite::Gone);
    assert!(!StepWrite::Superseded.committed() && StepWrite::Gone.committed());
}
