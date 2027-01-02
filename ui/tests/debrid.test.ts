import assert from "node:assert/strict";
import { test } from "node:test";
import {
  type AccountHealth,
  accountTone,
  type AccountView,
  canReconnect,
  clientSaves,
  inTrouble,
  refusesAll,
  serves,
  suggestedPolicy,
  type TorrentClient,
  troubledFiles,
  usernameFor,
} from "../src/debrid.ts";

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

test("files play while an allowance is used up, and only what can come back by itself reconnects", () => {
  assert.ok(serves("ready") && serves("quota"));
  for (const state of ["checking", "plan"] as const) assert.ok(!serves(state) && canReconnect(state));
  // A rejected token stays rejected, so that account needs a new one.
  for (const state of ["unauthorized", "disabled", "removed"] as const) assert.ok(!serves(state) && !canReconnect(state));
});

test("an account is as bad as its worst file, and unchecked files are no trouble", () => {
  const files = (change: Partial<AccountHealth["files"]>) => {
    const counts = { available: 0, unchecked: 0, unknown: 0, unavailable: 0, returned: 0, read_failed: 0, suspected: 0, missing: 0, ...change };
    return { ...counts, total: Object.values(counts).reduce((a, b) => a + b, 0) };
  };
  const tone = (change: Partial<AccountHealth["files"]>, account: Partial<AccountHealth> = {}) =>
    accountTone({ serves: true, failed: null, files: files(change), ...account });
  assert.equal(inTrouble(files({ available: 4, unchecked: 2 })), 0);
  assert.equal(inTrouble(files({ available: 4, unknown: 1, missing: 2 })), 3);
  assert.equal(tone({ available: 4, unchecked: 2 }), "success");
  assert.equal(tone({ available: 4, suspected: 1 }), "warning");
  assert.equal(tone({ available: 4 }, { failed: "no answer" }), "warning");
  assert.equal(tone({ available: 4, missing: 1 }), "destructive");
  assert.equal(tone({ available: 4 }, { serves: false }), "destructive");
});

test("files in trouble count only while their account serves", () => {
  const account = (state: AccountView["state"], troubled_files: number) => ({ state, troubled_files }) as AccountView;
  assert.equal(troubledFiles(undefined), 0);
  assert.equal(troubledFiles([account("ready", 2), account("quota", 1), account("unauthorized", 9)]), 3);
});

test("a username comes from the name and is free", () => {
  assert.equal(usernameFor("Sonarr 4K", []), "sonarr-4k");
  assert.equal(usernameFor("  Séries (TV) ", ["other"]), "series-tv");
  assert.equal(usernameFor("Sonarr", ["SONARR", "sonarr-2"]), "sonarr-3");
  assert.equal(usernameFor("!", []), "app");
});
