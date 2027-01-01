use crate::{remove_set, temp_sqlite};
use infinidysk_core::{BlobId, ItemId, ItemKind, JobId};
use infinidysk_db::{Db, HistoryEntry, Item, JobStatus};

/// Unlinked-file cleanup: only files outside every download in history go, then the
/// folders that leaves empty.
/// A finished download `name` in category folder `cat` created at `created`: the folder,
/// two files and, with `extra`, a subfolder with a file.
fn unread_tree(cat: &Item, name: &str, created: i64, extra: bool) -> Vec<Item> {
    let mut dir = Item::child(cat, name, ItemKind::Directory).expect("valid");
    dir.created_at = created;
    let mut items = vec![dir.clone()];
    for file in ["a.mkv", "b.mkv"] {
        let mut item = Item::child(&dir, file, ItemKind::NzbFile).expect("valid");
        item.size = Some(5);
        item.created_at = created;
        items.push(item);
    }
    if extra {
        let mut sub = Item::child(&dir, "extras", ItemKind::Directory).expect("valid");
        sub.created_at = created;
        let mut file = Item::child(&sub, "c.mkv", ItemKind::NzbFile).expect("valid");
        file.created_at = created;
        items.extend([sub, file]);
    }
    items
}

fn unread_entry(id: JobId, dir: ItemId, status: JobStatus, created_at: i64) -> HistoryEntry {
    HistoryEntry {
        id,
        created_at,
        file_name: "x.nzb".into(),
        job_name: "x".into(),
        category: "Unread".into(),
        status,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(dir),
        nzb_blob: None,
        storage: None,
    }
}

