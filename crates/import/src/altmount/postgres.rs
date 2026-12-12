//! An altmount install on PostgreSQL: connects read-only using `database.dsn` from
//! `config.yaml` and copies the tables the importer reads into a private (`0o600`) SQLite
//! file inside infinidysk's own config folder (never writing to altmount's read-only mount).
//!
//! `database.dsn` is never logged or included in error messages because it holds credentials.

use std::fs::DirBuilder;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use std::str::FromStr as _;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use infinidysk_db::ConnectFailure;
use percent_encoding::percent_decode_str;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use sqlx::{ConnectOptions as _, Connection as _};
use uuid::Uuid;

use super::survey::{OLDEST_MIGRATION, Survey};
use super::{Error, SourceDb, TempDir};
use crate::pg_copy::{CopyError, CopyOptions, copy_tables_to_sqlite, remove_if_present};
use crate::{Progress, Stage};

/// The staged SQLite copy inside infinidysk's own `/config`, present only while an
/// altmount PostgreSQL import is running.
pub const STAGED: &str = "altmount-postgres-import.sqlite";
const STAGED_TMP: &str = "altmount-postgres-import.sqlite.tmp";

/// Tables read by the altmount importer.
const TABLES: [&str; 7] = [
    "goose_db_version",
    "users",
    "system_state",
    "system_stats",
    "import_history",
    "file_health",
    "import_queue",
];

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

fn parse_dsn(dsn: &str) -> Result<PgConnectOptions, Error> {
    let url = dsn.trim();
    if url.is_empty() {
        return Err(Error::PostgresDsn);
    }
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        let (url, root_cert) = filter_url_params(url)?;
        let opts = PgConnectOptions::from_str(&url).map_err(|_| Error::PostgresDsn)?;
        return Ok(apply_root_cert(opts, root_cert, env_root_cert().as_deref()));
    }
    // Untrimmed at the end: the last value may end in an escaped space.
    parse_libpq_kv(dsn)
}

/// URL query keys `SQLx` reads.
const URL_KEYS: [&str; 18] = [
    "sslmode",
    "ssl-mode",
    "sslrootcert",
    "ssl-root-cert",
    "ssl-ca",
    "sslcert",
    "ssl-cert",
    "sslkey",
    "ssl-key",
    "statement-cache-capacity",
    "host",
    "hostaddr",
    "port",
    "dbname",
    "user",
    "password",
    "application_name",
    "options",
];
/// `pgx` keys that do not apply to one read-only connection, dropped before parsing.
const IGNORED_KEYS: [&str; 3] = ["connect_timeout", "timezone", "TimeZone"];
const ROOT_CERT_KEYS: [&str; 3] = ["sslrootcert", "ssl-root-cert", "ssl-ca"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootCert {
    None,
    File,
    System,
}

/// The setting a URL query key names, so `SQLx`'s aliases (`ssl-mode`, `ssl-ca`, ...) and
/// `pgx`'s `database` count as one key when a URL repeats it.
fn canonical_url_key(key: &str) -> &str {
    match key {
        "ssl-mode" => "sslmode",
        "ssl-root-cert" | "ssl-ca" => "sslrootcert",
        "ssl-cert" => "sslcert",
        "ssl-key" => "sslkey",
        "database" => "dbname",
        other => other,
    }
}

/// Checks a `postgres://` URL's query keys before `SQLx` parses it. `SQLx` logs the key and
/// value of every query parameter it does not know (for example `sslpassword`), so an
/// unknown key fails here without naming it. A repeated key keeps its first value, as in
/// `pgx` (`SQLx` would apply the last one, so `sslmode=verify-full&sslmode=disable` would
/// connect in plaintext). Returns the URL without ignored `pgx` keys (and without
/// `sslrootcert=system`, which `pgx` maps to the system trust store + `verify-full` instead
/// of a literal filename) and the root setting the URL gives, `None` when it gives none.
fn filter_url_params(url: &str) -> Result<(String, Option<RootCert>), Error> {
    let (base, fragment) = url
        .split_once('#')
        .map_or((url, None), |(b, f)| (b, Some(f)));
    let Some((head, query)) = base.split_once('?') else {
        return Ok((url.to_owned(), None));
    };
    let mut kept: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut root_cert = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        // `SQLx` reads form-urlencoded names, so `application%5Fname` is `application_name`.
        let (raw_key, value) = pair
            .split_once('=')
            .map_or((pair, None), |(k, v)| (k, Some(v)));
        let raw = raw_key.replace('+', " ");
        let key = percent_decode_str(&raw).decode_utf8_lossy();
        let key = key.as_ref();
        if IGNORED_KEYS.contains(&key) {
            continue;
        }
        let known = URL_KEYS.contains(&key)
            || matches!(key, "search_path" | "database")
            || key
                .strip_prefix("options[")
                .and_then(|k| k.strip_suffix(']'))
                .is_some_and(|k| !k.is_empty());
        if !known {
            return Err(Error::PostgresDsn);
        }
        let canonical = canonical_url_key(key);
        if seen.iter().any(|k| k == canonical) {
            continue;
        }
        seen.push(canonical.to_owned());
        if key == "search_path" {
            kept.push(format!("options[search_path]={}", value.unwrap_or("")));
            continue;
        }
        if key == "database" {
            kept.push(format!("dbname={}", value.unwrap_or("")));
            continue;
        }
        if ROOT_CERT_KEYS.contains(&key) {
            let raw_val = value.unwrap_or("").replace('+', " ");
            let decoded = percent_decode_str(&raw_val).decode_utf8_lossy();
            root_cert = Some(match decoded.as_ref() {
                "" => RootCert::None,
                "system" => RootCert::System,
                _ => {
                    kept.push(pair.to_owned());
                    RootCert::File
                }
            });
            continue;
        }
        kept.push(pair.to_owned());
    }
    let mut out = head.to_owned();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    Ok((out, root_cert))
}

