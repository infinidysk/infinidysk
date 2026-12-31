//! What the debrid accounts did, for Prometheus and the history. Never part of the numbers of
//! the Usenet providers: the two are paid and limited apart.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use infinidysk_db::torrents::{HostedCount, HostedState, TorrentList, TorrentQuery, TorrentState};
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

/// Adds the counters of every account to `totals`, keyed like the store. They start over when
/// the token changes.
pub(super) fn count(totals: &mut HashMap<String, u64>, run: &Accounts) {
    for account in run.all() {
        let (id, usage) = (account.id(), account.usage());
        for (field, value) in [
            ("received", usage.fetched_bytes),
            ("served", usage.served_bytes),
            ("unused", usage.abandoned_bytes),
            ("api", usage.api_requests),
            ("files", usage.file_requests),
            ("waits", usage.waits),
            ("wait_ms", super::ms(usage.waited)),
        ] {
            totals.insert(format!("d.{id}.{field}"), value);
        }
    }
}

/// The accounts with a counter in `sums`.
pub(super) fn traffic(sums: &HashMap<String, u64>) -> Vec<DebridTraffic> {
    let mut accounts: BTreeMap<Uuid, DebridTraffic> = BTreeMap::new();
    for (key, value) in sums {
        let parts = key.strip_prefix("d.").and_then(|k| k.split_once('.'));
        let Some((Ok(account), field)) = parts.map(|(id, field)| (id.parse::<Uuid>(), field))
        else {
            continue;
        };
        let traffic = accounts.entry(account).or_default();
        traffic.account = account;
        match field {
            "received" => traffic.fetched_bytes = *value,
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
    let mut accounts: Vec<Exported> = Vec::with_capacity(settings.len());
    for a in settings {
        // Two series with the same labels would spoil the scrape.
        let twin = |b: &&DebridAccount| (&b.name, b.service) == (&a.name, a.service);
        let twins = settings[..accounts.len()].iter().filter(twin).count();
        let number = (twins > 0).then(|| format!(" {}", twins + 1));
        let (name, service) = (escape(&a.name), Service::from(a.service));
        let number = number.unwrap_or_default();
        let account = run.get(a.id);
        accounts.push(Exported {
            id: a.id,
            labels: format!("account=\"{name}{number}\",service=\"{service}\""),
            ready: account.as_ref().is_some_and(|a| a.suspension().is_none()),
            usage: account.map_or_default(|a| a.usage()),
        });
    }
    write_usage(out, &accounts);
    match counts(db).await {
        Ok((files, jobs)) => write_counts(out, &accounts, &files, jobs),
        Err(error) => tracing::warn!(reason = %error, "could not count torrents for Prometheus"),
    }
}

/// The files of every account by state, and the jobs in the order of [`JOBS`].
async fn counts(db: &Db) -> Result<(Vec<HostedCount>, [u64; JOBS.len()]), Error> {
    let active = TorrentQuery {
        list: TorrentList::Active,
        limit: i64::MAX,
        ..TorrentQuery::default()
    };
    let (active, _) = db.torrent_page(&active).await?;
    // As the Queue filters them: the app of a refused one went on to another release.
    let failed = TorrentQuery {
        list: TorrentList::Finished,
        state: Some(TorrentState::Failed),
        refused: Some(false),
        ..TorrentQuery::default()
    };
    let (_, failed) = db.torrent_page(&failed).await?;
    let count = |state| active.iter().filter(|job| job.state == state).count() as u64;
    let jobs =
        JOBS.map(|(state, _)| count(state) + u64::from(state == TorrentState::Failed) * failed);
    Ok((db.hosted_counts().await?, jobs))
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
            "debrid_received_bytes_total",
            "Bytes received from the file hosts of the service.",
            |a| a.usage.fetched_bytes.to_string(),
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
    jobs: [u64; JOBS.len()],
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
    for ((_, state), n) in JOBS.iter().zip(jobs) {
        let _ = writeln!(out, "infinidysk_torrent_jobs{{state=\"{state}\"}} {n}");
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
                fetched_bytes: 5_000_000_000_000_001,
                served_bytes: 40,
                abandoned_bytes: 3,
                api_requests: 7,
                file_requests: 2,
                open_reads: 1,
                waits: 4,
                waited: Duration::from_millis(1500),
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
        write_counts(&mut out, &accounts, &[gone, lost], [1, 0, 0, 2, 0, 0, 5]);
        assert_eq!(
            out,
            "\
# HELP infinidysk_debrid_account_ready 1 while the debrid account serves files.
# TYPE infinidysk_debrid_account_ready gauge
infinidysk_debrid_account_ready{account=\"main\",service=\"torbox\"} 1
# HELP infinidysk_debrid_received_bytes_total Bytes received from the file hosts of the service.
# TYPE infinidysk_debrid_received_bytes_total counter
infinidysk_debrid_received_bytes_total{account=\"main\",service=\"torbox\"} 5000000000000001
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
# HELP infinidysk_debrid_open_reads Files of the account being read now.
# TYPE infinidysk_debrid_open_reads gauge
infinidysk_debrid_open_reads{account=\"main\",service=\"torbox\"} 1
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
        export(&mut out, &db, &[account(1), account(2)], &run).await;
        let ready: Vec<&str> = out
            .lines()
            .filter_map(|l| l.strip_prefix("infinidysk_debrid_account_ready"))
            .collect();
        assert_eq!(
            ready,
            [
                "{account=\"a \\\"b\\\"\",service=\"real_debrid\"} 0",
                "{account=\"a \\\"b\\\" 2\",service=\"real_debrid\"} 0",
            ]
        );
        assert!(out.ends_with("infinidysk_torrent_jobs{state=\"failed\"} 0\n"));
        assert!(!out.contains("placeholder"), "{out}");
    }
}
