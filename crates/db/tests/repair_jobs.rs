#![allow(clippy::unwrap_used)] // Assertions in shared database test helpers.

use std::time::Duration;

use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::{
    Db, Error, Item, QueueEntry,
    repair::Owner,
    repair_jobs::{DAMAGED, EXHAUSTED, Job, QUEUE_CAPACITY},
};
use sha2::{Digest as _, Sha256};

#[tokio::test]
async fn manual_checks_overtake_a_scan_without_starving_it_or_waiting_for_repairs() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    lane_contract(&db).await;
}

#[tokio::test]
async fn damage_handoff_releases_a_slot_before_queuing_repair_at_capacity() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    handoff_at_capacity(&db).await;
}

#[tokio::test]
async fn the_queue_takes_its_last_job_and_refuses_the_next() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    capacity_bounds(&db).await;
}

async fn capacity_bounds(db: &Db) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut items = Vec::new();
    for n in 0..QUEUE_CAPACITY + 2 {
        let mut item = Item::child(&root, &format!("capacity-{n}.bin"), ItemKind::NzbFile).unwrap();
        let (meta, nzb) = (BlobId::new(), BlobId::new());
        item.meta_blob = Some(meta);
        item.nzb_blob = Some(nzb);
        db.insert(&[item.clone()], &[(meta, b"meta"), (nzb, b"nzb")])
            .await
            .unwrap();
        items.push(item.id);
    }
    let last = usize::try_from(QUEUE_CAPACITY - 1).unwrap();
    for &item in &items[..last] {
        db.request_par2_scan(item, 10, 1, true)
            .await
            .unwrap()
            .unwrap();
    }
    let repair = db
        .request_par2(Owner::Item(items[last]), false, 10)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(db.par2_pending().await.unwrap(), QUEUE_CAPACITY);
    let full = |r: Result<Option<uuid::Uuid>, Error>| matches!(r, Err(Error::RepairQueueFull));
    let next = Owner::Item(items[last + 1]);
    assert!(full(db.request_par2(next, false, 11).await));
    assert!(full(db.request_par2(next, true, 11).await));
    assert!(full(
        db.request_par2_scan(items[last + 1], 11, 1, true).await
    ));
    // A repeated request names the job it already has.
    assert_eq!(
        db.request_par2(Owner::Item(items[last]), false, 11)
            .await
            .unwrap(),
        Some(repair)
    );
    db.cancel_par2(repair, 12).await.unwrap();
    let check = db.request_par2(next, true, 13).await.unwrap().unwrap();
    assert!(matches!(
        db.restart_par2(repair, 14).await,
        Err(Error::RepairQueueFull)
    ));
    db.cancel_par2(check, 15).await.unwrap();
    db.restart_par2(repair, 16).await.unwrap();
    assert_eq!(db.par2_pending().await.unwrap(), QUEUE_CAPACITY);
}

#[tokio::test]
async fn repair_history_counts_only_final_repairs_inside_the_window() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    history_contract(&db).await;
}

async fn history_contract(db: &Db) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    for (n, (state, check)) in [
        (3, false),
        (2, false),
        (5, false),
        (6, false),
        (2, true),
        (5, true),
        (1, false),
    ]
    .into_iter()
    .enumerate()
    {
        let mut item = Item::child(&root, &format!("history-{n}.bin"), ItemKind::NzbFile).unwrap();
        let meta = BlobId::new();
        let nzb = BlobId::new();
        item.meta_blob = Some(meta);
        item.nzb_blob = Some(nzb);
        db.insert(&[item.clone()], &[(meta, b"meta"), (nzb, b"nzb")])
            .await
            .unwrap();
        let id = db
            .request_par2(Owner::Item(item.id), check, 100)
            .await
            .unwrap()
            .unwrap();
        let claim = db
            .claim_par2_lane(100, check, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.id, id);
        if state != 1 {
            db.finish_par2(
                claim.claim(),
                state,
                "result",
                0,
                0,
                100 + i64::try_from(n).unwrap(),
                None,
                0,
            )
            .await
            .unwrap();
        }
    }
    assert_eq!(db.par2_history(100, 106).await.unwrap(), (1, 1, 1, 1));
    assert_eq!(db.par2_history(101, 103).await.unwrap(), (1, 0, 1, 1));
    assert_eq!(db.par2_history(100, 100).await.unwrap(), (0, 1, 0, 0));
    assert_eq!(db.par2_history(107, 108).await.unwrap(), (0, 0, 0, 0));
    assert_eq!(db.par2_history(103, 101).await.unwrap(), (0, 0, 0, 0));
}

async fn handoff_at_capacity(db: &Db) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let nzb = BlobId::new();
    let mut items = Vec::new();
    let mut blobs = vec![(nzb, b"nzb".as_slice())];
    for n in 0..QUEUE_CAPACITY {
        let mut item = Item::child(&root, &format!("handoff-{n}.bin"), ItemKind::NzbFile).unwrap();
        let meta = BlobId::new();
        item.meta_blob = Some(meta);
        item.nzb_blob = Some(nzb);
        blobs.push((meta, b"meta"));
        items.push(item);
    }
    db.insert(&items, &blobs).await.unwrap();
    for item in &items {
        db.request_par2_scan(item.id, 10, 1, true).await.unwrap();
    }
    assert_eq!(db.par2_pending().await.unwrap(), QUEUE_CAPACITY);
    let check = db.claim_par2_lane(11, true, true).await.unwrap().unwrap();
    assert!(db.escalate_par2(check.claim(), 12).await.unwrap());
    assert_eq!(db.par2_pending().await.unwrap(), QUEUE_CAPACITY);
    let repair = db.claim_par2_lane(13, false, false).await.unwrap().unwrap();
    assert_eq!(repair.nzb_blob, Some(nzb.0));
    assert_eq!(repair.scan_at, Some(1));
    assert!(!db.escalate_par2(check.claim(), 14).await.unwrap());
    let next = db.claim_par2_lane(14, true, true).await.unwrap().unwrap();
    db.cancel_par2(next.id, 15).await.unwrap();
    assert!(!db.escalate_par2(next.claim(), 16).await.unwrap());
}

