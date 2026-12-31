use fold::{unicode_names, unicode_names_match};
use health::{
    files_that_need_action, first_checks, guarded_writes_for_files_that_need_action,
    health_steps_name_the_state_they_replace, user_requests_for_files_that_need_action,
};
use history::history_ids;
use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::{
    ArrOwner, Db, Error, FileQuery, FileSort, Handoff, HealthCheck, HealthResult, HealthState,
    HealthStatus, HistoryEntry, HistoryQuery, Item, JobStatus, MediaProbe, OwnedFile, QueueEntry,
    Recheck, Rejection, Repair, SubtreeStats, UnownedDelete,
};
use items::listing_changes_follow_committed_writes;
use maintenance::{adoption_during_cleanup_keeps_the_item, unlinked, unread_jobs};
use media_probe::media_probes;
use replacements::{
    repair_requests, replacement_cap, replacement_charges, replacement_links,
    takeovers_and_late_records,
};

mod backup;
mod connect;
mod fold;
mod health;
mod history;
mod items;
mod library;
mod maintenance;
mod media_probe;
mod replacements;

/// Exercises the tree, blob and config paths that must behave the same on both backends.
async fn exercise(db: &Db) {
    // Unreferenced NZBs go at once until the retention section at the end.
    db.set_nzb_retention_days(0);
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    assert_eq!(content.id, ItemId::CONTENT);
    assert_eq!(
        db.item(ItemId::ROOT).await.expect("query").map(|i| i.path),
        Some("/".into())
    );

    let mut dir = Item::child(&content, "job", ItemKind::Directory).expect("valid");
    let nzb = BlobId::new();
    dir.nzb_blob = Some(nzb);
    let mut file = Item::child(&dir, "b.mkv", ItemKind::NzbFile).expect("valid");
    let meta = BlobId::new();
    file.meta_blob = Some(meta);
    file.nzb_blob = Some(nzb);
    file.size = Some(5 << 32);
    let mut other = Item::child(&dir, "a.mkv", ItemKind::Multipart).expect("valid");
    other.encrypted = true;
    db.insert(
        &[dir.clone(), file.clone(), other.clone()],
        &[(nzb, b"nzb"), (meta, b"meta")],
    )
    .await
    .expect("insert");

    assert_eq!(file.path, "/content/job/b.mkv");
    assert_eq!(
        db.item_by_path(&file.path).await.expect("query"),
        Some(file.clone())
    );
    let names: Vec<_> = db
        .children(dir.id)
        .await
        .expect("query")
        .into_iter()
        .map(|i| i.name)
        .collect();
    assert_eq!(names, ["a.mkv", "b.mkv"]);
    assert!(db.has_child_named(dir.id, "A.MKV").await.expect("query"));
    assert!(!db.has_child_named(dir.id, "c.mkv").await.expect("query"));
    let ids = |items: Vec<Item>| items.into_iter().map(|i| i.id).collect::<Vec<_>>();
    assert_eq!(
        ids(db.files_in_id_range(dir.id, None).await.expect("query")),
        [file.id, other.id],
        "directories are skipped"
    );
    assert_eq!(
        ids(db
            .files_in_id_range(file.id, Some(other.id))
            .await
            .expect("query")),
        [file.id]
    );
    assert_eq!(
        db.blob(meta).await.expect("query").as_deref(),
        Some(&b"meta"[..])
    );
    db.update_blob(meta, b"meta2").await.expect("update");
    assert_eq!(
        db.blob(meta).await.expect("query").as_deref(),
        Some(&b"meta2"[..])
    );
    let (generation, _) = db
        .blob_with_generation(meta)
        .await
        .expect("query")
        .expect("stored");
    let epoch = db.blob_epoch();
    assert!(
        !db.update_blob_if(meta, generation - 1, b"stale")
            .await
            .expect("update"),
        "a write read before a newer one is refused"
    );
    assert_eq!(
        db.blob(meta).await.expect("query").as_deref(),
        Some(&b"meta2"[..])
    );
    assert_eq!(db.blob_epoch(), epoch, "a refused write changes nothing");
    assert!(
        db.update_blob_if(meta, generation, b"meta3")
            .await
            .expect("update")
    );
    assert_eq!(
        db.blob(meta).await.expect("query").as_deref(),
        Some(&b"meta3"[..])
    );
    assert_eq!(
        db.blob_epoch(),
        epoch + 1,
        "one write advances the epoch once"
    );

    let dup = Item {
        id: ItemId::new(),
        ..other.clone()
    };
    assert!(db.insert(&[dup], &[]).await.is_err(), "paths are unique");
    assert!(matches!(
        Item::child(&dir, "x/y", ItemKind::NzbFile),
        Err(Error::InvalidName(_))
    ));

    db.record_health_check(&HealthCheck {
        created_at: 7,
        item_id: file.id,
        path: file.path.clone(),
        result: HealthResult::Missing,
        repair: Repair::ActionNeeded,
        message: Some("gone".into()),
    })
    .await
    .expect("record");
    let names = |q: FileQuery<'static>| async move {
        let (rows, total) = db.files(&q).await.expect("query");
        let names: Vec<String> = rows.into_iter().map(|r| r.item.name).collect();
        (names, total)
    };
    let page = |offset| FileQuery {
        limit: 10,
        offset,
        ..FileQuery::default()
    };
    assert_eq!(
        names(page(0)).await,
        (vec!["job".into(), "a.mkv".into(), "b.mkv".into()], 3),
        "directories first"
    );
    assert_eq!(
        names(FileQuery {
            limit: 1,
            ..page(1)
        })
        .await
        .0,
        ["a.mkv"]
    );
    let flat = FileQuery {
        files_only: true,
        sort: FileSort::Size,
        descending: true,
        ..page(0)
    };
    assert_eq!(names(flat.clone()).await.0, ["b.mkv", "a.mkv"]);
    for (q, want) in [
        (
            FileQuery {
                search: Some("B.M"),
                ..flat.clone()
            },
            "b.mkv",
        ),
        (
            FileQuery {
                kind: Some(ItemKind::Multipart),
                ..flat.clone()
            },
            "a.mkv",
        ),
        (
            FileQuery {
                min_size: Some(1),
                ..flat.clone()
            },
            "b.mkv",
        ),
        (
            FileQuery {
                result: Some(HealthResult::Missing),
                ..flat.clone()
            },
            "b.mkv",
        ),
        (
            FileQuery {
                state: Some(HealthState::Unchecked),
                min_size: Some(1),
                ..flat.clone()
            },
            "b.mkv",
        ),
        (
            FileQuery {
                repair: Some(Repair::ActionNeeded),
                ..flat.clone()
            },
            "b.mkv",
        ),
        (
            FileQuery {
                encrypted: Some(true),
                ..flat.clone()
            },
            "a.mkv",
        ),
        (
            FileQuery {
                encrypted: Some(false),
                ..flat.clone()
            },
            "b.mkv",
        ),
    ] {
        assert_eq!(names(q.clone()).await.0, [want], "{q:?}");
    }
    assert_eq!(
        names(FileQuery {
            search: Some("%"),
            ..flat.clone()
        })
        .await
        .1,
        0
    );
    assert_eq!(
        names(FileQuery {
            category: Some("job"),
            ..flat.clone()
        })
        .await
        .1,
        2
    );
    assert_eq!(
        names(FileQuery {
            category: Some("jo"),
            ..flat.clone()
        })
        .await
        .1,
        0
    );
    let (rows, _) = db
        .files(&FileQuery {
            search: Some("b.mkv"),
            ..flat
        })
        .await
        .expect("query");
    assert_eq!(
        rows[0].health.as_ref().map(|h| h.repair),
        Some(Repair::ActionNeeded)
    );
    assert_eq!(db.item_checks(file.id, 5).await.expect("query").len(), 1);

    // Health work: unchecked first, recheck reasons survive a concurrent write, hidden
    // items leave listings.
    let due = |routine| async move {
        let work = db.due_health_work(100, routine, 10).await.expect("query");
        work.into_iter().map(|(i, _)| i.id).collect::<Vec<_>>()
    };
    assert_eq!(due(true).await, [file.id], "only files with metadata");
    assert_eq!(due(false).await, [] as [ItemId; 0], "routine checks off");
    let delayed = HealthStatus {
        state: HealthState::Degraded,
        next_check: Some(101),
        ..HealthStatus::default()
    };
    db.set_health_recheck(file.id, &delayed, Recheck::None, Recheck::Deferred)
        .await
        .expect("schedule deferred repair");
    assert_eq!(due(false).await, [] as [ItemId; 0]);
    assert_eq!(
        db.due_health_work(101, false, 10)
            .await
            .expect("due repair")[0]
            .0
            .id,
        file.id
    );
    let suspect = HealthStatus {
        state: HealthState::Suspect,
        next_check: Some(100),
        ..HealthStatus::default()
    };
    db.set_health_recheck(file.id, &suspect, Recheck::Deferred, Recheck::None)
        .await
        .expect("first miss");
    assert_eq!(
        due(false).await,
        [file.id],
        "a confirming re-check runs with routine off"
    );
    db.set_health_recheck(file.id, &delayed, Recheck::None, Recheck::Deferred)
        .await
        .expect("restore deferred repair");
    db.request_recheck(file.id, Recheck::Playback)
        .await
        .expect("recheck");
    db.request_recheck(file.id, Recheck::User)
        .await
        .expect("recheck");
    let (_, status) = db.health(file.id).await.expect("query").expect("exists");
    assert_eq!(status.recheck, Recheck::Playback, "the urgent reason wins");
    assert_eq!(due(false).await, [file.id], "rechecks run with routine off");
    let hidden = HealthStatus {
        state: HealthState::Hidden,
        next_check: Some(1_000),
        hidden_until: Some(2_000),
        ..status
    };
    db.set_health(file.id, &hidden, Recheck::User)
        .await
        .expect("set");
    let (item, stored) = db.health(file.id).await.expect("query").expect("exists");
    assert_eq!(item.health_state, HealthState::Hidden);
    assert_eq!(stored.recheck, Recheck::Playback, "not the handled reason");
    assert_eq!(
        due(true).await,
        [] as [ItemId; 0],
        "hidden waits for its time"
    );
    assert_eq!(
        names(flat.clone()).await.0,
        ["a.mkv"],
        "hidden files are not listed"
    );
    assert_eq!(
        names(FileQuery {
            state: Some(HealthState::Hidden),
            ..flat.clone()
        })
        .await
        .0,
        ["b.mkv"]
    );
    assert_eq!(
        db.health_summary().await.expect("query"),
        [(HealthState::Hidden, 1)]
    );

    db.reject_release("rel", &["a@b", "c@d"], 0, 50)
        .await
        .expect("reject");
    media_probes(db, &other, &file).await;
    assert_eq!(
        db.rejection("rel", &[], 10).await.expect("query"),
        Rejection::Name
    );
    assert_eq!(
        db.rejection("other", &["c@d"], 10).await.expect("query"),
        Rejection::Articles
    );
    assert_eq!(
        db.rejection("rel", &["c@d"], 10).await.expect("query"),
        Rejection::Articles,
        "an article match wins over a name match"
    );
    assert_eq!(
        db.rejection("other", &["x@y"], 10).await.expect("query"),
        Rejection::None
    );
    // Past the first batch of compared ids, a late article match still counts.
    let early: Vec<String> = (0..1200).map(|i| format!("early-{i}@x")).collect();
    let mut late: Vec<&str> = early.iter().map(String::as_str).collect();
    assert_eq!(
        db.rejection("other", &late, 10).await.expect("query"),
        Rejection::None
    );
    late.push("c@d");
    assert_eq!(
        db.rejection("other", &late, 10).await.expect("query"),
        Rejection::Articles
    );
    let listed = db.rejected_releases(10).await.expect("query");
    assert_eq!(
        listed
            .iter()
            .map(|r| (r.name.as_str(), r.expires_at))
            .collect::<Vec<_>>(),
        [("rel", 50)]
    );
    assert!(listed[0].rejected_at > 0, "stamped from the id");
    // Rejected again, the release is remembered once: more ids, and a later expiry only.
    db.reject_release("rel", &["e@f"], 10, 40)
        .await
        .expect("reject");
    db.reject_release("rel", &["a@b", "e@f"], 10, 50)
        .await
        .expect("reject");
    assert_eq!(
        db.rejection("other", &["e@f"], 10).await.expect("query"),
        Rejection::Articles
    );
    assert_eq!(db.rejected_releases(10).await.expect("query"), listed);
    assert_eq!(db.rejected_releases(50).await.expect("query"), []);
    assert_eq!(
        db.rejection("rel", &["a@b"], 50).await.expect("query"),
        Rejection::None,
        "expired"
    );
    // Rejected again after it expired, the name is a new rejection: the ids of the
    // expired one stay expired.
    db.reject_release("rel", &["g@h"], 50, 90)
        .await
        .expect("reject");
    assert_eq!(
        db.rejection("other", &["g@h"], 60).await.expect("query"),
        Rejection::Articles
    );
    assert_eq!(
        db.rejection("other", &["a@b"], 60).await.expect("query"),
        Rejection::None,
        "an expired id is not rejected again"
    );
    db.prune_rejected_releases(90).await.expect("prune");
    assert_eq!(
        db.rejection("other", &["c@d"], 0).await.expect("query"),
        Rejection::None
    );
    assert_eq!(
        db.subtree_stats(dir.id).await.expect("query"),
        SubtreeStats {
            files: 2,
            directories: 1,
            bytes: 5 << 32
        }
    );

    db.delete_item(dir.id).await.expect("delete");
    assert_eq!(
        db.item(file.id).await.expect("query"),
        None,
        "subtree cascades"
    );
    assert_eq!(
        db.blob(meta).await.expect("query"),
        None,
        "unused blobs go too"
    );
    assert_eq!(db.blob(nzb).await.expect("query"), None);
    assert_eq!(
        db.media_probe(other.id).await.expect("query"),
        MediaProbe::default(),
        "probe rows cascade"
    );

    db.write_config(&[("sab", "{}"), ("providers", "[1]")], &[])
        .await
        .expect("write");
    db.write_config_durable(&[("providers", "[2]")], &["sab"])
        .await
        .expect("write");
    assert_eq!(
        db.config().await.expect("query"),
        [("providers".into(), "[2]".into())]
    );
    // The durable write's connection did not go back to the pool.
    db.write_config(&[("sab", "{}")], &[]).await.expect("write");
    db.write_config(&[], &["sab"]).await.expect("write");

    let job = QueueEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "job.nzb".into(),
        job_name: "job".into(),
        category: "tv".into(),
        priority: 0,
        post_processing: 3,
        nzb_blob: BlobId::new(),
        nzb_size: 3,
        total_bytes: 5 << 32,
        paused: true,
        retry_at: Some(10),
        attempts: 0,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    };
    db.enqueue(&job, b"nzb").await.expect("enqueue");
    assert_eq!(
        db.unhashed_jobs().await.expect("query"),
        [(job.id, job.nzb_blob)]
    );
    db.set_content_hash(job.id, "ab").await.expect("hash");
    assert_eq!(db.unhashed_jobs().await.expect("query"), []);
    assert_eq!(
        db.job_with_content("ab").await.expect("query"),
        Some(job.id)
    );
    assert_eq!(db.job_with_content("cd").await.expect("query"), None);
    let job = QueueEntry {
        content_hash: Some("ab".into()),
        ..job
    };
    assert_eq!(db.next_jobs(10, 1).await.expect("query"), [], "paused");
    assert_eq!(db.pause_jobs(&[job.id], false).await.expect("resume"), 1);
    assert_eq!(db.next_jobs(9, 1).await.expect("query"), [], "waiting");
    db.retry_job(job.id, 10, "down").await.expect("retry");
    let job = QueueEntry {
        paused: false,
        attempts: 1,
        last_error: Some("down".into()),
        ..job
    };
    assert_eq!(
        db.next_jobs(10, 1).await.expect("query"),
        std::slice::from_ref(&job)
    );
    let mut out = Item::child(&content, "job", ItemKind::Directory).expect("valid");
    out.nzb_blob = Some(job.nzb_blob);
    let history = HistoryEntry {
        id: job.id,
        created_at: 2,
        file_name: job.file_name.clone(),
        job_name: job.job_name.clone(),
        category: job.category.clone(),
        status: JobStatus::Completed,
        total_bytes: job.total_bytes,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(out.id),
        nzb_blob: Some(job.nzb_blob),
        storage: None,
    };
    let handoff = Handoff {
        path: "/strm/tv/job/a.strm".into(),
        item: out.id,
        job: Some(job.id),
        size: None,
    };
    assert!(
        db.finish_job(
            &history,
            &[out.clone()],
            &[],
            &[],
            std::slice::from_ref(&handoff)
        )
        .await
        .expect("finish")
    );
    assert!(
        !db.finish_job(&history, &[], &[], &[], &[])
            .await
            .expect("finish"),
        "a job no longer queued is not finished twice"
    );
    assert_eq!(
        db.handoff_item(&handoff.path).await.expect("query"),
        Some(out.id)
    );
    let gone = [
        Handoff {
            path: "/strm/tv/gone/a.strm".into(),
            job: Some(JobId::new()),
            ..handoff.clone()
        },
        Handoff {
            path: "/strm/tv/old/a.srt".into(),
            item: ItemId::new(),
            job: None,
            size: Some(7),
        },
    ];
    db.record_handoffs(&gone).await.expect("record");
    let mut stale = db.stale_handoffs().await.expect("query");
    stale.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(
        stale,
        [gone[0].clone(), gone[1].clone()],
        "job or item gone"
    );
    db.forget_handoffs(&[gone[0].path.clone(), gone[1].path.clone()])
        .await
        .expect("forget");
    assert_eq!(db.stale_handoffs().await.expect("query"), []);
    let category = job.category.to_lowercase();
    let pending = db.pending_refreshes().await.expect("query");
    assert_eq!(pending, [(category.clone(), 1)]);
    let gone = JobId::new();
    db.add_history(
        &HistoryEntry {
            id: gone,
            download_dir: None,
            ..history.clone()
        },
        &[],
        &[],
    )
    .await
    .expect("history");
    db.refreshed(&category, 1).await.expect("refreshed");
    assert_eq!(
        db.pending_refreshes().await.expect("query"),
        [(category.clone(), 2)],
        "a finish after the read stays pending"
    );
    db.refreshed(&category, 2).await.expect("refreshed");
    assert_eq!(db.pending_refreshes().await.expect("query"), []);

    // Search limit: per media, all or nothing for a pack, sliding window, per instance.
    let arr = uuid::Uuid::now_v7();
    let reserve = |ids: &'static [i64], at: i64| db.reserve_searches(arr, "episode", ids, at);
    for at in [0, 1, 2] {
        assert!(reserve(&[1], at).await.expect("reserve"));
    }
    assert!(
        !reserve(&[2, 1], 3).await.expect("reserve"),
        "episode 1 is at the limit"
    );
    assert!(
        reserve(&[2], 3).await.expect("reserve"),
        "the denied pack reserved nothing"
    );
    assert!(
        db.reserve_searches(uuid::Uuid::now_v7(), "episode", &[1], 3)
            .await
            .expect("reserve")
    );
    assert!(
        reserve(&[1], infinidysk_db::SEARCH_WINDOW_MS)
            .await
            .expect("reserve")
    );
    replacement_cap(db, arr).await;
    replacement_charges(db).await;
    repair_requests(db).await;
    replacement_links(db).await;
    takeovers_and_late_records(db).await;
    assert_eq!(db.queue().await.expect("query"), []);
    assert_eq!(
        db.history_entry(job.id).await.expect("query"),
        Some(history.clone())
    );
    assert_eq!(
        db.completed_dirs(ItemId::CONTENT).await.expect("query"),
        [out.clone()]
    );
    assert!(db.is_completed_dir(out.id).await.expect("query"));
    assert!(!db.is_completed_dir(content.id).await.expect("query"));

    // History filters run in SQL; a completed job without its folder reports as failed.
    let mut both = vec![job.id, gone];
    both.sort_by_key(|id| id.0);
    let all = HistoryQuery::default();
    assert_eq!(history_ids(db, all).await, (both.clone(), 2));
    let completed = HistoryQuery {
        status: Some(JobStatus::Completed),
        ..all
    };
    assert_eq!(history_ids(db, completed).await, (vec![job.id], 1));
    let failed = HistoryQuery {
        status: Some(JobStatus::Failed),
        search: Some("JOB.N"),
        category: Some("tv"),
        ..all
    };
    assert_eq!(history_ids(db, failed).await, (vec![gone], 1));
    // The cutoff drops stored failures only; a missing folder cannot be retried.
    let stored_failure = JobId::new();
    db.add_history(
        &HistoryEntry {
            id: stored_failure,
            status: JobStatus::Failed,
            download_dir: None,
            ..history.clone()
        },
        &[],
        &[],
    )
    .await
    .expect("history");
    let recent = HistoryQuery {
        failed_since: Some(i64::MAX),
        ..all
    };
    assert_eq!(history_ids(db, recent).await, (both.clone(), 2));
    let recent_ids = HistoryQuery {
        ids: Some(&[stored_failure, gone]),
        ..recent
    };
    assert_eq!(history_ids(db, recent_ids).await, (vec![gone], 1));
    let recent_failed = HistoryQuery {
        status: Some(JobStatus::Failed),
        ..recent
    };
    assert_eq!(history_ids(db, recent_failed).await, (vec![gone], 1));
    let recent_failed_ids = HistoryQuery {
        ids: Some(&[stored_failure, gone]),
        ..recent_failed
    };
    assert_eq!(history_ids(db, recent_failed_ids).await, (vec![gone], 1));
    let old = HistoryQuery {
        failed_since: Some(i64::MIN),
        ..all
    };
    assert_eq!(history_ids(db, old).await.1, 3);
    let at_cutoff = HistoryQuery {
        failed_since: Some(history.created_at),
        ..all
    };
    let (rows, total) = history_ids(db, at_cutoff).await;
    assert_eq!(total, 3);
    assert!(rows.contains(&stored_failure));
    // Marking finished jobs as seen hides both completions and failures at or before the cutoff.
    let seen = HistoryQuery {
        finished_after: Some(history.created_at),
        ..at_cutoff
    };
    assert_eq!(history_ids(db, seen).await, (vec![], 0));
    let unseen = HistoryQuery {
        finished_after: Some(history.created_at - 1),
        ..at_cutoff
    };
    let (rows, total) = history_ids(db, unseen).await;
    assert_eq!(total, 3);
    assert!(rows.contains(&stored_failure));
    let unseen_recent = HistoryQuery {
        finished_after: Some(history.created_at - 1),
        ..recent
    };
    assert_eq!(history_ids(db, unseen_recent).await, (both.clone(), 2));
    let at_cutoff_ids = HistoryQuery {
        ids: Some(&[stored_failure]),
        ..at_cutoff
    };
    assert_eq!(
        history_ids(db, at_cutoff_ids).await,
        (vec![stored_failure], 1)
    );
    // Indefinite retention only protects completed jobs, even if the folder is gone.
    assert_eq!(db.prune_history(None, 3).await.expect("prune"), 1);
    let by_id = HistoryQuery {
        ids: Some(&[gone, JobId::new(), job.id]),
        offset: 1,
        limit: Some(5),
        ..all
    };
    assert_eq!(history_ids(db, by_id).await, (vec![both[1]], 2), "paged");
    let escaped = HistoryQuery {
        search: Some("j%"),
        ..all
    };
    let other = HistoryQuery {
        category: Some("TV"),
        ..all
    };
    for q in [escaped, other] {
        assert_eq!(history_ids(db, q).await, (vec![], 0));
    }
    assert_eq!(db.history_ids(true).await.expect("query"), []);
    assert_eq!(db.history_ids(false).await.expect("query").len(), 2);

    assert_eq!(db.delete_history(&[job.id]).await.expect("delete"), 1);
    assert_eq!(
        db.job_at(&out.path).await.expect("query"),
        Some((job.id, job.job_name.clone())),
        "provenance outlives history"
    );
    assert_eq!(db.job_at(&content.path).await.expect("query"), None);

    // Arr owners: an item is free once its last owner forgets it.
    assert_eq!(
        db.job_dir(job.id).await.expect("query"),
        Some(out.path.clone())
    );
    let sub = Item::child(&out, "S", ItemKind::Directory).expect("valid");
    let ep = Item::child(&sub, "e.mkv", ItemKind::NzbFile).expect("valid");
    db.insert(&[sub.clone(), ep.clone()], &[])
        .await
        .expect("insert");
    let (a, b) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    db.record_owner(a, ep.id, Some(7), "/tv/S/e.mkv", Some(job.id))
        .await
        .expect("record");
    db.record_owner(b, ep.id, None, "/tv2/S/e.mkv", None)
        .await
        .expect("record");
    db.move_owner(a, ep.id, Some(7), "/tv/S/e.mkv", "/tv/S/e.mkv", true)
        .await
        .expect("pending");
    db.rename_owner(a, Some(7), "/tv/S/e.mkv", "/tv/S/f.mkv")
        .await
        .expect("rename");
    assert!(!db.item_remap_pending(ep.id).await.expect("renamed"));
    let forget =
        |arr, which| async move { db.forget_owners(arr, &which, None).await.expect("forget") };
    assert_eq!(forget(a, OwnedFile::Path("/tv/S/e.mkv".into())).await, []);
    let mut owners = db.owner_instances(ep.id).await.expect("query");
    owners.sort_unstable();
    assert_eq!(owners, [a.min(b), a.max(b)], "renamed, not forgotten");
    // A delayed upgrade delete at the same path does not touch an owner with another file id.
    assert_eq!(
        forget(
            a,
            OwnedFile::File {
                id: 99,
                path: "/tv/S/f.mkv".into()
            }
        )
        .await,
        []
    );
    // An in-place override clears the file id while keeping ownership; a rename or delete
    // under the new id still matches by path.
    db.move_owner(a, ep.id, Some(7), "/tv/S/f.mkv", "/tv/S/f.mkv", true)
        .await
        .expect("pending");
    assert!(db.clear_owner_file(a, 7).await.expect("clear"));
    assert!(!db.item_remap_pending(ep.id).await.expect("cleared"));
    assert!(
        !db.clear_owner_file(a, 7).await.expect("clear"),
        "nothing left to clear"
    );
    assert_eq!(db.owner_file(a, ep.id).await.expect("query"), None);
    db.rename_owner(a, Some(12), "/tv/S/f.mkv", "/tv/S/g.mkv")
        .await
        .expect("rename after override");
    // The rename moves the path but gives no id: another download may have imported the
    // file, and only a lookup that checks the import history may give it.
    let cleared = ArrOwner {
        item: ep.id,
        file_id: None,
        path: "/tv/S/g.mkv".into(),
        remap_pending: false,
    };
    assert_eq!(
        db.owners(a).await.expect("query"),
        std::slice::from_ref(&cleared)
    );
    assert!(db.refile_owner(a, &cleared, 12).await.expect("refile"));
    // A rename for an unknown id never hijacks an owner that still holds its own id.
    db.rename_owner(a, Some(13), "/tv/S/g.mkv", "/tv/S/h.mkv")
        .await
        .expect("rename mismatch");
    assert_eq!(db.owners(a).await.expect("query")[0].path, "/tv/S/g.mkv");
    assert!(db.clear_owner_file(a, 12).await.expect("clear"));
    assert_eq!(
        forget(
            a,
            OwnedFile::File {
                id: 14,
                path: "/tv/S/g.mkv".into()
            }
        )
        .await,
        [],
        "b still owns it"
    );
    assert_eq!(db.owners(a).await.expect("query"), []);
    assert_eq!(forget(b, OwnedFile::Under("/tv".into())).await, []);
    assert_eq!(forget(b, OwnedFile::Under("/tv2/".into())).await, [ep.id]);
    db.record_owner(a, ep.id, Some(9), "/tv/x.mkv", None)
        .await
        .expect("record");
    let owner = ArrOwner {
        item: ep.id,
        file_id: Some(9),
        path: "/tv/x.mkv".into(),
        remap_pending: false,
    };
    assert_eq!(
        db.owners(a).await.expect("query"),
        std::slice::from_ref(&owner)
    );
    let stale = ArrOwner {
        path: "/tv/old.mkv".into(),
        ..owner.clone()
    };
    assert_eq!(
        db.forget_owner(a, &stale).await.expect("forget"),
        None,
        "changed since read"
    );
    // A conversion's pending owner settles only after its restore, never by a refile.
    db.move_owner(a, ep.id, Some(9), "/tv/x.mkv", "/tv/x.mkv", true)
        .await
        .expect("pending");
    assert!(db.owners(a).await.expect("owners")[0].remap_pending);
    assert_eq!(
        db.forget_owner(a, &owner).await.expect("forget"),
        None,
        "a deletion reviewed before the move cannot remove its pending owner"
    );
    assert!(
        !db.refile_owner(a, &owner, 10).await.expect("refile"),
        "a pending owner waits for its conversion"
    );
    assert!(db.item_remap_pending(ep.id).await.expect("still pending"));
    db.move_owner(a, ep.id, Some(9), "/tv/x.mkv", "/tv/x.mkv", false)
        .await
        .expect("settled");
    assert!(db.refile_owner(a, &owner, 10).await.expect("refile"));
    let owner = ArrOwner {
        file_id: Some(10),
        ..owner
    };
    assert_eq!(
        db.owners(a).await.expect("query"),
        std::slice::from_ref(&owner)
    );
    assert_eq!(
        db.forget_owner(a, &owner).await.expect("forget"),
        Some(ep.id)
    );

    // Cleanup deletes an item only while no Arr owns it.
    let re = Item::child(&sub, "f.mkv", ItemKind::NzbFile).expect("valid");
    db.insert(std::slice::from_ref(&re), &[])
        .await
        .expect("insert");
    let owner = ArrOwner {
        item: re.id,
        file_id: Some(11),
        path: "/tv/f.mkv".into(),
        remap_pending: false,
    };
    db.record_owner(a, re.id, owner.file_id, &owner.path, None)
        .await
        .expect("record");
    assert_eq!(
        db.forget_owner(a, &owner).await.expect("forget"),
        Some(re.id)
    );
    let owner = ArrOwner {
        item: re.id,
        file_id: None,
        path: "/tv2/f.mkv".into(),
        remap_pending: false,
    };
    db.record_owner(b, re.id, owner.file_id, &owner.path, None)
        .await
        .expect("record");
    assert!(
        !db.delete_unowned(re.id).await.expect("delete"),
        "b adopted it"
    );
    assert!(db.item(re.id).await.expect("query").is_some());
    assert_eq!(db.owner_instances(re.id).await.expect("query"), [b]);
    assert_eq!(
        db.forget_owner(b, &owner).await.expect("forget"),
        Some(re.id)
    );
    assert!(db.delete_unowned(re.id).await.expect("delete"));
    assert_eq!(db.item(re.id).await.expect("query"), None);
    assert!(
        !db.delete_unowned(ItemId::new()).await.expect("delete"),
        "no such item"
    );

    // A client delete refuses a folder with an owned file anywhere below it, never takes the
    // folders above what it names, and forgets the history row only when the folder goes.
    let mut client_job = Item::child(&content, "client", ItemKind::Directory).expect("valid");
    let job_nzb = BlobId::new();
    client_job.nzb_blob = Some(job_nzb);
    let sub = Item::child(&client_job, "sub", ItemKind::Directory).expect("valid");
    let owned = Item::child(&sub, "owned.mkv", ItemKind::NzbFile).expect("valid");
    let loose = Item::child(&client_job, "loose.mkv", ItemKind::NzbFile).expect("valid");
    let client_job_id = JobId::new();
    let client_history = HistoryEntry {
        id: client_job_id,
        created_at: 1,
        file_name: "client.nzb".into(),
        job_name: "client".into(),
        category: "manual".into(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(client_job.id),
        nzb_blob: Some(job_nzb),
        storage: None,
    };
    db.add_history(
        &client_history,
        &[
            client_job.clone(),
            sub.clone(),
            owned.clone(),
            loose.clone(),
        ],
        &[(job_nzb, b"nzb")],
    )
    .await
    .expect("add_history");
    let owner = ArrOwner {
        item: owned.id,
        file_id: Some(12),
        path: "/tv/owned.mkv".into(),
        remap_pending: false,
    };
    db.record_owner(a, owned.id, owner.file_id, &owner.path, None)
        .await
        .expect("record");
    assert_eq!(
        db.delete_unowned_exact(client_job.id, true, Some(client_job_id))
            .await
            .expect("delete"),
        UnownedDelete::Owned
    );
    assert!(db.item(loose.id).await.expect("query").is_some());
    assert!(
        db.history_entry(client_job_id)
            .await
            .expect("query")
            .is_some(),
        "a refused delete keeps the history row"
    );
    assert_eq!(
        db.delete_unowned_exact(loose.id, false, None)
            .await
            .expect("delete"),
        UnownedDelete::Removed
    );
    assert_eq!(db.item(loose.id).await.expect("query"), None);
    assert_eq!(
        db.forget_owner(a, &owner).await.expect("forget"),
        Some(owned.id)
    );
    // A non-recursive delete (`rmdir`) refuses a folder that still holds entries.
    assert_eq!(
        db.delete_unowned_exact(sub.id, false, None)
            .await
            .expect("delete"),
        UnownedDelete::NotEmpty
    );
    assert!(db.item(owned.id).await.expect("query").is_some());
    assert_eq!(
        db.delete_unowned_exact(sub.id, true, None)
            .await
            .expect("delete"),
        UnownedDelete::Removed
    );
    assert!(
        db.item(client_job.id).await.expect("query").is_some(),
        "the emptied job folder stays"
    );
    assert!(
        db.blob(job_nzb).await.expect("query").is_some(),
        "with its NZB"
    );
    assert_eq!(
        db.delete_unowned_exact(client_job.id, false, Some(client_job_id))
            .await
            .expect("delete"),
        UnownedDelete::Removed
    );
    assert_eq!(db.item(client_job.id).await.expect("query"), None);
    assert_eq!(
        db.history_entry(client_job_id).await.expect("query"),
        None,
        "folder and history row go in the same transaction"
    );
    assert_eq!(
        db.blob(job_nzb).await.expect("query"),
        None,
        "and the NZB blob is released once both are gone"
    );
    assert_eq!(
        db.delete_unowned_exact(ItemId::new(), false, None)
            .await
            .expect("delete"),
        UnownedDelete::NotFound
    );

    // A removal confirmed for one file count goes only while the folder holds that many.
    let held = Item::child(&content, "held", ItemKind::Directory).expect("valid");
    let inner = Item::child(&held, "d", ItemKind::Directory).expect("valid");
    let one = Item::child(&inner, "1.mkv", ItemKind::NzbFile).expect("valid");
    let two = Item::child(&held, "2.mkv", ItemKind::NzbFile).expect("valid");
    db.insert(&[held.clone(), inner, one, two], &[])
        .await
        .expect("insert");
    assert!(
        !db.delete_item_holding(held.id, 1).await.expect("delete"),
        "it holds two files"
    );
    assert!(db.item(held.id).await.expect("query").is_some());
    assert!(db.delete_item_holding(held.id, 2).await.expect("delete"));
    assert_eq!(db.item(held.id).await.expect("query"), None);

    db.push_arr_event(a, b"1").await.expect("push");
    db.push_arr_event(b, b"2").await.expect("push");
    db.push_arr_event(a, b"3").await.expect("push");
    // Each instance has an order of its own.
    let mut waiting = db.arr_event_instances().await.expect("query");
    waiting.sort_unstable();
    assert_eq!(waiting, [a.min(b), a.max(b)]);
    for (arr, event) in [(b, b"2"), (a, b"1"), (a, b"3")] {
        let next = db.next_arr_event(arr).await.expect("query");
        let (id, body) = next.expect("stored");
        assert_eq!(body.as_slice(), event);
        db.drop_arr_event(id).await.expect("drop");
    }
    assert_eq!(db.next_arr_event(a).await.expect("query"), None);
    let waiting = db.arr_event_instances().await.expect("query");
    assert_eq!(waiting, [] as [uuid::Uuid; 0]);

    let job = QueueEntry {
        id: JobId::new(),
        nzb_blob: BlobId::new(),
        ..job
    };
    db.enqueue(&job, b"nzb").await.expect("enqueue");
    assert!(db.remove_job(job.id).await.expect("remove"));
    assert!(!db.remove_job(job.id).await.expect("remove"));
    assert_eq!(db.blob(job.nzb_blob).await.expect("query"), None);

    // NZB retention: kept through the window, reused by identical content, then expired.
    db.set_nzb_retention_days(1);
    let job = QueueEntry {
        id: JobId::new(),
        nzb_blob: BlobId::new(),
        content_hash: Some("ef".into()),
        ..job
    };
    db.enqueue(&job, b"nzb").await.expect("enqueue");
    assert_eq!(
        db.nzbs_with_content("ef").await.expect("query"),
        [job.nzb_blob]
    );
    assert!(db.remove_job(job.id).await.expect("remove"));
    assert_eq!(db.delete_expired_nzbs().await.expect("expire"), 0);
    let again = QueueEntry {
        id: JobId::new(),
        ..job.clone()
    };
    db.enqueue(&again, b"unused").await.expect("reuse");
    assert_eq!(
        db.blob(job.nzb_blob).await.expect("query").as_deref(),
        Some(&b"nzb"[..]),
        "the kept NZB is reused"
    );
    db.set_nzb_retention_days(0);
    assert_eq!(
        db.delete_expired_nzbs().await.expect("expire"),
        0,
        "referenced again"
    );
    db.set_nzb_retention_days(1);
    assert!(db.remove_job(again.id).await.expect("remove"));
    db.set_nzb_retention_days(0);
    assert_eq!(db.delete_expired_nzbs().await.expect("expire"), 1);
    assert_eq!(db.blob(job.nzb_blob).await.expect("query"), None);

    assert_eq!(db.prune_history(Some(2), 3).await.expect("prune"), 0);
    assert_eq!(db.prune_history(Some(3), 3).await.expect("prune"), 1);
    assert_eq!(db.prune_history(Some(3), 3).await.expect("prune"), 0);
    assert!(
        db.item(out.id).await.expect("query").is_some(),
        "pruning keeps downloads"
    );
    db.delete_item(ep.id).await.expect("delete");
    assert_eq!(
        db.item(out.id).await.expect("query"),
        None,
        "an emptied job folder goes"
    );
    assert!(db.item(content.id).await.expect("query").is_some());
    unlinked(db).await;
    unread_jobs(db).await;
    first_checks(db).await;
    files_that_need_action(db).await;
    guarded_writes_for_files_that_need_action(db).await;
    user_requests_for_files_that_need_action(db).await;
    health_steps_name_the_state_they_replace(db).await;
    listing_changes_follow_committed_writes(db).await;
}

