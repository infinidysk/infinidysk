//! An older build refuses the torrent schema instead of serving a library it cannot read.

use super::{Kind, completed, fixtures, torrent};
use infinidysk_core::ItemId;
use infinidysk_db::{Db, check_file};
use sqlx::migrate::{MigrateError, Migrator};
use std::borrow::Cow;
use uuid::Uuid;

/// The migrations of the last build without torrents.
fn older(known: &Migrator) -> Migrator {
    let migrations: Vec<_> = known.iter().filter(|m| m.version < 31).cloned().collect();
    assert_eq!(migrations.len(), 30);
    Migrator {
        migrations: Cow::Owned(migrations),
        ..Migrator::DEFAULT
    }
}

#[tokio::test]
async fn an_older_build_refuses_the_new_schema() {
    for f in fixtures().await {
        let refused = match &f.kind {
            Kind::Sqlite(_) => {
                let pool = sqlx::SqlitePool::connect(&f.url).await.expect("open");
                let refused = older(&sqlx::migrate!("./migrations/sqlite"))
                    .run(&pool)
                    .await;
                pool.close().await;
                refused
            }
            Kind::Postgres { .. } => {
                let pool = sqlx::PgPool::connect(&f.url).await.expect("open");
                let refused = older(&sqlx::migrate!("./migrations/postgres"))
                    .run(&pool)
                    .await;
                pool.close().await;
                refused
            }
        };
        assert!(
            matches!(refused, Err(MigrateError::VersionMissing(31))),
            "{refused:?}"
        );
        f.close().await;
    }
}

/// A database of the older build opens here with its library as it was.
#[tokio::test]
async fn an_older_database_upgrades_in_place() {
    let path = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
    let url = format!("sqlite:{}", path.display());
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await
    .expect("open");
    older(&sqlx::migrate!("./migrations/sqlite"))
        .run(&pool)
        .await
        .expect("migrate");
    pool.close().await;
    let before = check_file(&path, || false).await.expect("check");
    assert_eq!(
        (before.schema_version, before.failure()),
        (30, None),
        "an old backup"
    );
    let db = Db::connect(&url).await.expect("upgrade");
    assert!(db.is_fresh().await.expect("query"));
    db.close().await;
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[tokio::test]
async fn a_backup_brings_jobs_and_files_back() {
    for f in fixtures().await {
        if !matches!(f.kind, Kind::Sqlite(_)) {
            f.close().await;
            continue;
        }
        let db = &f.db;
        let client = Uuid::now_v7();
        let (done, out) = completed(
            db,
            &torrent(Some(client), Uuid::now_v7(), 1, 100),
            "Pack",
            &["a.mkv", "b.mkv"],
        )
        .await;
        db.delete_item(out.hosted()[0]).await.expect("delete");
        let copy = std::env::temp_dir().join(format!("infinidysk-db-{}.sqlite", ItemId::new()));
        db.backup_into(&copy, || false).await.expect("backup");
        assert_eq!(
            check_file(&copy, || false).await.expect("check").failure(),
            None
        );
        // What happens after the backup is not in it.
        db.delete_item(out.dir().id).await.expect("delete");

        let restored = Db::connect(&format!("sqlite:{}", copy.display()))
            .await
            .expect("restore");
        assert_eq!(
            restored.client_torrents(client).await.expect("query"),
            std::slice::from_ref(&done)
        );
        let files = restored.torrent_job_files(done.id).await.expect("query");
        assert_eq!(
            files.iter().map(|f| f.item).collect::<Vec<_>>(),
            out.hosted()[1..]
        );
        assert_eq!(
            restored
                .torrent_reservation(done.id)
                .await
                .expect("query")
                .as_deref(),
            Some(&b"plan"[..])
        );
        assert_eq!(
            restored
                .torrent_source(done.id)
                .await
                .expect("query")
                .as_deref(),
            Some(&b"source"[..])
        );
        assert_eq!(
            restored.retired_hosted_items().await.expect("query"),
            [out.hosted()[0]]
        );
        // The trigger came along.
        restored.delete_item(out.hosted()[1]).await.expect("delete");
        assert_eq!(
            restored.retired_hosted_items().await.expect("query").len(),
            2
        );
        restored.close().await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", copy.display()));
        }
        f.close().await;
    }
}
