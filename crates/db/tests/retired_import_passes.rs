//! Migration 0015 retires the one-time passes that ran after an import from 1.x. It
//! replays here on databases in the state those passes left behind. `PostgreSQL` cases
//! need `INFINIDYSK_TEST_POSTGRES_URL`.

use std::fmt::Write as _;

use infinidysk_core::ItemId;
use infinidysk_db::Db;
use sqlx::{AssertSqlSafe, Connection as _, PgConnection, PgPool, SqliteConnection};

const STATE: (&str, &str) = ("upgrade.state", "\"done\"");
const REVIEW: &str = "maintenance.dead_links_review";
const RETIRED: [&str; 4] = [
    "upgrade.download_ids",
    "upgrade.unowned_kept",
    "upgrade.skipped_retried.4",
    "upgrade.skipped_retried.5",
];

/// Stores `rows` as the only config, marks 0015 as not run yet, and reopens `url` so it
/// runs; returns the config it leaves, sorted.
async fn replay(url: &str, rows: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut sql =
        String::from("DELETE FROM config; DELETE FROM _sqlx_migrations WHERE version = 15;");
    for (key, value) in rows {
        write!(
            sql,
            "INSERT INTO config (key, value) VALUES ('{key}', '{}');",
            value.replace('\'', "''")
        )
        .expect("writing to a String cannot fail");
    }
    let sql = AssertSqlSafe(sql);
    if url.starts_with("sqlite:") {
        let mut conn = SqliteConnection::connect(url)
            .await
            .expect("raw connection");
        sqlx::raw_sql(sql)
            .execute(&mut conn)
            .await
            .expect("test SQL");
        conn.close().await.expect("close");
    } else {
        let mut conn = PgConnection::connect(url).await.expect("raw connection");
        sqlx::raw_sql(sql)
            .execute(&mut conn)
            .await
            .expect("test SQL");
        conn.close().await.expect("close");
    }
    let db = Db::connect(url).await.expect("migrate");
    let mut config = db.config().await.expect("config");
    db.close().await;
    config.sort();
    config
}

fn value<'a>(config: &'a [(String, String)], key: &str) -> Option<&'a str> {
    config
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn health(config: &[(String, String)]) -> Option<serde_json::Value> {
    value(config, "health").map(|v| serde_json::from_str(v).expect("health JSON"))
}

async fn exercise(url: &str) {
    Db::connect(url).await.expect("create").close().await;

    // Never finished bringing back the files the import skipped (only an older pass ran):
    // remove dead links holds what it finds for review.
    let config = replay(
        url,
        &[
            STATE,
            ("upgrade.download_ids", "true"),
            ("upgrade.unowned_kept", "true"),
            ("upgrade.skipped_retried.4", "true"),
            ("health", r#"{"enabled":false}"#),
        ],
    )
    .await;
    assert_eq!(value(&config, REVIEW), Some("true"), "{config:?}");
    assert!(
        RETIRED.iter().all(|k| value(&config, k).is_none()),
        "{config:?}"
    );
    assert_eq!(
        health(&config),
        Some(serde_json::json!({ "enabled": false }))
    );
    assert_eq!(value(&config, STATE.0), Some(STATE.1));

    // Every pass finished and the import skipped nothing: only their keys go.
    let clean = ("upgrade.report", r#""Imported 2 directories, 3 files\n""#);
    let config = replay(
        url,
        &[
            STATE,
            clean,
            ("upgrade.download_ids", "true"),
            ("upgrade.unowned_kept", "true"),
            ("upgrade.skipped_retried.5", "true"),
        ],
    )
    .await;
    let mut expected = vec![
        (clean.0.to_owned(), clean.1.to_owned()),
        (STATE.0.to_owned(), STATE.1.to_owned()),
    ];
    expected.sort();
    assert_eq!(config, expected);

    // Imports write the retry key with their done state even when they skip files; the
    // saved report says they did, so remove dead links holds what it finds for review.
    let config = replay(
        url,
        &[
            STATE,
            (
                "upgrade.report",
                r#""Imported 2 directories, 3 files\nFiles not carried over: 1\n""#,
            ),
            ("upgrade.download_ids", "true"),
            ("upgrade.unowned_kept", "true"),
            ("upgrade.skipped_retried.5", "true"),
        ],
    )
    .await;
    assert_eq!(value(&config, REVIEW), Some("true"), "{config:?}");
    assert!(
        RETIRED.iter().all(|k| value(&config, k).is_none()),
        "{config:?}"
    );

    // Imported before broken unowned files were kept for review: they are now, and the
    // other health settings stay.
    let config = replay(url, &[STATE, ("health", r#"{"enabled":false}"#)]).await;
    assert_eq!(value(&config, REVIEW), Some("true"));
    assert_eq!(
        health(&config),
        Some(serde_json::json!({ "enabled": false, "unowned_action": "action_needed" }))
    );
    let config = replay(url, &[STATE]).await;
    assert_eq!(
        health(&config),
        Some(serde_json::json!({ "unowned_action": "action_needed" }))
    );

    // Not imported from 1.x, or an import still to finish: nothing changes.
    for state in [None, Some("\"failed\""), Some("\"importing\"")] {
        let mut rows = vec![("health", r#"{"enabled":false}"#)];
        rows.extend(state.map(|s| (STATE.0, s)));
        let mut expected: Vec<(String, String)> = rows
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        expected.sort();
        assert_eq!(replay(url, &rows).await, expected, "{state:?}");
    }
}

#[tokio::test]
async fn sqlite_retires_the_import_passes() {
    let path = std::env::temp_dir().join(format!("infinidysk-retired-{}.sqlite", ItemId::new()));
    exercise(&format!("sqlite:{}", path.display())).await;
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[tokio::test]
async fn postgres_retires_the_import_passes() {
    let Ok(admin_url) = std::env::var("INFINIDYSK_TEST_POSTGRES_URL") else {
        eprintln!("skipped: INFINIDYSK_TEST_POSTGRES_URL is not set");
        return;
    };
    let admin = PgPool::connect(&admin_url).await.expect("connect admin");
    let name = format!("infinidysk_retired_{}", ItemId::new().0.simple());
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .expect("create");
    let (base, _) = admin_url.rsplit_once('/').expect("url has a database path");
    exercise(&format!("{base}/{name}")).await;
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
        .execute(&admin)
        .await
        .expect("drop");
    admin.close().await;
}
