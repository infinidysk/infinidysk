// The speed test job rules in `src/speed-test.ts` are pure, so Node runs them as they are: `npm test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as s from "../src/speed-test.ts";

const run: s.Run = {
  provider_id: "p",
  name: "Primary",
  state: "running",
  configured_connections: 50,
  received_bytes: 0,
  saved: false,
  warnings: [],
};

function job(id: string, state: s.RunState): s.Job {
  return { id, state, route: "direct", budget_bytes: 1e9, ignore_download_limit: false, providers: [{ ...run, state }] };
}

const preview: s.Preview = {
  block_consent_required: false,
  depth: 4,
  estimate_bytes: 1_300_000_000,
  in_flight_bytes: 207_700_000,
  limit_mb_per_s: 50,
  remaining_quota_bytes: null,
  revision: "r1",
  route: "direct",
  tested_connections: 48,
};

test("a dialog shows only its own job, and waits for a read from after its start", () => {
  const since = 1000;
  // The previous job, read before the start answered: still waiting, never shown as ours.
  assert.deepEqual(s.viewOf({ job: job("old", "done") }, 900, "new", since), { kind: "waiting" });
  assert.deepEqual(s.viewOf(undefined, 2000, "new", since), { kind: "waiting" });
  const mine = job("new", "pending");
  assert.deepEqual(s.viewOf({ job: mine }, 1100, "new", since), { kind: "job", job: mine });
  // A read from after the start without our job: a restart or a newer job replaced it.
  assert.deepEqual(s.viewOf({ job: job("newer", "running") }, 1100, "new", since), { kind: "gone" });
  assert.deepEqual(s.viewOf({ job: null }, 1100, "new", since), { kind: "gone" });
});

test("the status is read until the followed job ends", () => {
  const track: s.Track = { kind: "job", id: "a", since: 0 };
  assert.ok(s.watching(track, { kind: "waiting" }));
  for (const state of ["pending", "running", "stopping"] as const) assert.ok(s.watching(track, { kind: "job", job: job("a", state) }));
  for (const state of ["done", "failed", "cancelled"] as const) assert.ok(!s.watching(track, { kind: "job", job: job("a", state) }));
  assert.ok(!s.watching(track, { kind: "gone" }));
  assert.ok(!s.watching({ kind: "draft" }, null));
  assert.ok(!s.watching({ kind: "starting" }, null));
});

test("closing stops the followed job only while it may still run", () => {
  const track: s.Track = { kind: "job", id: "a", since: 0 };
  assert.equal(s.stopOnClose(track, { kind: "waiting" }), "a");
  assert.equal(s.stopOnClose(track, { kind: "job", job: job("a", "pending") }), "a");
  assert.equal(s.stopOnClose(track, { kind: "job", job: job("a", "running") }), "a");
  // Already told, ended, or replaced by another job: nothing to stop.
  assert.equal(s.stopOnClose(track, { kind: "job", job: job("a", "stopping") }), null);
  assert.equal(s.stopOnClose(track, { kind: "job", job: job("a", "done") }), null);
  assert.equal(s.stopOnClose(track, { kind: "gone" }), null);
  // Nothing started yet; a start in flight is stopped by its own answer.
  assert.equal(s.stopOnClose({ kind: "draft" }, null), null);
  assert.equal(s.stopOnClose({ kind: "starting" }, null), null);
});

test("a start that answers after the dialog closed stops the job it created", () => {
  assert.deepEqual(s.afterStart(true, "a", 5), { stop: "a" });
  assert.deepEqual(s.afterStart(false, "a", 5), { follow: { kind: "job", id: "a", since: 5 } });
});

test("ignoring the download limit drops the capped estimate", () => {
  assert.equal(s.shownEstimate(preview, false), 1_300_000_000);
  assert.equal(s.shownEstimate(preview, true), null);
  // Without a limit there is nothing to ignore, and the estimate stands.
  assert.equal(s.shownEstimate({ ...preview, limit_mb_per_s: null }, true), 1_300_000_000);
  assert.equal(s.shownEstimate({ ...preview, estimate_bytes: null }, false), null);
});

const sample = {
  articles: 0,
  bytes: 0,
  decoded_bytes: 0,
  depth: 4,
  elapsed_ms: 3000,
  repeats: 0,
  seconds_mb_per_s: [],
  stalls: 0,
  warming: false,
  warmup_ms: 2000,
  window_articles: 0,
  window_bytes: 0,
  window_ms: 10_000,
};

test("progress covers the warm-up and the measured window", () => {
  assert.equal(s.timedPercent(sample), 25);
  assert.equal(s.timedPercent({ ...sample, elapsed_ms: 20_000 }), 100);
  assert.equal(s.timedPercent(null), undefined);
});

