//! Test hooks of the update. They exist in debug builds only; the release workflow fails
//! when a release binary holds one of their names.
//!
//! One test binary plays both versions of an update. With `INFINIDYSK_TEST_UPDATE` set it
//! takes its version from the `version.txt` beside it, which the update moves together
//! with the binary, and it counts as a release that is not in a container.

use std::sync::OnceLock;
use std::time::Duration;

/// `<release server>|<public key>|<offered tag>`: where this process gets releases, the
/// key that signs them and the release it is offered. The build then counts as a release.
const UPDATE: &str = "INFINIDYSK_TEST_UPDATE";
/// Startup fails when this names the running version.
const FAIL_START: &str = "INFINIDYSK_TEST_FAIL_START";
/// Startup never ends when this names the running version.
const HANG_START: &str = "INFINIDYSK_TEST_HANG_START";
/// Milliseconds a new version may take to get ready, instead of ten minutes.
const START_LIMIT_MS: &str = "INFINIDYSK_TEST_START_LIMIT_MS";
/// The running version says it changes the database schema when this names it.
const SCHEMA_CHANGE: &str = "INFINIDYSK_TEST_SCHEMA_CHANGE";

pub struct Update {
    pub downloads: String,
    pub key: String,
    pub offered: String,
}

pub fn update() -> Option<&'static Update> {
    static UPDATE_HOOK: OnceLock<Option<Update>> = OnceLock::new();
    UPDATE_HOOK
        .get_or_init(|| {
            let value = std::env::var(UPDATE).ok()?;
            let mut parts = value.split('|').map(str::to_owned);
            Some(Update {
                downloads: parts.next()?,
                key: parts.next()?,
                offered: parts.next()?,
            })
        })
        .as_ref()
}

/// The content of `version.txt` beside the binary, when the update hook is set.
pub fn version() -> Option<&'static str> {
    static VERSION: OnceLock<Option<String>> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            update()?;
            let file = std::env::current_exe().ok()?.with_file_name("version.txt");
            Some(std::fs::read_to_string(file).ok()?.trim().to_owned())
        })
        .as_deref()
}

/// Added to the schema numbers this binary reports: 1 when a test asked for a schema
/// change in the running version, else 0.
pub fn schema_change() -> i64 {
    i64::from(names_running(SCHEMA_CHANGE))
}

fn names_running(key: &str) -> bool {
    std::env::var(key).is_ok_and(|version| version == super::running())
}

pub fn start_limit() -> Option<Duration> {
    let millis = std::env::var(START_LIMIT_MS).ok()?.parse().ok()?;
    Some(Duration::from_millis(millis))
}

/// Fails or hangs this start when a test asked for that for the running version.
///
/// # Errors
///
/// The test asked for a failed start.
pub async fn start() -> anyhow::Result<()> {
    if names_running(HANG_START) {
        tracing::info!("a test holds this start");
        std::future::pending::<()>().await;
    }
    anyhow::ensure!(!names_running(FAIL_START), "a test made this start fail");
    Ok(())
}
