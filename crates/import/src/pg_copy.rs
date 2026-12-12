//! Shared PostgreSQL-to-SQLite table staging copier used by both the C# 1.x and altmount
//! importers. Copies a consistent `REPEATABLE READ, READ ONLY` snapshot of selected tables
//! into a private (`0o600`) SQLite file so downstream SQLite readers work identically.

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::TryStreamExt as _;
use sqlx::postgres::{PgArguments, PgConnection};
use sqlx::query::Query;
use sqlx::sqlite::{SqliteArguments, SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous};
use sqlx::{AssertSqlSafe, ConnectOptions as _, Connection as _, Postgres, Row as _, Sqlite};

use crate::{Progress, Stage};

const PROGRESS_ROWS: u64 = 1000;
/// Copied text between progress reports, so large NZB rows still give a heartbeat.
const PROGRESS_BYTES: usize = 16_000_000;
/// Longest gap between progress reports while rows arrive, well below the stall
/// watchdog, so a slow source that stays under both limits above still gives a heartbeat.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

/// The relation an unqualified name resolves to through `search_path`, fully qualified.
const RELATION: &str = "SELECT quote_ident(n.nspname) || '.' || quote_ident(c.relname) \
                        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                        WHERE c.oid = to_regclass(quote_ident($1))";
const COLUMNS: &str = "SELECT a.attname::text, format_type(a.atttypid, NULL) \
                       FROM pg_attribute a WHERE a.attrelid = to_regclass(quote_ident($1)) \
                       AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum";
/// The planner's row estimate for a table: instant, where `count(*)` scans the whole
/// table and can outlast the stall watchdog. 0 when never analyzed; progress then
/// grows the total with the rows copied.
const ESTIMATE: &str = "SELECT greatest(c.reltuples, 0)::bigint FROM pg_class c \
                        WHERE c.oid = to_regclass(quote_ident($1))";

pub(crate) enum CopyError {
    MissingTable(&'static str),
    Db(sqlx::Error),
    Stage(io::Error),
}

impl From<sqlx::Error> for CopyError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

pub(crate) struct CopyOptions<'a> {
    pub tables: &'a [&'static str],
    /// Upper-case PostgreSQL `uuid` values when copying (matches EF Core's SQLite format).
    pub uuid_uppercase: bool,
    pub log_label: &'static str,
}

/// How a column is read from PostgreSQL and stored in the SQLite copy.
#[derive(Clone, Copy)]
enum Kind {
    Int,
    Text,
}

fn column(name: &str, data_type: &str, uuid_uppercase: bool) -> (String, &'static str, Kind) {
    let c = ident(name);
    match data_type {
        "uuid" if uuid_uppercase => (format!("upper({c}::text)"), "TEXT", Kind::Text),
        "boolean" => (format!("{c}::int::int8"), "INTEGER", Kind::Int),
        "smallint" | "integer" | "bigint" => (format!("{c}::int8"), "INTEGER", Kind::Int),
        // `timestamp` / `timestamptz` / `uuid`: with sqlx's `DateStyle=ISO`, `::text` is ISO-8601.
        _ => (format!("{c}::text"), "TEXT", Kind::Text),
    }
}

/// A quoted identifier, `"` doubled. Names come only from caller table lists and `pg_attribute`.
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn dynamic_pg(sql: String) -> Query<'static, Postgres, PgArguments> {
    sqlx::query(AssertSqlSafe(sql)).persistent(false)
}

fn dynamic_sqlite(sql: Arc<str>) -> Query<'static, Sqlite, SqliteArguments> {
    sqlx::query(AssertSqlSafe(sql))
}

struct Table {
    name: &'static str,
    relation: String,
    columns: Vec<(String, String)>,
}

/// Removes a partial `.tmp` file if the copy returns an error or is cancelled.
struct CleanTmp(Option<PathBuf>);

