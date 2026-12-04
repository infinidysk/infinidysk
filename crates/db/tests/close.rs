#![allow(clippy::unwrap_used)] // Assertions in test helpers.

//! Closing a SQLite database: no connection is still open when `Db::close` or a failed
//! `Db::connect` returns.

use infinidysk_core::ItemId;
use infinidysk_db::{Db, Error};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection as _, SqliteConnection};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::time::Duration;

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

/// Whether no other connection has the database open.
///
/// Leaving WAL mode needs the only connection to the database, and without a busy timeout
/// the probe does not wait for one. (The WAL file itself is no signal: connections that
/// close at the same moment can all leave it behind.) `Db::connect` turns WAL back on.
async fn none_open(dir: &Path) -> bool {
    let options = SqliteConnectOptions::from_str(&url(dir))
        .unwrap()
        .busy_timeout(Duration::ZERO);
    let mut probe = SqliteConnection::connect_with(&options).await.unwrap();
    let left = sqlx::query_scalar::<_, String>("PRAGMA journal_mode = DELETE")
        .fetch_one(&mut probe)
        .await;
    probe.close().await.unwrap();
    match left {
        Ok(mode) => mode == "delete",
        Err(sqlx::Error::Database(e)) if e.message().contains("locked") => false,
        Err(e) => panic!("{e}"),
    }
}

#[tokio::test]
async fn close_waits_for_connections_whose_callers_stopped() {
    let dir = dir();
    for round in 0..100 {
        let db = Db::connect(&url(&dir)).await.unwrap();
        // Durable writes retire their connections. Exercise cancellation while
        // subsequent queries compete for replacements.
        for _ in 0..10 {
            db.write_config_durable(&[("close-test", "1")], &[])
                .await
                .unwrap();
        }
        let tasks: Vec<_> = (0..16)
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
        assert!(none_open(&dir).await, "round {round}: a connection is open");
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
        assert!(none_open(&dir).await, "round {round}: a connection is open");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