fn env_root_cert() -> Option<String> {
    std::env::var("PGSSLROOTCERT").ok()
}

/// The root setting `SQLx` connects with: the DSN's own when it gives one (an explicit
/// empty value included, which overrides the environment in `pgx`), or else the
/// `PGSSLROOTCERT` value `SQLx` inherits from the environment, so an inherited `system` or
/// file still gets the verification `pgx` gives it.
fn inherit_root_cert(from_dsn: Option<RootCert>, env: Option<&str>) -> RootCert {
    match (from_dsn, env) {
        (Some(root_cert), _) => root_cert,
        (None, Some("system")) => RootCert::System,
        (None, Some(path)) if !path.is_empty() => RootCert::File,
        (None, _) => RootCert::None,
    }
}

/// Resolves the root setting and applies it. Unless it resolves to a file, the root
/// certificate input `SQLx` read from `PGSSLROOTCERT` is replaced, so an explicit empty or
/// `system` setting, or an inherited `system`, does not verify against that file. Empty
/// adds no roots. `system` adds the OS trust store, which `pgx` verifies against and
/// `SQLx`'s bundled `webpki-roots` lack (a private CA installed on the host).
fn apply_root_cert(
    opts: PgConnectOptions,
    from_dsn: Option<RootCert>,
    env: Option<&str>,
) -> PgConnectOptions {
    let root_cert = inherit_root_cert(from_dsn, env);
    let opts = match root_cert {
        RootCert::File => opts,
        RootCert::System => opts.ssl_root_cert_from_pem(native_roots_pem()),
        RootCert::None => opts.ssl_root_cert_from_pem(Vec::new()),
    };
    match_pgx_ssl(opts, root_cert)
}

/// The OS trust store as one PEM bundle. Certificates the store fails to load are logged
/// and skipped, like `SQLx`'s own native-roots backend does.
fn native_roots_pem() -> Vec<u8> {
    let loaded = rustls_native_certs::load_native_certs();
    if !loaded.errors.is_empty() {
        tracing::warn!(
            errors = loaded.errors.len(),
            reason = "some system trust roots could not be loaded",
            "altmount PostgreSQL import verifies against the system roots that loaded"
        );
    }
    pem_bundle(&loaded.certs)
}

/// Encodes DER certificates as one PEM bundle.
fn pem_bundle<C: AsRef<[u8]>>(certs: &[C]) -> Vec<u8> {
    let mut pem = Vec::new();
    for cert in certs {
        pem.extend_from_slice(b"-----BEGIN CERTIFICATE-----\n");
        let encoded = STANDARD.encode(cert.as_ref());
        for line in encoded.as_bytes().chunks(64) {
            pem.extend_from_slice(line);
            pem.push(b'\n');
        }
        pem.extend_from_slice(b"-----END CERTIFICATE-----\n");
    }
    pem
}