/// Remove unread downloads: which downloads qualify, how reads are stamped, and what a
/// removal takes.
pub(super) async fn unread_jobs(db: &Db) {
    const DAY: i64 = 24 * 60 * 60 * 1000;
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let cat = Item::child(&content, "Unread", ItemKind::Directory).expect("valid");
    db.insert(std::slice::from_ref(&cat), &[])
        .await
        .expect("insert");

    // Completed, with its history row, which finished after the folder was made.
    let done = unread_tree(&cat, "done", 10, false);
    let (done_job, nzb) = (JobId::new(), BlobId::new());
    let mut done_dir = done[0].clone();
    done_dir.nzb_blob = Some(nzb);
    let done: Vec<Item> = std::iter::once(done_dir)
        .chain(done[1..].iter().cloned())
        .collect();
    db.add_history(
        &HistoryEntry {
            nzb_blob: Some(nzb),
            ..unread_entry(done_job, done[0].id, JobStatus::Completed, 50)
        },
        &done,
        &[(nzb, b"nzb")],
    )
    .await
    .expect("history");
    // History pruned: only the job stamp on the folder is left.
    let pruned = unread_tree(&cat, "pruned", 20, false);
    db.insert(&pruned, &[]).await.expect("insert");
    let pruned_job = JobId::new();
    assert_eq!(
        db.stamp_jobs(&[(pruned[0].path.clone(), pruned_job)])
            .await
            .expect("stamp"),
        1
    );
    // Failed.
    let failed = unread_tree(&cat, "failed", 30, false);
    db.add_history(
        &unread_entry(JobId::new(), failed[0].id, JobStatus::Failed, 40),
        &failed,
        &[],
    )
    .await
    .expect("history");
    // A failed duplicate names an earlier download's folder.
    let shared = unread_tree(&cat, "shared", 30, false);
    db.add_history(
        &unread_entry(JobId::new(), shared[0].id, JobStatus::Failed, 35),
        &shared,
        &[],
    )
    .await
    .expect("history");
    db.import_history(&[unread_entry(
        JobId::new(),
        shared[0].id,
        JobStatus::Completed,
        36,
    )])
    .await
    .expect("history");
    // Another job's row names a folder inside the download.
    let deep = unread_tree(&cat, "deep", 30, true);
    db.add_history(
        &unread_entry(JobId::new(), deep[0].id, JobStatus::Completed, 30),
        &deep,
        &[],
    )
    .await
    .expect("history");
    db.import_history(&[unread_entry(
        JobId::new(),
        deep[3].id,
        JobStatus::Failed,
        31,
    )])
    .await
    .expect("history");

    let cutoff = 1_000;
    let roots = async |cutoff| -> Vec<infinidysk_db::UnreadRoot> {
        db.unread_roots(cutoff)
            .await
            .expect("query")
            .into_iter()
            .filter(|r| r.path.starts_with("/content/Unread/"))
            .collect()
    };
    let found = roots(cutoff).await;
    let names: Vec<&str> = found
        .iter()
        .map(|r| r.path.rsplit('/').next().unwrap_or_default())
        .collect();
    assert_eq!(
        names,
        ["pruned", "deep", "done"],
        "oldest first; failed and shared stay"
    );
    let (pruned_root, deep_root, done_root) = (&found[0], &found[1], &found[2]);
    assert_eq!(pruned_root.job, pruned_job);
    assert_eq!(
        pruned_root.completed_ms, 20,
        "the folder's time once history is gone"
    );
    assert_eq!(pruned_root.history_category, None);
    assert_eq!(pruned_root.folder_category, "Unread");
    assert_eq!(done_root.completed_ms, 50, "a later completion wins");
    assert_eq!(done_root.history_category.as_deref(), Some("Unread"));
    assert_eq!(roots(49).await.len(), 2, "finished after the cutoff");

    // Another job's history inside the tree keeps all of it.
    let members = db.unread_members(deep_root).await.expect("query");
    assert_eq!(members.len(), 5);
    assert_eq!(
        members
            .iter()
            .filter(|m| m.other_history)
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        [deep[3].id]
    );
    assert!(
        !db.delete_unread_download(deep_root, &members, cutoff)
            .await
            .expect("delete")
    );
    assert!(db.item(deep[0].id).await.expect("query").is_some());

    // Reads: stamped at most once a day, and a fresh one keeps both siblings.
    let (a, b) = (&pruned[1], &pruned[2]);
    assert_eq!(
        db.note_external_read(a.id, 900).await.expect("note"),
        Some(900)
    );
    assert_eq!(
        db.note_external_read(a.id, 900 + DAY - 1)
            .await
            .expect("note"),
        Some(900),
        "within a day the stored stamp stays"
    );
    assert_eq!(
        db.note_external_read(pruned[0].id, 900)
            .await
            .expect("note"),
        None
    );
    assert_eq!(
        db.note_external_read(ItemId::new(), 900)
            .await
            .expect("note"),
        None
    );
    let members = db.unread_members(pruned_root).await.expect("query");
    assert_eq!(
        members
            .iter()
            .find(|m| m.id == a.id)
            .and_then(|m| m.read_ms),
        Some(900)
    );
    assert!(
        !db.delete_unread_download(pruned_root, &members, cutoff)
            .await
            .expect("delete")
    );
    assert!(db.item(b.id).await.expect("query").is_some());

    // A file replaced since the check, same count, keeps the download.
    let members = db.unread_members(done_root).await.expect("query");
    db.delete_item(done[2].id).await.expect("delete");
    let replacement = Item::child(&done[0], "c.mkv", ItemKind::NzbFile).expect("valid");
    db.insert(std::slice::from_ref(&replacement), &[])
        .await
        .expect("insert");
    assert_eq!(
        db.unread_members(done_root).await.expect("query").len(),
        members.len()
    );
    assert!(
        !db.delete_unread_download(done_root, &members, cutoff)
            .await
            .expect("delete")
    );

    // The download and its history go together; the category and the kept NZB stay.
    db.set_nzb_retention_days(30);
    let members = db.unread_members(done_root).await.expect("query");
    assert!(
        db.delete_unread_download(done_root, &members, cutoff)
            .await
            .expect("delete")
    );
    assert_eq!(db.item(done[0].id).await.expect("query"), None);
    assert_eq!(db.item(replacement.id).await.expect("query"), None);
    assert_eq!(db.history_entry(done_job).await.expect("query"), None);
    assert!(db.item(cat.id).await.expect("query").is_some());
    assert!(db.blob(nzb).await.expect("query").is_some());
    db.set_nzb_retention_days(0);
    db.delete_item(cat.id).await.expect("delete");
}

