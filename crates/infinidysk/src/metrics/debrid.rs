//! What the debrid accounts did, for Prometheus and the history. Never part of the numbers of
//! the Usenet providers: the two are paid and limited apart.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use infinidysk_db::torrents::{HostedCount, HostedState, TorrentState};
use infinidysk_db::{Db, Error};
use infinidysk_debrid::{Accounts, Service, Usage};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{escape, family};
use crate::config::DebridAccount;

/// What a debrid account did in the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
pub(super) struct DebridTraffic {
    /// Its id in the settings. One that left them keeps its numbers.
    account: Uuid,
    /// Received from the service's file hosts.
    fetched_bytes: u64,
    /// Given to players and checks.
    served_bytes: u64,
    /// Received and thrown away unread.
    abandoned_bytes: u64,
    api_requests: u64,
    file_requests: u64,
    /// Reads that had to wait for bytes, and for how long in total.
    waits: u64,
    waited_ms: u64,
}

/// What debrid accounts did in one bucket of the history, as [`super::Point`] has it for
/// Usenet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
pub(super) struct DebridPoint {
    /// Received from the services for playback, imports and health checks.
    stream_bytes: u64,
    queue_bytes: u64,
    health_bytes: u64,
    /// Reads that failed for the caller after every retry.
    errors: u64,
    /// Torrents that finished, and their size. Refused ones are no failures.
    imports: u64,
    import_failures: u64,
    import_bytes: u64,
    /// Files checked, any result. A list of the account that answers for a file counts.
    checks: u64,
    unhealthy: u64,
    inconclusive: u64,
}

impl DebridPoint {
    /// Adds counter `key`, if it is about torrents.
    pub(super) fn tally(&mut self, key: &str, value: u64) {
        match key {
            "torrents.completed" => self.imports += value,
            "torrents.failed" => self.import_failures += value,
            "torrents.bytes" => self.import_bytes += value,
            "hosted.healthy" | "hosted.unhealthy" | "hosted.inconclusive" => {
                self.checks += value;
                match key {
                    "hosted.unhealthy" => self.unhealthy += value,
                    "hosted.inconclusive" => self.inconclusive += value,
                    _ => {}
                }
            }
            _ => match account_field(key) {
                Some((_, "stream")) => self.stream_bytes += value,
                Some((_, "queue")) => self.queue_bytes += value,
                Some((_, "health")) => self.health_bytes += value,
                Some((_, "failed")) => self.errors += value,
                _ => {}
            },
        }
    }
}

/// An account and its counter, from keys like `d.<id>.served`.
fn account_field(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("d.")?.split_once('.')
}

/// Bytes that `deltas` of the counters received, and the reads that failed.
pub(super) fn received(deltas: &HashMap<&str, u64>) -> (u64, u64) {
    let mut added = DebridPoint::default();
    for (key, value) in deltas {
        added.tally(key, *value);
    }
    let bytes = added.stream_bytes + added.queue_bytes + added.health_bytes;
    (bytes, added.errors)
}

/// Adds the counters of every account to `totals`, keyed like the store. They start over when
/// the token changes.
pub(super) fn count(totals: &mut HashMap<String, u64>, run: &Accounts) {
    for account in run.all() {
        let (id, usage) = (account.id(), account.usage());
        for (field, value) in [
            // By the names that the workloads of Usenet have.
            ("stream", usage.player_bytes),
            ("queue", usage.import_bytes),
            ("health", usage.check_bytes),
            ("served", usage.served_bytes),
            ("unused", usage.abandoned_bytes),
            ("api", usage.api_requests),
            ("files", usage.file_requests),
            ("waits", usage.waits),
            ("wait_ms", super::ms(usage.waited)),
            ("failed", usage.failed_reads),
        ] {
            totals.insert(format!("d.{id}.{field}"), value);
        }
    }
}

