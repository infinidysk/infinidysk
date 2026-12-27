const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { mkdirSync, mkdtempSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const { test } = require("node:test");
const { parseVouches, collect, labelPR, changedLines, sizeLabel } = require("./contribution-labels.cjs");

test("validate the repository trust list and reject conflicting entries before labeling", () => {
  parseVouches();
  assert.throws(() => parseVouches("github:example\n-github:Example reason"), /duplicate/);
  assert.throws(() => parseVouches("github:bad/login"), /invalid/);
  assert.throws(() => parseVouches("-github:example\treason"), /invalid/);
});

test("rechecks label the author and only an explicit ban can close new work", async () => {
  const entries = parseVouches("# example\ngithub:listed\n-github:blocked reason");
  const labels = new Set(["bug", "size:L", "vouch:trusted"]);
  const item = { number: 1, state: "open", labels: [], user: { id: 1 }, pull_request: {} };
  const closed = [];
  const definitions = [];
  const github = {
    paginate: async method => method === "labels" ? definitions : [item],
    rest: {
      issues: {
        listLabelsForRepo: "labels",
        createLabel: label => definitions.push(label),
        get: () => ({ data: item }),
        addLabels: params => labels.add(params.labels[0]),
        removeLabel: params => labels.delete(params.name),
        update: params => closed.push(params.state_reason),
        createComment: () => {},
      },
      pulls: { update: params => closed.push(params.state) },
    },
  };
  async function run(login, status, eventName = "pull_request_target", action = "opened", sender = 1) {
    item.user.login = login;
    item.labels = Array.from(labels, name => ({ name }));
    const payload = { action, sender: { id: sender }, repository: { html_url: "https://example.org" } };
    if (eventName === "pull_request_target") payload.pull_request = item;
    if (["issues", "issue_comment"].includes(eventName)) payload.issue = item;
    const context = { eventName, payload };
    const targets = await collect(github, context, entries);
    assert.deepEqual(targets, item.pull_request ? [{ number: 1, login }] : []);
    for (const target of targets) await labelPR(github, context, target, status);
    return [...labels];
  }

  const trusted = ["bug", "size:L", "vouch:trusted"];
  assert.deepEqual(await run("outside", "unknown"), ["bug", "size:L", "vouch:unvouched"]);
  // A queued result for a previous login cannot label or close the PR.
  await labelPR(github, { eventName: "pull_request_target", payload: { action: "opened" } },
    { number: 1, login: "previous" }, "denounced");
  assert.deepEqual([...labels], ["bug", "size:L", "vouch:unvouched"]);
  assert.deepEqual(await run("Listed", "vouched", "issue_comment", "created"), trusted);
  assert.deepEqual(await run("writer", "collaborator"), trusted);
  assert.deepEqual(await run("automation[bot]", "bot"), trusted);
  await assert.rejects(run("outside", ""), /unexpected status/);
  assert.deepEqual(await run("blocked", "denounced", "push"), ["bug", "size:L", "vouch:denounced"]);
  await run("blocked", "denounced", "pull_request_target", "reopened", 2);
  await run("blocked", "denounced", "pull_request_target", "synchronize");
  assert.deepEqual(closed, []);
  await run("blocked", "denounced");
  assert.deepEqual(closed, ["closed"]);

  delete item.pull_request;
  assert.deepEqual(await run("listed", null, "issues"), trusted);
  assert.deepEqual(await run("outside", null, "issues"), ["bug", "size:L"]);
  await run("blocked", null, "issues", "reopened", 2);
  await run("blocked", null, "issues", "reopened");
  assert.deepEqual(closed, ["closed", "not_planned"]);
});

test("size counts additions and deletions, falling back to tests only for test-only diffs", t => {
  const cwd = process.cwd();
  const dir = mkdtempSync(join(tmpdir(), "pr-size-"));
  t.after(() => {
    process.chdir(cwd);
    rmSync(dir, { recursive: true, force: true });
  });
  process.chdir(dir);
  const git = (...args) => execFileSync("git", args, { encoding: "utf8" }).trim();
  git("init", "-q");
  writeFileSync("lib.rs", "one line\n");
  git("add", ".");
  const base = git("write-tree");
  writeFileSync("lib.rs", "one   line\n\n");
  writeFileSync("tests.rs", "test\n".repeat(10));
  mkdirSync("ui");
  writeFileSync("ui/file.spec.ts", "test\n".repeat(20));
  git("add", ".");
  assert.equal(changedLines(base), 30);
  writeFileSync("lib.rs", "new line\n");
  assert.equal(changedLines(base), 2);

  assert.deepEqual([0, 9, 10, 29, 30, 99, 100, 499, 500, 999, 1000].map(sizeLabel), [
    "size:XS", "size:XS", "size:S", "size:S", "size:M", "size:M",
    "size:L", "size:L", "size:XL", "size:XL", "size:XXL",
  ]);
});
