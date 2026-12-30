//! Collect recovery packets on request or in the daily window. A dry run consults
//! only the local catalog. No part of the job claims or schedules a repair.

use std::sync::Arc;
use std::time::Duration;

use infinidysk_db::now_ms;
use infinidysk_db::repair_bucket::{CollectionEstimate, Cursor, MAX_PAGE};
use infinidysk_nntp::RunBudget;
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

use super::{Maintenance, MaintenanceReport, Order, Settings, Stop};
use crate::repair::bucket::{Session, collect};

const CURSOR: &str = "maintenance.recovery_cursor";
const MB: u64 = 1_000_000;

#[derive(Clone, Debug, Default, Serialize, ToSchema)]
pub struct RecoveryReport {
    // Never offer an old destination's estimate when confirming a new run.
    #[serde(skip)]
    destination: [u8; 32],
    /// Imported sources and sources known to hold the complete target.
    sources: u64,
    covered_sources: u64,
    /// No complete set list, so these sources have no reliable total.
    unknown_inventory_sources: u64,
    sets: u64,
    complete_sets: u64,
    unindexed_sets: u64,
    /// Missing recovery packets with a known slice size, before the run.
    pub(super) packets: u64,
    /// Packet content, not the cost of discovery and whole article downloads.
    pub(super) packet_bytes: u64,
    unsized_sets: u64,
    unsized_packets: u64,
    /// Per-run provider allowance and charges including uncertain transfers.
    budget_bytes: u64,
    pub(super) used_bytes: u64,
    saved_indexes: u64,
    pub(super) saved_packets: u64,
    skipped_sources: u64,
    budget_exhausted: bool,
}

impl RecoveryReport {
    fn estimate(e: CollectionEstimate, budget_bytes: u64, destination: [u8; 32]) -> Self {
        Self {
            destination,
            sources: e.sources,
            covered_sources: e.covered_sources,
            unknown_inventory_sources: e.unknown_inventory_sources,
            sets: e.sets,
            complete_sets: e.complete_sets,
            unindexed_sets: e.unindexed_sets,
            packets: e.packets,
            packet_bytes: e.packet_bytes,
            unsized_sets: e.unsized_sets,
            unsized_packets: e.unsized_packets,
            budget_bytes,
            ..Self::default()
        }
    }

    pub(super) fn current(&self, session: Option<&Session>) -> bool {
        session.is_some_and(|s| s.binding.destination == self.destination)
    }
}

pub(super) fn ready(settings: &Settings, session: Option<&Session>) -> Result<u64, &'static str> {
    let session = session
        .filter(|s| s.write_mode.is_some() && !s.cancel.is_cancelled())
        .ok_or("Connect the repair bucket and resume uploads first.")?;
    if !session.save_recovery
        || !settings.par2_bucket.enabled
        || !settings.par2_bucket.save_recovery
    {
        return Err(
            "Under Health monitoring, enable PAR2 repair in Advanced settings and Save recovery data in PAR2 storage. Restart to apply PAR2 repair.",
        );
    }
    let budget = u64::from(settings.maintenance.recovery_download_mb) * MB;
    if budget < RunBudget::RESERVE {
        return Err("Set a download budget for recovery data first.");
    }
    Ok(budget)
}

impl Maintenance {
    pub(super) async fn fetch_recovery(
        &self,
        order: &Order,
        cancel: &CancellationToken,
        report: &mut MaintenanceReport,
    ) -> Result<(), Stop> {
        let settings = self.settings().await;
        let session = self.parts.repairs.bucket_session();
        let budget = ready(&settings, session.as_deref())
            .map_err(|reason| Stop::Reason(reason.to_owned()))?;
        let session = session.ok_or(Stop::Cancelled)?;
        self.parts.live.step("Checking saved recovery data", None);
        let destination = session.binding.destination;
        let estimate = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Stop::Cancelled),
            () = session.cancel.cancelled() => return Err(Stop::Cancelled),
            result = self.parts.db.collection_estimate(&destination) => result?,
        };
        let totals =
            report
                .recovery
                .insert(RecoveryReport::estimate(estimate, budget, destination));
        if order.dry_run {
            report.checked = totals.sources;
            return Ok(());
        }

        self.parts.live.step(
            "Fetching recovery data",
            Some(totals.sources.saturating_sub(totals.covered_sources)),
        );
        let allowance = Arc::new(RunBudget::new(budget));
        // The guard also stops blocking discovery if shutdown drops the scheduled task.
        let stop = cancel.child_token().drop_guard();
        let result = {
            let mut work = std::pin::pin!(self.collect(
                &session,
                &allowance,
                stop.token(),
                totals,
                &mut report.checked
            ));
            tokio::select! {
                biased;
                () = stop.token().cancelled() => Err(Stop::Cancelled),
                () = session.cancel.cancelled() => Err(Stop::Reason("Bucket access changed. Run the job again to resume.".into())),
                result = self.wait_for_other_work(budget) => result,
                result = &mut work => result,
            }
        };
        drop(stop);
        // Count outstanding reservations conservatively when a transfer was interrupted.
        totals.used_bytes = budget.saturating_sub(allowance.remaining());
        totals.budget_exhausted = allowance.exhausted();
        result
    }

    async fn wait_for_other_work(&self, budget: u64) -> Result<(), Stop> {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.check_idle().await?;
            let current = self
                .parts
                .config
                .read()
                .await
                .settings()
                .maintenance
                .recovery_download_mb;
            if u64::from(current) * MB != budget {
                return Err(Stop::Reason(
                    "The download budget changed. Run the job again to resume.".into(),
                ));
            }
        }
    }

    async fn check_idle(&self) -> Result<(), Stop> {
        if self.parts.health.playback_active()
            || !self.parts.queue.active().is_empty()
            || self.parts.db.par2_due(now_ms()).await?
        {
            return Err(Stop::Reason(
                "Paused for playback, import or repair. Run the job again to resume.".into(),
            ));
        }
        Ok(())
    }

    async fn collect(
        &self,
        session: &Arc<Session>,
        allowance: &Arc<RunBudget>,
        cancel: &CancellationToken,
        totals: &mut RecoveryReport,
        visited: &mut u64,
    ) -> Result<(), Stop> {
        let mut cursor = self
            .stored::<String>(CURSOR)
            .await
            .and_then(|text| text.parse::<Cursor>().ok())
            .unwrap_or_default();
        loop {
            let page = self
                .parts
                .db
                .collection_page(&session.binding.destination, &cursor, MAX_PAGE)
                .await?;
            for candidate in page.candidates {
                if allowance.exhausted() {
                    return Ok(());
                }
                self.check_idle().await?;
                let source = self.parts.db.repair_source(candidate.owner).await?;
                if let Some(source) = source
                    .filter(|s| s.nzb() == candidate.nzb && s.generation() == candidate.generation)
                {
                    *visited += 1;
                    self.parts.live.done(*visited);
                    let saved = collect::source(
                        &self.parts.db,
                        &self.parts.client,
                        session,
                        &source,
                        allowance,
                        cancel,
                    )
                    .await?;
                    totals.saved_indexes += saved.indexes;
                    totals.saved_packets += saved.packets;
                    totals.skipped_sources += u64::from(saved.skipped);
                    if allowance.exhausted() {
                        // Retry a partially collected source from its verified rows.
                        return Ok(());
                    }
                }
                cursor.advance(&candidate);
                self.store(CURSOR, &cursor.to_string()).await;
            }
            if page.older_end {
                cursor.rewind();
                self.store(CURSOR, &cursor.to_string()).await;
                return Ok(());
            }
        }
    }
}
