// Fetch recovery data reports in whole sentences. Pure, so Node runs them as they are: `npm test`.
import type { TFunction } from "i18next";
import type { Schemas } from "./api/client";
import { bytes } from "./format.ts";

type Report = Schemas["MaintenanceReport"];
type Recovery = Schemas["RecoveryReport"];

/**
 * What the catalog says is still wanted, from a dry run or the start of a real run. Sizes leave out sets no saved
 * index measures and sources whose sets are not known yet, so each of those gets its own sentence.
 */
export function recoveryEstimate(t: TFunction, e: Recovery): string[] {
  if (!e.sources) return [t("maintenance.recovery.estimate.no_sources")];
  const sentences = [t("maintenance.recovery.estimate.sources", { count: e.sources, covered: e.covered_sources })];
  if (e.sets) {
    sentences.push(
      t("maintenance.recovery.estimate.sets", { count: e.sets, complete: e.complete_sets, unindexed: e.unindexed_sets }),
      e.packets
        ? t("maintenance.recovery.estimate.packets", { count: e.packets, size: bytes(e.packet_bytes) })
        : t("maintenance.recovery.estimate.no_sized_packets"),
    );
  }
  if (e.unsized_packets) {
    sentences.push(
      t("maintenance.recovery.estimate.unsized", {
        count: e.unsized_packets,
        in_sets: t("maintenance.recovery.estimate.unsized_in_sets", { count: e.unsized_sets }),
      }),
    );
  }
  if (e.unknown_inventory_sources) sentences.push(t("maintenance.recovery.estimate.unknown_sources", { count: e.unknown_inventory_sources }));
  return sentences;
}

/** A recovery run: the estimate for a dry run, what was saved and downloaded for a real one. */
export function recoverySummary(t: TFunction, r: Report, e: Recovery): string {
  if (r.dry_run) return [...recoveryEstimate(t, e), t("maintenance.recovery.estimate.uncertain")].join(" ");
  const sentences = [
    t("maintenance.recovery.run.visited", { count: r.checked, total: e.sources }),
    e.saved_packets ? t("maintenance.recovery.run.saved_packets", { count: e.saved_packets }) : t("maintenance.recovery.run.saved_no_packets"),
  ];
  if (e.saved_indexes) sentences.push(t("maintenance.recovery.run.saved_indexes", { count: e.saved_indexes }));
  sentences.push(t("maintenance.recovery.run.downloaded", { used: bytes(e.used_bytes), budget: bytes(e.budget_bytes) }));
  if (e.skipped_sources) sentences.push(t("maintenance.recovery.run.skipped", { count: e.skipped_sources }));
  if (e.budget_exhausted) sentences.push(t("maintenance.recovery.run.budget_exhausted"));
  else if (r.outcome === "cancelled" || r.outcome === "interrupted") sentences.push(t("maintenance.recovery.run.partial"));
  return sentences.join(" ");
}