async fn lane_contract(db: &Db) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut ids = Vec::new();
    for n in 0..6 {
        let mut item = Item::child(&root, &format!("lane-{n}.bin"), ItemKind::NzbFile).unwrap();
        let meta = BlobId::new();
        let nzb = BlobId::new();
        item.meta_blob = Some(meta);
        item.nzb_blob = Some(nzb);
        db.insert(&[item.clone()], &[(meta, b"meta"), (nzb, b"nzb")])
            .await
            .unwrap();
        let id = if n < 2 {
            db.request_par2_scan(item.id, 10 + n, 1, true)
                .await
                .unwrap()
                .unwrap()
        } else {
            db.request_par2(Owner::Item(item.id), n != 5, 100 + n)
                .await
                .unwrap()
                .unwrap()
        };
        ids.push(id);
    }
    let repair = db
        .claim_par2_lane(1000, false, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repair.id, ids[5]);
    let mut manual_claims = Vec::new();
    for expected in &ids[2..5] {
        let claimed = db
            .claim_par2_lane(1000, true, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            claimed.id, *expected,
            "manual work must overtake older scan requests"
        );
        manual_claims.push(claimed.claim());
    }
    let scan = db.claim_par2_lane(1000, true, true).await.unwrap().unwrap();
    assert_eq!(scan.id, ids[0]);
    assert_eq!(scan.scan_at, Some(1));
    assert_eq!(
        scan.next_at, 10,
        "enqueue time stays separate from the scan receipt scope"
    );
    assert!(scan.repair_on_failure);
    db.update_availability_progress(scan.claim(), 2, 10)
        .await
        .unwrap();
    assert!(
        db.update_availability_progress(scan.claim(), 11, 10)
            .await
            .is_err()
    );
    db.finish_par2(scan.claim(), 2, "available", 0, 0, 1001, None, 0)
        .await
        .unwrap();
    db.restart_par2(scan.id, 1002).await.unwrap();
    let manual = db
        .claim_par2_lane(1003, true, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(manual.id, scan.id);
    assert_eq!(manual.scan_at, None);
    assert_eq!(manual.checked_articles, 0);
    for _ in 0..2 {
        db.yield_par2(manual.claim(), manual.attempts, "waiting", 0, 0, 1003, 1003)
            .await
            .unwrap();
    }
    let yielded = db
        .par2_jobs()
        .await
        .unwrap()
        .into_iter()
        .find(|job| job.id == manual.id)
        .unwrap();
    assert_eq!(
        yielded.attempts, 0,
        "playback must not consume a repair retry"
    );
    assert_eq!(
        (yielded.state, yielded.next_at),
        (4, 1003),
        "the refund and the deferral are saved together"
    );
    let manual = db
        .claim_par2_lane(1003, true, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((manual.id, manual.attempts), (yielded.id, 1));
    db.update_par2_progress(manual.claim(), 4096, 0, 1003)
        .await
        .unwrap();
    let running = db
        .par2_jobs()
        .await
        .unwrap()
        .into_iter()
        .find(|job| job.id == manual.id)
        .unwrap();
    assert_eq!(running.transferred_bytes, 4096);
    assert_eq!(
        running.reason, "waiting",
        "a progress heartbeat must keep the reason for the last deferral"
    );
    let before = db
        .par2_counts()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.0 == 5)
        .unwrap_or((5, 0, 0, 0));
    // Reasons are display text: the damaged result lacks the old wording and a check
    // error carries it, so only the stored outcome can separate them.
    db.finish_par2(
        manual.claim(),
        5,
        "damage found",
        0,
        0,
        1004,
        None,
        infinidysk_db::repair_jobs::DAMAGED,
    )
    .await
    .unwrap();
    db.finish_par2(
        manual_claims[0],
        5,
        "Missing or corrupt articles found: memory allowance",
        0,
        0,
        1004,
        None,
        0,
    )
    .await
    .unwrap();
    db.finish_par2(
        repair.claim(),
        5,
        "repair unavailable: source matching",
        0,
        0,
        1004,
        None,
        0,
    )
    .await
    .unwrap();
    let after = db
        .par2_counts()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.0 == 5)
        .unwrap();
    assert_eq!(
        after,
        (5, before.1 + 3, before.2 + 2, before.3 + 1),
        "keep total job counts compatible while separating check errors, damage and repair failures"
    );
    let outcome = |jobs: Vec<infinidysk_db::repair_jobs::Job>| {
        jobs.into_iter()
            .find(|job| job.id == manual.id)
            .unwrap()
            .outcome
    };
    assert_eq!(
        outcome(db.par2_jobs().await.unwrap()),
        infinidysk_db::repair_jobs::DAMAGED
    );
    db.restart_par2(manual.id, 1005).await.unwrap();
    assert_eq!(outcome(db.par2_jobs().await.unwrap()), 0);
}

