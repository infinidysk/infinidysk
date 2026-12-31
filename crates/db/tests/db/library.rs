use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::{Conversion, ConversionOwner, Db, Item, OwnedFile, UnownedDelete};
use uuid::Uuid;

pub(super) async fn shared_link(db: &Db) {
    let root = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("root");
    let category = Item::child(&root, "shared", ItemKind::Directory).expect("category");
    let dir = Item::child(&category, "1", ItemKind::Directory).expect("directory");
    let file = Item::child(&dir, "a.mkv", ItemKind::NzbFile).expect("file");
    let other = Item::child(&dir, "b.mkv", ItemKind::NzbFile).expect("other file");
    db.insert(&[category, dir.clone(), file.clone(), other.clone()], &[])
        .await
        .expect("insert");
    let job = JobId::new();
    db.stamp_jobs(&[(dir.path, job)]).await.expect("stamp job");
    let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
    db.record_owner(a, file.id, Some(1), "/tv/a.mkv", Some(job))
        .await
        .expect("record owner");
    let path = "/library/a.strm";
    // Inventory finds the link without a download id. It cannot take over the job.
    assert!(
        !db.record_link_owner(b, &file, Some(2), path, None, true)
            .await
            .expect("check conflicting link")
    );
    assert_eq!(db.owners(b).await.expect("owners"), []);
    // A migrated co-owner may change file IDs, but cannot take another
    // item's ID or inherit the original owner's download job.
    db.record_owner(b, file.id, Some(2), path, None)
        .await
        .expect("old file id");
    db.move_owner(b, file.id, Some(2), path, path, true)
        .await
        .expect("pending move");
    db.record_owner(b, other.id, Some(3), "/library/b.strm", None)
        .await
        .expect("occupied file id");
    for (id, confirmed, pending) in [(3, true, true), (4, false, true), (4, true, false)] {
        assert!(
            !db.record_link_owner(b, &file, Some(id), path, None, confirmed)
                .await
                .expect("check co-owned link")
        );
        assert_eq!(
            db.item_remap_pending(file.id).await.expect("pending"),
            pending
        );
        assert_eq!(
            db.owner_file(b, file.id).await.expect("file id"),
            Some(if pending { 2 } else { 4 })
        );
    }
    assert_eq!(
        db.owner_file(b, other.id).await.expect("other file id"),
        Some(3)
    );
    assert_eq!(db.owner_jobs(file.id).await.expect("jobs"), [(a, job)]);
    db.forget_owners(b, &OwnedFile::Under("/library".into()))
        .await
        .expect("remove co-owner, retaining its hold");
    let owner = db
        .owners(a)
        .await
        .expect("owners")
        .pop()
        .expect("original owner");
    assert_eq!(
        db.forget_owner(a, &owner).await.expect("forget owner"),
        Some(file.id)
    );
    assert!(!db.delete_unowned(file.id).await.expect("try deletion"));
    assert_eq!(
        db.delete_unowned_exact(dir.id, true, None)
            .await
            .expect("try folder deletion"),
        UnownedDelete::Owned
    );
    assert_eq!(
        db.delete_unowned_exact(file.id, false, None)
            .await
            .expect("try exact deletion"),
        UnownedDelete::Owned
    );

    // Only a verified replacement may clear the hold at this path.
    assert!(
        !db.record_link_owner(b, &other, None, path, Some(JobId::new()), false)
            .await
            .expect("check wrong job")
    );
    assert!(!db.delete_unowned(file.id).await.expect("try deletion"));
    assert!(
        db.record_link_owner(b, &other, None, path, Some(job), false)
            .await
            .expect("record replacement")
    );
    assert!(
        db.delete_unowned(file.id)
            .await
            .expect("delete released file")
    );
    assert_eq!(
        db.owner_jobs(other.id).await.expect("owner jobs"),
        [(b, job)]
    );
    db.move_owner(b, other.id, None, path, path, true)
        .await
        .expect("mark a pending move");
    for confirmed in [false, true] {
        assert!(
            db.record_link_owner(b, &other, Some(3), path, None, confirmed)
                .await
                .expect("adopt linked file")
        );
        assert_eq!(
            db.item_remap_pending(other.id).await.expect("pending move"),
            !confirmed
        );
    }
    let owner = db
        .owners(b)
        .await
        .expect("owners")
        .pop()
        .expect("replacement owner");
    assert_eq!(
        db.forget_owner(b, &owner)
            .await
            .expect("forget replacement owner"),
        Some(other.id)
    );
    assert!(
        db.delete_unowned(other.id)
            .await
            .expect("delete replacement")
    );
}

