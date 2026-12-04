use infinidysk_core::{BlobId, ItemKind, JobId};
use infinidysk_db::{
    Db, HealthState, HealthStatus, HistoryEntry, Item, JobStatus, ListingChange, QueueEntry,
    Recheck,
};

/// Listing changes go out after their commit, and only for writes that changed
/// something.
pub(super) async fn listing_changes_follow_committed_writes(db: &Db) {
    use tokio::sync::broadcast::error::TryRecvError;

    let mut listings = db.subscribe_listings();
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let job = QueueEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "listing.nzb".into(),
        job_name: "listing job".into(),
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
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Nzbs)));
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    let mut dir = Item::child(&content, "listing job", ItemKind::Directory).expect("valid");
    dir.nzb_blob = Some(job.nzb_blob);
    let mut file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).expect("valid");
    let meta = BlobId::new();
    file.meta_blob = Some(meta);
    file.nzb_blob = Some(job.nzb_blob);
    file.size = Some(1);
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
        download_dir: Some(dir.id),
        nzb_blob: Some(job.nzb_blob),
        storage: None,
    };
    assert!(
        db.finish_job(
            &history,
            &[dir.clone(), file.clone()],
            &[(meta, b"meta")],
            &[],
            &[]
        )
        .await
        .expect("finish")
    );
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Nzbs)));
    let Ok(ListingChange::Items(items)) = listings.try_recv() else {
        panic!("finishing names the published items");
    };
    assert!(items.contains(&(file.path.clone(), Some(file.id))));
    assert!(items.contains(&(dir.path.clone(), None)));
    assert_eq!(
        db.item_by_path(&file.path).await.expect("query"),
        Some(file.clone()),
        "announced only once queryable"
    );
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));
    assert!(
        db.announced_refreshes()
            .await
            .expect("query")
            .iter()
            .any(|(category, _)| category == "tv"),
        "its Arr refresh is readable once its listings went out"
    );

    assert!(
        !db.finish_job(&history, &[], &[], &[], &[])
            .await
            .expect("finish")
    );
    assert!(!db.remove_job(job.id).await.expect("remove"));
    assert!(
        matches!(listings.try_recv(), Err(TryRecvError::Empty)),
        "no-ops change no listing"
    );

    assert_eq!(db.delete_history(&[job.id]).await.expect("delete"), 1);
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Completed)));
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));
    assert!(
        db.item_by_path(&file.path).await.expect("query").is_some(),
        "deleting history keeps the content"
    );
    assert_eq!(db.delete_history(&[job.id]).await.expect("delete"), 0);
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    // Visibility follows the stored state, whatever state the writer read before.
    let health = |state| HealthStatus {
        state,
        ..HealthStatus::default()
    };
    let shown = Some((file.path.clone(), Some(file.id)));
    for (state, announced) in [
        (HealthState::Suspect, false),
        (HealthState::Hidden, true),
        (HealthState::Hidden, false),
        (HealthState::Suspect, true),
    ] {
        db.set_health(file.id, &health(state), Recheck::None)
            .await
            .expect("set health");
        let sent = match listings.try_recv() {
            Ok(ListingChange::Items(items)) => items.first().cloned(),
            Err(TryRecvError::Empty) => None,
            other => panic!("{state:?}: unexpected {other:?}"),
        };
        assert_eq!(
            sent,
            if announced { shown.clone() } else { None },
            "{state:?}"
        );
    }
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    db.delete_item(dir.id).await.expect("delete");
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Tree)));
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    // Files brought back from another install show like any other.
    let imported = Item::child(&content, "imported job", ItemKind::Directory).expect("valid");
    db.import_items(&[(imported.clone(), HealthStatus::default())], &[])
        .await
        .expect("import");
    let Ok(ListingChange::Items(items)) = listings.try_recv() else {
        panic!("imported items are announced");
    };
    assert_eq!(items.as_ref(), [(imported.path.clone(), None)]);
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));

    let imported = HistoryEntry {
        id: JobId::new(),
        download_dir: Some(imported.id),
        nzb_blob: None,
        ..history
    };
    db.import_history(&[imported])
        .await
        .expect("import history");
    assert!(matches!(listings.try_recv(), Ok(ListingChange::Completed)));
    db.import_history(&[]).await.expect("import nothing");
    assert!(matches!(listings.try_recv(), Err(TryRecvError::Empty)));
}