#[tokio::test]
async fn repair_requests_are_durable_deduplicated_and_claimed_once() {
    let path = std::env::temp_dir().join(format!("infinidysk-jobs-{}.sqlite", ItemId::new()));
    let url = format!("sqlite:{}", path.display());
    let mut db = Db::connect(&url).await.unwrap();
    durable_requests(&mut db, &url).await;
    db.close().await;
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

async fn durable_requests(db: &mut Db, url: &str) {
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&root, "source.bin", ItemKind::NzbFile).unwrap();
    let nzb = BlobId::new();
    let meta = BlobId::new();
    item.nzb_blob = Some(nzb);
    item.meta_blob = Some(meta);
    db.insert(&[item.clone()], &[(nzb, b"nzb"), (meta, b"meta")])
        .await
        .unwrap();
    let first = db
        .request_par2(Owner::Item(item.id), false, 10)
        .await
        .unwrap()
        .unwrap();
    let duplicate = db
        .request_par2(Owner::Item(item.id), false, 11)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, duplicate);
    assert!(!db.par2_due(9).await.unwrap());
    assert!(db.par2_due(10).await.unwrap());
    let saved = async |db: &Db, verify| {
        db.par2_result(Owner::Item(item.id), verify)
            .await
            .unwrap()
            .unwrap()
    };
    // Two failed attempts leave the last one. A start keeps them spent and their cooldown.
    for (now, spent) in [(10, 1), (11, 2)] {
        let failed = claim(db, first, now).await;
        deferred(db, &failed, now + 1, now + 1).await;
        db.resume_par2(100).await.unwrap();
        let kept = saved(db, false).await;
        assert_eq!((kept.state, kept.attempts), (4, spent));
        assert_eq!(kept.next_at, now + 1);
    }
    let job = db.claim_par2(12).await.unwrap().unwrap();
    assert_eq!(job.id, first);
    assert!(
        db.par2_due(9).await.unwrap(),
        "running even if time moved back"
    );
    db.update_par2_progress(job.claim(), 40, 0, 13)
        .await
        .unwrap();
    db.update_par2_requests(job.claim(), 12, 10).await.unwrap();
    assert!(db.update_par2_requests(job.claim(), 9, 10).await.is_err());
    assert!(db.update_par2_requests(job.claim(), 12, -1).await.is_err());
    let listed = db.par2_jobs().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].completed_requests, listed[0].missing_requests),
        (12, 10)
    );
    assert_eq!(
        (listed[0].transferred_bytes, listed[0].started_at),
        (40, Some(12))
    );
    assert_eq!(db.par2_counts().await.unwrap(), vec![(1, 1, 0, 0)]);
    assert!(db.claim_par2(12).await.unwrap().is_none());
    let check = db
        .request_par2(Owner::Item(item.id), true, 12)
        .await
        .unwrap()
        .unwrap();
    let failed = db.claim_par2_lane(12, true, false).await.unwrap().unwrap();
    assert_eq!(failed.id, check);
    deferred(db, &failed, 14, 14).await;
    let checking = db.claim_par2_lane(14, true, false).await.unwrap().unwrap();
    db.update_availability_progress(checking.claim(), 5, 9)
        .await
        .unwrap();
    // The process ends with both claims open. Only the first start afterwards settles them.
    for start in [1_000, 2_000] {
        db.close().await;
        *db = Db::connect(url).await.unwrap();
        db.resume_par2(start).await.unwrap();
    }
    // Failed attempts stay spent and the time spent stopped is not work.
    for (claimed, verify, attempts, duration) in [(&job, false, 2, 3), (&checking, true, 1, 2)] {
        let settled = saved(db, verify).await;
        assert_eq!(
            (settled.state, settled.attempts, settled.next_at),
            (4, attempts, 1_000)
        );
        assert_eq!((settled.started_at, settled.duration_ms), (None, duration));
        assert_eq!(settled.claim_generation, claimed.claim_generation + 1);
        assert_eq!(settled.reason, "Interrupted when infinidysk stopped.");
    }
    let settled = saved(db, false).await;
    assert_eq!(
        (settled.transferred_bytes, settled.completed_requests),
        (40, 12)
    );
    let settled = saved(db, true).await;
    assert_eq!((settled.checked_articles, settled.total_articles), (5, 9));

    // An earlier version deferred both with their claims open, and the check was
    // cancelled long after that.
    let checking = db
        .claim_par2_lane(1_000, true, false)
        .await
        .unwrap()
        .unwrap();
    let job = claim(db, first, 1_000).await;
    db.close().await;
    let old = "UPDATE repair_jobs SET state = 4, next_at = 1001, reason = 'interrupted; retrying' WHERE state = 1";
    if url.starts_with("sqlite:") {
        let raw = sqlx::SqlitePool::connect(url).await.unwrap();
        sqlx::query(old).execute(&raw).await.unwrap();
        raw.close().await;
    } else {
        let raw = sqlx::PgPool::connect(url).await.unwrap();
        sqlx::query(old).execute(&raw).await.unwrap();
        raw.close().await;
    }
    *db = Db::connect(url).await.unwrap();
    db.cancel_par2(check, 9_000).await.unwrap();
    db.resume_par2(9_001).await.unwrap();
    let settled = saved(db, false).await;
    assert_eq!(
        (settled.state, settled.attempts, settled.next_at),
        (4, 2, 9_001)
    );
    assert_eq!((settled.started_at, settled.duration_ms), (None, 3));
    assert_eq!(settled.claim_generation, job.claim_generation + 1);
    let cancelled = saved(db, true).await;
    assert_eq!((cancelled.state, cancelled.attempts), (6, 2));
    assert_eq!((cancelled.updated_at, cancelled.next_at), (9_000, 1_001));
    assert_eq!((cancelled.started_at, cancelled.duration_ms), (None, 2));
    assert_eq!(cancelled.claim_generation, checking.claim_generation + 1);
    assert_eq!(cancelled.reason, "cancelled");
    // Date the check before the results listed below.
    db.restart_par2(check, 13).await.unwrap();
    db.cancel_par2(check, 13).await.unwrap();

    let resumed = db.claim_par2(9_001).await.unwrap().unwrap();
    db.finish_par2(job.claim(), 3, "late completion", 999, 99, 9_002, None, 0)
        .await
        .unwrap();
    assert_eq!(resumed.id, first);
    assert_eq!(
        (resumed.completed_requests, resumed.missing_requests),
        (12, 10)
    );
    db.cancel_unpublished_par2(first, 14, Some(resumed.claim()))
        .await
        .unwrap();
    db.finish_par2(resumed.claim(), 2, "verified", 100, 0, 14, None, 0)
        .await
        .unwrap();
    assert!(db.claim_par2(15).await.unwrap().is_none());
    assert!(!db.par2_due(15).await.unwrap());
    assert_eq!(
        db.par2_result(Owner::Item(item.id), false)
            .await
            .unwrap()
            .unwrap()
            .state,
        2
    );
    db.restart_par2(first, 16).await.unwrap();
    let restarted = db.claim_par2(16).await.unwrap().unwrap();
    assert_eq!(restarted.id, first);
    assert_eq!(
        (restarted.completed_requests, restarted.missing_requests),
        (0, 0)
    );
    db.cancel_unpublished_par2(first, 17, Some(resumed.claim()))
        .await
        .unwrap();
    db.update_par2_progress(restarted.claim(), 999, 0, 18)
        .await
        .unwrap();
    let cancelled = &db.par2_jobs().await.unwrap()[0];
    assert_eq!(cancelled.reason, "cancelled");
    assert_eq!(cancelled.transferred_bytes, 0);
    db.finish_par2(
        restarted.claim(),
        3,
        "late completion",
        200,
        50,
        18,
        None,
        0,
    )
    .await
    .unwrap();
    let duration = db
        .par2_result(Owner::Item(item.id), false)
        .await
        .unwrap()
        .unwrap()
        .duration_ms;
    db.finish_par2(
        restarted.claim(),
        3,
        "late completion",
        999,
        99,
        19,
        None,
        0,
    )
    .await
    .unwrap();
    db.update_par2_requests(restarted.claim(), 9, 1)
        .await
        .unwrap();
    db.update_availability_progress(restarted.claim(), 2, 9)
        .await
        .unwrap();
    db.set_par2_verified(restarted.claim(), 900).await.unwrap();
    let final_job = db
        .par2_result(Owner::Item(item.id), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            final_job.transferred_bytes,
            final_job.stored_bytes,
            final_job.updated_at
        ),
        (200, 50, 18)
    );
    assert_eq!(
        (
            final_job.completed_requests,
            final_job.checked_articles,
            final_job.verified_bytes
        ),
        (0, 0, 0)
    );
    assert_eq!(
        db.par2_result(Owner::Item(item.id), false)
            .await
            .unwrap()
            .unwrap()
            .duration_ms,
        duration
    );
    assert_eq!(
        db.par2_result(Owner::Item(item.id), false)
            .await
            .unwrap()
            .unwrap()
            .state,
        6
    );
    db.restart_par2(first, 20).await.unwrap();
    db.set_nzb_retention_days(0);
    db.delete_item(item.id).await.unwrap();
    assert_eq!(
        db.blob(nzb).await.unwrap().as_deref(),
        Some(b"nzb".as_slice())
    );
    db.cancel_par2(first, 21).await.unwrap();
    assert!(db.blob(nzb).await.unwrap().is_none());
    let refreshing = BlobId::new();
    let items = (0..25)
        .map(|n| {
            let mut item =
                Item::child(&root, &format!("status-{n}.bin"), ItemKind::NzbFile).unwrap();
            item.nzb_blob = (n == 0).then_some(refreshing);
            item.meta_blob = Some(BlobId::new());
            item
        })
        .collect::<Vec<_>>();
    let blobs = items
        .iter()
        .map(|item| (item.meta_blob.unwrap(), b"meta".as_slice()))
        .chain([(refreshing, b"nzb".as_slice())])
        .collect::<Vec<_>>();
    db.insert(&items, &blobs).await.unwrap();
    for (n, item) in items.iter().enumerate() {
        db.request_par2(Owner::Item(item.id), n != 0, 30)
            .await
            .unwrap();
        if n < 22 {
            let job = db.claim_par2(31).await.unwrap().unwrap();
            let finished = if n == 0 { 32 } else { 33 };
            db.finish_par2(job.claim(), 2, "", 0, 0, finished, None, 0)
                .await
                .unwrap();
        }
    }
    let jobs = db.par2_jobs().await.unwrap();
    assert_eq!(
        jobs.len(),
        23,
        "all three pending jobs and the latest twenty results"
    );
    assert_eq!(jobs.iter().filter(|job| job.state == 0).count(), 3);
    assert!(jobs.iter().all(|job| job.file_path.is_some()));
    let jobs = db.par2_jobs_with_refresh(&[refreshing]).await.unwrap();
    assert_eq!(jobs.len(), 24);
    assert_eq!(jobs[0].nzb_blob, Some(refreshing.0));
}

