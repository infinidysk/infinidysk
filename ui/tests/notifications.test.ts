// The notification destination draft rules in `src/notifications.ts` are pure, so Node runs them as they are: `npm test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as n from "../src/notifications.ts";

const MASK = "********";

const savedGotify: n.Destination = {
  id: "a",
  name: "Home",
  enabled: true,
  allow_private: true,
  events: ["queue.import.failed"],
  service: { kind: "gotify", url: MASK, token: MASK },
};

test("a replacement receiver's results stay hidden until its settings revision loads", () => {
  const report = {
    revision: "new",
    destinations: [{ id: savedGotify.id, last_success_ms: 123, dropped: 2, sending: false }],
    dropped: 2,
  };
  assert.equal(n.currentReport(report, "old"), undefined);
  assert.equal(n.currentReport(report, undefined), undefined);
  assert.equal(n.currentReport(undefined, "new"), undefined);
  assert.equal(n.currentReport(report, "new"), report);
});

test("a new destination sends every event except routine completions", () => {
  assert.deepEqual(n.blankDestination("x").events, ["queue.import.failed", "health.action_needed", "provider.unavailable", "provider.recovered"]);
});

test("another kind drops the stored values and the private address choice", () => {
  const telegram = n.withKind(savedGotify, savedGotify, "telegram");
  assert.deepEqual(telegram.service, { kind: "telegram", token: "", chat_id: "", topic_id: null });
  assert.equal(telegram.allow_private, false);
  const ntfy = n.withKind(savedGotify, savedGotify, "ntfy");
  assert.deepEqual(ntfy.service, { kind: "ntfy", url: "", topic: "", token: "" });
  assert.equal(ntfy.allow_private, false);
  // Back to the saved kind: the stored values and the choice come back.
  assert.deepEqual(n.withKind(telegram, savedGotify, "gotify"), savedGotify);
});

test("a new URL clears the stored token, and the saved URL brings it back", () => {
  const moved = n.withUrl(savedGotify, savedGotify, "https://elsewhere.example");
  assert.deepEqual(moved.service, { kind: "gotify", url: "https://elsewhere.example", token: "" });
  assert.equal(n.keepsStored(moved, savedGotify, "token"), false);
  assert.equal(n.needsReentry(moved, savedGotify, "token"), true);
  assert.equal(n.complete(moved.service), false);
  assert.deepEqual(n.withUrl(moved, savedGotify, MASK), savedGotify);
  // A token the user typed stays when the URL goes back.
  const typed = { ...moved, service: n.setText(moved.service, "token", "new") };
  assert.equal(n.text(n.withUrl(typed, savedGotify, MASK).service, "token"), "new");
});

test("a new URL clears every stored ntfy value, optional ones too", () => {
  const saved: n.Destination = { ...savedGotify, service: { kind: "ntfy", url: MASK, topic: MASK, token: MASK } };
  const moved = n.withUrl(saved, saved, "https://ntfy.example");
  assert.deepEqual(moved.service, { kind: "ntfy", url: "https://ntfy.example", topic: "" });
  assert.equal(n.needsReentry(moved, saved, "token"), true);
  // The token is optional; the topic is not.
  assert.equal(n.complete(n.setText(moved.service, "topic", "alerts")), true);
});

test("a new URL sends an explicit empty credential unless the user supplied a replacement", () => {
  for (const service of [
    { kind: "ntfy", url: MASK, topic: MASK, token: MASK },
    { kind: "webhook", url: MASK, secret: MASK },
  ] as const) {
    const field = service.kind === "ntfy" ? "token" : "secret";
    const saved: n.Destination = { ...savedGotify, service };
    const moved = n.withUrl(saved, saved, "https://new.example");
    if (service.kind === "ntfy") moved.service = n.setText(moved.service, "topic", "alerts");
    const payload = JSON.parse(JSON.stringify(n.forSubmission(moved)));
    assert.equal(payload.service[field], "");
    assert.equal(payload.service.url, "https://new.example");
    // A test send must leave the draft able to restore the original credential.
    assert.equal(n.text(n.withUrl(moved, saved, MASK).service, field), MASK);
    const value = service.kind === "ntfy" ? "new-token" : " two words ";
    const replaced = { ...moved, service: n.setText(moved.service, field, value) };
    assert.equal(n.text(n.forSubmission(replaced).service, field), value);
    assert.equal(n.text(n.forSubmission(saved).service, field), MASK);
  }
});

test("restoring the saved URL restores only automatically cleared credentials", () => {
  for (const service of [
    { kind: "ntfy", url: MASK, topic: MASK, token: MASK },
    { kind: "webhook", url: MASK, secret: MASK },
  ] as const) {
    const field = service.kind === "ntfy" ? "token" : "secret";
    const saved: n.Destination = { ...savedGotify, service };
    const moved = n.withUrl(saved, saved, "https://new.example");
    assert.deepEqual(n.withUrl(moved, saved, MASK), saved);
    const removed = { ...saved, service: n.setText(service, field, "") };
    const changed = n.withUrl(removed, saved, "https://new.example");
    assert.equal(n.needsReentry(changed, saved, field), false);
    assert.deepEqual(n.withUrl(changed, saved, MASK), removed);
    const cleared = { ...moved, service: n.setText(moved.service, field, "") };
    assert.deepEqual(n.withUrl(cleared, saved, MASK), removed);
    assert.equal(n.text(saved.service, field), MASK);
  }
});

test("services without a URL keep their stored values", () => {
  const saved: n.Destination = { ...savedGotify, service: { kind: "pushover", token: MASK, user_key: MASK } };
  assert.equal(n.keepsStored(saved, saved, "token"), true);
  assert.equal(n.complete(saved.service), true);
  // A new destination with the same values has nothing stored.
  assert.equal(n.keepsStored(saved, undefined, "token"), false);
});

test("a typed webhook secret keeps its spaces, and other fields are trimmed", () => {
  assert.equal(n.entered("secret", " two words "), " two words ");
  assert.equal(n.entered("token", " two words "), "two words");
  assert.equal(n.entered("url", "  "), "");
});

test("a test needs every required field and a URL that parses", () => {
  const blank = n.blankService("webhook");
  assert.equal(n.incomplete(blank), "missing");
  assert.equal(n.incomplete(n.setText(blank, "url", "not a url")), "url");
  assert.equal(n.complete(n.setText(blank, "url", "not a url")), false);
  assert.equal(n.incomplete(n.setText(blank, "url", "https://example.com/notify")), null);
  // A stored URL is masked, and still counts.
  assert.equal(n.incomplete({ kind: "webhook", url: MASK, secret: "" }), null);
  // Services without a URL only need their fields filled.
  assert.equal(n.incomplete({ kind: "telegram", token: "t", chat_id: "1", topic_id: null }), null);
});
