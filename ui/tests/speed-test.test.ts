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
  estimate_bytes: 1_300_000_000,
  limit_mb_per_s: 50,
  remaining_quota_bytes: null,
  revision: "r1",
  route: "direct",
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

test("progress covers the warm-up and the measured window", () => {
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
  assert.equal(s.timedPercent(sample), 25);
  assert.equal(s.timedPercent({ ...sample, elapsed_ms: 20_000 }), 100);
  assert.equal(s.timedPercent(null), undefined);
});

test("a stored speed shows counts only when it has them and they differ", () => {
  const speed: s.Speed = { at: 0, mb_per_s: 94.2 };
  // An older record: no counts, nothing invented.
  assert.equal(s.speedConnections(speed, 50), null);
  assert.equal(s.speedDepth(speed, 4), null);
  const full = { ...speed, configured_connections: 50, sustained_connections: 50, depth: 4 };
  assert.equal(s.speedConnections(full, 50), null);
  assert.equal(s.speedDepth(full, 4), null);
  assert.deepEqual(s.speedConnections({ ...full, sustained_connections: 28 }, 50), { sustained: 28, of: 50 });
  // Measured at another connection limit or depth than the saved one.
  assert.deepEqual(s.speedConnections(full, 40), { sustained: 50, of: 50 });
  assert.equal(s.speedDepth(full, 8), 4);
});