#[tokio::test]
async fn a_stale_success_cannot_revive_a_cancelled_or_move_a_deferred_job() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    stale_retries(&db).await;
}

async fn stale_retries(db: &Db) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&root, "retry.bin", ItemKind::NzbFile).unwrap();
    let (nzb, meta) = (BlobId::new(), BlobId::new());
    item.nzb_blob = Some(nzb);
    item.meta_blob = Some(meta);
    db.insert(&[item.clone()], &[(nzb, b"nzb"), (meta, b"meta")])
        .await
        .unwrap();
    let owner = Owner::Item(item.id);
    let mut check = infinidysk_db::repair_jobs::DegradedCheck {
        started: 9,
        repair_request: db.health(item.id).await.unwrap().unwrap().1.repair_request,
        metadata: db.item_meta_generation(item.id).await.unwrap().unwrap(),
    };
    // A new blob generation alone must prevent creation.
    db.update_blob(meta, b"updated").await.unwrap();
    assert_eq!(db.queue_repair(owner, 10, Some(check)).await.unwrap(), None);
    assert!(db.par2_result(owner, false).await.unwrap().is_none());
    check.metadata = db.item_meta_generation(item.id).await.unwrap().unwrap();
    let id = db
        .queue_repair(owner, 10, Some(check))
        .await
        .unwrap()
        .unwrap();
    let job = |db: &Db| {
        let db = db.clone();
        async move { db.par2_result(owner, false).await.unwrap().unwrap() }
    };
    let claimed = db.claim_par2_lane(10, false, false).await.unwrap().unwrap();
    db.finish_par2(claimed.claim(), 3, "repaired", 0, 0, 11, None, 0)
        .await
        .unwrap();
    // A playback report can supersede a later check without changing metadata.
    check.started = 12;
    let repeated = infinidysk_db::HealthMetadata {
        id: meta,
        generation: check.metadata.1,
        changed: None,
    };
    assert!(db.report_playback(item.id, Some(repeated)).await.unwrap());
    assert_eq!(db.queue_repair(owner, 12, Some(check)).await.unwrap(), None);
    let observed = job(db).await;
    assert_eq!(observed.state, 3);
    db.restart_par2(id, 12).await.unwrap();
    db.cancel_par2(id, 13).await.unwrap();
    assert!(!db.retry_par2(observed.claim(), 14).await.unwrap());
    assert_eq!(job(db).await.state, 6, "the cancellation stands");

    db.restart_par2(id, 15).await.unwrap();
    let claimed = db.claim_par2_lane(15, false, false).await.unwrap().unwrap();
    db.finish_par2(claimed.claim(), 3, "repaired", 0, 0, 16, None, 0)
        .await
        .unwrap();
    let observed = job(db).await;
    db.restart_par2(id, 17).await.unwrap();
    let claimed = db.claim_par2_lane(17, false, false).await.unwrap().unwrap();
    db.finish_par2(claimed.claim(), 4, "busy", 0, 0, 18, Some(1_000), 0)
        .await
        .unwrap();
    assert!(!db.retry_par2(observed.claim(), 19).await.unwrap());
    let deferred = job(db).await;
    assert_eq!(
        (deferred.state, deferred.next_at),
        (4, 1_000),
        "the cooldown stands"
    );

    db.cancel_unpublished_par2(id, 20, Some(claimed.claim()))
        .await
        .unwrap();
    assert_eq!(job(db).await.state, 6, "a deferred claim is cancellable");
    db.restart_par2(id, 21).await.unwrap();
    let claimed = db.claim_par2_lane(21, false, false).await.unwrap().unwrap();
    db.finish_par2(claimed.claim(), 2, "verified", 0, 0, 22, None, 0)
        .await
        .unwrap();
    assert!(db.retry_par2(job(db).await.claim(), 23).await.unwrap());
    assert_eq!(job(db).await.state, 0, "an unchanged result queues again");
}

#[tokio::test]
async fn cancelled_attempt_cannot_finish_or_refund_a_restarted_claim() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    stale_claims(&db).await;
}

#[tokio::test]
async fn a_stale_check_cannot_escalate_a_restarted_claim() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    escalation_fencing(&db).await;
}