impl Drop for CleanTmp {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Copies `options.tables` from an open PostgreSQL connection (already inside a
/// `REPEATABLE READ, READ ONLY` transaction) into `dest` via atomic rename from `tmp`.
pub(crate) async fn copy_tables_to_sqlite(
    pg: &mut PgConnection,
    dest: &Path,
    tmp: &Path,
    options: CopyOptions<'_>,
    progress: &(dyn Fn(Progress) + Sync),
) -> Result<u64, CopyError> {
    let mut tables = Vec::with_capacity(options.tables.len());
    let mut total: u64 = 0;
    for &name in options.tables {
        progress(Progress::counting(Stage::Copying));
        let relation: Option<String> = sqlx::query_scalar(RELATION)
            .bind(name)
            .fetch_optional(&mut *pg)
            .await?;
        let relation = relation.ok_or(CopyError::MissingTable(name))?;
        let columns: Vec<(String, String)> = sqlx::query_as(COLUMNS)
            .bind(name)
            .fetch_all(&mut *pg)
            .await?;
        let rows: i64 = sqlx::query_scalar(ESTIMATE)
            .bind(name)
            .fetch_one(&mut *pg)
            .await?;
        total += u64::try_from(rows).unwrap_or_default();
        tables.push(Table {
            name,
            relation,
            columns,
        });
    }
    progress(Progress::at(Stage::Copying, 0, total));

    remove_if_present(tmp).map_err(CopyError::Stage)?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(tmp)
        .map_err(CopyError::Stage)?;
    let mut cleanup = CleanTmp(Some(tmp.to_owned()));

    let mut copy = SqliteConnectOptions::new()
        .filename(tmp)
        .journal_mode(SqliteJournalMode::Off)
        .synchronous(SqliteSynchronous::Off)
        .connect()
        .await?;
    sqlx::raw_sql("BEGIN").execute(&mut copy).await?;

    let mut done: u64 = 0;
    let mut bytes: usize = 0;
    let mut reported = Instant::now();
    for table in &tables {
        let mapped: Vec<_> = table
            .columns
            .iter()
            .map(|(name, data_type)| (name, column(name, data_type, options.uuid_uppercase)))
            .collect();
        let definition = mapped
            .iter()
            .map(|(name, (_, sqlite_type, _))| format!("{} {sqlite_type}", ident(name)))
            .collect::<Vec<_>>()
            .join(", ");
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE TABLE {} ({definition})",
            ident(table.name)
        )))
        .execute(&mut copy)
        .await?;
        let placeholders = (1..=mapped.len())
            .map(|i| format!("${i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let insert: Arc<str> =
            format!("INSERT INTO {} VALUES ({placeholders})", ident(table.name)).into();
        let kinds: Vec<Kind> = mapped.iter().map(|(_, (_, _, kind))| *kind).collect();
        let select = mapped
            .iter()
            .map(|(_, (expr, _, _))| expr.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let select = dynamic_pg(format!("SELECT {select} FROM {}", table.relation));
        let mut rows = select.fetch(&mut *pg);
        while let Some(row) = rows.try_next().await? {
            let mut insert = dynamic_sqlite(Arc::clone(&insert));
            for (i, kind) in kinds.iter().enumerate() {
                insert = match kind {
                    Kind::Int => insert.bind(row.try_get::<Option<i64>, _>(i)?),
                    Kind::Text => {
                        let text: Option<String> = row.try_get(i)?;
                        bytes += text.as_ref().map_or(0, String::len);
                        insert.bind(text)
                    }
                };
            }
            insert.execute(&mut copy).await?;
            done += 1;
            if done.is_multiple_of(PROGRESS_ROWS)
                || bytes >= PROGRESS_BYTES
                || reported.elapsed() >= PROGRESS_INTERVAL
            {
                bytes = 0;
                reported = Instant::now();
                progress(Progress::at(Stage::Copying, done, total.max(done)));
            }
        }
    }

    sqlx::raw_sql("COMMIT").execute(&mut copy).await?;
    copy.close().await?;
    std::fs::rename(tmp, dest).map_err(CopyError::Stage)?;
    cleanup.0 = None;
    progress(Progress::at(Stage::Copying, done, total.max(done)));
    tracing::info!(rows = done, "{}", options.log_label);
    Ok(done)
}

/// Deletes `path` if it exists; ignores `NotFound`.
pub(crate) fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
