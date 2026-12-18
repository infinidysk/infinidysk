// The PAR2 bucket settings rules in `src/par2-bucket.ts` are pure, so Node runs them as they are: `npm test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as b from "../src/par2-bucket.ts";

const MASK = "********";

const saved: b.Bucket = {
  enabled: true,
  save_recovery: false,
  endpoint: "https://s3.example.invalid",
  bucket: "repairs",
  region: "us-east-1",
  prefix: "infinidysk/",
  path_style: true,
  access_key_id: MASK,
  secret_access_key: MASK,
};

const check = (revision: string, ok = true): b.BucketCheck => ({
  ok,
  conditional_writes: "supported",
  write_mode: ok ? "conditional" : null,
  latency_ms: 40,
  steps: [],
  objects_left: 2,
  revision,
  fingerprint: "f",
});

test("a bucket save needs a passed test of the same connection at the current revision", () => {
  const off = { ...saved, enabled: false };
  // Turning it on needs a test; a passed one of these settings at this revision lets the save through.
  assert.equal(b.bucketGate(off, "r1", saved, undefined).blocked, true);
  assert.equal(b.bucketGate(off, "r1", saved, { bucket: saved, check: check("r1") }).blocked, false);
  // A save since the test, a failed test or a test of another endpoint does not count.
  const stale = b.bucketGate(off, "r2", saved, { bucket: saved, check: check("r1") });
  assert.deepEqual([stale.blocked, stale.stale], [true, true]);
  assert.equal(b.bucketGate(off, "r1", saved, { bucket: saved, check: check("r1", false) }).blocked, true);
  const other = { ...saved, endpoint: "https://s3.other.invalid" };
  assert.equal(b.bucketGate(off, "r1", saved, { bucket: other, check: check("r1") }).blocked, true);
  // While on, only a connection change needs one; saving recovery data or turning it off does not.
  assert.equal(b.bucketGate(saved, "r1", { ...saved, save_recovery: true }, undefined).blocked, false);
  assert.equal(b.bucketGate(saved, "r1", other, undefined).blocked, true);
  const turningOff = b.bucketGate(saved, "r1", off, undefined);
  assert.deepEqual([turningOff.blocked, turningOff.turningOff], [false, true]);
});

test("kept keys go only to their destination and a new key ID needs its secret", () => {
  const none = { keyId: false, secret: false };
  // The server normalizes case, a trailing slash, the default port and the prefix's slashes.
  const same = { ...saved, endpoint: "HTTPS://S3.EXAMPLE.INVALID:443/", prefix: "/infinidysk" };
  assert.equal(b.keyProblem(same, saved, none), null);
  for (const moved of [{ bucket: "elsewhere" }, { region: "eu-central-1" }, { prefix: "other/" }, { path_style: false }]) {
    assert.equal(b.keyProblem({ ...saved, ...moved }, saved, none), "moved", JSON.stringify(moved));
  }
  assert.equal(b.keyProblem({ ...saved, bucket: "elsewhere" }, saved, { keyId: true, secret: false }), "env_moved");
  // Both keys entered: any destination.
  const fresh = { ...saved, bucket: "elsewhere", access_key_id: "id", secret_access_key: "secret" };
  assert.equal(b.keyProblem(fresh, saved, none), null);
  assert.equal(b.keyProblem({ ...saved, access_key_id: "other-id" }, saved, none), "rekeyed");
  // Nothing saved yet: nothing is kept.
  const empty = { ...saved, access_key_id: "", secret_access_key: "" };
  assert.equal(b.keyProblem({ ...fresh, secret_access_key: "" }, empty, none), null);
});
