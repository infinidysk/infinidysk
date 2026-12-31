import assert from "node:assert/strict";
import { test } from "node:test";
import { canReconnect, clientSaves, refusesAll, serves, suggestedPolicy, type TorrentClient, usernameFor } from "../src/debrid.ts";

const client = (change: Partial<TorrentClient> = {}): TorrentClient => ({
  id: "00000000-0000-4000-8000-000000000001",
  name: "Sonarr",
  username: "sonarr",
  password: "********",
  account: "a",
  downloads: false,
  ...change,
});

test("a login that moves to another account sends its choice after the account", () => {
  const moved = client({ account: "b", downloads: true });
  assert.deepEqual(clientSaves(client(), moved), [{ ...moved, downloads: null }, moved]);
  // Without a choice there is nothing left to send.
  assert.deepEqual(clientSaves(client(), client({ account: "b", downloads: null })), [client({ account: "b", downloads: null })]);
});

test("a login goes in one save when the server keeps its choice", () => {
  for (const [saved, next] of [
    [undefined, client()],
    [client(), client({ downloads: true })],
    [client({ account: null, downloads: null }), client()],
    [client(), client({ account: null, downloads: null })],
  ] as const) {
    assert.deepEqual(clientSaves(saved, next), [next]);
  }
});

test("a login refuses everything until it has an account and a choice", () => {
  assert.equal(refusesAll(client({ account: null })), "no_account");
  assert.equal(refusesAll(client({ downloads: null })), "no_choice");
  assert.equal(refusesAll(client({ downloads: false })), null);
  assert.equal(refusesAll(client({ downloads: true })), null);
});

test("the suggestion lets something through on every install", () => {
  assert.equal(suggestedPolicy("torbox", false), "strict");
  assert.equal(suggestedPolicy("torbox", true), "strict");
  assert.equal(suggestedPolicy("real_debrid", true), "strict");
  assert.equal(suggestedPolicy("real_debrid", false), "downloads");
});

test("files play while an allowance is used up, and an account that is off cannot reconnect", () => {
  assert.ok(serves("ready") && serves("quota"));
  for (const state of ["checking", "unauthorized", "plan"] as const) assert.ok(!serves(state) && canReconnect(state));
  for (const state of ["disabled", "removed"] as const) assert.ok(!serves(state) && !canReconnect(state));
});

test("a username comes from the name and is free", () => {
  assert.equal(usernameFor("Sonarr 4K", []), "sonarr-4k");
  assert.equal(usernameFor("  Séries (TV) ", ["other"]), "series-tv");
  assert.equal(usernameFor("Sonarr", ["SONARR", "sonarr-2"]), "sonarr-3");
  assert.equal(usernameFor("!", []), "app");
});