/// The accounts with a counter in `sums`.
pub(super) fn traffic(sums: &HashMap<String, u64>) -> Vec<DebridTraffic> {
    let mut accounts: BTreeMap<Uuid, DebridTraffic> = BTreeMap::new();
    for (key, value) in sums {
        let parts = account_field(key).map(|(id, field)| (id.parse::<Uuid>(), field));
        let Some((Ok(account), field)) = parts else {
            continue;
        };
        let traffic = accounts.entry(account).or_default();
        traffic.account = account;
        match field {
            "stream" | "queue" | "health" => traffic.fetched_bytes += *value,
            "served" => traffic.served_bytes = *value,
            "unused" => traffic.abandoned_bytes = *value,
            "api" => traffic.api_requests = *value,
            "files" => traffic.file_requests = *value,
            "waits" => traffic.waits = *value,
            "wait_ms" => traffic.waited_ms = *value,
            _ => {}
        }
    }
    accounts.into_values().collect()
}

/// The states of Health, by the names its API gives them.
const FILES: [(HostedState, &str); 8] = [
    (HostedState::Available, "available"),
    (HostedState::Unchecked, "unchecked"),
    (HostedState::Unknown, "unknown"),
    (HostedState::Unavailable, "unavailable"),
    (HostedState::Returned, "returned"),
    (HostedState::ReadFailed, "read_failed"),
    (HostedState::Suspected, "suspected"),
    (HostedState::Missing, "missing"),
];
const JOBS: [(TorrentState, &str); 7] = [
    (TorrentState::Submitted, "submitted"),
    (TorrentState::Adding, "adding"),
    (TorrentState::Resolving, "resolving"),
    (TorrentState::Downloading, "downloading"),
    (TorrentState::Verifying, "verifying"),
    (TorrentState::Publishing, "publishing"),
    (TorrentState::Failed, "failed"),
];

/// An account of the settings.
struct Exported {
    id: Uuid,
    labels: String,
    ready: bool,
    usage: Usage,
}

/// Appends the families of the accounts in the `settings`; nothing without one.
pub(super) async fn export(out: &mut String, db: &Db, settings: &[DebridAccount], run: &Accounts) {
    if settings.is_empty() {
        return;
    }
    let export = |a: &DebridAccount| {
        let (mut name, service) = (escape(&a.name), Service::from(a.service));
        // Two series with the same labels would spoil the scrape. The end of an id is random,
        // its start can be a time.
        let twin = |b: &&DebridAccount| (&b.name, b.service) == (&a.name, a.service);
        if settings.iter().filter(twin).count() > 1 {
            let _ = write!(name, " {}", &a.id.simple().to_string()[24..]);
        }
        let account = run.get(a.id);
        Exported {
            id: a.id,
            labels: format!("account=\"{name}\",service=\"{service}\""),
            ready: account.as_ref().is_some_and(|a| a.suspension().is_none()),
            usage: account.map_or_default(|a| a.usage()),
        }
    };
    let accounts: Vec<Exported> = settings.iter().map(export).collect();
    write_usage(out, &accounts);
    match counts(db).await {
        Ok((files, jobs)) => write_counts(out, &accounts, &files, &jobs),
        Err(error) => tracing::warn!(reason = %error, "could not count torrents for Prometheus"),
    }
}

async fn counts(db: &Db) -> Result<(Vec<HostedCount>, Vec<(TorrentState, u64)>), Error> {
    Ok((db.hosted_counts().await?, db.torrent_counts().await?))
}

