//! Folds the names of rows written before the folded columns existed (migration 13),
//! in Rust with [`fold`], never with SQL `LOWER`.

use infinidysk_core::name::fold;
use sqlx::{PgPool, SqlitePool};
use uuid::Uuid;

use crate::{Error, Pool};

/// Rows folded per transaction.
const BATCH: i64 = 1000;

/// A table whose names get a folded copy.
struct Table {
    /// `id` and the one or two names to fold of at most `$1` rows not yet folded.
    select: &'static str,
    /// Sets the folded names from `$2` (and `$3`) on row `$1`.
    sqlite: &'static str,
    /// Sets the folded names from arrays `$2` (and `$3`) on the rows in array `$1`.
    postgres: &'static str,
}

const TABLES: &[Table] = &[
    Table {
        select: "SELECT id, name, path FROM items WHERE name_folded IS NULL LIMIT $1",
        sqlite: "UPDATE items SET name_folded = $2, path_folded = $3 WHERE id = $1",
        postgres: "UPDATE items SET name_folded = v.a, path_folded = v.b \
                   FROM UNNEST($1::uuid[], $2::text[], $3::text[]) AS v (id, a, b) \
                   WHERE items.id = v.id",
    },
    Table {
        select: "SELECT id, job_name, file_name FROM history \
                 WHERE job_name_folded IS NULL LIMIT $1",
        sqlite: "UPDATE history SET job_name_folded = $2, file_name_folded = $3 WHERE id = $1",
        postgres: "UPDATE history SET job_name_folded = v.a, file_name_folded = v.b \
                   FROM UNNEST($1::uuid[], $2::text[], $3::text[]) AS v (id, a, b) \
                   WHERE history.id = v.id",
    },
    Table {
        select: "SELECT id, path, CAST(NULL AS TEXT) FROM health_checks \
                 WHERE path_folded IS NULL LIMIT $1",
        sqlite: "UPDATE health_checks SET path_folded = $2 WHERE id = $1",
        postgres: "UPDATE health_checks SET path_folded = v.a \
                   FROM UNNEST($1::uuid[], $2::text[]) AS v (id, a) \
                   WHERE health_checks.id = v.id",
    },
];

type Row = (Uuid, String, Option<String>);

/// Folds every row not yet folded. Each start checks through a partial index that is
/// empty once this has run, so it costs nothing after the first.
pub(crate) async fn backfill(pool: &Pool) -> Result<(), Error> {
    for table in TABLES {
        loop {
            let rows: Vec<Row> = match pool {
                Pool::Sqlite(pool) => {
                    sqlx::query_as(table.select)
                        .bind(BATCH)
                        .fetch_all(pool)
                        .await?
                }
                Pool::Postgres(pool) => {
                    sqlx::query_as(table.select)
                        .bind(BATCH)
                        .fetch_all(pool)
                        .await?
                }
            };
            if rows.is_empty() {
                break;
            }
            match pool {
                Pool::Sqlite(pool) => sqlite(pool, table, &rows).await?,
                Pool::Postgres(pool) => postgres(pool, table, &rows).await?,
            }
        }
    }
    Ok(())
}

async fn sqlite(pool: &SqlitePool, table: &Table, rows: &[Row]) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    for (id, a, b) in rows {
        let mut query = sqlx::query(table.sqlite).bind(id).bind(fold(a));
        if let Some(b) = b {
            query = query.bind(fold(b));
        }
        query.execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn postgres(pool: &PgPool, table: &Table, rows: &[Row]) -> Result<(), Error> {
    let ids: Vec<Uuid> = rows.iter().map(|(id, _, _)| *id).collect();
    let a: Vec<String> = rows.iter().map(|(_, a, _)| fold(a)).collect();
    let b: Vec<String> = rows
        .iter()
        .filter_map(|(_, _, b)| b.as_deref().map(fold))
        .collect();
    let mut query = sqlx::query(table.postgres).bind(ids).bind(a);
    if !b.is_empty() {
        query = query.bind(b);
    }
    query.execute(pool).await?;
    Ok(())
}