/// Maps `sslmode` to what `pgx` does where `SQLx` differs. `pgx` treats `sslrootcert=system`
/// as system trust roots with `verify-full` regardless of `sslmode`, and verifies the server
/// against a file `sslrootcert` even with `require` (`verify-ca`), which `SQLx` does not.
/// `SQLx` treats `allow` as `disable` and never retries with TLS; `prefer` reaches every
/// server `allow` reaches, TLS-only ones included.
fn match_pgx_ssl(opts: PgConnectOptions, root_cert: RootCert) -> PgConnectOptions {
    if root_cert == RootCert::System {
        return opts.ssl_mode(PgSslMode::VerifyFull);
    }
    match opts.get_ssl_mode() {
        PgSslMode::Require if root_cert == RootCert::File => opts.ssl_mode(PgSslMode::VerifyCa),
        PgSslMode::Allow => opts.ssl_mode(PgSslMode::Prefer),
        _ => opts,
    }
}

/// Parses one libpq value following `pgx`'s `parseKeywordValueSettings` rules: both
/// single-quoted and unquoted values honor backslash escapes (`\\` -> `\`, `\'` -> `'`,
/// and `\x` for any other character keeps `\x` without splitting on escaped whitespace).
fn take_pgx_value(rest: &str) -> Result<(String, &str), Error> {
    if let Some(after_quote) = rest.strip_prefix('\'') {
        let mut val = String::new();
        let mut chars = after_quote.char_indices();
        let mut closed_at = None;
        while let Some((i, ch)) = chars.next() {
            if ch == '\\' {
                let (_, escaped) = chars.next().ok_or(Error::PostgresDsn)?;
                match escaped {
                    '\\' => val.push('\\'),
                    '\'' => val.push('\''),
                    other => {
                        val.push('\\');
                        val.push(other);
                    }
                }
            } else if ch == '\'' {
                closed_at = Some(i + 1);
                break;
            } else {
                val.push(ch);
            }
        }
        let end = closed_at.ok_or(Error::PostgresDsn)?;
        Ok((val, &after_quote[end..]))
    } else {
        let mut val = String::new();
        let mut chars = rest.char_indices();
        let mut end = rest.len();
        while let Some((i, ch)) = chars.next() {
            if ch.is_whitespace() {
                end = i;
                break;
            }
            if ch == '\\' {
                let (_, escaped) = chars.next().ok_or(Error::PostgresDsn)?;
                match escaped {
                    '\\' => val.push('\\'),
                    '\'' => val.push('\''),
                    other => {
                        val.push('\\');
                        val.push(other);
                    }
                }
            } else {
                val.push(ch);
            }
        }
        Ok((val, &rest[end..]))
    }
}