pub(super) async fn unlinked(db: &Db) {
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let cat = Item::child(&content, "maint", ItemKind::Directory).expect("valid");
    let mut kept = Item::child(&cat, "kept", ItemKind::Directory).expect("valid");
    let mut loose = Item::child(&cat, "loose", ItemKind::Directory).expect("valid");
    let (kept_nzb, loose_nzb) = (BlobId::new(), BlobId::new());
    kept.nzb_blob = Some(kept_nzb);
    loose.nzb_blob = Some(loose_nzb);
    let kept_file = Item::child(&kept, "a.mkv", ItemKind::NzbFile).expect("valid");
    let loose_file = Item::child(&loose, "b.mkv", ItemKind::NzbFile).expect("valid");
    let mid = Item::child(&loose, "mid", ItemKind::Directory).expect("valid");
    let empty = Item::child(&mid, "sub", ItemKind::Directory).expect("valid");
    db.insert(
        &[
            cat.clone(),
            kept.clone(),
            loose.clone(),
            kept_file.clone(),
            loose_file.clone(),
            mid,
            empty.clone(),
        ],
        &[(kept_nzb, b"nzb"), (loose_nzb, b"nzb")],
    )
    .await
    .expect("insert");
    db.import_history(&[HistoryEntry {
        id: JobId::new(),
        created_at: 1,
        file_name: "kept.nzb".into(),
        job_name: "kept".into(),
        category: "maint".into(),
        status: JobStatus::Completed,
        total_bytes: 1,
        download_seconds: 1,
        fail_message: None,
        download_dir: Some(kept.id),
        nzb_blob: Some(kept_nzb),
        storage: None,
    }])
    .await
    .expect("history");
    let before = infinidysk_db::now_ms() + 1;
    let paths: Vec<String> = db
        .files_outside_history(before)
        .await
        .expect("query")
        .into_iter()
        .map(|i| i.path)
        .filter(|p| p.starts_with("/content/maint/"))
        .collect();
    assert_eq!(paths, std::slice::from_ref(&loose_file.path));
    let records = async || -> Vec<(ItemId, i64, i64)> {
        let mut rows: Vec<_> = db
            .unlinked_records()
            .await
            .expect("records")
            .into_iter()
            .map(|r| (r.id, r.first_seen_at, r.last_seen_at))
            .collect();
        rows.sort_unstable();
        rows
    };
    let both = [kept_file.id, loose_file.id];
    db.note_unlinked(&both, &[loose_file.id, kept_file.id, ItemId::new()], 100, 0)
        .await
        .expect("note");
    let mut expected = vec![(kept_file.id, 100, 100), (loose_file.id, 100, 100)];
    expected.sort_unstable();
    assert_eq!(records().await, expected, "a missing item gets no record");
    db.note_unlinked(&[loose_file.id], &[loose_file.id], 200, 50)
        .await
        .expect("note");
    assert_eq!(
        records().await,
        [(loose_file.id, 100, 200)],
        "a file no longer unlinked loses its record; one seen again keeps its first sighting"
    );
    db.note_unlinked(&[loose_file.id], &[loose_file.id], 300, 250)
        .await
        .expect("note");
    assert_eq!(
        records().await,
        [(loose_file.id, 300, 300)],
        "a record last seen too long ago starts over"
    );
    db.note_unlinked(&both, &[], 400, 250).await.expect("note");
    assert_eq!(
        records().await,
        [(loose_file.id, 300, 300)],
        "an unlinked file the run did not see keeps a fresh record"
    );
    db.note_unlinked(&both, &[], 400, i64::MAX)
        .await
        .expect("note");
    assert_eq!(
        records().await,
        [],
        "an unlinked file the run did not see loses a stale record"
    );
    db.note_unlinked(&[loose_file.id], &[loose_file.id], 300, 0)
        .await
        .expect("note");
    db.note_unlinked(&both, &both, before, 0)
        .await
        .expect("note");

    assert!(
        !db.delete_unlinked(kept_file.id, before, before)
            .await
            .expect("delete"),
        "history keeps a file whatever the cleanup saw"
    );
    assert!(
        !db.delete_unlinked(loose_file.id, before, 299)
            .await
            .expect("delete"),
        "a file first seen unlinked too recently stays"
    );
    assert!(
        !db.delete_unlinked(loose_file.id, before + 1, 300)
            .await
            .expect("delete"),
        "a file the deleting run did not see unlinked stays"
    );
    assert!(
        !db.delete_unlinked(loose_file.id, 0, 300)
            .await
            .expect("delete"),
        "files added after the run started stay"
    );
    assert!(
        db.delete_unlinked(loose_file.id, before, 300)
            .await
            .expect("delete")
    );
    assert!(
        !db.delete_unlinked(loose_file.id, before, 300)
            .await
            .expect("delete"),
        "a file already gone is not reported removed again"
    );
    assert_eq!(
        records().await,
        [(kept_file.id, before, before)],
        "a removed file's record goes with it"
    );
    assert_eq!(
        db.delete_empty_dirs(before).await.expect("sweep"),
        3,
        "sub, mid and the job folder"
    );
    assert_eq!(db.delete_empty_dirs(before).await.expect("sweep"), 0);
    assert_eq!(db.item(loose.id).await.expect("query"), None);
    assert!(db.item(kept.id).await.expect("query").is_some());
    assert!(db.item(cat.id).await.expect("query").is_some());
    assert_eq!(db.blob(loose_nzb).await.expect("query"), None);

    let folders: Vec<_> = (0..501)
        .map(|index| {
            let mut folder =
                Item::child(&cat, &format!("empty-{index}"), ItemKind::Directory).expect("valid");
            folder.created_at = 1;
            folder
        })
        .collect();
    db.insert(&folders, &[]).await.expect("insert");
    assert_eq!(
        db.delete_empty_dirs(before).await.expect("first batch"),
        500
    );
    assert_eq!(db.children(cat.id).await.expect("remaining").len(), 2);
    assert_eq!(db.delete_empty_dirs(before).await.expect("second batch"), 1);
    assert_eq!(db.delete_empty_dirs(before).await.expect("finished"), 0);
}