fn write_usage(out: &mut String, accounts: &[Exported]) {
    type Value = fn(&Exported) -> String;
    let families: [(&str, &str, Value); 7] = [
        (
            "debrid_account_ready",
            "1 while the debrid account serves files.",
            |a| u8::from(a.ready).to_string(),
        ),
        (
            "debrid_served_bytes_total",
            "Bytes given to players and checks.",
            |a| a.usage.served_bytes.to_string(),
        ),
        (
            "debrid_unused_bytes_total",
            "Bytes received and thrown away unread.",
            |a| a.usage.abandoned_bytes.to_string(),
        ),
        (
            "debrid_waits_total",
            "Reads that had to wait for bytes. Short waits are normal.",
            |a| a.usage.waits.to_string(),
        ),
        (
            "debrid_wait_seconds_total",
            "Time that reads waited for bytes.",
            |a| a.usage.waited.as_secs_f64().to_string(),
        ),
        (
            "debrid_failed_reads_total",
            "Reads that failed for a player, an import or a check after every retry.",
            |a| a.usage.failed_reads.to_string(),
        ),
        (
            "debrid_open_reads",
            "Files of the account being read now.",
            |a| a.usage.open_reads.to_string(),
        ),
    ];
    for (name, help, value) in families {
        let counter = name.ends_with("_total");
        family(out, name, if counter { "counter" } else { "gauge" }, help);
        for a in accounts {
            let _ = writeln!(out, "infinidysk_{name}{{{}}} {}", a.labels, value(a));
        }
    }
    let help = "Bytes received from the file hosts of the service.";
    family(out, "debrid_received_bytes_total", "counter", help);
    for Exported { labels, usage, .. } in accounts {
        for (workload, n) in [
            ("stream", usage.player_bytes),
            ("queue", usage.import_bytes),
            ("health", usage.check_bytes),
        ] {
            let _ = writeln!(
                out,
                "infinidysk_debrid_received_bytes_total{{{labels},workload=\"{workload}\"}} {n}"
            );
        }
    }
    let help = "Requests to the API of the service and to its file hosts.";
    family(out, "debrid_requests_total", "counter", help);
    for Exported { labels, usage, .. } in accounts {
        for (kind, n) in [("api", usage.api_requests), ("file", usage.file_requests)] {
            let _ = writeln!(
                out,
                "infinidysk_debrid_requests_total{{{labels},kind=\"{kind}\"}} {n}"
            );
        }
    }
}

