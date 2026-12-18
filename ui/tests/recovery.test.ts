// The Fetch recovery data report sentences in `src/recovery.ts` are pure, so Node runs them as they are: `npm test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import type { TFunction } from "i18next";
import type { Schemas } from "../src/api/client";
import * as r from "../src/recovery.ts";

// Returns the message ID and its values, so a test sees which sentences a report gets.
const t = ((key: string, values?: Record<string, unknown>) => (values ? `${key} ${JSON.stringify(values)}` : key)) as unknown as TFunction;
const keys = (text: string) => text.split(/ (?=maintenance\.)/).map((s) => s.split(" ")[0]);

const recovery: Schemas["RecoveryReport"] = {
  sources: 40,
  covered_sources: 10,
  unknown_inventory_sources: 5,
  sets: 30,
  complete_sets: 8,
  unindexed_sets: 6,
  packets: 200,
  packet_bytes: 500_000_000,
  unsized_sets: 6,
  unsized_packets: 96,
  budget_bytes: 1_000_000_000,
  used_bytes: 1_000_000_000,
  saved_indexes: 3,
  saved_packets: 120,
  skipped_sources: 2,
  budget_exhausted: true,
};

const report = (dry_run: boolean, outcome: Schemas["RunOutcome"] = "finished"): Schemas["MaintenanceReport"] => ({
  at_ms: 0,
  checked: 25,
  databases: [],
  deferred: 0,
  dry_run,
  finished_ms: 0,
  folders_removed: 0,
  job: "fetch-recovery-data",
  newly_unlinked: 0,
  outcome,
  removed: 0,
  removed_bytes: 0,
  skipped_open: 0,
  trigger: "manual",
  unlinked: 0,
  unlinked_bytes: 0,
  warnings: [],
  recovery,
});

test("a dry run shows the estimate, its unknown parts and its uncertainty", () => {
  const text = r.recoverySummary(t, report(true), recovery);
  assert.deepEqual(keys(text), [
    "maintenance.recovery.estimate.sources",
    "maintenance.recovery.estimate.sets",
    "maintenance.recovery.estimate.packets",
    "maintenance.recovery.estimate.unsized",
    "maintenance.recovery.estimate.unknown_sources",
    "maintenance.recovery.estimate.uncertain",
  ]);
  assert.match(text, /"size":"500\.0 MB"/);
  assert.equal(r.recoverySummary(t, report(true), { ...recovery, sources: 0 }), "maintenance.recovery.estimate.no_sources maintenance.recovery.estimate.uncertain");
});

test("a real run shows what it saved and downloaded, skips and why it stopped", () => {
  const text = r.recoverySummary(t, report(false), recovery);
  assert.deepEqual(keys(text), [
    "maintenance.recovery.run.visited",
    "maintenance.recovery.run.saved_packets",
    "maintenance.recovery.run.saved_indexes",
    "maintenance.recovery.run.downloaded",
    "maintenance.recovery.run.skipped",
    "maintenance.recovery.run.budget_exhausted",
  ]);
  const cancelled = { ...recovery, budget_exhausted: false, saved_indexes: 0, saved_packets: 0, skipped_sources: 0 };
  assert.deepEqual(keys(r.recoverySummary(t, report(false, "cancelled"), cancelled)), [
    "maintenance.recovery.run.visited",
    "maintenance.recovery.run.saved_no_packets",
    "maintenance.recovery.run.downloaded",
    "maintenance.recovery.run.partial",
  ]);
});