test("only a done run shows a measured result, and a live rate only while the window runs", () => {
  const measured = { ...sample, mb_per_s: 47.2 };
  assert.equal(s.shownRate(run), null);
  const warming = { ...run, phase: "warming_up" as const, sample: { ...sample, warming: true } };
  assert.deepEqual(s.shownRate(warming), { kind: "warming" });
  assert.deepEqual(s.shownRate({ ...run, phase: "measuring", sample: measured }), { kind: "window", mb_per_s: 47.2 });
  // Cleanup reads replies after the window; the rate waits for the verified result.
  assert.deepEqual(s.shownRate({ ...run, phase: "cleaning_up", sample: measured }), { kind: "checking" });
  assert.deepEqual(s.shownRate({ ...run, state: "done", sample: measured }), { kind: "result", mb_per_s: 47.2 });
  // A stopped or failed run carries a rate from an older server: never shown as measured.
  for (const state of ["stopping", "cancelled", "failed"] as const) {
    assert.deepEqual(s.shownRate({ ...run, state, phase: "cleaning_up", sample: measured }), { kind: "none" });
  }
});

test("a stored speed shows counts only when it has them and they differ", () => {
  const speed: s.Speed = { at: 0, mb_per_s: 94.2 };
  // An older record: no counts, nothing invented.
  assert.equal(s.speedConnections(speed, 50), null);
  assert.equal(s.speedDepth(speed, 4), null);
  const full = { ...speed, configured_connections: 50, sustained_connections: 50, reserved_connections: 0, depth: 4 };
  assert.equal(s.speedConnections(full, 50), null);
  assert.equal(s.speedDepth(full, 4), null);
  assert.deepEqual(s.speedConnections({ ...full, sustained_connections: 28, reserved_connections: 2 }, 50), {
    productive: 28,
    reserved: 2,
    configured: 50,
  });
  // A healthy pool can have fewer productive connections solely because of its playback reserve.
  assert.deepEqual(s.speedConnections({ ...full, sustained_connections: 48, reserved_connections: 2 }, 50), {
    productive: 48,
    reserved: 2,
    configured: 50,
  });
  // Measured at another connection limit or depth than the saved one.
  assert.deepEqual(s.speedConnections(full, 40), { productive: 50, reserved: 0, configured: 50 });
  assert.equal(s.speedDepth(full, 8), 4);
  // A record without the reserved count says nothing about it.
  assert.deepEqual(s.speedConnections({ ...speed, configured_connections: 10, sustained_connections: 8 }, 10), {
    productive: 8,
    reserved: null,
    configured: 10,
  });
});

test("a start submits the typed budget, held to the remaining quota shown", () => {
  assert.equal(s.submittedBudget(5e9, 2e9), 2e9);
  assert.equal(s.submittedBudget(1e9, 2e9), 1e9);
  assert.equal(s.submittedBudget(5e9, null), 5e9);
  assert.equal(s.submittedBudget(5e9, undefined), 5e9);
});

test("suggested budget leaves room above the in-flight reserve, estimate or limit", () => {
  // With a comparable estimate, rounds up with headroom above the estimate.
  assert.equal(s.suggestedBudgetMb(preview, false), 2000);
  // Ignoring the limit drops the estimate and falls back to the uncapped floor rule.
  assert.equal(s.suggestedBudgetMb(preview, true), 2000);
  // High connections × depth (e.g. 149 × 16 ≈ 2.43 GB in flight) suggests well above 2000 MB.
  const wide: s.Preview = {
    ...preview,
    tested_connections: 149,
    depth: 16,
    in_flight_bytes: 2_432_824_320,
    estimate_bytes: null,
    limit_mb_per_s: null,
  };
  assert.equal(s.suggestedBudgetMb(wide, false), 5000);
  // A low download limit without a recent speed keeps the suggestion proportional.
  const capped: s.Preview = {
    ...preview,
    tested_connections: 8,
    depth: 2,
    in_flight_bytes: 18_621_440,
    estimate_bytes: null,
    limit_mb_per_s: 10,
  };
  assert.equal(s.suggestedBudgetMb(capped, false), 200);
  assert.equal(s.suggestedBudgetMb(capped, true), 2000);
  // A remaining quota below the suggestion holds it, rounded down to whole MB.
  assert.equal(s.suggestedBudgetMb({ ...capped, remaining_quota_bytes: 1_000_400_000 }, true), 1000);
  assert.equal(s.suggestedBudgetMb({ ...capped, remaining_quota_bytes: 5_000_000_000 }, true), 2000);
  // A quota under 1 MB suggests that quota, never more; the dialog warns about it.
  assert.equal(s.suggestedBudgetMb({ ...capped, remaining_quota_bytes: 400_000 }, true), 0.4);
  // Whole MB that would fall to the in-flight reserve suggests the exact quota instead, which clears it.
  const small: s.Preview = { ...capped, in_flight_bytes: 1_200_000 };
  assert.equal(s.suggestedBudgetMb({ ...small, remaining_quota_bytes: 1_500_000 }, true), 1.5);
  assert.equal(s.suggestedBudgetMb({ ...small, remaining_quota_bytes: 2_500_000 }, true), 2);
});