/// What counts as outside the download history: history rows without a folder, folders
/// listed inside a listed folder, and a listed folder inside one that is not.
pub(super) async fn outside_history(db: &Db) {
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let child = |parent: &Item, name: &str, kind: ItemKind| {
        let mut item = Item::child(parent, name, kind).expect("valid");
        item.created_at = 1;
        item
    };
    let dir = |parent: &Item, name: &str| child(parent, name, ItemKind::Directory);
    let file = |parent: &Item, name: &str| child(parent, name, ItemKind::NzbFile);
    let cat = dir(&content, "outside");
    let (never, listed, partly) = (dir(&cat, "never"), dir(&cat, "listed"), dir(&cat, "partly"));
    let (sub, inner) = (dir(&listed, "sub"), dir(&partly, "inner"));
    let (swept, stays) = (dir(&never, "empty"), dir(&sub, "empty"));
    let outside = [
        file(&cat, "loose.mkv"),
        file(&never, "a.mkv"),
        file(&partly, "a.mkv"),
    ];
    let mut new = file(&cat, "new.mkv");
    new.created_at = 2;
    let in_history = [
        file(&listed, "a.mkv"),
        file(&sub, "a.mkv"),
        file(&inner, "a.mkv"),
    ];
    let history: Vec<HistoryEntry> = [Some(listed.id), Some(sub.id), Some(inner.id), None]
        .into_iter()
        .map(|download_dir| HistoryEntry {
            download_dir,
            ..unread_entry(JobId::new(), cat.id, JobStatus::Completed, 1)
        })
        .collect();
    let mut items = vec![cat.clone(), never, listed, partly, sub, inner];
    items.extend([swept.clone(), stays.clone(), new]);
    items.extend(outside.iter().chain(&in_history).cloned());
    db.insert(&items, &[]).await.expect("insert");
    db.import_history(&history).await.expect("history");

    let mut found = db.files_outside_history(2).await.expect("query");
    found.retain(|i| i.path.starts_with("/content/outside/"));
    assert_eq!(found, outside);
    assert_eq!(db.delete_empty_dirs(2).await.expect("sweep"), 1);
    assert_eq!(db.item(swept.id).await.expect("query"), None);
    assert!(db.item(stays.id).await.expect("query").is_some());

    let jobs: Vec<JobId> = history.iter().map(|h| h.id).collect();
    db.delete_history(&jobs).await.expect("delete");
    db.delete_item(cat.id).await.expect("delete");
}

