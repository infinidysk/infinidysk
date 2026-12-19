// The import report reader in `src/import-report.ts` is pure, so Node runs it as it is: `npm test`.
// The reports follow the writers: `describe` and the altmount and Decypharr upgrade modules in `crates/infinidysk`,
// and `Imported`'s `Display` in `crates/import/src/writer.rs`.
import assert from "node:assert/strict";
import { test } from "node:test";
import { parseImportReport } from "../src/import-report.ts";

const counts = "Imported 2 directories, 5 files, 5 NZBs, 3 history rows, 1 queued jobs\n  fetched 0 articles to learn segment sizes\n";

test("1.x: settings stay in the raw report, Note lines are notes, and an empty tail left nothing behind", () => {
  const text = "C# schema 42: supported\nSettings:\n  admin login: created at first visit\nNote: provider password not set\n" + counts;
  const r = parseImportReport(text);
  assert.ok(r);
  assert.deepEqual(r.counts, { directories: 2, files: 5, nzbs: 5, history: 3, queued: 1 });
  assert.deepEqual(r.notes, ["provider password not set"]);
  assert.deepEqual(r.other, []);
  assert.equal(r.nothingLeftBehind, true);
});

test("altmount: notes under a Notes header, skipped files and queued jobs left behind", () => {
  const text =
    "altmount database migration 7: supported\nNot carried over:\n  1: v2 metadata\n\nNotes:\n  - quota block carried over\n" +
    counts +
    "Files not carried over: 3\n  2: no segments\n    /a/one.mkv\n    /a/two.mkv\n  1: v2 metadata\n    /b/three.mkv\n" +
    "Queued jobs not carried over: 1\n  /queue/job.nzb: queued NZB file not found\n";
  const r = parseImportReport(text);
  assert.ok(r);
  assert.deepEqual(r.notes, ["quota block carried over"]);
  assert.deepEqual(r.skipped, [
    { reason: "no segments", count: 2, paths: ["/a/one.mkv", "/a/two.mkv"] },
    { reason: "v2 metadata", count: 1, paths: ["/b/three.mkv"] },
  ]);
  assert.deepEqual(r.omitted, ["/queue/job.nzb: queued NZB file not found"]);
  assert.deepEqual(r.other, []);
  assert.equal(r.nothingLeftBehind, false);
});

test("altmount: a folder named like a root folder is a warning, so it never claims nothing was left behind", () => {
  const warning = "Folders named like infinidysk's own root folders: content, nzbs; their old paths cannot be served";
  const r = parseImportReport("altmount database migration 7: supported\n" + warning + "\nQueue: none\n" + counts);
  assert.ok(r);
  assert.deepEqual(r.other, [warning]);
  assert.equal(r.nothingLeftBehind, false);
});

test("Decypharr: survey and appended note lines and the closing next steps are kept, so it never claims nothing was left behind", () => {
  const steps = "Create a new admin account. The pending queue is not migrated.";
  const text =
    "Decypharr install\n  mount: /mnt/old (rclone)\n  notes:\n    - drain the Decypharr queue before cutover\n" +
    "  - 4 signed STRM identities imported.\n" +
    counts +
    steps +
    "\n";
  const r = parseImportReport(text);
  assert.ok(r);
  assert.deepEqual(r.notes, ["drain the Decypharr queue before cutover", "4 signed STRM identities imported."]);
  assert.deepEqual(r.other, [steps]);
  assert.equal(r.nothingLeftBehind, false);
});

test("a line the reader does not know inside the skipped list is kept, not dropped", () => {
  const r = parseImportReport(counts + "Files not carried over: 1\n  stray detail\n");
  assert.ok(r);
  assert.deepEqual(r.skipped, []);
  assert.deepEqual(r.other, ["stray detail"]);
  assert.equal(r.nothingLeftBehind, false);
});

test("no counts line: the dialog shows the raw report alone", () => {
  assert.equal(parseImportReport("import failed\n"), null);
});
