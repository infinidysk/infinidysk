import assert from "node:assert/strict";
import { test } from "node:test";
import { signInWait } from "../src/auth-throttle.ts";

const now = Date.UTC(2026, 11, 20, 12, 0, 0);
const dateAfter = (seconds: number) => new Date(now + seconds * 1000).toUTCString();

test("a 429 counts down Retry-After seconds or the time left until the HTTP date", () => {
  assert.equal(signInWait(429, "2", now), 2);
  assert.equal(signInWait(429, dateAfter(60), now + 250), 59.75);
});

test("short or unusable waits and other statuses keep the original error", () => {
  for (const value of [null, "", "  ", "invalid", "-5", "0", "1", dateAfter(-60), dateAfter(1)]) {
    assert.equal(signInWait(429, value, now), null, String(value));
  }
  assert.equal(signInWait(401, "60", now), null);
});