/// An owner insert still in progress when cleanup checks the item keeps the item.
pub(super) async fn adoption_during_cleanup_keeps_the_item(db: &Db, url: &str) {
    const RECORD: &str = "INSERT INTO arr_owners (instance_id, item_id, file_id, path, job_id) \
                          VALUES ($1, $2, $3, $4, $5) ON CONFLICT (instance_id, item_id) DO UPDATE \
                          SET file_id = excluded.file_id, path = excluded.path, job_id = excluded.job_id";
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let item = Item::child(&content, "adopted.mkv", ItemKind::NzbFile).expect("valid");
    db.insert(std::slice::from_ref(&item), &[])
        .await
        .expect("insert");
    let arr = uuid::Uuid::now_v7();
    let id = item.id;
    let cleanup = |db: Db| tokio::spawn(async move { db.delete_unowned(id).await });
    let pause = std::time::Duration::from_millis(200);
    let deleted = if url.starts_with("sqlite:") {
        let raw = sqlx::SqlitePool::connect(url).await.expect("open");
        let mut tx = raw.begin().await.expect("begin");
        sqlx::query(RECORD)
            .bind(arr)
            .bind(id.0)
            .bind(Some(1_i64))
            .bind("/tv/adopted.mkv")
            .bind(None::<uuid::Uuid>)
            .execute(&mut *tx)
            .await
            .expect("record");
        let deleted = cleanup(db.clone());
        tokio::time::sleep(pause).await;
        tx.commit().await.expect("commit");
        let deleted = deleted.await.expect("join");
        raw.close().await;
        deleted
    } else {
        let raw = sqlx::PgPool::connect(url).await.expect("open");
        let mut tx = raw.begin().await.expect("begin");
        sqlx::query(RECORD)
            .bind(arr)
            .bind(id.0)
            .bind(Some(1_i64))
            .bind("/tv/adopted.mkv")
            .bind(None::<uuid::Uuid>)
            .execute(&mut *tx)
            .await
            .expect("record");
        let deleted = cleanup(db.clone());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = current_database() \
             AND wait_event_type = 'Lock' \
             AND query LIKE '%WHERE id IN (SELECT id FROM sub) ORDER BY id FOR UPDATE'",
        )
        .fetch_one(&raw)
        .await
        .expect("query")
            == 0
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "cleanup never waited on the item lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tx.commit().await.expect("commit");
        let deleted = deleted.await.expect("join");
        raw.close().await;
        deleted
    };
    assert!(
        !matches!(deleted, Ok(true)),
        "cleanup deleted an adopted item: {deleted:?}"
    );
    assert!(db.item(id).await.expect("query").is_some());
    assert_eq!(db.owner_instances(id).await.expect("query"), [arr]);
}

