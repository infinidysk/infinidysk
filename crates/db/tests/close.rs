#![allow(clippy::unwrap_used)] // Assertions in test helpers.

//! Closing a SQLite database: no connection is still open when `Db::close` or a failed
//! `Db::connect` returns. SQLite removes the WAL file when the last connection closes, so
//! a WAL file that remains means a connection is still open.

use infinidysk_core::ItemId;
use infinidysk_db::{Db, Error};
use sqlx::{Connection as _, SqliteConnection};
use std::path::{Path, PathBuf};

fn dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("infinidysk-db-close-{}", ItemId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn url(dir: &Path) -> String {
    format!("sqlite:{}", dir.join("db.sqlite").display())
}

fn wal(dir: &Path) -> PathBuf {
    dir.join("db.sqlite-wal")
}

#[tokio::test]
async fn close_waits_for_connections_whose_callers_stopped() {
    let dir = dir();
    for round in 0..40 {
        let db = Db::connect(&url(&dir)).await.unwrap();
        // Each task needs its own connection, so the pool opens more.
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let db = db.clone();
                tokio::spawn(async move { db.ping().await })
            })
            .collect();
        // Stop the callers at a different point of the connect each round.
        for _ in 0..round % 8 {
            tokio::task::yield_now().await;
        }
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        db.close().await;
        assert!(!wal(&dir).exists(), "round {round}: a connection is open");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_failed_connect_leaves_no_connection_open() {
    let dir = dir();
    Db::connect(&url(&dir)).await.unwrap().close().await;
    let mut raw = SqliteConnection::connect(&url(&dir)).await.unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         SELECT max(version) + 1, 'future', 1, x'00', 0 FROM _sqlx_migrations",
    )
    .execute(&mut raw)
    .await
    .unwrap();
    raw.close().await.unwrap();
    assert!(!wal(&dir).exists());

    for round in 0..40 {
        let failed = Db::connect(&url(&dir)).await.unwrap_err();
        assert!(matches!(failed, Error::OtherSchema(_)), "{failed}");
        assert!(!wal(&dir).exists(), "round {round}: a connection is open");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