/// Parses a libpq `key=value` connection string (the other format `pgx` accepts beside
/// `postgres://` URLs), supporting single-quoted and unquoted values with `pgx` escaping.
fn parse_libpq_kv(input: &str) -> Result<PgConnectOptions, Error> {
    let mut opts = PgConnectOptions::new_without_pgpass();
    let mut saw_any = false;
    let mut root_cert = None;
    let mut root_cert_path: Option<String> = None;
    let mut rest = input.trim_start();
    while !rest.is_empty() {
        let eq = rest.find('=').ok_or(Error::PostgresDsn)?;
        let key = rest[..eq].trim();
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            return Err(Error::PostgresDsn);
        }
        rest = rest[eq + 1..].trim_start();
        let (value, tail) = take_pgx_value(rest)?;
        saw_any = true;
        match key {
            "host" => {
                if value.starts_with('/') {
                    opts = opts.socket(&value);
                } else {
                    opts = opts.host(&value);
                }
            }
            "hostaddr" => {
                value
                    .parse::<std::net::IpAddr>()
                    .map_err(|_| Error::PostgresDsn)?;
                opts = opts.host(&value);
            }
            "port" => {
                let port: u16 = value.parse().map_err(|_| Error::PostgresDsn)?;
                if port == 0 {
                    return Err(Error::PostgresDsn);
                }
                opts = opts.port(port);
            }
            "user" => {
                if !value.is_empty() {
                    opts = opts.username(&value);
                }
            }
            "password" => opts = opts.password(&value),
            "dbname" | "database" => opts = opts.database(&value),
            "search_path" => opts = opts.options([("search_path", value.as_str())]),
            "sslmode" => {
                let mode = match value.as_str() {
                    "disable" => PgSslMode::Disable,
                    "allow" => PgSslMode::Allow,
                    "prefer" => PgSslMode::Prefer,
                    "require" => PgSslMode::Require,
                    "verify-ca" => PgSslMode::VerifyCa,
                    "verify-full" => PgSslMode::VerifyFull,
                    _ => return Err(Error::PostgresDsn),
                };
                opts = opts.ssl_mode(mode);
            }
            "sslrootcert" => match value.as_str() {
                "" => {
                    root_cert = Some(RootCert::None);
                    root_cert_path = None;
                }
                "system" => {
                    root_cert = Some(RootCert::System);
                    root_cert_path = None;
                }
                _ => {
                    root_cert = Some(RootCert::File);
                    root_cert_path = Some(value);
                }
            },
            "sslcert" => opts = opts.ssl_client_cert(&value),
            "sslkey" => opts = opts.ssl_client_key(&value),
            "application_name" => opts = opts.application_name(&value),
            "connect_timeout" | "timezone" | "TimeZone" => {}
            _ => return Err(Error::PostgresDsn),
        }
        rest = tail.trim_start();
    }
    if !saw_any {
        return Err(Error::PostgresDsn);
    }
    if let Some(path) = root_cert_path {
        opts = opts.ssl_root_cert(&path);
    }
    Ok(apply_root_cert(opts, root_cert, env_root_cert().as_deref()))
}

async fn connect_readonly(dsn: &str) -> Result<PgConnection, Error> {
    let options = parse_dsn(dsn)?;
    let mut pg = tokio::time::timeout(CONNECT_TIMEOUT, options.connect())
        .await
        .map_err(|_| Error::ConnectTimeout)?
        .map_err(|error| Error::Connect(ConnectFailure::from(&error)))?;
    sqlx::raw_sql("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut pg)
        .await?;
    sqlx::query("SELECT set_config('lock_timeout', '30s', true)")
        .execute(&mut pg)
        .await?;
    Ok(pg)
}

/// Copies `TABLES` from altmount's PostgreSQL database into `config/STAGED` in one
/// read-only snapshot, replacing any earlier copy. Reports [`Stage::Copying`] by rows.
pub async fn stage(
    config: &Path,
    dsn: &str,
    progress: &(dyn Fn(Progress) + Sync),
) -> Result<(), Error> {
    progress(Progress::counting(Stage::Copying));
    remove_staged(config)?;
    let mut pg = connect_readonly(dsn).await?;
    let res = copy_snapshot(
        &mut pg,
        &config.join(STAGED),
        &config.join(STAGED_TMP),
        progress,
    )
    .await;
    let _ = pg.close().await;
    res
}

async fn copy_snapshot(
    pg: &mut PgConnection,
    dest: &Path,
    tmp: &Path,
    progress: &(dyn Fn(Progress) + Sync),
) -> Result<(), Error> {
    let has_goose: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('goose_db_version')::text")
            .fetch_one(&mut *pg)
            .await?;
    if has_goose.is_none() {
        return Err(Error::MissingTable("goose_db_version"));
    }
    let migration: Option<i64> =
        sqlx::query_scalar("SELECT MAX(version_id) FROM goose_db_version WHERE is_applied")
            .fetch_one(&mut *pg)
            .await?;
    let version = migration.unwrap_or(0);
    if version < OLDEST_MIGRATION {
        return Err(Error::TooOld(version));
    }

    copy_tables_to_sqlite(
        pg,
        dest,
        tmp,
        CopyOptions {
            tables: &TABLES,
            uuid_uppercase: false,
            log_label: "altmount import: PostgreSQL tables copied",
        },
        progress,
    )
    .await
    .map_err(|err| match err {
        CopyError::MissingTable(name) => Error::MissingTable(name),
        CopyError::Db(error) => Error::Db(error),
        CopyError::Stage(error) => Error::Stage(error),
    })?;
    Ok(())
}

/// Stages altmount's PostgreSQL tables into a drop-cleaned `0o700` temporary directory
/// and opens them as a [`SourceDb`]. Used by standalone library callers that did not
/// pre-stage into infinidysk's config folder.
pub(super) async fn stage_temp(
    dsn: &str,
    progress: &(dyn Fn(Progress) + Sync),
) -> Result<SourceDb, Error> {
    let dir = std::env::temp_dir().join(format!("infinidysk-altmount-pg-{}", Uuid::new_v4()));
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(&dir).map_err(Error::Stage)?;
    let guard = TempDir(dir);
    let dest = guard.0.join(STAGED);
    let tmp = guard.0.join(STAGED_TMP);
    let mut pg = connect_readonly(dsn).await?;
    let copied = copy_snapshot(&mut pg, &dest, &tmp, progress).await;
    let _ = pg.close().await;
    copied?;
    SourceDb::open_with_guard(&dest, guard).await
}

/// Reads the lightweight aggregate counts for [`Survey`] directly from PostgreSQL without
/// staging full tables.
pub(super) async fn read_survey_counts(s: &mut Survey, dsn: &str) -> Result<(), Error> {
    let mut pg = connect_readonly(dsn).await?;
    let res = read_survey_counts_on(&mut pg, s).await;
    let _ = pg.close().await;
    res
}

async fn read_survey_counts_on(pg: &mut PgConnection, s: &mut Survey) -> Result<(), Error> {
    let count = |n: i64| u64::try_from(n).unwrap_or_default();
    let has_goose: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('goose_db_version')::text")
            .fetch_one(&mut *pg)
            .await?;
    if has_goose.is_none() {
        return Err(Error::MissingTable("goose_db_version"));
    }
    s.migration =
        sqlx::query_scalar("SELECT MAX(version_id) FROM goose_db_version WHERE is_applied")
            .fetch_one(&mut *pg)
            .await?;
    if !s.supported() {
        return Ok(());
    }
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT status, COUNT(*) FROM import_queue GROUP BY status")
            .fetch_all(&mut *pg)
            .await?;
    s.queue = rows.into_iter().map(|(k, n)| (k, count(n))).collect();
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT status, COUNT(*) FROM file_health GROUP BY status")
            .fetch_all(&mut *pg)
            .await?;
    s.health = rows.into_iter().map(|(k, n)| (k, count(n))).collect();
    let (jobs, without): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(DISTINCT download_id), \
                COALESCE(SUM(CASE WHEN download_id IS NULL THEN 1 ELSE 0 END), 0) \
         FROM import_history",
    )
    .fetch_one(&mut *pg)
    .await?;
    s.history_jobs = count(jobs);
    s.history_without_id = count(without);
    Ok(())
}