/// The cleanup never waits on a busy file or folder row: it leaves the file for the next
/// run. A pending history insert on the download folder keeps the file; once rolled back,
/// the file goes. A delete holding the last file of a job and then removing the emptied job
/// folder does not deadlock with it. Needs `INFINIDYSK_TEST_POSTGRES_URL`.
#[tokio::test]
async fn postgres_unlinked_deletes_skip_busy_rows() {
    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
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
    let raw = sqlx::PgPool::connect(&url).await.expect("connect raw");
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let cat = Item::child(&content, "race", ItemKind::Directory).expect("valid");
    db.insert(std::slice::from_ref(&cat), &[])
        .await
        .expect("insert");

    for commit in [true, false] {
        // The file sits one folder below the download folder history names.
        let job = Item::child(&cat, &format!("job-{commit}"), ItemKind::Directory).expect("valid");
        let sub = Item::child(&job, "sub", ItemKind::Directory).expect("valid");
        let file = Item::child(&sub, "a.mkv", ItemKind::NzbFile).expect("valid");
        let keep = Item::child(&sub, "b.mkv", ItemKind::NzbFile).expect("valid");
        db.insert(&[job.clone(), sub, file.clone(), keep], &[])
            .await
            .expect("insert");
        let before = infinidysk_db::now_ms() + 1;
        db.note_unlinked(&[file.id], &[file.id], before, 0)
            .await
            .expect("note");

        let mut a = raw.begin().await.expect("begin");
        sqlx::query(
            "INSERT INTO history (id, created_at, file_name, job_name, category, status, \
             total_bytes, download_seconds, download_dir) \
             VALUES ($1, 1, 'job.nzb', 'job', 'race', 1, 1, 1, $2)",
        )
        .bind(JobId::new().0)
        .bind(job.id.0)
        .execute(&mut *a)
        .await
        .expect("history");
        let deleted = tokio::time::timeout(WAIT, db.delete_unlinked(file.id, before, before))
            .await
            .expect("the cleanup does not wait on the history")
            .expect("delete");
        assert!(!deleted, "commit={commit}: pending history keeps the file");

        if commit {
            a.commit().await.expect("commit");
        } else {
            a.rollback().await.expect("rollback");
        }
        let deleted = db
            .delete_unlinked(file.id, before, before)
            .await
            .expect("delete");
        assert_eq!(deleted, !commit, "commit={commit}");
        assert_eq!(
            db.item(file.id).await.expect("query").is_some(),
            commit,
            "commit={commit}"
        );
    }

    // Another delete holds the last file of a job and then removes the job folder it
    // empties. A cleanup that locked the folder and waited on the file would deadlock it.
    let job = Item::child(&cat, "job-last", ItemKind::Directory).expect("valid");
    let file = Item::child(&job, "only.mkv", ItemKind::NzbFile).expect("valid");
    db.insert(&[job.clone(), file.clone()], &[])
        .await
        .expect("insert");
    let before = infinidysk_db::now_ms() + 1;
    db.note_unlinked(&[file.id], &[file.id], before, 0)
        .await
        .expect("note");
    let mut a = raw.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM items WHERE id = $1 FOR UPDATE")
        .bind(file.id.0)
        .execute(&mut *a)
        .await
        .expect("lock file");
    let deleted = tokio::time::timeout(WAIT, db.delete_unlinked(file.id, before, before))
        .await
        .expect("the cleanup does not wait on the file")
        .expect("delete");
    assert!(!deleted, "a busy file stays for the next run");
    sqlx::query("DELETE FROM items WHERE id = $1")
        .bind(job.id.0)
        .execute(&mut *a)
        .await
        .expect("the other delete removes the job folder");
    a.commit().await.expect("commit");
    assert!(db.item(job.id).await.expect("query").is_none());

    raw.close().await;
    db.close().await;
    let drop = sqlx::AssertSqlSafe(format!("DROP DATABASE {name}"));
    sqlx::query(drop).execute(&admin).await.expect("drop");
}

/// Runs `op` while another connection holds an uncommitted write, then commits it.
/// A cleanup that reads in a deferred transaction fails here with code 517.
async fn under_contention<T: Send + 'static>(
    url: &str,
    op: impl Future<Output = Result<T, infinidysk_db::Error>> + Send + 'static,
) -> T {
    let raw = sqlx::SqlitePool::connect(url).await.expect("open");
    sqlx::query("CREATE TABLE IF NOT EXISTS contention (x INTEGER)")
        .execute(&raw)
        .await
        .expect("create");
    let mut tx = raw.begin().await.expect("begin");
    sqlx::query("INSERT INTO contention VALUES (1)")
        .execute(&mut *tx)
        .await
        .expect("write");
    let op = tokio::spawn(op);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    tx.commit().await.expect("commit");
    let out = op
        .await
        .expect("join")
        .expect("cleanup survives the other writer");
    raw.close().await;
    out
}

#[tokio::test]
async fn cleanup_survives_a_concurrent_sqlite_writer() {
    let path = temp_sqlite();
    let url = format!("sqlite:{}", path.display());
    let db = Db::connect(&url).await.expect("connect");
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let cat = Item::child(&content, "contention", ItemKind::Directory).expect("valid");
    let job = Item::child(&cat, "job", ItemKind::Directory).expect("valid");
    let file = Item::child(&job, "a.mkv", ItemKind::NzbFile).expect("valid");
    let folder = Item::child(&cat, "nofiles", ItemKind::Directory).expect("valid");
    let unowned = Item::child(&content, "unowned.mkv", ItemKind::NzbFile).expect("valid");
    let empty = Item::child(&cat, "empty", ItemKind::Directory).expect("valid");
    db.insert(
        &[
            cat,
            job,
            file.clone(),
            folder.clone(),
            unowned.clone(),
            empty,
        ],
        &[],
    )
    .await
    .expect("insert");
    let before = infinidysk_db::now_ms() + 1;
    db.note_unlinked(&[file.id], &[file.id], before, 0)
        .await
        .expect("note");

    let d = db.clone();
    assert!(under_contention(&url, async move { d.delete_unowned(unowned.id).await }).await);
    let d = db.clone();
    assert!(under_contention(&url, async move { d.delete_without_files(folder.id).await }).await);
    let d = db.clone();
    assert!(
        under_contention(&url, async move {
            d.delete_unlinked(file.id, before, before).await
        })
        .await
    );
    let d = db.clone();
    assert!(under_contention(&url, async move { d.delete_empty_dirs(before).await }).await >= 1);

    db.close().await;
    remove_set(&path);
}