/// A stale rollback must leave a newer move alone. A failed rollback must
/// leave the journal and every owner together for another attempt.
pub(super) async fn conversion_rollback(db: &Db, url: &str) {
    const FAIL: &str = "CREATE UNIQUE INDEX fail_restore ON arr_owners (path) \
                        WHERE path = '/test/a.mkv' AND file_id IS DISTINCT FROM 99";
    const CLEAR: &str = "DROP INDEX fail_restore";
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("root");
    let file = Item::child(&content, "rollback.mkv", ItemKind::NzbFile).expect("file");
    db.insert(std::slice::from_ref(&file), &[])
        .await
        .expect("insert");
    let row = Conversion {
        source: "/test/a.mkv".into(),
        target: "/test/a.strm".into(),
        item: file.id,
        state: 2,
        from_link: true,
        to_link: false,
        original: file.id.ids_path(),
        written: "pointer".into(),
        owners: "[]".into(),
        reason: None,
    };
    assert!(db.insert_conversion(&row).await.expect("journal"));
    let competing = Conversion {
        target: "/test/other.strm".into(),
        state: 1,
        ..row.clone()
    };
    assert!(
        !db.insert_conversion(&competing).await.expect("conflict"),
        "a new move for the same source must not overwrite an existing row"
    );
    assert_eq!(
        db.conversions().await.expect("journal"),
        std::slice::from_ref(&row)
    );
    let owners = [None, Some(7), Some(8), Some(9)].map(|file_id| ConversionOwner {
        instance: Uuid::now_v7(),
        file_id,
        from: &row.source,
        to: &row.target,
        // This owner waited for an earlier restore before the move.
        pending: file_id == Some(7),
    });
    for owner in &owners {
        db.record_owner(owner.instance, file.id, owner.file_id, owner.from, None)
            .await
            .expect("owner");
    }
    // Arr assigned a new ID at the fourth owner's source before replay.
    db.record_owner(owners[3].instance, file.id, Some(99), &row.source, None)
        .await
        .expect("reimport");
    for owner in &owners {
        db.move_owner(
            owner.instance,
            file.id,
            owner.file_id,
            owner.from,
            owner.to,
            true,
        )
        .await
        .expect("move");
    }
    let stale = Conversion {
        state: 3,
        ..row.clone()
    };
    assert!(
        !db.rollback_conversion(&stale, &owners)
            .await
            .expect("stale")
    );
    assert_eq!(db.remap_pending().await.expect("pending"), 3);

    // Fail the second restore after the first has already succeeded.
    if url.starts_with("sqlite:") {
        let raw = sqlx::SqlitePool::connect(url).await.expect("open");
        sqlx::query(FAIL).execute(&raw).await.expect("index");
        assert!(db.rollback_conversion(&row, &owners).await.is_err());
        sqlx::query(CLEAR).execute(&raw).await.expect("drop");
        raw.close().await;
    } else {
        let raw = sqlx::PgPool::connect(url).await.expect("open");
        sqlx::query(FAIL).execute(&raw).await.expect("index");
        assert!(db.rollback_conversion(&row, &owners).await.is_err());
        sqlx::query(CLEAR).execute(&raw).await.expect("drop");
        raw.close().await;
    }
    assert_eq!(
        db.conversions().await.expect("journal"),
        std::slice::from_ref(&row)
    );
    assert_eq!(db.remap_pending().await.expect("pending"), 3);

    // A new import at the target must not inherit a pending rescan.
    db.record_owner(owners[2].instance, file.id, Some(77), &row.target, None)
        .await
        .expect("reimport");
    assert!(
        !db.settle_owner(owners[2].instance, file.id, Some(8), &row.target, 88)
            .await
            .expect("stale rescan")
    );
    assert!(
        db.rollback_conversion(&row, &owners)
            .await
            .expect("rollback")
    );
    assert!(!db.rollback_conversion(&row, &owners).await.expect("repeat"));
    assert_eq!(db.conversions().await.expect("journal").len(), 0);
    // Only the owner that waited before the move still waits.
    assert_eq!(db.remap_pending().await.expect("pending"), 1);
    for (i, owner) in owners.iter().enumerate() {
        let files = db.owners(owner.instance).await.expect("owners");
        assert_eq!(files[0].path, if i == 2 { owner.to } else { owner.from });
        assert_eq!(files[0].file_id, [None, Some(7), Some(77), Some(99)][i]);
        assert_eq!(files[0].remap_pending, i == 1);
    }

    // Reconciliation reads the stale owner before a move, then sees the new
    // id in inventory. Neither it nor backfill may take the conversion's id.
    let arr = owners[0].instance;
    let stale = Item::child(&content, "stale.mkv", ItemKind::NzbFile).expect("file");
    let earlier = Item::child(&content, "earlier.mkv", ItemKind::NzbFile).expect("file");
    let (old, candidate) = (stale.id, earlier.id);
    db.insert(&[stale, earlier], &[]).await.expect("insert");
    assert!(
        db.adopt_owner(arr, old, 10, &row.target, None)
            .await
            .expect("adopt")
    );
    let snapshot = db.owners(arr).await.expect("owners");
    let stale = snapshot.iter().find(|o| o.item == old).expect("owner");
    db.move_owner(arr, file.id, None, &row.source, &row.target, true)
        .await
        .expect("move");
    // The stale owner already holds 10: the move keeps waiting for its own id.
    assert!(
        !db.settle_owner(arr, file.id, None, &row.target, 10)
            .await
            .expect("taken id")
    );
    let owners = db.owners(arr).await.expect("owners");
    let moved = owners
        .iter()
        .find(|o| o.item == file.id && o.path == row.target)
        .expect("moved owner");
    assert_eq!((moved.file_id, moved.remap_pending), (None, true));
    for settled in [false, true] {
        if settled {
            assert!(
                db.settle_owner(arr, file.id, None, &row.target, 11)
                    .await
                    .expect("settle")
            );
        }
        assert!(!db.refile_owner(arr, stale, 11).await.expect("refile"));
        assert!(
            !db.adopt_owner(arr, candidate, 11, &row.target, None)
                .await
                .expect("backfill")
        );
    }
}
