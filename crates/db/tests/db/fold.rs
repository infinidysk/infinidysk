use crate::history::history_ids;
use crate::{remove_set, temp_sqlite};
use infinidysk_core::{ItemId, ItemKind, JobId};
use infinidysk_db::{
    Db, FileQuery, HealthCheck, HealthFilter, HealthResult, HistoryEntry, HistoryQuery, Item,
    JobStatus, Repair,
};

/// A job folder, a file in it, its health check and its history entry, all named with
/// upper-case letters beyond ASCII.
pub(super) struct UnicodeNames {
    category: ItemId,
    file: ItemId,
    job: JobId,
}

pub(super) async fn unicode_names(db: &Db) -> UnicodeNames {
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let category = Item::child(&content, "fold", ItemKind::Directory).expect("valid");
    let dir = Item::child(&category, "Été Über", ItemKind::Directory).expect("valid");
    let file = Item::child(&dir, "ÉPISODE.mkv", ItemKind::NzbFile).expect("valid");
    db.insert(&[category.clone(), dir.clone(), file.clone()], &[])
        .await
        .expect("insert");
    db.record_health_check(&HealthCheck {
        created_at: 9,
        item_id: file.id,
        path: file.path.clone(),
        result: HealthResult::Healthy,
        repair: Repair::None,
        message: None,
    })
    .await
    .expect("record");
    let job = JobId::new();
    db.add_history(
        &HistoryEntry {
            id: job,
            created_at: 9,
            file_name: "ÜBERSICHT.nzb".into(),
            job_name: "Été Über".into(),
            category: "fold".into(),
            status: JobStatus::Completed,
            total_bytes: 1,
            download_seconds: 1,
            fail_message: None,
            download_dir: Some(dir.id),
            nzb_blob: None,
            storage: None,
        },
        &[],
        &[],
    )
    .await
    .expect("history");
    UnicodeNames {
        category: category.id,
        file: file.id,
        job,
    }
}

/// Searches find non-ASCII names whatever the case of the query, and a sibling that
/// differs only in case is taken, the same on both backends.
pub(super) async fn unicode_names_match(db: &Db, names: &UnicodeNames) {
    for name in ["Été Über", "été über", "ÉTÉ ÜBER"] {
        assert!(
            db.has_child_named(names.category, name)
                .await
                .expect("query"),
            "{name}"
        );
    }
    assert!(
        !db.has_child_named(names.category, "Ete Uber")
            .await
            .expect("query")
    );
    assert!(
        !db.has_child_named(ItemId::CONTENT, "été über")
            .await
            .expect("query"),
        "only siblings count"
    );
    for search in ["ÉPISODE", "épisode", "ÉTÉ ÜB"] {
        let (rows, total) = db
            .files(&FileQuery {
                search: Some(search),
                files_only: true,
                limit: 10,
                ..FileQuery::default()
            })
            .await
            .expect("query");
        let ids: Vec<ItemId> = rows.into_iter().map(|r| r.item.id).collect();
        assert_eq!((ids, total), (vec![names.file], 1), "{search}");
    }
    for search in ["ÉPISODE", "épisode"] {
        let filter = HealthFilter {
            search: Some(search),
            result: None,
        };
        let checks = db.health_checks(filter, 10).await.expect("query");
        let ids: Vec<ItemId> = checks.into_iter().map(|(c, _)| c.item_id).collect();
        assert_eq!(ids, [names.file], "{search}");
    }
    for search in ["ÉTÉ", "été über", "übersicht"] {
        let q = HistoryQuery {
            search: Some(search),
            ..HistoryQuery::default()
        };
        assert_eq!(history_ids(db, q).await, (vec![names.job], 1), "{search}");
    }
}

/// Rows written before the folded columns existed are folded in Rust when the migration
/// adds them, so searches and sibling checks find them too.
#[tokio::test]
async fn names_written_before_the_folded_columns_are_folded_on_upgrade() {
    let path = temp_sqlite();
    let url = format!("sqlite:{}", path.display());
    let db = Db::connect(&url).await.expect("connect");
    let names = unicode_names(&db).await;
    db.close().await;
    let pool = sqlx::SqlitePool::connect(&url).await.expect("open");
    sqlx::raw_sql(
        "DROP TRIGGER items_retire_hosted; DROP TABLE torrent_files; DROP TABLE torrent_sources; \
         DROP TABLE torrent_jobs; DROP TABLE torrent_manifests; DROP TABLE debrid_accounts; \
         DROP TABLE retired_hosted_items; DROP TABLE replacement_holds; \
         DROP TABLE repair_bucket_history; DROP TABLE arr_link_holds; \
         DROP TABLE repair_bucket_inventory; DROP TABLE repair_bucket_recovery; DROP TABLE repair_bucket_sets; \
         DROP TABLE repair_patch_copies; DROP TABLE repair_bucket; \
         DROP TABLE cache_pins; DROP TABLE legacy_job_ids; DROP TABLE legacy_paths; DROP TABLE replacement_reports; DROP TABLE replacement_imports; DROP TABLE replacement_results; DROP TABLE replacement_media; DROP TABLE replacement_attempts; DROP TABLE unlinked_files; \
         DROP INDEX items_health_work; \
         DROP INDEX items_parent_folded; DROP INDEX items_unfolded; \
         DROP INDEX history_unfolded; DROP INDEX health_checks_unfolded; \
         ALTER TABLE items DROP COLUMN name_folded; ALTER TABLE items DROP COLUMN path_folded; \
         ALTER TABLE history DROP COLUMN job_name_folded; \
         ALTER TABLE history DROP COLUMN file_name_folded; \
         ALTER TABLE health_checks DROP COLUMN path_folded; \
         ALTER TABLE items DROP COLUMN blocklist_arr; \
         ALTER TABLE items DROP COLUMN blocklist_since; \
         ALTER TABLE items DROP COLUMN reset_repair_request; \
         ALTER TABLE items DROP COLUMN repair_request; \
         ALTER TABLE items DROP COLUMN last_read_at; \
         DROP INDEX items_user_action; \
         ALTER TABLE items DROP COLUMN user_action; \
         ALTER TABLE items DROP COLUMN user_action_at; \
         ALTER TABLE items DROP COLUMN unread_consent; \
         ALTER TABLE queue DROP COLUMN unread_consent; \
         ALTER TABLE queue DROP COLUMN waiting_par2_job; \
         ALTER TABLE search_reservations DROP COLUMN reservation_id; \
         DELETE FROM _sqlx_migrations WHERE version >= 13;",
    )
    .execute(&pool)
    .await
    .expect("old schema");
    pool.close().await;
    let db = Db::connect(&url).await.expect("upgrade");
    unicode_names_match(&db, &names).await;
    db.close().await;
    remove_set(&path);
}