/// A removal that fails after its history row went keeps both the folder and the row.
#[tokio::test]
async fn unread_delete_is_atomic() {
    let path = temp_sqlite();
    let url = format!("sqlite:{}", path.display());
    let db = Db::connect(&url).await.expect("connect");
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let cat = Item::child(&content, "Unread", ItemKind::Directory).expect("valid");
    db.insert(std::slice::from_ref(&cat), &[])
        .await
        .expect("insert");
    let items = unread_tree(&cat, "job", 10, false);
    let job = JobId::new();
    db.add_history(
        &unread_entry(job, items[0].id, JobStatus::Completed, 20),
        &items,
        &[],
    )
    .await
    .expect("history");
    let raw = sqlx::SqlitePool::connect(&url).await.expect("open");
    sqlx::query(
        "CREATE TRIGGER failing BEFORE DELETE ON items WHEN OLD.name = 'job' \
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&raw)
    .await
    .expect("trigger");
    raw.close().await;

    let root = db
        .unread_roots(1_000)
        .await
        .expect("query")
        .into_iter()
        .find(|r| r.dir == items[0].id)
        .expect("listed");
    let members = db.unread_members(&root).await.expect("query");
    let error = db
        .delete_unread_download(&root, &members, 1_000)
        .await
        .expect_err("the folder delete fails");
    assert!(
        error.to_string().contains("injected"),
        "failed at the folder delete, not before it: {error}"
    );
    assert!(db.item(items[0].id).await.expect("query").is_some());
    assert!(db.item(items[1].id).await.expect("query").is_some());
    assert_eq!(
        db.history_entry(job)
            .await
            .expect("query")
            .map(|h| h.status),
        Some(JobStatus::Completed)
    );
    db.close().await;
    remove_set(&path);
}

#[tokio::test]
async fn unread_members_counts_arr_link_holds_as_owned() {
    let db = Db::connect("sqlite::memory:").await.expect("connect");
    let content = db
        .item_by_path("/content")
        .await
        .expect("query")
        .expect("seeded");
    let cat = Item::child(&content, "tv", ItemKind::Directory).expect("valid");
    db.insert(std::slice::from_ref(&cat), &[])
        .await
        .expect("insert");
    let items = unread_tree(&cat, "job", 10, false);
    let job = JobId::new();
    db.add_history(
        &unread_entry(job, items[0].id, JobStatus::Completed, 20),
        &items,
        &[],
    )
    .await
    .expect("history");

    let primary = uuid::Uuid::now_v7();
    let secondary = uuid::Uuid::now_v7();
    db.record_owner(primary, items[1].id, Some(1), "/tv/a.mkv", Some(job))
        .await
        .expect("record primary owner");
    assert!(
        !db.record_link_owner(secondary, &items[1], Some(2), "/data/a.mkv", None)
            .await
            .expect("record hold"),
        "a link from a second instance creates a hold while the primary owns the download"
    );
    db.forget_owners(primary, &infinidysk_db::OwnedFile::Path("/tv/a.mkv".into()))
        .await
        .expect("forget primary owner");

    let root = db
        .unread_roots(1_000)
        .await
        .expect("query")
        .into_iter()
        .find(|r| r.dir == items[0].id)
        .expect("listed");
    let members = db.unread_members(&root).await.expect("query");
    let file = members
        .iter()
        .find(|m| m.id == items[1].id)
        .expect("file member");
    assert!(file.owned, "arr_link_holds must protect unread downloads");
}