fn write_counts(
    out: &mut String,
    accounts: &[Exported],
    files: &[HostedCount],
    jobs: &[(TorrentState, u64)],
) {
    let help = "Files the account serves, by the state that Health shows.";
    family(out, "debrid_files", "gauge", help);
    for Exported { id, labels, .. } in accounts {
        for (state, label) in FILES {
            let found = files.iter().find(|c| (c.account, c.state) == (*id, state));
            let n = found.map_or(0, |c| c.files);
            let _ = writeln!(
                out,
                "infinidysk_debrid_files{{{labels},state=\"{label}\"}} {n}"
            );
        }
    }
    let help = "Torrents that are not finished, by state, and failed ones in the history. \
                Refused ones are not counted.";
    family(out, "torrent_jobs", "gauge", help);
    for (state, label) in JOBS {
        let n = jobs
            .iter()
            .find(|(s, _)| *s == state)
            .map_or(0, |(_, n)| *n);
        let _ = writeln!(out, "infinidysk_torrent_jobs{{state=\"{label}\"}} {n}");
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn an_account_is_exported_by_its_name_and_service() {
        let account = |id: u128, labels: &str, ready| Exported {
            id: Uuid::from_u128(id),
            labels: labels.to_owned(),
            ready,
            usage: Usage {
                fetched_bytes: 5_000_000_000_000_023,
                player_bytes: 5_000_000_000_000_001,
                import_bytes: 20,
                check_bytes: 2,
                served_bytes: 40,
                abandoned_bytes: 3,
                api_requests: 7,
                file_requests: 2,
                open_reads: 1,
                waits: 4,
                waited: Duration::from_millis(1500),
                failed_reads: 6,
            },
        };
        let accounts = [account(1, "account=\"main\",service=\"torbox\"", true)];
        let mut out = String::new();
        write_usage(&mut out, &accounts);
        let gone = HostedCount {
            account: Uuid::from_u128(2),
            state: HostedState::Missing,
            files: 9,
        };
        let lost = HostedCount {
            account: Uuid::from_u128(1),
            files: 3,
            ..gone
        };
        let jobs = [
            (TorrentState::Submitted, 1),
            (TorrentState::Downloading, 2),
            (TorrentState::Failed, 5),
        ];
        write_counts(&mut out, &accounts, &[gone, lost], &jobs);
        assert_eq!(
            out,
            "\
# HELP infinidysk_debrid_account_ready 1 while the debrid account serves files.
# TYPE infinidysk_debrid_account_ready gauge
infinidysk_debrid_account_ready{account=\"main\",service=\"torbox\"} 1
# HELP infinidysk_debrid_served_bytes_total Bytes given to players and checks.
# TYPE infinidysk_debrid_served_bytes_total counter
infinidysk_debrid_served_bytes_total{account=\"main\",service=\"torbox\"} 40
# HELP infinidysk_debrid_unused_bytes_total Bytes received and thrown away unread.
# TYPE infinidysk_debrid_unused_bytes_total counter
infinidysk_debrid_unused_bytes_total{account=\"main\",service=\"torbox\"} 3
# HELP infinidysk_debrid_waits_total Reads that had to wait for bytes. Short waits are normal.
# TYPE infinidysk_debrid_waits_total counter
infinidysk_debrid_waits_total{account=\"main\",service=\"torbox\"} 4
# HELP infinidysk_debrid_wait_seconds_total Time that reads waited for bytes.
# TYPE infinidysk_debrid_wait_seconds_total counter
infinidysk_debrid_wait_seconds_total{account=\"main\",service=\"torbox\"} 1.5
# HELP infinidysk_debrid_failed_reads_total Reads that failed for a player, an import or a check after every retry.
# TYPE infinidysk_debrid_failed_reads_total counter
infinidysk_debrid_failed_reads_total{account=\"main\",service=\"torbox\"} 6
# HELP infinidysk_debrid_open_reads Files of the account being read now.
# TYPE infinidysk_debrid_open_reads gauge
infinidysk_debrid_open_reads{account=\"main\",service=\"torbox\"} 1
# HELP infinidysk_debrid_received_bytes_total Bytes received from the file hosts of the service.
# TYPE infinidysk_debrid_received_bytes_total counter
infinidysk_debrid_received_bytes_total{account=\"main\",service=\"torbox\",workload=\"stream\"} 5000000000000001
infinidysk_debrid_received_bytes_total{account=\"main\",service=\"torbox\",workload=\"queue\"} 20
infinidysk_debrid_received_bytes_total{account=\"main\",service=\"torbox\",workload=\"health\"} 2
# HELP infinidysk_debrid_requests_total Requests to the API of the service and to its file hosts.
# TYPE infinidysk_debrid_requests_total counter
infinidysk_debrid_requests_total{account=\"main\",service=\"torbox\",kind=\"api\"} 7
infinidysk_debrid_requests_total{account=\"main\",service=\"torbox\",kind=\"file\"} 2
# HELP infinidysk_debrid_files Files the account serves, by the state that Health shows.
# TYPE infinidysk_debrid_files gauge
infinidysk_debrid_files{account=\"main\",service=\"torbox\",state=\"available\"} 0
infinidysk_debrid_files{account=\"main\",service=\"torbox\",state=\"unchecked\"} 0
infinidysk_debrid_files{account=\"main\",service=\"torbox\",state=\"unknown\"} 0
infinidysk_debrid_files{account=\"main\",service=\"torbox\",state=\"unavailable\"} 0
infinidysk_debrid_files{account=\"main\",service=\"torbox\",state=\"returned\"} 0
infinidysk_debrid_files{account=\"main\",service=\"torbox\",state=\"read_failed\"} 0
infinidysk_debrid_files{account=\"main\",service=\"torbox\",state=\"suspected\"} 0
infinidysk_debrid_files{account=\"main\",service=\"torbox\",state=\"missing\"} 3
# HELP infinidysk_torrent_jobs Torrents that are not finished, by state, and failed ones in the history. Refused ones are not counted.
# TYPE infinidysk_torrent_jobs gauge
infinidysk_torrent_jobs{state=\"submitted\"} 1
infinidysk_torrent_jobs{state=\"adding\"} 0
infinidysk_torrent_jobs{state=\"resolving\"} 0
infinidysk_torrent_jobs{state=\"downloading\"} 2
infinidysk_torrent_jobs{state=\"verifying\"} 0
infinidysk_torrent_jobs{state=\"publishing\"} 0
infinidysk_torrent_jobs{state=\"failed\"} 5
"
        );
    }

    #[test]
    fn a_bucket_has_torrents_by_the_same_workloads_as_usenet() {
        let id = Uuid::from_u128(1);
        let field = |name: &str| format!("d.{id}.{name}");
        let counters = [
            (field("stream"), 100),
            (format!("d.{}.stream", Uuid::from_u128(2)), 50),
            (field("queue"), 7),
            (field("health"), 3),
            (field("failed"), 2),
            (field("served"), 90),
            ("torrents.completed".to_owned(), 4),
            ("torrents.failed".to_owned(), 1),
            ("torrents.bytes".to_owned(), 9000),
            ("hosted.healthy".to_owned(), 20),
            ("hosted.unhealthy".to_owned(), 5),
            ("hosted.inconclusive".to_owned(), 6),
            ("queue.completed".to_owned(), 8),
        ];
        let mut point = DebridPoint::default();
        for (key, value) in &counters {
            point.tally(key, *value);
        }
        let expected = DebridPoint {
            stream_bytes: 150,
            queue_bytes: 7,
            health_bytes: 3,
            errors: 2,
            imports: 4,
            import_failures: 1,
            import_bytes: 9000,
            checks: 31,
            unhealthy: 5,
            inconclusive: 6,
        };
        assert_eq!(point, expected);
        let deltas = counters.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        assert_eq!(received(&deltas), (160, 2));
    }

    #[tokio::test]
    async fn no_account_exports_nothing_and_two_of_one_name_stay_apart() {
        let db = Db::connect("sqlite::memory:").await.unwrap();
        let run = Accounts::new(
            infinidysk_debrid::ReadLimits::BALANCED,
            infinidysk_debrid::Endpoints::default(),
        )
        .unwrap();
        let mut out = String::new();
        export(&mut out, &db, &[], &run).await;
        assert_eq!(out, "");

        let account = |id| DebridAccount {
            id: Uuid::from_u128(id),
            name: "a \"b\"".to_owned(),
            service: crate::config::DebridService::RealDebrid,
            token: crate::config::Secret("placeholder-token".to_owned()),
            enabled: true,
        };
        // As two that were saved in the same minute.
        let (first, second) = (
            0x01a2_cbe5_0000_7000_8000_0000_89ab_cdef,
            0x01a2_cbe5_0001_7000_8000_0000_0123_4567,
        );
        let mut other = account(3);
        other.name = "other".to_owned();
        export(
            &mut out,
            &db,
            &[account(first), other, account(second)],
            &run,
        )
        .await;
        let ready: Vec<&str> = out
            .lines()
            .filter_map(|l| l.strip_prefix("infinidysk_debrid_account_ready"))
            .collect();
        assert_eq!(
            ready,
            [
                "{account=\"a \\\"b\\\" 89abcdef\",service=\"real_debrid\"} 0",
                "{account=\"other\",service=\"real_debrid\"} 0",
                "{account=\"a \\\"b\\\" 01234567\",service=\"real_debrid\"} 0",
            ]
        );
        assert!(out.ends_with("infinidysk_torrent_jobs{state=\"failed\"} 0\n"));
        assert!(!out.contains("placeholder"), "{out}");
    }
}