async fn escalation_fencing(db: &Db) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&root, "escalate.bin", ItemKind::NzbFile).unwrap();
    let (nzb, meta) = (BlobId::new(), BlobId::new());
    item.nzb_blob = Some(nzb);
    item.meta_blob = Some(meta);
    db.insert(&[item.clone()], &[(nzb, b"nzb"), (meta, b"meta")])
        .await
        .unwrap();
    let id = db
        .request_par2(Owner::Item(item.id), true, 10)
        .await
        .unwrap()
        .unwrap();
    let old = db.claim_par2_lane(10, true, false).await.unwrap().unwrap();
    assert_eq!(old.id, id);
    db.cancel_par2(id, 11).await.unwrap();
    db.restart_par2(id, 12).await.unwrap();
    let current = db.claim_par2_lane(12, true, false).await.unwrap().unwrap();
    assert_eq!(current.id, id);
    assert!(!db.escalate_par2(old.claim(), 13).await.unwrap());
    let source = db
        .repair_source(Owner::Item(item.id))
        .await
        .unwrap()
        .unwrap();
    assert!(
        db.publish_repair_metadata(&source, b"new-meta", None)
            .await
            .unwrap()
    );
    assert!(!db.escalate_par2(current.claim(), 14).await.unwrap());
}

async fn stale_claims(db: &Db) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&root, "claim.bin", ItemKind::NzbFile).unwrap();
    let nzb = BlobId::new();
    let meta = BlobId::new();
    item.nzb_blob = Some(nzb);
    item.meta_blob = Some(meta);
    db.insert(&[item.clone()], &[(nzb, b"nzb"), (meta, b"meta")])
        .await
        .unwrap();
    let id = db
        .request_par2(Owner::Item(item.id), false, 10)
        .await
        .unwrap()
        .unwrap();
    let old = db.claim_par2(10).await.unwrap().unwrap();
    db.cancel_par2(id, 11).await.unwrap();
    db.restart_par2(id, 12).await.unwrap();
    let current = db.claim_par2_lane(12, false, false).await.unwrap().unwrap();
    assert_eq!(old.attempts, current.attempts);
    assert!(current.claim_generation > old.claim_generation);
    db.yield_par2(old.claim(), old.attempts, "stale", 999, 99, 13, 13)
        .await
        .unwrap();
    db.update_par2_progress(old.claim(), 999, 99, 13)
        .await
        .unwrap();
    db.update_par2_requests(old.claim(), 999, 99).await.unwrap();
    db.update_availability_progress(old.claim(), 99, 999)
        .await
        .unwrap();
    db.set_par2_verified(old.claim(), 999).await.unwrap();
    assert!(!db.escalate_par2(old.claim(), 13).await.unwrap());
    db.finish_par2(old.claim(), 3, "stale", 999, 99, 13, None, 0)
        .await
        .unwrap();
    let after = db
        .par2_jobs()
        .await
        .unwrap()
        .into_iter()
        .find(|job| job.id == id)
        .unwrap();
    assert_eq!(
        (after.state, after.attempts, after.transferred_bytes),
        (1, 1, 0)
    );
    assert_eq!(
        (
            after.completed_requests,
            after.checked_articles,
            after.verified_bytes
        ),
        (0, 0, 0)
    );
    db.update_par2_progress(current.claim(), 42, 0, 14)
        .await
        .unwrap();
    db.finish_par2(current.claim(), 2, "verified", 42, 0, 15, None, 0)
        .await
        .unwrap();
    assert_eq!(
        db.par2_result(Owner::Item(item.id), false)
            .await
            .unwrap()
            .unwrap()
            .state,
        2
    );
    db.restart_par2_scan(id, 16, Some(16), false).await.unwrap();
    let restarted = db
        .par2_jobs()
        .await
        .unwrap()
        .into_iter()
        .find(|job| job.id == id)
        .unwrap();
    assert!(restarted.claim_generation > current.claim_generation);
    let next = db.claim_par2(16).await.unwrap().unwrap();
    assert!(next.claim_generation > restarted.claim_generation);
    db.finish_par2(current.claim(), 5, "late", 999, 0, 17, None, 0)
        .await
        .unwrap();
    db.finish_par2(next.claim(), 2, "verified", 0, 0, 17, None, 0)
        .await
        .unwrap();
    assert_eq!(
        db.par2_result(Owner::Item(item.id), false)
            .await
            .unwrap()
            .unwrap()
            .state,
        2
    );
}

#[tokio::test]
async fn postgres_requests_obey_the_same_claim_resume_and_cancellation_contract() {
    let Ok(url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") else {
        return;
    };
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    let name = format!("infinidysk_jobs_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = url.rsplit_once('/').unwrap();
    let mut db = Db::connect(&format!("{base}/{name}")).await.unwrap();
    durable_requests(&mut db, &format!("{base}/{name}")).await;
    lane_contract(&db).await;
    history_contract(&db).await;
    handoff_at_capacity(&db).await;
    capacity_bounds(&db).await;
    stale_claims(&db).await;
    stale_retries(&db).await;
    escalation_fencing(&db).await;
    import_wakes(&db).await;
    parks_keep_a_wake(&db).await;
    let raw = sqlx::PgPool::connect(&format!("{base}/{name}"))
        .await
        .unwrap();
    wake_races(&db, &raw, &name).await;
    raw.close().await;
    db.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&admin)
    .await
    .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn existing_files_can_queue_verification_without_an_original_nzb() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut item = Item::child(&root, "existing.bin", ItemKind::NzbFile).unwrap();
    let meta = BlobId::new();
    item.meta_blob = Some(meta);
    db.insert(&[item.clone()], &[(meta, b"meta")])
        .await
        .unwrap();
    assert!(
        db.request_par2(Owner::Item(item.id), false, 10)
            .await
            .unwrap()
            .is_none()
    );
    let id = db
        .request_par2(Owner::Item(item.id), true, 10)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(db.claim_par2(10).await.unwrap().unwrap().id, id);
    db.update_blob(meta, b"new metadata").await.unwrap();
    assert!(
        db.par2_result(Owner::Item(item.id), true)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn library_scan_pages_surviving_files_by_id_with_a_fixed_boundary() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    let parent = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut items = Vec::new();
    for i in 0..40 {
        let mut item = Item::child(&parent, &format!("file-{i}.bin"), ItemKind::NzbFile).unwrap();
        let meta = BlobId::new();
        item.meta_blob = Some(meta);
        db.insert(&[item.clone()], &[(meta, b"metadata")])
            .await
            .unwrap();
        items.push(item.id);
    }
    items.sort();
    let boundary = db.par2_scan_boundary().await.unwrap().unwrap();
    let first = db.par2_scan_page(None, boundary, i64::MAX).await.unwrap();
    assert_eq!(first, items[..16]);
    db.delete_item(items[2]).await.unwrap();
    let next = db
        .par2_scan_page(first.last().copied(), boundary, i64::MAX)
        .await
        .unwrap();
    assert_eq!(next, items[16..32]);
}

#[tokio::test]
async fn legacy_candidates_are_durable_and_not_visible_as_committed_repairs() {
    let path = std::env::temp_dir().join(format!("infinidysk-legacy-{}.sqlite", ItemId::new()));
    let url = format!("sqlite:{}", path.display());
    let db = Db::connect(&url).await.unwrap();
    db.stage_legacy_repair(
        &"A".repeat(64),
        b"header",
        b"candidate",
        &Sha256::digest(b"candidate"),
        |_, _| true,
    )
    .await
    .unwrap();
    db.close().await;
    let db = Db::connect(&url).await.unwrap();
    let saved = db.legacy_repair(&"A".repeat(64)).await.unwrap().unwrap();
    assert_eq!(saved.1, b"candidate");
    assert_eq!(db.repair_files(None).await.unwrap(), []);
    db.close().await;
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn a_repair_that_ends_wakes_only_the_imports_waiting_for_it() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    import_wakes(&db).await;
}

#[tokio::test]
async fn a_park_after_the_repair_ended_does_not_wait() {
    let db = Db::connect("sqlite::memory:").await.unwrap();
    parks_keep_a_wake(&db).await;
}

/// When the imports below last ran.
const T0: i64 = 1_000_000;
/// One minute later.
const T1: i64 = T0 + 60_000;
/// The retry time of an import parked at the 15-minute step at `T0`.
const PARKED: i64 = T0 + 900_000;
/// Repairs requested at this time never become due in these tests.
const NEVER: i64 = i64::MAX / 2;
const WAITING: &str = "Waiting for PAR2 repair.";

/// An import of `nzb` that failed four times, so its next wait is 15 minutes.
fn importing(nzb: BlobId) -> QueueEntry {
    QueueEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "input.nzb".into(),
        job_name: "input".into(),
        category: String::new(),
        priority: 0,
        post_processing: 3,
        nzb_blob: nzb,
        nzb_size: 3,
        total_bytes: 100,
        paused: false,
        retry_at: None,
        attempts: 4,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    }
}

