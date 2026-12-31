//! Maintenance jobs, their daily window and backups.

use super::{Error, invalid};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ops::RangeInclusive;
use utoipa::ToSchema;

/// Maintenance jobs and the daily window they run in (`infinidysk-lab:docs/maintenance-policy.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Maintenance {
    pub window: MaintenanceWindow,
    /// Jobs that run in the window, once each per window.
    #[serde(deserialize_with = "known_jobs")]
    pub scheduled: Vec<MaintenanceJob>,
    pub backup: BackupSettings,
    /// Optional collection only. A zero allowance prevents new Usenet downloads.
    pub recovery_download_mb: u32,
    /// Remove unread downloads: a download goes once none of its files was read through
    /// FUSE or `WebDAV` for this many days.
    pub unread_days: u16,
    /// Remove unread downloads: the category folders under `/content` it may remove from,
    /// matched case-insensitively as literal folder names; empty means every eligible folder.
    pub unread_categories: Vec<String>,
}

impl Default for Maintenance {
    fn default() -> Self {
        Self {
            window: MaintenanceWindow::default(),
            scheduled: vec![MaintenanceJob::RemoveDeadLinks],
            backup: BackupSettings::default(),
            recovery_download_mb: 0,
            unread_days: 30,
            unread_categories: Vec::new(),
        }
    }
}

/// A run must be able to reserve one large Usenet article. Zero disables downloads.
pub(super) const MIN_RECOVERY_MB: u64 = infinidysk_nntp::RunBudget::RESERVE.div_ceil(1_000_000);

impl Maintenance {
    pub(super) const fn insufficient_budget(&self) -> bool {
        self.recovery_download_mb != 0 && (self.recovery_download_mb as u64) < MIN_RECOVERY_MB
    }
}

pub const UNREAD_DAYS: RangeInclusive<u16> = 7..=u16::MAX;

/// Where backups go and how many the backup job keeps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct BackupSettings {
    /// Absolute folder; empty means `backups` beside the database.
    pub dir: String,
    /// Scheduled and manual backups kept; pinned, uploaded and added ones are extra.
    pub keep: u16,
}

impl Default for BackupSettings {
    fn default() -> Self {
        Self {
            dir: String::new(),
            keep: 3,
        }
    }
}

pub const BACKUP_KEEP: RangeInclusive<u16> = 1..=100;

/// Daily, in server time, as `HH:MM`. An end at or before the start ends the next day.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct MaintenanceWindow {
    pub start: String,
    pub end: String,
}

impl Default for MaintenanceWindow {
    fn default() -> Self {
        Self {
            start: "03:00".to_owned(),
            end: "06:00".to_owned(),
        }
    }
}

impl MaintenanceWindow {
    /// `(start, end)` in minutes after midnight; `None` when either is not `HH:MM` or
    /// they are equal.
    #[must_use]
    pub fn minutes(&self) -> Option<(u16, u16)> {
        let (start, end) = (Self::time(&self.start)?, Self::time(&self.end)?);
        (start != end).then_some((start, end))
    }

    /// `HH:MM` in minutes after midnight.
    fn time(value: &str) -> Option<u16> {
        let (h, m) = value.split_once(':')?;
        if h.len() != 2 || m.len() != 2 {
            return None;
        }
        let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    }

    /// Each end on its own. Whether they differ is checked once both are known, since a
    /// variable can set one end and the saved settings the other.
    pub(super) fn check_times(&self) -> Result<(), Error> {
        for (path, value) in [
            ("maintenance.window.start", &self.start),
            ("maintenance.window.end", &self.end),
        ] {
            if Self::time(value).is_none() {
                return Err(invalid(
                    path,
                    "The window start and end must each be HH:MM".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// A maintenance job, in the order the window runs them.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum MaintenanceJob {
    /// Writes a checked copy of the SQLite library database and prunes old copies.
    BackupDatabase,
    /// Deletes downloads nothing in the library folders points to.
    RemoveUnlinked,
    /// Forgets torrent files that no Arr has any more and nothing else uses; always
    /// scheduled. Nothing at the debrid service is deleted.
    RemoveUnusedTorrentFiles,
    /// Deletes eligible downloads whose files nobody read during the retention window.
    RemoveUnreadDownloads,
    /// Removes library links and STRM files whose download is gone, and has the Arr
    /// search for it again.
    RemoveDeadLinks,
    /// Rewrites the SQLite databases without their unused space; always scheduled.
    CompactDatabase,
    /// Fetches useful PAR2 packets into the private bucket. Always runs last.
    FetchRecoveryData,
}

impl MaintenanceJob {
    pub const ALL: [Self; 7] = [
        Self::BackupDatabase,
        Self::RemoveUnlinked,
        Self::RemoveUnusedTorrentFiles,
        Self::RemoveUnreadDownloads,
        Self::RemoveDeadLinks,
        Self::CompactDatabase,
        Self::FetchRecoveryData,
    ];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::BackupDatabase => "backup-database",
            Self::RemoveUnlinked => "remove-unlinked",
            Self::RemoveUnusedTorrentFiles => "remove-unused-torrent-files",
            Self::RemoveUnreadDownloads => "remove-unread-downloads",
            Self::RemoveDeadLinks => "remove-dead-links",
            Self::CompactDatabase => "compact-database",
            Self::FetchRecoveryData => "fetch-recovery-data",
        }
    }

    /// Runs in every window; not part of the `scheduled` setting.
    #[must_use]
    pub const fn always_scheduled(self) -> bool {
        matches!(self, Self::CompactDatabase | Self::RemoveUnusedTorrentFiles)
    }

    #[must_use]
    pub const fn has_dry_run(self) -> bool {
        matches!(
            self,
            Self::RemoveUnlinked
                | Self::RemoveUnusedTorrentFiles
                | Self::RemoveUnreadDownloads
                | Self::RemoveDeadLinks
                | Self::FetchRecoveryData
        )
    }
}

/// Drops job ids this build does not know (stored by a newer one) and jobs that are
/// always scheduled.
fn known_jobs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<MaintenanceJob>, D::Error> {
    let ids = Vec::<Value>::deserialize(d)?;
    Ok(ids
        .into_iter()
        .filter_map(|id| serde_json::from_value::<MaintenanceJob>(id).ok())
        .filter(|job| !job.always_scheduled())
        .collect())
}
