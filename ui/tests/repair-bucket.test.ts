// The repair bucket access and refresh rules in `src/repair-bucket.ts` are pure, so Node runs them as they are: `npm test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as b from "../src/repair-bucket.ts";

const status = (connection: b.BucketStatus["connection"], needs_write_test = false): b.BucketStatus => ({
  connection,
  needs_write_test,
  transfers: null,
});

test("a ready connection is uploading, paused or waiting for a write test", () => {
  assert.equal(b.access(status({ state: "ready", uploads: true })), "uploading");
  assert.equal(b.access(status({ state: "ready", uploads: false })), "paused");
  // The saved mode may still say active: without a tested write mode nothing uploads.
  assert.equal(b.access(status({ state: "ready", uploads: false }, true)), "needs_write_test");
  assert.equal(b.access(status({ state: "disabled" })), "experiment_off");
  assert.equal(b.access(status({ state: "mismatch" })), "mismatch");
});

test("bucket-only repairs are unreadable only when the state says so", () => {
  for (const a of ["uploading", "paused", "needs_write_test", "connecting"] as const) assert.equal(b.unreadable(a), false, a);
  for (const a of ["experiment_off", "off", "unbound", "reconnect", "unavailable", "mismatch"] as const) assert.equal(b.unreadable(a), true, a);
});

test("a read failure leaves the upload controls available", () => {
  const reading = { ...status({ state: "ready", uploads: false }), read_problem: "timeout" as const };
  assert.equal(b.problem(reading), "timeout");
  assert.equal(b.access(reading), "paused");
  assert.equal(b.bucketPoll(reading, 0), b.UNAVAILABLE_POLL_MS);
  assert.equal(b.problem(status({ state: "unavailable", problem: "credentials" })), "credentials");
  assert.equal(b.problem(status({ state: "connecting" })), undefined);
});

test("readable connections refresh counters even without active uploads", () => {
  assert.equal(b.bucketPoll(undefined, 5), false);
  assert.equal(b.bucketPoll(status({ state: "disabled" }), 5), false);
  assert.equal(b.bucketPoll(status({ state: "off", bound: true }), 5), false);
  assert.equal(b.bucketPoll(status({ state: "mismatch" }), 5), false);
  assert.equal(b.bucketPoll(status({ state: "connecting" }), 0), b.CONNECTING_POLL_MS);
  assert.equal(b.bucketPoll(status({ state: "unavailable", problem: "timeout" }), 0), b.UNAVAILABLE_POLL_MS);
  assert.equal(b.bucketPoll(status({ state: "ready", uploads: true }), 0), b.READS_POLL_MS);
  assert.equal(b.bucketPoll(status({ state: "ready", uploads: true }), 3), b.UPLOADS_POLL_MS);
  // Paused or untested uploads do not move, however many wait.
  assert.equal(b.bucketPoll(status({ state: "ready", uploads: false }), 3), b.READS_POLL_MS);
  assert.equal(b.bucketPoll(status({ state: "ready", uploads: false }, true), 3), b.READS_POLL_MS);
});

test("the PAR2 overview refreshes for uploads only while they move", () => {
  assert.equal(b.uploading(status({ state: "ready", uploads: true }), 2), true);
  assert.equal(b.uploading(status({ state: "ready", uploads: true }), 0), false);
  assert.equal(b.uploading(status({ state: "ready", uploads: false }), 2), false);
  assert.equal(b.uploading(undefined, 2), false);
});

test("a state this UI does not know is not called unreadable", () => {
  assert.equal(b.unreadable("later_state" as b.Access), false);
});