/// Queues an import of `nzb`, requests its repair at `requested` and parks the import.
async fn parked(db: &Db, nzb: BlobId, requested: i64) -> (JobId, uuid::Uuid) {
    let job = importing(nzb);
    db.enqueue(&job, b"nzb").await.unwrap();
    let repair = db
        .request_par2(Owner::Queue(job.id), false, requested)
        .await
        .unwrap()
        .unwrap();
    db.retry_job_after_par2(job.id, repair, PARKED, WAITING)
        .await
        .unwrap();
    assert_eq!(entry(db, job.id).await.unwrap().retry_at, Some(PARKED));
    (job.id, repair)
}

async fn entry(db: &Db, id: JobId) -> Option<QueueEntry> {
    db.queue()
        .await
        .unwrap()
        .into_iter()
        .find(|job| job.id == id)
}

async fn retry_time(db: &Db, id: JobId) -> Option<i64> {
    entry(db, id).await.unwrap().retry_at
}

async fn due(db: &Db, id: JobId, now: i64) -> bool {
    db.next_jobs(now, 1000)
        .await
        .unwrap()
        .iter()
        .any(|job| job.id == id)
}

/// Claims repair `id`, which must be the next due job.
async fn claim(db: &Db, id: uuid::Uuid, now: i64) -> Job {
    let job = db.claim_par2(now).await.unwrap().unwrap();
    assert_eq!(job.id, id, "the claimed job");
    job
}

/// A failed attempt that retries after `until`.
async fn deferred(db: &Db, job: &Job, now: i64, until: i64) {
    db.finish_par2(job.claim(), 4, "provider error", 0, 0, now, Some(until), 0)
        .await
        .unwrap();
}

async fn unavailable(db: &Db, job: &Job, now: i64) {
    db.finish_par2(job.claim(), 5, "repair unavailable", 0, 0, now, None, 0)
        .await
        .unwrap();
}