#[tokio::test]
async fn sqlite_storage_round_trips() {
    let path = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
    let url = format!("sqlite:{}", path.display());
    let db = Db::connect(&url).await.expect("connect");
    exercise(&db).await;
    library::shared_link(&db).await;
    library::conversion_rollback(&db, &url).await;
    adoption_during_cleanup_keeps_the_item(&db, &url).await;
    let names = unicode_names(&db).await;
    unicode_names_match(&db, &names).await;
    db.close().await;
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[tokio::test]
async fn pausing_writes_waits_for_permits_and_holds_new_ones() {
    use std::time::Duration;
    use tokio::time::timeout;
    let path = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .expect("connect");
    let wait = Duration::from_millis(50);
    let permit = db.write_permit().await;
    let pause = db.pause_writes();
    tokio::pin!(pause);
    assert!(
        timeout(wait, &mut pause).await.is_err(),
        "a permit holds the pause back"
    );
    drop(permit);
    let paused = timeout(wait, pause)
        .await
        .expect("pauses once the permit drops");
    let clone = db.clone();
    assert!(
        timeout(wait, clone.write_permit()).await.is_err(),
        "the pause holds new permits back, on clones too"
    );
    drop(paused);
    timeout(wait, db.write_permit())
        .await
        .expect("permits resume");
    db.close().await;
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

/// Runs when `INFINIDYSK_TEST_POSTGRES_URL` points at a server whose user may create databases.
#[tokio::test]
async fn postgres_storage_round_trips() {
    let Ok(admin_url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") else {
        eprintln!("skipped: INFINIDYSK_TEST_POSTGRES_URL is not set");
        return;
    };
    let name = format!("infinidysk_test_{}", ItemId::new().0.simple());
    let admin = sqlx::PgPool::connect(&admin_url)
        .await
        .expect("connect admin");
    let create = sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}"));
    sqlx::query(create).execute(&admin).await.expect("create");
    let (base, _) = admin_url.rsplit_once('/').expect("url has a database path");

    let url = format!("{base}/{name}");
    let db = Db::connect(&url).await.expect("connect");
    exercise(&db).await;
    library::shared_link(&db).await;
    library::conversion_rollback(&db, &url).await;
    adoption_during_cleanup_keeps_the_item(&db, &url).await;
    let names = unicode_names(&db).await;
    unicode_names_match(&db, &names).await;
    db.close().await;
    let drop = sqlx::AssertSqlSafe(format!("DROP DATABASE {name}"));
    sqlx::query(drop).execute(&admin).await.expect("drop");
}

fn temp_sqlite() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()))
}

fn remove_set(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}