/// Reads admin API keys directly from PostgreSQL for post-sweep rollback without staging
/// the full database.
pub(super) async fn read_admin_api_keys(dsn: &str) -> Result<Vec<String>, Error> {
    let mut pg = connect_readonly(dsn).await?;
    let rows: Result<Vec<String>, sqlx::Error> = sqlx::query_scalar(
        "SELECT api_key FROM users \
         WHERE is_admin AND api_key IS NOT NULL AND api_key != '' \
         ORDER BY id ASC",
    )
    .fetch_all(&mut pg)
    .await;
    let _ = pg.close().await;
    Ok(rows?)
}

/// Deletes the staged copy and any partial `.tmp` file under `config`; nothing when absent.
pub fn remove_staged(config: &Path) -> Result<(), Error> {
    for name in [STAGED, STAGED_TMP] {
        remove_if_present(&config.join(name)).map_err(Error::Stage)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_and_malformed_dsn_without_leaking_credentials() {
        for bad in ["", "   ", "not-a-valid-dsn://[:::"] {
            let err = parse_dsn(bad).unwrap_err();
            assert!(matches!(err, Error::PostgresDsn));
            assert!(!err.to_string().contains(":::"));
        }
        assert!(
            parse_dsn("postgres://user:secret@localhost:5432/altmount?sslmode=disable").is_ok()
        );
        assert!(
            parse_dsn("host=localhost port=5432 user=altmount password=secret dbname=altmount")
                .is_ok()
        );
    }

    #[test]
    fn unknown_url_parameters_fail_before_sqlx_can_log_them() {
        let err =
            parse_dsn("postgres://u:p@localhost/altmount?sslmode=require&sslpassword=hunter2")
                .unwrap_err();
        assert!(matches!(err, Error::PostgresDsn));
        assert!(!err.to_string().contains("hunter2"));
        let opts = parse_dsn(
            "postgres://u:p@localhost/altmount?sslmode=disable&connect_timeout=5\
             &application_name=importer&options[search_path]=public",
        )
        .unwrap();
        assert_eq!(opts.get_application_name(), Some("importer"));
        assert!(matches!(opts.get_ssl_mode(), PgSslMode::Disable));
    }

    #[test]
    fn url_parameter_names_are_checked_after_decoding() {
        let opts =
            parse_dsn("postgres://u@localhost/altmount?application%5Fname=importer").unwrap();
        assert_eq!(opts.get_application_name(), Some("importer"));
        let mode = parse_dsn("postgres://u@localhost/a?sslmode=require&ssl%72ootcert=/ca.pem")
            .unwrap()
            .get_ssl_mode();
        assert!(matches!(mode, PgSslMode::VerifyCa));
        assert!(parse_dsn("postgres://u@localhost/a?connect%5Ftimeout=5").is_ok());
        let err = parse_dsn("postgres://u@localhost/a?ssl%70assword=hunter2").unwrap_err();
        assert!(matches!(err, Error::PostgresDsn));
    }

    #[test]
    fn ssl_modes_follow_pgx() {
        let mode = |dsn: &str| parse_dsn(dsn).unwrap().get_ssl_mode();
        for dsn in [
            "postgres://u@localhost/a?sslmode=require&sslrootcert=/ca.pem",
            "host=localhost sslmode=require sslrootcert=/ca.pem",
        ] {
            assert!(matches!(mode(dsn), PgSslMode::VerifyCa), "{dsn}");
        }
        for dsn in [
            "postgres://u@localhost/a?sslmode=require",
            "host=localhost sslmode=require",
        ] {
            assert!(matches!(mode(dsn), PgSslMode::Require), "{dsn}");
        }
        for dsn in [
            "postgres://u@localhost/a?sslmode=allow",
            "host=localhost sslmode=allow",
        ] {
            assert!(matches!(mode(dsn), PgSslMode::Prefer), "{dsn}");
        }
        // `sslrootcert=system` forces `verify-full` against system trust roots (matching
        // pgx v5.8.0) and never forwards `"system"` as a literal certificate file path.
        for dsn in [
            "postgres://u@localhost/a?sslrootcert=system",
            "postgres://u@localhost/a?sslmode=prefer&sslrootcert=system",
            "postgres://u@localhost/a?sslmode=disable&sslrootcert=system",
            "postgres://u@localhost/a?sslrootcert=system&sslrootcert=/ca.pem",
            "postgres://u@localhost/a?ssl-root-cert=system",
            "host=localhost sslrootcert=system",
            "host=localhost sslmode=prefer sslrootcert=system",
            "host=localhost sslrootcert=/ca.pem sslrootcert=system",
        ] {
            let opts = parse_dsn(dsn).unwrap();
            assert!(
                matches!(opts.get_ssl_mode(), PgSslMode::VerifyFull),
                "{dsn}"
            );
            assert!(
                !format!("{opts:?}").contains("\"system\""),
                "system must not be passed as a file path: {dsn}"
            );
        }
        let (filtered, root_cert) =
            filter_url_params("postgres://u@localhost/a?sslmode=prefer&sslrootcert=system")
                .unwrap();
        assert_eq!(filtered, "postgres://u@localhost/a?sslmode=prefer");
        assert_eq!(root_cert, Some(RootCert::System));

        // An empty `sslrootcert=` clears the root cert requirement.
        assert!(matches!(
            mode("postgres://u@localhost/a?sslmode=require&sslrootcert="),
            PgSslMode::Require
        ));
        assert!(matches!(
            mode("host=localhost sslmode=require sslrootcert=''"),
            PgSslMode::Require
        ));
    }

    #[test]
    fn inherited_root_cert_gets_pgx_verification() {
        // `PGSSLROOTCERT=system` with `require` must become `verify-full`, not stay unverified.
        let inherited = inherit_root_cert(None, Some("system"));
        assert_eq!(inherited, RootCert::System);
        let opts = PgConnectOptions::new_without_pgpass().ssl_mode(PgSslMode::Require);
        assert!(matches!(
            match_pgx_ssl(opts, inherited).get_ssl_mode(),
            PgSslMode::VerifyFull
        ));
        assert_eq!(inherit_root_cert(None, Some("/ca.pem")), RootCert::File);
        assert_eq!(inherit_root_cert(None, Some("")), RootCert::None);
        assert_eq!(inherit_root_cert(None, None), RootCert::None);
        // The DSN's own setting wins over the environment, an explicit empty one included.
        assert_eq!(
            inherit_root_cert(Some(RootCert::File), Some("system")),
            RootCert::File
        );
        assert_eq!(
            inherit_root_cert(Some(RootCert::System), Some("/ca.pem")),
            RootCert::System
        );
        assert_eq!(
            inherit_root_cert(Some(RootCert::None), Some("/ca.pem")),
            RootCert::None
        );
    }

    #[test]
    fn explicit_empty_root_cert_overrides_the_environment() {
        let env = Some("/env-ca.pem");
        let inherited = PgConnectOptions::new_without_pgpass()
            .ssl_mode(PgSslMode::Require)
            .ssl_root_cert("/env-ca.pem");
        // `sslrootcert=''` in the DSN: no verification, and the inherited file is cleared.
        let cleared = apply_root_cert(inherited.clone(), Some(RootCert::None), env);
        assert!(matches!(cleared.get_ssl_mode(), PgSslMode::Require));
        assert!(!format!("{cleared:?}").contains("env-ca.pem"));
        // No `sslrootcert` in the DSN: the inherited file still means `verify-ca`.
        let kept = apply_root_cert(inherited, None, env);
        assert!(matches!(kept.get_ssl_mode(), PgSslMode::VerifyCa));
        assert!(format!("{kept:?}").contains("env-ca.pem"));
    }

    #[test]
    fn system_root_cert_replaces_the_inherited_file_with_os_roots() {
        let env = Some("/env-ca.pem");
        let inherited = PgConnectOptions::new_without_pgpass()
            .ssl_mode(PgSslMode::Require)
            .ssl_root_cert("/env-ca.pem");
        let system = apply_root_cert(inherited, Some(RootCert::System), env);
        assert!(matches!(system.get_ssl_mode(), PgSslMode::VerifyFull));
        assert!(!format!("{system:?}").contains("env-ca.pem"));
    }

    #[test]
    fn pem_bundle_round_trips_every_certificate() {
        // Deterministic stand-ins for DER certificates, one longer than a 64-column line.
        let certs: Vec<Vec<u8>> = vec![(0..=255).collect(), vec![1, 2, 3]];
        let pem = String::from_utf8(pem_bundle(&certs)).unwrap();
        assert!(pem.lines().all(|line| line.len() <= 64));
        let decoded: Vec<Vec<u8>> = pem
            .split("-----BEGIN CERTIFICATE-----\n")
            .skip(1)
            .map(|block| {
                let body = block.split("-----END CERTIFICATE-----").next().unwrap();
                STANDARD.decode(body.replace('\n', "")).unwrap()
            })
            .collect();
        assert_eq!(decoded, certs);
        assert_eq!(pem_bundle::<Vec<u8>>(&[]), Vec::<u8>::new());
    }

    #[test]
    fn repeated_url_keys_keep_the_first_value() {
        let mode = |dsn: &str| parse_dsn(dsn).unwrap().get_ssl_mode();
        assert!(matches!(
            mode("postgres://u@localhost/a?sslmode=verify-full&sslmode=disable"),
            PgSslMode::VerifyFull
        ));
        assert!(matches!(
            mode("postgres://u@localhost/a?ssl-mode=verify-ca&sslmode=disable"),
            PgSslMode::VerifyCa
        ));
        let (filtered, root_cert) = filter_url_params(
            "postgres://u@localhost/a?sslrootcert=/a.pem&ssl-ca=/b.pem&sslrootcert=system",
        )
        .unwrap();
        assert_eq!(filtered, "postgres://u@localhost/a?sslrootcert=/a.pem");
        assert_eq!(root_cert, Some(RootCert::File));
        let (filtered, root_cert) =
            filter_url_params("postgres://u@localhost/a?sslrootcert=&sslrootcert=/b.pem").unwrap();
        assert_eq!(filtered, "postgres://u@localhost/a");
        assert_eq!(root_cert, Some(RootCert::None));
        let (filtered, _) =
            filter_url_params("postgres://u@localhost/a?database=x&dbname=y&sslmode=require")
                .unwrap();
        assert_eq!(
            filtered,
            "postgres://u@localhost/a?dbname=x&sslmode=require"
        );
    }

    #[test]
    fn supports_search_path_and_pgx_kv_escaping() {
        let url_opts = parse_dsn(
            "postgres://u:p@localhost:5432/altmount?sslmode=disable&search_path=my_schema%2Cpublic",
        )
        .unwrap();
        assert_eq!(
            url_opts.get_options(),
            Some("-c search_path=my_schema,public")
        );

        let url_db_opts =
            parse_dsn("postgres://u:p@localhost/?database=altmount&search_path=custom").unwrap();
        assert_eq!(url_db_opts.get_database(), Some("altmount"));
        assert_eq!(url_db_opts.get_options(), Some("-c search_path=custom"));

        // Percent-encoded query parameter names are decoded before allowlist / TLS checks.
        let encoded_opts = parse_dsn(
            "postgres://u:p@localhost/altmount?application%5Fname=importer\
             &search%5Fpath=encoded_schema&ssl%72ootcert=/ca.pem&sslmode=require",
        )
        .unwrap();
        assert_eq!(encoded_opts.get_application_name(), Some("importer"));
        assert_eq!(
            encoded_opts.get_options(),
            Some("-c search_path=encoded_schema")
        );
        assert!(matches!(encoded_opts.get_ssl_mode(), PgSslMode::VerifyCa));
        let encoded_unknown =
            parse_dsn("postgres://u:p@localhost/altmount?ssl%70assword=hunter2").unwrap_err();
        assert!(matches!(encoded_unknown, Error::PostgresDsn));
        assert!(!encoded_unknown.to_string().contains("hunter2"));

        // Unquoted and quoted pgx escaping rules: `\'`, `\\`, and escaped whitespace without
        // splitting the value.
        let kv_opts = parse_dsn(
            "user=jack\\'s password=sooper\\\\secret host=localhost port=5432 \
             database=altmount search_path=altmount_schema",
        )
        .unwrap();
        assert_eq!(kv_opts.get_username(), "jack's");
        assert_eq!(kv_opts.get_database(), Some("altmount"));
        assert_eq!(
            kv_opts.get_options(),
            Some("-c search_path=altmount_schema")
        );

        let escaped_space =
            parse_dsn("user=a\\ b password=x\\ y host=/var/run/postgresql dbname='my\\\\db'")
                .unwrap();
        assert_eq!(escaped_space.get_username(), "a\\ b");
        assert_eq!(
            escaped_space.get_socket().map(std::path::PathBuf::as_path),
            Some(Path::new("/var/run/postgresql"))
        );
        assert_eq!(escaped_space.get_database(), Some("my\\db"));
        // An escaped space at the very end is part of the value; plain trailing space is not.
        let trailing = parse_dsn("  host=localhost user=a\\ ").unwrap();
        assert_eq!(trailing.get_username(), "a\\ ");
        let padded = parse_dsn("host=localhost user=a \n").unwrap();
        assert_eq!(padded.get_username(), "a");

        let quoted =
            parse_dsn("user='jack\\'s' password='a\\ b' dbname='abc\\\\' host=localhost").unwrap();
        assert_eq!(quoted.get_username(), "jack's");
        assert_eq!(quoted.get_database(), Some("abc\\"));

        assert_eq!(
            take_pgx_value("sooper\\\\secret host=localhost").unwrap(),
            ("sooper\\secret".to_owned(), " host=localhost")
        );
        assert_eq!(
            take_pgx_value("a\\ b host=localhost").unwrap(),
            ("a\\ b".to_owned(), " host=localhost")
        );
        assert_eq!(
            take_pgx_value("'a\\ b' host=localhost").unwrap(),
            ("a\\ b".to_owned(), " host=localhost")
        );
        assert_eq!(
            take_pgx_value("'abc\\\\' host=localhost").unwrap(),
            ("abc\\".to_owned(), " host=localhost")
        );

        // Trailing lone backslash and unterminated quotes are rejected without leaking values.
        for bad in [
            "host=localhost password=abc\\",
            "host=localhost password='abc\\",
            "host=localhost password='abc\\'",
        ] {
            let err = parse_dsn(bad).unwrap_err();
            assert!(matches!(err, Error::PostgresDsn), "{bad}");
            assert!(!err.to_string().contains("abc"));
        }
    }
}