async fn import_wakes(db: &Db) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    // Another NZB's import, waiting for a repair that never ends here.
    let (control, control_repair) = parked(db, BlobId::new(), NEVER).await;

    // Every final result wakes the import at once; its count and reason stay.
    for (state, outcome) in [(5, 0), (5, EXHAUSTED), (3, 0), (2, 0)] {
        let (id, repair) = parked(db, BlobId::new(), T0).await;
        assert!(!due(db, id, T1).await, "parked for 14 more minutes");
        let job = claim(db, repair, T1).await;
        db.finish_par2(job.claim(), state, "result", 0, 0, T1, None, outcome)
            .await
            .unwrap();
        let woken = entry(db, id).await.unwrap();
        assert_eq!(
            (woken.retry_at, woken.attempts, woken.last_error.as_deref()),
            (None, 5, Some(WAITING)),
            "state {state}, outcome {outcome}"
        );
        assert!(due(db, id, T1).await);
    }

    // A deferred repair keeps its import waiting until the job ends.
    let (id, repair) = parked(db, BlobId::new(), T0).await;
    let job = claim(db, repair, T1).await;
    let cooldown = T1 + 6 * 3_600_000;
    deferred(db, &job, T1, cooldown).await;
    assert_eq!(retry_time(db, id).await, Some(PARKED));
    let job = claim(db, repair, cooldown).await;
    db.yield_par2(
        job.claim(),
        job.attempts,
        "playback",
        0,
        0,
        cooldown,
        cooldown,
    )
    .await
    .unwrap();
    assert_eq!(retry_time(db, id).await, Some(PARKED));
    let job = claim(db, repair, cooldown).await;
    unavailable(db, &job, cooldown).await;
    assert_eq!(retry_time(db, id).await, None);

    // A cancel wakes queued and deferred repairs' imports, as no worker reports them.
    let (id, repair) = parked(db, BlobId::new(), T0).await;
    db.cancel_par2(repair, T1).await.unwrap();
    assert_eq!(retry_time(db, id).await, None);
    let (id, repair) = parked(db, BlobId::new(), T0).await;
    let job = claim(db, repair, T1).await;
    deferred(db, &job, T1, cooldown).await;
    db.cancel_par2(repair, T1).await.unwrap();
    assert_eq!(retry_time(db, id).await, None);

    // A running repair: a cancel refused after publication was admitted keeps the wait,
    // an accepted one ends it before the worker stops.
    let (id, repair) = parked(db, BlobId::new(), T0).await;
    let running = claim(db, repair, T1).await;
    db.cancel_unpublished_par2(repair, T1, Some(running.claim()))
        .await
        .unwrap();
    assert_eq!(retry_time(db, id).await, Some(PARKED));
    db.cancel_unpublished_par2(repair, T1, None).await.unwrap();
    assert_eq!(retry_time(db, id).await, None);
    // The worker's late report moves no retry the import saved since.
    db.retry_job(id, PARKED, "Provider timeout.").await.unwrap();
    unavailable(db, &running, T1).await;
    assert_eq!(retry_time(db, id).await, Some(PARKED));

    // A stale claim cannot end the wait for the restarted repair.
    let (id, repair) = parked(db, BlobId::new(), T0).await;
    let old = claim(db, repair, T1).await;
    db.cancel_par2(repair, T1).await.unwrap();
    db.restart_par2(repair, NEVER).await.unwrap();
    db.retry_job_after_par2(id, repair, PARKED, WAITING)
        .await
        .unwrap();
    assert_eq!(retry_time(db, id).await, Some(PARKED));
    unavailable(db, &old, T1).await;
    assert_eq!(retry_time(db, id).await, Some(PARKED));
    db.cancel_par2(repair, T1).await.unwrap();

    // A later ordinary retry replaces the wait, so the repair's end moves nothing.
    let (id, repair) = parked(db, BlobId::new(), T0).await;
    db.retry_job(id, PARKED, "Provider timeout.").await.unwrap();
    unavailable(db, &claim(db, repair, T1).await, T1).await;
    assert_eq!(retry_time(db, id).await, Some(PARKED));

    // A replaced NZB is not woken by the old NZB's repair.
    let (id, repair) = parked(db, BlobId::new(), T0).await;
    let source = db.repair_source(Owner::Queue(id)).await.unwrap().unwrap();
    db.replace_queued_repair_nzb(&source, b"inner", 5, 100, "inner.nzb")
        .await
        .unwrap()
        .unwrap();
    unavailable(db, &claim(db, repair, T1).await, T1).await;
    assert_eq!(retry_time(db, id).await, Some(PARKED));

    // A removed import stays removed.
    let (id, repair) = parked(db, BlobId::new(), T0).await;
    assert!(db.remove_job(id).await.unwrap());
    unavailable(db, &claim(db, repair, T1).await, T1).await;
    assert!(entry(db, id).await.is_none());

    // One repair shared by two imports and a file of the same NZB.
    let nzb = BlobId::new();
    let (first, repair) = parked(db, nzb, T0).await;
    let (paused, same) = parked(db, nzb, T0).await;
    assert_eq!(repair, same);
    assert_eq!(db.pause_jobs(&[paused], true).await.unwrap(), 1);
    // A third import of the NZB backs off for its own reason.
    let other = importing(nzb);
    db.enqueue(&other, b"nzb").await.unwrap();
    db.retry_job(other.id, PARKED, "Provider timeout.")
        .await
        .unwrap();
    let root = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let mut file = Item::child(&root, "shared.bin", ItemKind::NzbFile).unwrap();
    let meta = BlobId::new();
    file.nzb_blob = Some(nzb);
    file.meta_blob = Some(meta);
    db.insert(&[file.clone()], &[(meta, b"meta")])
        .await
        .unwrap();
    // The file's availability check reports damage; it is not the repair.
    let check = db
        .request_par2(Owner::Item(file.id), true, T0)
        .await
        .unwrap()
        .unwrap();
    let job = db.claim_par2_lane(T1, true, false).await.unwrap().unwrap();
    assert_eq!(job.id, check);
    db.finish_par2(job.claim(), 5, "damaged", 0, 0, T1, None, DAMAGED)
        .await
        .unwrap();
    assert_eq!(retry_time(db, first).await, Some(PARKED));
    let health = db.health(file.id).await.unwrap().unwrap().1;
    unavailable(db, &claim(db, repair, T1).await, T1).await;
    assert!(due(db, first, T1).await);
    assert_eq!(retry_time(db, paused).await, None);
    assert!(!due(db, paused, T1).await, "a paused import stays paused");
    assert_eq!(retry_time(db, other.id).await, Some(PARKED));
    // Waking imports leaves the file's health and repair requests alone.
    assert_eq!(db.health(file.id).await.unwrap().unwrap().1, health);
    assert_eq!(db.pause_jobs(&[paused], false).await.unwrap(), 1);
    assert!(due(db, paused, T1).await, "it runs as soon as it resumes");

    // A result that file metadata made stale is deferred again; the import keeps waiting.
    let nzb = BlobId::new();
    let (id, repair) = parked(db, nzb, T0).await;
    let mut file = Item::child(&root, "stale.bin", ItemKind::NzbFile).unwrap();
    let meta = BlobId::new();
    file.nzb_blob = Some(nzb);
    file.meta_blob = Some(meta);
    db.insert(&[file], &[(meta, b"meta")]).await.unwrap();
    let job = claim(db, repair, T1).await;
    db.update_blob(meta, b"changed").await.unwrap();
    db.finish_par2(job.claim(), 3, "repaired", 0, 0, T1, None, 0)
        .await
        .unwrap();
    let deferred = db.par2_jobs().await.unwrap();
    assert_eq!(deferred.iter().find(|j| j.id == repair).unwrap().state, 4);
    assert_eq!(retry_time(db, id).await, Some(PARKED));
    db.cancel_par2(repair, T1).await.unwrap();

    assert_eq!(retry_time(db, control).await, Some(PARKED));
    db.cancel_par2(control_repair, T1).await.unwrap();
}

async fn parks_keep_a_wake(db: &Db) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    // The repair ended before the import saved its retry: it is due at once.
    let job = importing(BlobId::new());
    db.enqueue(&job, b"nzb").await.unwrap();
    let repair = db
        .request_par2(Owner::Queue(job.id), false, T0)
        .await
        .unwrap()
        .unwrap();
    unavailable(db, &claim(db, repair, T1).await, T1).await;
    db.retry_job_after_par2(job.id, repair, PARKED, WAITING)
        .await
        .unwrap();
    let saved = entry(db, job.id).await.unwrap();
    assert_eq!(
        (saved.retry_at, saved.attempts, saved.last_error.as_deref()),
        (None, 5, Some(WAITING))
    );

    // Another NZB's pending repair never holds an import.
    let (_, elsewhere) = parked(db, BlobId::new(), NEVER).await;
    let job = importing(BlobId::new());
    db.enqueue(&job, b"nzb").await.unwrap();
    db.retry_job_after_par2(job.id, elsewhere, PARKED, WAITING)
        .await
        .unwrap();
    assert_eq!(retry_time(db, job.id).await, None);
    db.cancel_par2(elsewhere, T1).await.unwrap();

    // Queued (checked in `parked`), running and deferred repairs hold it.
    let (id, repair) = parked(db, BlobId::new(), T0).await;
    let running = claim(db, repair, T1).await;
    db.retry_job_after_par2(id, repair, PARKED, WAITING)
        .await
        .unwrap();
    assert_eq!(retry_time(db, id).await, Some(PARKED));
    deferred(db, &running, T1, NEVER).await;
    db.retry_job_after_par2(id, repair, PARKED, WAITING)
        .await
        .unwrap();
    assert_eq!(retry_time(db, id).await, Some(PARKED));
    db.cancel_par2(repair, T1).await.unwrap();
    assert_eq!(retry_time(db, id).await, None);
}

