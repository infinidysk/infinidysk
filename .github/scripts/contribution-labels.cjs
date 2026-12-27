const { execFileSync } = require("node:child_process");
const { readFileSync } = require("node:fs");

const trusted = "vouch:trusted";
const unvouched = "vouch:unvouched";
const denounced = "vouch:denounced";
const vouchLabels = [
  { name: trusted, color: "1f883d", description: "Trusted author." },
  { name: unvouched, color: "fbca04", description: "PR author is not yet vouched." },
  { name: denounced, color: "d1242f", description: "Author is banned from contributing." },
];
const sizes = [
  { name: "size:XS", color: "0e8a16", limit: 10 },
  { name: "size:S", color: "5ebd3e", limit: 30 },
  { name: "size:M", color: "fbca04", limit: 100 },
  { name: "size:L", color: "fe7d37", limit: 500 },
  { name: "size:XL", color: "d93f0b", limit: 1000 },
  { name: "size:XXL", color: "b60205", limit: Infinity },
];

async function ensureLabels(github, repo, definitions) {
  const api = github.rest.issues;
  const labels = await github.paginate(api.listLabelsForRepo, { ...repo, per_page: 100 });
  for (const label of definitions) {
    const current = labels.find(({ name }) => name === label.name);
    if (!current) {
      try {
        await api.createLabel({ ...repo, ...label });
      } catch (error) {
        // Another run may have created the same label since we read the list.
        if (!error.response?.data?.errors?.some(e => e.code === "already_exists")) throw error;
      }
    } else if (current.color !== label.color || current.description !== label.description) {
      await api.updateLabel({ ...repo, ...label });
    }
  }
}

// Never replace the whole set. Maintainers and other workflows can be labeling in parallel.
async function sync(github, repo, item, managed, next) {
  const api = github.rest.issues;
  const params = { ...repo, issue_number: item.number };
  const current = new Set(item.labels.map(label => label.name));
  if (next && !current.has(next)) await api.addLabels({ ...params, labels: [next] });
  for (const { name } of managed) {
    if (name === next || !current.has(name)) continue;
    try {
      await api.removeLabel({ ...params, name });
    } catch (error) {
      if (error.status !== 404) throw error;
    }
  }
}

function parseVouches(text = readFileSync(".github/VOUCHED.td", "utf8")) {
  const entries = new Map();
  for (const [index, raw] of text.split("\n").entries()) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const match = /^(-?)github:([a-z0-9]+(?:-[a-z0-9]+)*)(?:\s+.*)?$/i.exec(line);
    const login = match?.[2].toLowerCase();
    if (!login || login.length > 39 || entries.has(login)) {
      throw new Error(`.github/VOUCHED.td:${index + 1}: invalid or duplicate GitHub login`);
    }
    entries.set(login, match[1] ? denounced : trusted);
  }
  return entries;
}

function shouldClose(item, eventName, payload) {
  // A sweep or recheck never closes existing work. Respect a maintainer reopening it.
  if (!["issues", "pull_request_target"].includes(eventName)) return false;
  if (item.user.type === "Bot" || ["OWNER", "MEMBER", "COLLABORATOR"].includes(item.author_association)) {
    return false;
  }
  return payload.action === "opened" ||
    (payload.action === "reopened" && payload.sender.id === item.user.id);
}

async function vouch(github, context, entries = parseVouches()) {
  const { repo, payload, eventName } = context;
  const api = github.rest.issues;
  await ensureLabels(github, repo, vouchLabels);
  const number = payload.issue?.number ?? payload.pull_request?.number;
  const items = number
    ? [(await api.get({ ...repo, issue_number: number })).data]
    : await github.paginate(api.listForRepo, { ...repo, state: "open", per_page: 100 });

  // The issues API returns both issues and PRs. Only PRs get implicit trust
  // from write access and an explicit label for an unlisted author.
  for (const item of items) {
    if (item.state !== "open" || !item.user) continue;
    const { login, type } = item.user;
    let label = entries.get(login.toLowerCase());
    if (item.pull_request) {
      if (type === "Bot") {
        label = trusted;
      } else if (label !== trusted) {
        const { data } = await github.rest.repos.getCollaboratorPermissionLevel({ ...repo, username: login });
        label = ["admin", "write", "maintain"].includes(data.permission) ? trusted : label ?? unvouched;
      }
    }
    await sync(github, repo, item, vouchLabels, label);

    if (label !== denounced || !shouldClose(item, eventName, payload)) continue;
    const params = { ...repo, issue_number: item.number };
    if (item.pull_request) {
      await github.rest.pulls.update({ ...repo, pull_number: item.number, state: "closed" });
    } else {
      await api.update({ ...params, state: "closed", state_reason: "not_planned" });
    }
    const guide = `${payload.repository.html_url}/blob/main/CONTRIBUTING.md#contributor-labels`;
    await api.createComment({
      ...params,
      body: `Closed because this account is [banned from contributing](${guide}).`,
    });
  }
}

const testPaths = [
  "**/test/**", "**/tests/**", "**/__tests__/**", "**/benches/**",
  "**/tests.rs", "**/loom_models.rs", "crates/testkit/**", "crates/bench/**",
  "ui/e2e/**", "**/*.test.*", "**/*.spec.*", ".github/scripts/test-*", "fuzz/**",
];

function git(...args) {
  return execFileSync("git", args, { encoding: "utf8", maxBuffer: 32 * 1024 * 1024 });
}

function changedLines(range) {
  function count(paths) {
    const stats = git("diff", "--numstat", "--ignore-all-space", "--ignore-blank-lines",
      "--no-ext-diff", "--no-textconv", range, "--", ".", ...paths);
    let lines = 0;
    for (const [, added, removed] of stats.matchAll(/^(\d+)\t(\d+)\t/gm)) {
      lines += Number(added) + Number(removed);
    }
    return lines;
  }
  return count(testPaths.map(path => `:(glob,exclude)${path}`)) || count([]);
}

function sizeLabel(lines) {
  return sizes.find(({ limit }) => lines < limit).name;
}

async function size(github, context) {
  const { repo, payload } = context;
  await ensureLabels(github, repo, sizes.map(({ name, color, limit }, i) => {
    const min = sizes[i - 1]?.limit ?? 0;
    const range = limit === Infinity ? `${min}+` : `${min}-${limit - 1}`;
    return { name, color, description: `${range} changed lines. Tests count only on test-only PRs.` };
  }));
  const pulls = github.rest.pulls;
  const candidates = payload.pull_request
    ? [(await pulls.get({ ...repo, pull_number: payload.pull_request.number })).data]
    : await github.paginate(pulls.list, { ...repo, state: "open", per_page: 100 });

  for (const pr of candidates) {
    if (pr.state !== "open") continue;
    git("fetch", "--no-tags", "--filter=blob:none", "origin", pr.base.sha, pr.head.sha);
    const lines = changedLines(`${pr.base.sha}...${pr.head.sha}`);
    // A sweep can overlap a push. Don't apply a previous diff to a new head.
    const { data: current } = await pulls.get({ ...repo, pull_number: pr.number });
    if (current.state !== "open" || current.head.sha !== pr.head.sha || current.base.sha !== pr.base.sha) {
      continue;
    }
    const label = sizeLabel(lines);
    console.log(`PR #${pr.number}: ${lines} changed lines -> ${label}`);
    await sync(github, repo, current, sizes, label);
  }
}

module.exports = { vouch, size, parseVouches, changedLines, sizeLabel };