/// Waits until `waiters` connections block on a row lock in PostgreSQL database `name`.
async fn blocked(raw: &sqlx::PgPool, name: &str, waiters: i64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = $1 AND wait_event_type = 'Lock'",
            )
            .bind(name)
            .fetch_one(raw)
            .await
            .unwrap();
            if waiting >= waiters {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the second writer waits for the first");
}

/// The park and the settlement race on PostgreSQL. The first holds its locks
/// uncommitted on `raw` while the second runs; either order ends with the import due.
async fn wake_races(db: &Db, raw: &sqlx::PgPool, name: &str) {
    for job in db.par2_jobs().await.unwrap() {
        db.cancel_par2(job.id, 0).await.unwrap();
    }
    // An import still running parks while the repair settles or is cancelled.
    for cancel in [false, true] {
        let job = importing(BlobId::new());
        db.enqueue(&job, b"nzb").await.unwrap();
        let repair = db
            .request_par2(Owner::Queue(job.id), false, T0)
            .await
            .unwrap()
            .unwrap();
        let running = claim(db, repair, T1).await;
        let mut park = raw.begin().await.unwrap();
        sqlx::query("SELECT id FROM repair_jobs WHERE id = $1 FOR SHARE")
            .bind(repair)
            .execute(&mut *park)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM queue WHERE id = $1 FOR UPDATE")
            .bind(job.id.0)
            .execute(&mut *park)
            .await
            .unwrap();
        sqlx::query("UPDATE queue SET retry_at = $2, waiting_par2_job = $3 WHERE id = $1")
            .bind(job.id.0)
            .bind(PARKED)
            .bind(repair)
            .execute(&mut *park)
            .await
            .unwrap();
        let settle = tokio::spawn({
            let db = db.clone();
            let claim = running.claim();
            async move {
                if cancel {
                    db.cancel_par2(repair, T1).await
                } else {
                    db.finish_par2(claim, 5, "repair unavailable", 0, 0, T1, None, 0)
                        .await
                }
            }
        });
        blocked(raw, name, 1).await;
        park.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), settle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(retry_time(db, job.id).await, None, "cancel: {cancel}");
    }

    // The repair settles while the import parks.
    let job = importing(BlobId::new());
    db.enqueue(&job, b"nzb").await.unwrap();
    let repair = db
        .request_par2(Owner::Queue(job.id), false, T0)
        .await
        .unwrap()
        .unwrap();
    claim(db, repair, T1).await;
    let mut settle = raw.begin().await.unwrap();
    sqlx::query("UPDATE repair_jobs SET state = 5, started_at = NULL WHERE id = $1")
        .bind(repair)
        .execute(&mut *settle)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM queue WHERE nzb_blob = $1 ORDER BY id FOR UPDATE")
        .bind(job.nzb_blob.0)
        .execute(&mut *settle)
        .await
        .unwrap();
    let park = tokio::spawn({
        let db = db.clone();
        async move {
            db.retry_job_after_par2(job.id, repair, PARKED, WAITING)
                .await
        }
    });
    blocked(raw, name, 1).await;
    settle.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), park)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(retry_time(db, job.id).await, None);
    let waiting: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT waiting_par2_job FROM queue WHERE id = $1")
            .bind(job.id.0)
            .fetch_one(raw)
            .await
            .unwrap();
    assert_eq!(waiting, None);

    // An import joins the NZB after the settlement locked its queue rows. Until the
    // settlement commits, the import still reads the repair as running.
    let first = importing(BlobId::new());
    db.enqueue(&first, b"nzb").await.unwrap();
    let repair = db
        .request_par2(Owner::Queue(first.id), false, T0)
        .await
        .unwrap()
        .unwrap();
    claim(db, repair, T1).await;
    let mut settle = raw.begin().await.unwrap();
    sqlx::query("UPDATE repair_jobs SET state = 5, started_at = NULL WHERE id = $1")
        .bind(repair)
        .execute(&mut *settle)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM queue WHERE nzb_blob = $1 ORDER BY id FOR UPDATE")
        .bind(first.nzb_blob.0)
        .execute(&mut *settle)
        .await
        .unwrap();
    let late = importing(first.nzb_blob);
    db.enqueue(&late, b"nzb").await.unwrap();
    let park = tokio::spawn({
        let db = db.clone();
        async move {
            db.retry_job_after_par2(late.id, repair, PARKED, WAITING)
                .await
        }
    });
    blocked(raw, name, 1).await;
    settle.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), park)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        retry_time(db, late.id).await,
        None,
        "the late import is due"
    );

    // A settlement that wakes two imports and a bulk pause of both lock the rows in
    // one order. The higher ID is stored first, so table order is not ID order.
    let nzb = BlobId::new();
    let mut jobs = [importing(nzb), importing(nzb)];
    jobs.sort_unstable_by_key(|job| std::cmp::Reverse(job.id.0));
    for job in &jobs {
        db.enqueue(job, b"nzb").await.unwrap();
    }
    let [high, low] = jobs.map(|job| job.id);
    let repair = db
        .request_par2(Owner::Queue(low), false, T0)
        .await
        .unwrap()
        .unwrap();
    for id in [high, low] {
        db.retry_job_after_par2(id, repair, PARKED, WAITING)
            .await
            .unwrap();
    }
    let running = claim(db, repair, T1).await;
    let mut hold = raw.begin().await.unwrap();
    sqlx::query("SELECT id FROM queue WHERE id = $1 FOR UPDATE")
        .bind(low.0)
        .execute(&mut *hold)
        .await
        .unwrap();
    let settle = tokio::spawn({
        let db = db.clone();
        async move {
            db.finish_par2(running.claim(), 5, "repair unavailable", 0, 0, T1, None, 0)
                .await
        }
    });
    blocked(raw, name, 1).await;
    let pause = tokio::spawn({
        let db = db.clone();
        async move { db.pause_jobs(&[high, low], true).await }
    });
    blocked(raw, name, 2).await;
    // Both wait for the lower row and hold the higher one free.
    sqlx::query("SELECT id FROM queue WHERE id = $1 FOR UPDATE NOWAIT")
        .bind(high.0)
        .execute(raw)
        .await
        .expect("no writer holds the higher row while it waits");
    hold.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), settle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let paused = tokio::time::timeout(Duration::from_secs(10), pause)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(paused, 2);
    for id in [low, high] {
        let job = entry(db, id).await.unwrap();
        assert!(job.paused);
        assert_eq!(job.retry_at, None, "woken while paused");
    }
}
